//! A session driven by a program: what waits while the model works, stopping, going back, branching, settings.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::{FakeResponses, Output};
use common::{call, say};
use rusthand_app::context::resolve;
use rusthand_app::control::files::What;
use rusthand_app::control::{history, Controller, Mode, Sent};
use rusthand_app::session::{info, New};
use rusthand_app::settings::Home;
use rusthand_runtime::shell::find_bash;
use rusthand_runtime::util::{read_json, truthy};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Ends only a test that is broken: starting Git and bash takes seconds each on a busy Windows computer.
const LONG: Duration = Duration::from_secs(120);

struct Driven {
    ctl: Arc<Controller>,
    home: Home,
    work: PathBuf,
    events: Receiver<Value>,
    seen: Vec<Value>,
    srv: FakeResponses,
    _dir: TempDir,
}

fn driven(script: Vec<Output>) -> Driven {
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    let srv = FakeResponses::new(script);
    let settings = json!({"api_base": srv.url, "provider": "openai-responses", "auth": "none", "api_key_env": "",
        "model": "offline", "session_titles": "off"});
    for (key, value) in settings.as_object().unwrap() {
        home.save_setting(key, value.clone()).unwrap();
    }
    let session = home.create(New { cwd: Some(&work), interactive: true, ..New::default() }).unwrap();
    let ctl = Controller::open(&home, &session, &work, None).unwrap();
    let (sender, events) = channel();
    let sender = Mutex::new(sender);
    ctl.listen(Arc::new(move |event| drop(sender.lock().unwrap().send(event.clone()))));
    Driven { ctl, home, work, events, seen: Vec::new(), srv, _dir: dir }
}

impl Driven {
    fn until(&mut self, kind: &str) -> Value {
        loop {
            let event = self.events.recv_timeout(LONG);
            let event = event.unwrap_or_else(|e| panic!("no {kind}: {e}; {:?}", self.seen));
            self.seen.push(event.clone());
            if event["type"] == kind {
                return event;
            }
        }
    }

    fn all(&self, kind: &str) -> Vec<&Value> {
        self.seen.iter().filter(|event| event["type"] == kind).collect()
    }

    fn start(&mut self, text: &str) {
        assert_eq!(self.ctl.send(text, Vec::new(), Mode::Steer), Ok(Sent::Started));
    }

    fn turn(&mut self, text: &str) {
        self.start(text);
        self.until("idle");
    }

    /// Send `text` while the model works; its ID in the queue.
    fn wait_with(&self, text: &str, mode: Mode) -> String {
        assert_eq!(self.ctl.send(text, Vec::new(), mode), Ok(Sent::Queued));
        self.ctl.waiting().last().unwrap()["id"].as_str().unwrap().into()
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.work.join(name)).ok()
    }

    /// What the person has said, as the model was told in its `k`th call.
    fn told(&self, k: usize) -> Vec<String> {
        let body = &self.srv.bodies()[k];
        let items = body["input"].as_array().unwrap().iter().filter(|item| item["role"] == "user");
        items.map(|item| item["content"][0]["text"].as_str().unwrap_or_default().to_string()).collect()
    }
}

fn no_bash() -> bool {
    let missing = find_bash().is_none();
    if missing {
        eprintln!("skipped: no bash");
    }
    missing
}

fn bash(command: &str) -> Vec<Value> {
    vec![call("bash", 1, json!({ "command": command }))]
}

/// An answer that is given once the test lets it go; it says when it was asked for.
fn held(answer: Vec<Value>) -> (Output, Receiver<()>, Sender<()>) {
    let (sender, asked) = channel();
    let (release, released) = channel::<()>();
    let (sender, released) = (Mutex::new(sender), Mutex::new(released));
    let make = move |_: &Value| {
        let _ = sender.lock().unwrap().send(());
        let _ = released.lock().unwrap().recv_timeout(LONG);
        answer.clone()
    };
    (Output::Make(Box::new(make)), asked, release)
}

#[test]
fn a_queued_message_waits_for_the_turn_and_a_steering_one_for_the_next_step() {
    let (first, asked, release) = held(vec![say("one")]);
    let mut d = driven(vec![first, vec![say("two")].into(), vec![say("three")].into()]);
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    let later = d.wait_with("later", Mode::Queue);
    let sooner = d.wait_with("sooner", Mode::Steer);
    assert_eq!(d.until("queue_changed")["state"]["queued_messages"][0]["mode"], "queue");
    release.send(()).unwrap();
    d.until("idle");
    let sent: Vec<(&Value, &Value)> = d.all("user").iter().map(|e| (&e["text"], &e["queue_id"])).collect();
    assert_eq!(
        sent,
        [(&json!("begin"), &Value::Null), (&json!("sooner"), &json!(sooner)), (&json!("later"), &json!(later))]
    );
    assert_eq!((d.told(1).last().unwrap().as_str(), d.told(2).last().unwrap().as_str()), ("sooner", "later"));
    assert!(d.ctl.waiting().is_empty() && !d.ctl.busy());
}

#[test]
fn messages_with_the_same_words_are_taken_back_by_their_own_ids() {
    let (first, asked, release) = held(vec![say("one")]);
    let mut d = driven(vec![first, vec![say("two")].into(), vec![say("three")].into()]);
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    let queued = d.wait_with("same", Mode::Queue);
    let old = d.wait_with("same", Mode::Steer);
    let new = d.wait_with("same", Mode::Steer);
    assert!(d.ctl.unqueue(&old).unwrap_err().0.contains("newest"));
    assert_eq!(d.ctl.unqueue(&new).unwrap(), "same");
    assert!(d.ctl.unqueue(&new).unwrap_err().0.contains("read it already"));
    assert_eq!(d.ctl.waiting().len(), 2);
    assert_eq!(d.ctl.unqueue(&queued).unwrap(), "same");
    release.send(()).unwrap();
    d.until("idle");
    let ids: Vec<Value> = d.all("user").iter().map(|event| event["queue_id"].clone()).collect();
    assert_eq!(ids, [Value::Null, json!(old)]);
    assert_eq!(d.srv.requests().len(), 2);
}

#[test]
fn a_message_sent_during_a_command_is_read_at_the_next_step_with_its_image() {
    if no_bash() {
        return;
    }
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01".to_vec();
    let mut d = driven(vec![bash("while [ ! -e go ]; do sleep 0.05; done").into(), vec![say("seen")].into()]);
    d.start("begin");
    d.until("tool_start");
    assert_eq!(d.ctl.send("look", vec![("a.png".into(), png.clone())], Mode::Steer), Ok(Sent::Queued));
    assert_eq!(d.ctl.waiting()[0]["images"], json!(["a.png"]));
    std::fs::write(d.work.join("go"), "").unwrap();
    d.until("idle");
    let read = d.all("user").pop().unwrap().clone();
    assert_eq!((&read["queued"], &read["pictures"]), (&json!(true), &json!(["0001.png"])));
    assert_eq!(d.ctl.picture("0001.png"), Some(png));
    assert!(d.srv.bodies()[1]["input"].to_string().contains("input_image"));
    let past = history(&d.ctl.dir).into_iter().find(|event| event["text"] == "look").unwrap();
    assert_eq!((&past["queued"], &past["pictures"]), (&json!(true), &json!(["0001.png"])));
}

#[test]
fn a_stopped_turn_gives_back_what_waited_and_is_at_rest_when_it_says_so() {
    let (first, asked, _release) = held(vec![say("never read")]);
    let mut d = driven(vec![first, vec![say("on we go")].into()]);
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    d.wait_with("steer me", Mode::Steer);
    d.wait_with("and then", Mode::Queue);
    let start = Instant::now();
    d.ctl.interrupt();
    let end = d.until("turn_end");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!((&end["status"], &end["give_back"]), (&json!("interrupted"), &json!(["steer me", "and then"])));
    assert!(!d.ctl.busy());
    assert_eq!(d.ctl.rewind(0, What::Conversation, false).unwrap().text, "begin");
    d.until("idle");
    assert_eq!(d.all("stopping").len(), 1);
    d.turn("again");
    assert!(!d.told(1).iter().any(|text| text.contains("steer me") || text.contains("begin")));
    assert!(d.told(1).last().unwrap().contains("<environment>")); // it is the first message again
}

#[test]
fn a_failed_turn_returns_the_messages_it_never_started() {
    let (first, asked, release) = held(vec![say("unused")]);
    let Output::Make(wait) = first else { unreachable!() };
    // the service refuses the request after the messages have come
    let refusing = Output::Make(Box::new(move |body| {
        wait(body);
        vec![json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": ""}]})]
    }));
    let empty = || Output::Items(vec![say("")]);
    let mut d = driven(vec![refusing, empty(), empty()]);
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    d.wait_with("and then", Mode::Queue);
    release.send(()).unwrap();
    let returned = d.until("returned");
    assert_eq!(returned["texts"], json!(["and then"]));
    d.until("idle");
    assert!(d.ctl.waiting().is_empty());
}

#[test]
fn what_a_turn_changed_is_undone_and_rewound() {
    if no_bash() {
        return;
    }
    let mut d = driven(vec![
        bash("echo one > a.txt").into(),
        vec![say("made a")].into(),
        bash("echo two > a.txt; echo b > b.txt").into(),
        vec![say("made b")].into(),
        vec![say("told")].into(),
    ]);
    assert!(d.ctl.rewind(0, What::Both, false).is_err() && d.ctl.undo().is_err());
    d.turn("make a");
    d.turn("make b");
    let changes = d.ctl.changes(None, None).unwrap().unwrap();
    let names: Vec<&str> = changes.files.iter().map(|file| file.path.as_str()).collect();
    assert!(names == ["a.txt", "b.txt"] && changes.patch.contains("+two"), "{names:?}");
    // a part of it, then all of it
    let (label, done) = d.ctl.revert_files(&["b.txt"]).unwrap();
    assert_eq!((label.as_str(), done.len(), d.read("b.txt")), ("make b", 1, None));
    let (_, done) = d.ctl.undo().unwrap();
    assert_eq!((done.len(), d.read("a.txt").as_deref().map(str::trim)), (1, Some("one")));
    assert!(d.ctl.rewind(7, What::Both, false).is_err());
    let back = d.ctl.rewind(0, What::Both, false).unwrap();
    assert_eq!((back.text.as_str(), back.files, d.read("a.txt")), ("make a", 1, None));
    assert!(history(&d.ctl.dir).is_empty() && d.ctl.fresh());
    d.turn("what happened?");
    assert!(d.srv.bodies()[4]["input"].to_string().contains("these files are back to their earlier state"));
}

#[test]
fn a_reply_branches_into_a_session_of_its_own() {
    let mut d = driven(vec![vec![say("first")].into(), vec![say("second")].into()]);
    d.turn("one");
    d.turn("two");
    assert!(d.ctl.branch(2).is_err());
    let copy = d.ctl.branch(0).unwrap();
    let texts = |dir: &PathBuf| -> Vec<Value> {
        let said = |e: &Value| ["user", "assistant"].contains(&e["type"].as_str().unwrap());
        history(dir).into_iter().filter(said).map(|event| event["text"].clone()).collect()
    };
    assert_eq!(texts(&copy), ["one", "first"]);
    assert_eq!(texts(&d.ctl.dir), ["one", "first", "two", "second"]);
    assert!(info(&copy).unwrap().title.ends_with("(branch)"));
    let items = read_json(&copy.join("transcript.json")).unwrap().unwrap().to_string();
    assert!(items.contains("first") && !items.contains("second"));
    assert_eq!(texts(&d.ctl.branch(1).unwrap()).len(), 4);
}

#[test]
fn the_persons_own_command_is_shared_and_stopped() {
    if no_bash() {
        return;
    }
    let mut d = driven(vec![vec![say("I see")].into()]);
    assert!(d.ctl.shell(" ", true).is_err());
    let ran = d.ctl.shell("echo private", false).unwrap();
    assert_eq!((&ran["rc"], &ran["output"]), (&json!(0), &json!("private")));
    d.ctl.shell("echo shared; exit 3", true).unwrap();
    let ctl = d.ctl.clone();
    let line = "echo begun; : > begun.txt; sleep 30";
    let running = std::thread::spawn(move || ctl.shell(line, false).unwrap()["output"].clone());
    let start = Instant::now();
    while !d.work.join("begun.txt").exists() {
        assert!(start.elapsed() < LONG, "the command did not begin");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(d.ctl.shell("echo no", false).is_err());
    let start = Instant::now();
    d.ctl.interrupt();
    assert!(running.join().unwrap().as_str().unwrap().ends_with("[stopped]"));
    assert!(start.elapsed() < Duration::from_secs(20));
    d.turn("what did I run?");
    let told = d.srv.bodies()[0]["input"].to_string();
    assert!(told.contains("$ echo shared; exit 3\\nshared\\n[exit 3]") && !told.contains("echo private"), "{told}");
}

#[test]
fn settings_chosen_while_the_model_works_are_set_when_it_is_done() {
    let (first, asked, release) = held(vec![say("one")]);
    let mut d = driven(vec![first, vec![say("two")].into()]);
    let model = |d: &Driven| d.ctl.config()["model"].clone();
    for (key, value) in [
        ("model", json!("")),
        ("model", json!(3)),
        ("next_question", json!("yes")),
        ("reasoning_effort", json!("a lot")),
        ("compaction", json!({"enabled": 1})),
        ("workdir", json!("/")),
    ] {
        assert!(d.ctl.configure(key, value).is_err(), "{key}");
    }
    d.ctl.configure("next_question", json!(true)).unwrap();
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    d.ctl.configure("reasoning_effort", json!("low")).unwrap();
    d.ctl.configure("model", json!("another")).unwrap();
    assert_eq!(model(&d), "offline");
    release.send(()).unwrap();
    assert!(d.until("idle")["problem"].is_null());
    assert_eq!(model(&d), "another");
    d.turn("again");
    let last = d.srv.bodies().pop().unwrap();
    assert_eq!((&last["model"], &last["reasoning"]["effort"]), (&json!("another"), &json!("low")));
    let kept = read_json(&d.ctl.dir.join("config.json")).unwrap().unwrap();
    assert_eq!((&kept["model"], &kept["next_question"]), (&json!("another"), &json!(true)));
    assert!(truthy(&d.home.load_settings()["next_question"]));
}

#[test]
fn a_rewind_is_shown_before_it_is_done() {
    if no_bash() {
        return;
    }
    let mut d = driven(vec![bash("echo new > a.txt; echo c > c.txt").into(), vec![say("done")].into()]);
    std::fs::write(d.work.join("a.txt"), "old\n").unwrap();
    std::fs::write(d.work.join("mine.txt"), "before\n").unwrap();
    d.turn("change them");
    std::fs::write(d.work.join("mine.txt"), "my later edit\n").unwrap();
    let shown = d.ctl.rewind_preview(0).unwrap().unwrap();
    let files: Vec<(&str, char)> = shown.iter().map(|p| (p.file.path.as_str(), p.file.status)).collect();
    assert_eq!(files, [("a.txt", 'M'), ("c.txt", 'A')]);
    assert_eq!(d.read("a.txt").as_deref(), Some("new\n")); // only looked at
    assert!(d.ctl.rewind_preview(1).is_err());
    assert_eq!(d.ctl.rewind(0, What::Code, false).unwrap().files, 2);
    assert_eq!((d.read("a.txt").as_deref(), d.read("mine.txt").as_deref()), (Some("old\n"), Some("my later edit\n")));
}

#[test]
fn the_state_says_what_goes_on_and_missed_events_come_again() {
    let (first, asked, release) = held(vec![say("one two")]);
    let mut d = driven(vec![first]);
    let state = d.ctl.state();
    assert_eq!((&state["busy"], &state["model"], &state["items"]), (&json!(false), &json!("offline"), &json!(0)));
    assert_eq!((&state["since"], &state["doing"], &state["cost"]), (&Value::Null, &Value::Null, &json!("")));
    assert_eq!(state["service"], "127.0.0.1");
    d.start("begin");
    asked.recv_timeout(LONG).unwrap();
    let state = d.ctl.state();
    assert_eq!((&state["busy"], &state["doing"]["kind"]), (&json!(true), &json!("thinking")));
    assert!(state["since"].as_f64().is_some());
    release.send(()).unwrap();
    let idle = d.until("idle");
    assert_eq!((&idle["state"]["busy"], &idle["state"]["model_calls"]), (&json!(false), &json!(1)));
    let last = idle["seq"].as_u64().unwrap();
    assert_eq!(d.ctl.events_after(0).unwrap(), d.seen);
    assert_eq!(d.ctl.events_after(last - 1).unwrap(), [idle]);
    assert_eq!((d.ctl.events_after(last), d.ctl.events_after(last + 1)), (Some(vec![]), None));
    let context = d.ctl.context();
    let kinds: Vec<&Value> = context["items"].as_array().unwrap().iter().map(|item| &item["kind"]).collect();
    assert_eq!(kinds, ["user", "reasoning", "assistant", "note"]); // the last is the status line
    assert_eq!(context["items"][2]["preview"], "one two");
    let tokens: i64 = context["items"].as_array().unwrap().iter().filter_map(|item| item["tokens"].as_i64()).sum();
    assert!((tokens - context["tokens"].as_i64().unwrap()).abs() <= 2);
}

#[test]
fn a_turn_in_another_window_is_followed_and_gone_on_from() {
    let (first, asked, release) = held(vec![say("one")]);
    let mut d = driven(vec![first, vec![say("two")].into()]);
    let other = Controller::open(&d.home, &d.ctl.dir, &d.work, None).unwrap();
    other.send("from there", Vec::new(), Mode::Steer).unwrap();
    asked.recv_timeout(LONG).unwrap();
    let seen = d.until("external");
    assert_eq!((&seen["done"], &seen["state"]["elsewhere"]), (&json!(false), &json!(true)));
    assert_eq!(seen["history"][0]["text"], "from there");
    assert!(d.ctl.send("meanwhile", Vec::new(), Mode::Steer).unwrap_err().0.contains("another RustHand window"));
    release.send(()).unwrap();
    let end = loop {
        let seen = d.until("external");
        if seen["done"] == true {
            break seen;
        }
    };
    assert_eq!((&end["history"][1]["text"], &end["state"]["elsewhere"]), (&json!("one"), &json!(false)));
    d.turn("and here");
    let told = d.told(1);
    assert!(told[0].ends_with("from there") && told[1] == "and here", "{told:?}");
    other.close();
}

#[test]
fn a_next_question_is_suggested_once_and_only_after_a_turn_that_ended_well() {
    let mut d = driven(vec![vec![say("Fixed it. Want a test?")].into(), vec![say("Add a regression test")].into()]);
    assert_eq!(d.ctl.state()["suggestion_turn"], Value::Null);
    d.turn("Fix this failure");
    let turn = d.ctl.state()["suggestion_turn"].as_str().unwrap().to_string();
    assert_eq!(d.ctl.suggest("wrong", false)["status"], "stale");
    assert_eq!(d.ctl.suggest(&turn, false)["status"], "disabled");
    d.ctl.configure("next_question", json!(true)).unwrap();
    let before = std::fs::read(d.ctl.dir.join("transcript.json")).unwrap();
    assert_eq!(d.ctl.suggest(&turn, false)["status"], "pending");
    let told = d.until("suggestion");
    assert_eq!((&told["status"], &told["text"]), (&json!("ready"), &json!("Add a regression test")));
    assert_eq!(d.ctl.suggest(&turn, false)["text"], "Add a regression test");
    assert_eq!(std::fs::read(d.ctl.dir.join("transcript.json")).unwrap(), before);
    d.ctl.close();
    // the same after a restart, without another request
    let again = Controller::open(&d.home, &d.ctl.dir, &d.work, None).unwrap();
    assert_eq!(again.state()["suggestion_turn"], json!(turn));
    assert_eq!(again.suggest(&turn, false)["text"], "Add a regression test");
    assert_eq!(d.srv.requests().len(), 2);
    again.rewind(0, What::Conversation, false).unwrap();
    assert_eq!(again.suggest(&turn, false)["status"], "stale");
}
