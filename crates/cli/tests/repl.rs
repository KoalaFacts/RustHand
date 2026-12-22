//! The interactive session, driven as a person drives it: keys go in as a terminal sends them, and what is on the
//! screen is read back.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::{FakeResponses, Output};
use common::server::Server;
use common::{call, say};
use rusthand_app::context::resolve;
use rusthand_app::settings::Home;
use rusthand_app::ui::keys::{Input, Parser};
use rusthand_app::ui::repl::{Msg, Repl, Start};
use rusthand_app::ui::screen::Screen;
use rusthand_app::ui::text::{plain_lines, width, Line};
use rusthand_runtime::shell::find_bash;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::TempDir;

#[derive(Default)]
struct Shown {
    size: (usize, usize),
    frame: String,
    /// What was said to the terminal, and what was left in it at the end.
    said: String,
    left: Option<String>,
}

struct Fake(Arc<Mutex<Shown>>);

impl Screen for Fake {
    fn size(&self) -> (usize, usize) {
        self.0.lock().unwrap().size
    }

    fn draw(&mut self, rows: &[Line], cursor: Option<(usize, usize)>) {
        let mut shown = self.0.lock().unwrap();
        let text = plain_lines(rows);
        let (columns, height) = shown.size;
        assert_eq!(rows.len(), height, "{text}");
        assert!(text.lines().all(|line| width(line) <= columns), "{text}");
        assert!(cursor.is_none_or(|(row, _)| row < height));
        shown.frame = text;
    }

    fn forget(&mut self) {}

    fn say(&mut self, sequence: &str) {
        self.0.lock().unwrap().said += sequence;
    }

    fn mouse(&mut self, _: bool) {}

    fn lend(&mut self, work: &mut dyn FnMut()) {
        work();
    }

    fn suspend(&mut self) {}

    fn leave(&mut self, rows: &[Line]) {
        self.0.lock().unwrap().left = Some(plain_lines(rows));
    }
}

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
}

/// A trusted folder whose sessions go to `url`, which needs no key.
fn place(url: &str) -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    home.save_setting("api_base", url.into()).unwrap();
    home.save_setting("session_titles", "off".into()).unwrap();
    home.set_trust(&work, true).unwrap();
    Place { home, work, _dir: dir }
}

struct Driver {
    shown: Arc<Mutex<Shown>>,
    sender: Sender<Msg>,
    thread: Option<JoinHandle<i32>>,
}

impl Place {
    fn start(&self) -> Driver {
        self.start_with(Start::default)
    }

    fn start_with(&self, start: impl FnOnce() -> Start + Send + 'static) -> Driver {
        let shown = Arc::new(Mutex::new(Shown { size: (140, 60), ..Shown::default() }));
        let (sender, messages) = channel();
        let (home, work, screen, own) = (self.home.clone(), self.work.clone(), shown.clone(), sender.clone());
        let thread = std::thread::spawn(move || {
            Repl::new(&home, &work, Box::new(Fake(screen)), own, messages).run(start()).unwrap()
        });
        Driver { shown, sender, thread: Some(thread) }
    }

    fn session(&self) -> PathBuf {
        self.home.all_sessions()[0].path.clone()
    }
}

impl Driver {
    /// Keys as a terminal sends them.
    fn send(&self, keys: &str) {
        let mut parser = Parser::default();
        let mut inputs = parser.feed(keys.as_bytes());
        inputs.extend(parser.flush());
        for input in inputs {
            self.input(input);
        }
    }

    fn input(&self, input: Input) {
        assert!(self.sender.send(Msg::Input(input)).is_ok(), "the session is over");
    }

    fn frame(&self) -> String {
        self.shown.lock().unwrap().frame.clone()
    }

    fn until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let frame = self.frame();
            if done(&frame) {
                return frame;
            }
            let over = self.thread.as_ref().is_some_and(JoinHandle::is_finished);
            assert!(!over && start.elapsed() < Duration::from_secs(20), "waiting for {what}:\n{frame}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn sees(&self, text: &str) -> String {
        self.until(&format!("{text:?}"), |frame| frame.contains(text))
    }

    /// The text in the input.
    fn input_is(&self, text: &str) {
        let text = text.to_string();
        self.until(&format!("the input to be {text:?}"), |frame| typed(frame) == text);
    }

    /// Send a message and wait for the turn to end.
    fn turn(&self, text: &str) -> String {
        let ends = |frame: &str| frame.matches(" ╰─ ").count();
        let before = ends(&self.frame());
        self.send(&format!("{text}\r"));
        self.until("the turn to end", |frame| ends(frame) > before && !frame.contains(" ┆"))
    }

    /// Quit, and return what is left in the terminal.
    fn quit(&mut self) -> String {
        self.send("\x04");
        self.ended()
    }

    fn ended(&mut self) -> String {
        assert_eq!(self.thread.take().unwrap().join().unwrap(), 0);
        self.shown.lock().unwrap().left.clone().unwrap()
    }
}

/// What stands between the two rules.
fn typed(frame: &str) -> String {
    let lines: Vec<&str> = frame.lines().collect();
    let rules: Vec<usize> = (0..lines.len()).filter(|i| lines[*i].starts_with("────")).collect();
    let [.., above, below] = rules[..] else { return "no input".into() };
    let inside = lines[above + 1..below].iter().map(|line| line.chars().skip(2).collect::<String>());
    let text = inside.collect::<Vec<_>>().join("\n");
    let empty = text.starts_with("Ask anything ·") || text.starts_with("Write to the model;");
    if empty {
        String::new()
    } else {
        text
    }
}

fn sent(srv: &Server, k: usize) -> String {
    srv.bodies()[k]["input"].to_string()
}

/// Wait until the first request is on its way: a message sent earlier goes with it.
fn asked(srv: &Server) {
    let start = Instant::now();
    while srv.requests().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "no request");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_message_is_answered_and_the_conversation_stays_in_the_terminal() {
    let srv = FakeResponses::new([vec![say("Hi **there**.\n\n- a\n- b")], vec![say("Again.")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.sees("? for shortcuts");
    let frame = d.turn("hello");
    assert!(frame.contains(" › hello") && frame.contains(" ├─ Hi there.") && frame.contains(" │  - b"), "{frame}");
    assert!(frame.contains(" ╰─ ✓ Worked for 0s"), "{frame}");
    assert!(sent(&srv, 0).contains("<context>") && sent(&srv, 0).contains("hello"));
    d.turn("once more");
    assert_eq!(sent(&srv, 1).matches("<context>").count(), 1);
    let left = d.quit();
    assert!(
        left.contains("Hi there.") && left.contains("Again.") && left.contains("Session saved · 2.0K in"),
        "{left}"
    );
    assert!(left.trim_end().ends_with(&format!("--resume {})", p.home.all_sessions()[0].id())));

    // and it reads the same when it is resumed
    let dir = p.session();
    let mut d = p.start_with(move || Start { resume: Some(dir), ..Start::default() });
    let frame = d.sees("Resumed · 2 model calls so far");
    assert!(frame.contains(" ├─ Hi there.") && frame.matches(" ╰─ ✓ Worked for").count() == 2, "{frame}");
    d.quit();
}

#[test]
fn a_running_command_is_shown_and_escape_stops_it() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let run = |k, command: &str| vec![call("bash", k, json!({ "command": command }))];
    let srv = FakeResponses::new([
        run(1, "echo made > a.txt; echo fine"),
        run(2, "for i in 1 2 3 4 5 6; do echo line$i; done; sleep 30"),
        vec![say("Going on.")],
    ]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.sees("? for shortcuts");
    d.send("work\r");
    let frame = d.sees(" │    line6");
    assert!(frame.contains("Running…") && frame.contains(" │  $ for i in 1 2 3") && frame.contains("esc to interrupt"));
    assert!(frame.contains("line3") && !frame.contains("line2\n"), "{frame}");
    d.send("\x0f");
    let whole = d.until("the whole output", |f| f.contains("running") && f.contains(" │    line1"));
    assert!(whole.contains(" │    fine"), "{whole}");
    d.send("\x0f");
    d.send("also this\r");
    d.sees(" ↳ also this · at the next step");
    d.send("typed");
    let start = Instant::now();
    d.send("\x1b");
    let frame = d.sees("Interrupted · tell the model");
    assert!(start.elapsed() < Duration::from_secs(15));
    assert!(frame.contains("Ran 2 shell commands · stopped") && !frame.contains("Running"), "{frame}");
    d.sees("Not sent: also this · back in the input");
    d.input_is("also this\n\ntyped");
    d.send("\x03");
    d.input_is("");
    d.turn("go on");
    assert!(sent(&srv, 2).contains("the user interrupted your previous turn") && !sent(&srv, 2).contains("also this"));
    d.quit();
}

#[test]
fn a_reply_stopped_midway_is_kept_for_the_model() {
    let srv = Server::start(|k, _, conn| {
        if k > 0 {
            let done = json!({"id": "r", "status": "completed", "model": "fake", "output": [say("ok")], "usage": {}});
            return conn.sse(&common::providers::stream_events(&done));
        }
        conn.head(200, &[("Content-Type", "text/event-stream")]);
        let delta = json!({"type": "response.output_text.delta", "delta": "First half,\n\nand"});
        conn.event(Some("response.output_text.delta"), &delta.to_string());
        std::thread::sleep(Duration::from_secs(8));
    });
    let p = place(&srv.url);
    let mut d = p.start();
    d.send("write\r");
    d.sees("First half,");
    d.send("\x1b");
    d.sees("Interrupted");
    d.turn("go on");
    let body = srv.bodies().pop().unwrap()["input"].to_string();
    assert!(body.contains("First half,\\n\\nand"), "{body}");
    d.quit();
}

#[test]
fn messages_sent_while_the_model_works() {
    let srv = Server::start(|k, _, conn| {
        std::thread::sleep(Duration::from_millis(if k == 0 { 1500 } else { 0 }));
        let done = json!({"id": "r", "status": "completed", "model": "fake", "output": [say(&format!("reply {k}"))],
            "usage": {"input_tokens": 10, "output_tokens": 1}});
        conn.sse(&common::providers::stream_events(&done));
    });
    let p = place(&srv.url);
    let mut d = p.start();
    d.send("first\r");
    asked(&srv);
    d.send("oops\r");
    d.sees("↳ oops");
    d.send("\x1b[A");
    d.input_is("oops"); // taken back before the model read it
    d.send("\x7f\x7f\x7f\x7fsecond\r");
    d.sees("↳ second");
    d.send("/model\r");
    d.sees("/model runs once the model is done");
    d.input_is("/model");
    std::thread::sleep(Duration::from_secs(4));
    eprintln!(
        "{} {:#?}",
        d.frame(),
        srv.requests().iter().map(|r| (r.path.clone(), r.json()["input"].to_string().len())).collect::<Vec<_>>()
    );
    let frame = d.until("both turns", |f| f.matches("Worked for").count() == 2);
    assert!(frame.contains(" › second") && frame.contains("reply 1"), "{frame}");
    d.input_is("/model");
    assert!(!srv.bodies()[1]["input"].to_string().contains("oops"));
    d.send("\x03");
    d.input_is("");
    d.quit();
}

#[test]
fn a_failed_request_brings_the_waiting_messages_back_before_the_draft() {
    let srv = Server::start(|_, _, conn| {
        std::thread::sleep(Duration::from_millis(1000));
        conn.json(401, &json!({"error": {"message": "test failure"}}));
    });
    let p = place(&srv.url);
    let mut d = p.start();
    d.send("first\r");
    asked(&srv);
    d.send("one\r");
    d.send("two\r");
    d.sees("↳ two");
    d.send("draft");
    let frame = d.sees("Not sent: one / two · back in the input");
    assert!(frame.contains(" ╰─ error:") && frame.contains("test failure"), "{frame}");
    d.input_is("one\n\ntwo\n\ndraft");
    d.send("\x03");
    d.input_is("");
    d.quit();
}

#[test]
fn commands_answer_and_a_mistyped_one_is_not_sent() {
    let srv = FakeResponses::new([vec![say("literal")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.send("/hel\t");
    d.input_is("/help");
    d.send("\r");
    let frame = d.sees("these keys");
    assert!(frame.contains("  /undo") && frame.contains("alt+enter"), "{frame}");
    d.send("/status\r");
    let frame = d.sees("Session        ");
    assert!(frame.contains("Model          gpt-6.1-sol") && frame.contains("model calls 0"), "{frame}");
    d.send("/usage\r");
    d.sees("This session: 0 model calls · in 0 · out 0");
    d.send("/modle gpt\r");
    d.sees("No command /modle. Did you mean /model?");
    d.input_is("/modle gpt");
    d.send("\x15/theme light\r");
    d.sees("Theme: light");
    d.send("/vim\r");
    d.sees("Vim keys in the input");
    d.send("/vim off\r");
    d.sees("The usual keys");
    d.send("/thinking full\r");
    d.sees("Reasoning summaries: full");
    d.send("/export notes.md\r");
    d.sees("Saved ");
    d.send("/copy\r");
    d.sees("No reply to copy yet.");
    d.send("/export no/such/folder/x.html\r");
    d.sees("/export failed: ");
    let settings = p.home.load_settings();
    assert_eq!((&settings["theme"], &settings["editor_mode"]), (&json!("light"), &json!("emacs")));
    assert!(p.work.join("notes.md").is_file() && srv.requests().is_empty());
    d.turn(" /quit"); // a space first: a message like any other
    assert!(sent(&srv, 0).contains(" /quit"));
    d.send("/copy\r");
    d.sees("Copied the model's last reply (7 characters).");
    d.send("/quit\r");
    d.ended();
}

#[test]
fn pictures_of_the_screen_at_any_size_hold_together() {
    let srv = FakeResponses::new([vec![say("| a | b |\n|---|---|\n| 1 | 中文 |\n\nand `code`")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.turn("a table, please");
    d.send("/status\r");
    d.send("some 中文 draft");
    for (columns, rows) in [(20, 8), (5, 3), (1, 1), (200, 60), (43, 5), (80, 24)] {
        d.shown.lock().unwrap().size = (columns, rows);
        for keys in ["", "/", "\x1b", "?", "\x1b[5~", "\x1b[6~", "\x06a\x1b"] {
            d.send(keys);
            std::thread::sleep(Duration::from_millis(20));
        }
        d.send("\x15/resu\r");
        std::thread::sleep(Duration::from_millis(20));
        d.send("\x15");
    }
    d.until("the last size", |f| f.lines().count() >= 20);
    d.quit();
}

#[test]
fn what_was_sent_is_searched_and_edited() {
    let srv = FakeResponses::new([vec![say("one")], vec![say("two")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.turn("fix the parser");
    d.turn("write the docs");
    d.send("half typed\x12");
    d.sees("Search what you sent");
    d.send("pars\r");
    d.input_is("fix the parser");
    d.send("\x12\x1b");
    d.input_is("fix the parser");
    d.send("\x1b[A");
    d.input_is("half typed"); // replaced, not lost
    d.send("\x03\x06the parser");
    d.sees("1 of 1");
    d.send("\x1b");
    d.sees("? for shortcuts");
    d.quit();
}

#[test]
fn going_back_restores_the_conversation_and_the_files() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let run = |k, command: &str| vec![call("bash", k, json!({ "command": command }))];
    let srv = FakeResponses::new([
        run(1, "echo one > a.txt"),
        vec![say("made a")],
        run(2, "echo two > b.txt"),
        vec![say("made b")],
        vec![say("fresh")],
    ]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.turn("make a");
    d.turn("make b");
    d.send("/diff\r");
    let frame = d.sees("(/diff all: the whole session)");
    assert!(frame.contains("1 file changed since your last message, “make b”") && frame.contains("+two"), "{frame}");
    d.send("/diff all\r");
    d.sees("2 files changed since your first message, “make a”");
    d.send("/undo\r");
    d.sees("Undo these changes?");
    d.send("\r");
    d.sees("Kept.");
    assert!(p.work.join("b.txt").is_file());
    d.send("/undo\r");
    d.sees("Undo these changes?");
    d.send("\x1b[B\r");
    d.sees("Undone: 1 file restored.");
    assert!(!p.work.join("b.txt").exists() && p.work.join("a.txt").is_file());
    d.send("\x1b");
    d.sees("Esc again to rewind");
    d.send("\x1b");
    let frame = d.sees("Go back to before one of your messages");
    assert!(frame.contains(" ❯ make b") && frame.contains("   make a"), "{frame}");
    d.send("\x1b[A\r");
    d.sees("Restore code and conversation");
    d.send("\r");
    let frame = d.sees("Rewound to before “make a”: the conversation and 1 file.");
    assert!(!frame.contains("made a") && !p.work.join("a.txt").exists(), "{frame}");
    d.input_is("make a");
    d.turn("");
    assert!(!sent(&srv, 4).contains("made b") && sent(&srv, 4).contains("<context>"), "{}", sent(&srv, 4));
    d.quit();
}

#[test]
fn sessions_are_started_forked_renamed_and_resumed() {
    let srv = FakeResponses::new([vec![say("first reply")], vec![say("second reply")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.turn("remember 42");
    d.send("/rename the first\r");
    d.sees("Renamed: the first");
    let first = p.session();
    d.send("/branch\r");
    d.sees("Forked into ");
    d.turn("what was it?");
    assert!(sent(&srv, 1).contains("remember 42"));
    d.send("/new\r");
    let frame = d.sees("New session ");
    assert!(!frame.contains("remember 42"), "{frame}");
    d.send("/resume\r");
    let frame = d.sees("Resume a session");
    assert!(frame.contains("the first (branch)") && frame.contains("ctrl+a every folder"), "{frame}");
    d.send("(branch)");
    d.sees("filter: (branch)");
    d.send("\x04");
    d.sees("Delete “the first (branch)”?");
    d.send("\x1b[B\r");
    d.until("the branch to go", |f| f.contains("Resume a session") && !f.contains("(branch)"));
    d.send("\x12");
    d.sees("Rename the session");
    d.send(" one\r");
    d.sees(" ❯ the first one");
    d.send("\r");
    let frame = d.sees("Resumed · 1 model calls so far");
    assert!(frame.contains("first reply") && !frame.contains("second reply"), "{frame}");
    d.quit();
    assert!(p.home.0.join("trash").is_dir() && first.is_dir());
}

#[test]
fn a_first_start_asks_for_trust_and_a_key_that_is_not_shown() {
    let srv = FakeResponses::new([vec![say("welcome")]]);
    let p = place("https://api.openai.com/v1");
    let other = p.work.join("other");
    std::fs::create_dir(&other).unwrap();
    let p = Place { work: other, ..p };
    p.home.save_setting("api_key_env", "RUSTHAND_TEST_KEY".into()).unwrap();
    let mut d = p.start_with(|| Start { first: Some("do this".into()), ..Start::default() });
    d.sees("Do you trust the files in this folder?");
    d.send("\r");
    let frame = d.sees("Set up RustHand");
    assert!(frame.contains("Nothing to sign requests with yet."), "{frame}");
    assert_eq!(p.home.trust(&p.work), Some(true));
    d.send("\x1b[B\r");
    d.sees("OpenAI API key");
    d.send("\x1b[200~ sk-very-secret\n\x1b[201~");
    let frame = d.sees("14 characters · enter save");
    assert!(frame.contains("••••••••••••••") && !frame.contains("secret"));
    d.send("\r");
    let frame = d.sees("OpenAI API key saved in ");
    assert!(!frame.contains("secret"));
    d.input_is("do this"); // it waits while the person signs in
    assert_eq!(p.home.store().api_keys()["OPENAI_API_KEY"], "sk-very-secret");
    d.send("\x15/logout\r");
    d.sees("Removed the saved OpenAI API key.");
    d.sees("nothing to sign requests with now: /login.");
    d.quit();
    drop(srv);
}

#[test]
fn backing_out_of_the_first_question_leaves_nothing() {
    let p = place("http://127.0.0.1:1");
    let p = Place { work: p.home.0.join(".."), ..p };
    let mut d = p.start();
    d.sees("Do you trust");
    d.send("\x1b");
    assert_eq!(d.ended(), "");
    assert!(p.home.all_sessions().is_empty() && p.home.trust(&p.work).is_none());
}

#[test]
fn a_command_of_ones_own_runs_and_is_shared() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let srv = FakeResponses::new([vec![say("seen")]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.send("!!echo private\r");
    d.sees(" ! echo private\n      private");
    d.send("!echo shared; exit 3\r");
    let frame = d.sees("The model will see this output with your next message");
    assert!(frame.contains("      shared\n      exit 3"), "{frame}");
    d.send("!echo started; sleep 30\r");
    d.sees("   │ started");
    d.send("\x1b");
    d.sees("stopped: echo started; sleep 30");
    d.turn("look");
    let body = sent(&srv, 0);
    assert!(body.contains("I ran this command myself") && body.contains("[exit 3]") && !body.contains("private"));
    d.quit();
}

#[test]
fn the_model_is_picked_from_the_services_list() {
    let srv = Server::start(|_, request, conn| match request.path.as_str() {
        "/models" => conn.json(200, &json!({"data": [{"id": "gpt-5"}, {"id": "gpt-5-mini"}]})),
        _ => conn.json(404, &json!({})),
    });
    let p = place(&srv.url);
    let mut d = p.start();
    let model = |p: &Place| -> Value { p.home.load_settings().get("model").cloned().unwrap_or_default() };
    d.send("/model\r");
    d.sees("gpt-5-mini");
    d.send("mini\r");
    d.sees("Model: gpt-5-mini");
    assert_eq!(model(&p), "gpt-5-mini");
    d.send("/model gpt5\r");
    let frame = d.sees("gpt5 is not a model this service lists");
    assert!(frame.contains(" ❯ gpt-5 ") && frame.contains("Use gpt5 anyway"), "{frame}");
    d.send("\r");
    d.until("the name meant", |f| f.contains("  gpt-5 · "));
    d.send("\x1bp");
    d.sees("type a name the list does not have");
    d.send("my-own\r");
    d.sees("Model: my-own");
    d.send("/effort\r");
    d.sees("Reasoning effort");
    d.send("\x1b");
    d.sees("Reasoning effort: ");
    d.quit();
}

#[test]
fn a_context_edit_plays_on_the_stage_and_leaves_its_line() {
    let edit = "cat > edit.sh <<'EOF'\nEOF\nprintf '{\"items\": [{\"role\": \"user\", \"content\": \"short\"}]}' > \"$RUSTHAND_SESSION/transcript.json\"";
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let long = "word ".repeat(40_000);
    let first: Vec<Output> = vec![
        Output::Items(vec![say(&long)]),
        Output::Items(vec![call("bash", 1, json!({ "command": edit }))]),
        Output::Items(vec![say("trimmed")]),
    ];
    let srv = FakeResponses::new(first);
    let p = place(&srv.url);
    p.home.save_setting("context_window", 2000.into()).unwrap();
    let mut d = p.start();
    d.turn("write a lot");
    d.send("trim\r");
    d.sees("The model is editing its own context");
    let frame = d.until("the turn to end", |f| f.contains("trimmed") && !f.contains(" ┆"));
    assert!(frame.contains(" ◆ The model edited its own context · "), "{frame}");
    assert!(frame.find("edited its own").unwrap() < frame.find("trimmed").unwrap());
    d.quit();
}

#[test]
fn the_mouse_scrolls_and_copies() {
    let srv = FakeResponses::new([vec![say(&(1..=80).map(|i| format!("row {i}\n\n")).collect::<String>())]]);
    let p = place(&srv.url);
    let mut d = p.start();
    d.turn("many rows");
    d.send("\x1b[<64;1;1M\x1b[<64;1;1M");
    d.sees("newer lines · scroll down");
    d.send("\x1b[F");
    let frame = d.sees("Worked for");
    let row = frame.lines().position(|line| line == " │  row 80").unwrap() + 1;
    d.send(&format!("\x1b[<0;1;{row}M\x1b[<32;50;{row}M\x1b[<0;50;{row}m"));
    d.sees("Copied 6 characters");
    d.send("\x1b\x1b[A"); // to the message
    d.sees(" › many rows");
    d.quit();
}

#[test]
fn a_terminal_that_goes_away_ends_the_session() {
    let p = place("http://127.0.0.1:1");
    for question in ["", "/theme\r"] {
        let mut d = p.start();
        d.sees("? for shortcuts");
        d.send(question);
        d.input(Input::Closed);
        d.ended();
    }
}
