//! ACP through its real entry point: the program, spoken to over its standard input and output, with scripted services.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::{stream_events, FakeResponses, Output};
use common::server::Server;
use common::{call, say};
use rusthand_app::context::resolve;
use rusthand_app::control::{history, Controller, Mode, Sent};
use rusthand_app::settings::Home;
use rusthand_runtime::proc::Tree;
use rusthand_runtime::shell::find_bash;
use rusthand_runtime::util::{read_json, FileLock};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// Ends only a test that is broken: starting Git and bash takes seconds each on a busy Windows computer.
const LONG: Duration = Duration::from_secs(120);

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    Place { home, work, _dir: dir }
}

impl Place {
    /// Sessions talk to the scripted service at `url`.
    fn configure(&self, url: &str) {
        for (key, value) in [
            ("api_base", json!(url)),
            ("provider", json!("openai-responses")),
            ("api_key_env", json!("ACP_TEST_KEY")),
            ("model", json!("offline")),
            ("session_titles", json!("off")),
        ] {
            self.home.save_setting(key, value).unwrap();
        }
    }

    fn session(&self, id: &str) -> PathBuf {
        self.home.sessions_dir().join(id)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusthand"));
        for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "RUSTHAND_SESSION", "FREEHAND_SESSION"] {
            command.env_remove(name);
        }
        command.env("RUSTHAND_HOME", &self.home.0).env("ACP_TEST_KEY", "offline-test");
        command.arg("acp").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    fn peer(&self) -> Peer {
        let mut process = Tree::spawn(self.command()).unwrap();
        let stdout = process.child.stdout.take().unwrap();
        let (sender, inbox) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                let _ = sender.send(serde_json::from_str(&line).unwrap_or_else(|_| json!({ "invalid_stdout": line })));
            }
        });
        Peer { stdin: process.child.stdin.take(), process, inbox, seen: Vec::new(), n: 0 }
    }

    fn ready(&self) -> Peer {
        let mut peer = self.peer();
        peer.request("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}));
        peer
    }
}

/// A client.
struct Peer {
    process: Tree,
    stdin: Option<ChildStdin>,
    inbox: Receiver<Value>,
    seen: Vec<Value>,
    n: u64,
}

fn text_of(message: &Value) -> &Value {
    &message["params"]["update"]["content"]["text"]
}

impl Peer {
    fn write(&mut self, raw: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(raw).and_then(|()| stdin.flush()).unwrap();
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.n += 1;
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params, "id": self.n});
        self.write(format!("{message}\n").as_bytes());
        self.n
    }

    fn notify(&mut self, method: &str, params: Value) {
        let message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.write(format!("{message}\n").as_bytes());
    }

    fn until(&mut self, wanted: impl Fn(&Value) -> bool) -> Value {
        let end = Instant::now() + LONG;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let message = self.inbox.recv_timeout(left).unwrap_or_else(|e| panic!("{e}; seen: {:?}", self.seen));
            assert!(message["invalid_stdout"].is_null(), "{message}");
            self.seen.push(message.clone());
            if wanted(&message) {
                return message;
            }
        }
    }

    fn response(&mut self, id: u64) -> Value {
        self.until(|m| m["id"] == id)
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.response(id)
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let answer = self.ask(method, params);
        assert!(answer["error"].is_null(), "{answer}");
        answer["result"].clone()
    }

    fn new_session(&mut self, cwd: &Path, servers: Value) -> String {
        let new = self.request("session/new", json!({"cwd": cwd, "mcpServers": servers}));
        new["sessionId"].as_str().unwrap().into()
    }

    fn load(&mut self, id: &str, cwd: &Path) -> Value {
        self.load_with(id, cwd, json!([]))
    }

    fn load_with(&mut self, id: &str, cwd: &Path, servers: Value) -> Value {
        self.ask("session/load", json!({"sessionId": id, "cwd": cwd, "mcpServers": servers}))
    }

    fn prompt(&mut self, id: &str, text: &str) -> u64 {
        self.send("session/prompt", json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]}))
    }

    /// Why the turn for this prompt ended.
    fn turn(&mut self, id: &str, text: &str) -> Value {
        let sent = self.prompt(id, text);
        self.response(sent)["result"]["stopReason"].clone()
    }

    fn updates(&self, kind: &str) -> Vec<Value> {
        let updates = self.seen.iter().map(|m| &m["params"]["update"]);
        updates.filter(|update| update["sessionUpdate"] == kind).cloned().collect()
    }

    fn close(mut self) {
        self.stdin = None;
        let end = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = self.process.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "it did not stop when its input ended");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut stderr = self.process.child.stderr.take().unwrap();
        let (sender, said) = channel();
        std::thread::spawn(move || {
            let mut said = String::new();
            let _ = sender.send(stderr.read_to_string(&mut said).map(|_| said));
        });
        let said = said.recv_timeout(Duration::from_secs(15)).expect("something it started is still there").unwrap();
        assert!(status.success() && !said.contains("panicked"), "{status}: {said}");
    }
}

/// A test that failed must leave nothing behind: a server that lives on holds the output of `cargo test` open.
impl Drop for Peer {
    fn drop(&mut self) {
        self.stdin = None;
        if cfg!(unix) {
            // what it starts is in process groups of its own there, which only it can end
            let _ = self.process.wait(Some(Duration::from_secs(10)));
        }
        let _ = self.process.kill();
    }
}

/// Not a test: an MCP server, this program run again for this function alone. Its one tool says what it was given.
#[test]
fn fake_server() {
    let Ok(label) = std::env::var("FAKE_LABEL") else { return };
    println!();
    for line in std::io::stdin().lock().lines() {
        let m: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let said = format!("{} | {label}", m["params"]["arguments"]["text"].as_str().unwrap_or_default());
        let result = match m["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
            "tools/call" => json!({"content": [{"type": "text", "text": said}]}),
            _ => continue,
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": m["id"], "result": result}));
    }
    std::process::exit(0);
}

/// The fake server as a client names it.
fn server(name: &str, label: &str) -> Value {
    json!({"name": name, "command": std::env::current_exe().unwrap(), "args": ["--exact", "fake_server", "--nocapture"],
        "env": [{"name": "FAKE_LABEL", "value": label}]})
}

/// What the model writes to reach it.
fn mcp_call(server: &str) -> String {
    let program = rusthand_runtime::util::shell_path(env!("CARGO_BIN_EXE_rusthand").as_ref());
    format!(r#"'{program}' mcp call {server} echo '{{"text": "from ACP"}}'"#)
}

/// What the last command printed, as the model reads it in `body`.
fn printed(body: &Value) -> String {
    let items = body["input"].as_array().unwrap().iter().rev();
    let mut outputs = items.filter(|item| item["type"] == "function_call_output");
    outputs.next().unwrap()["output"].as_str().unwrap().into()
}

fn no_bash() -> bool {
    let missing = find_bash().is_none();
    if missing {
        eprintln!("skipped: no bash");
    }
    missing
}

fn code(answer: &Value) -> i64 {
    answer["error"]["code"].as_i64().unwrap_or_else(|| panic!("no error: {answer}"))
}

#[test]
fn a_client_introduces_itself_first_and_mistakes_are_named() {
    let p = place();
    let mut peer = p.peer();
    assert_eq!(code(&peer.ask("session/new", json!({"cwd": p.work, "mcpServers": []}))), -32600);
    let hello = peer.request("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}}));
    assert_eq!((&hello["protocolVersion"], &hello["agentCapabilities"]["loadSession"]), (&json!(1), &json!(true)));
    assert_eq!(code(&peer.ask("not/a/method", json!({}))), -32601);
    for params in [json!({"cwd": ".", "mcpServers": []}), json!({"cwd": p.work, "mcpServers": [{}]})] {
        assert_eq!(code(&peer.ask("session/new", params)), -32602);
    }
    let id = peer.new_session(&p.work, json!([]));
    let config = read_json(&p.session(&id).join("config.json")).unwrap().unwrap();
    assert_eq!(config["project_instructions"], false);
    peer.close();
}

#[test]
fn a_prompt_runs_a_command_and_the_session_is_loaded_again() {
    if no_bash() {
        return;
    }
    let p = place();
    let srv = FakeResponses::new([
        vec![call(
            "bash",
            1,
            json!({"command": "printf acp-demo > result.txt; printf running", "description": "Write"}),
        )],
        vec![say("Done ✓")],
        vec![say("Resumed")],
    ]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    assert_eq!(peer.turn(&id, "write a file"), "end_turn");
    assert_eq!(std::fs::read_to_string(p.work.join("result.txt")).unwrap(), "acp-demo");
    let said: String =
        peer.updates("agent_message_chunk").iter().filter_map(|u| u["content"]["text"].as_str()).collect();
    assert_eq!(said, "Done ✓");
    let (starts, ends) = (peer.updates("tool_call"), peer.updates("tool_call_update"));
    assert_eq!((&starts[0]["kind"], &starts[0]["title"]), (&json!("execute"), &json!("Write")));
    let last = ends.last().unwrap();
    assert_eq!((&last["toolCallId"], &last["status"]), (&starts[0]["toolCallId"], &json!("completed")));
    peer.close();
    let mut resumed = p.ready();
    assert_eq!(resumed.load(&id, &p.work)["result"], json!({}));
    assert_eq!(text_of(&resumed.seen[1]), "write a file");
    let shown = resumed.updates("tool_call_update");
    assert_eq!(
        (&shown[0]["status"], &shown[0]["content"][0]["content"]["text"]),
        (&json!("completed"), &json!("running"))
    );
    assert_eq!(srv.requests().len(), 2);
    assert_eq!(resumed.turn(&id, "continue"), "end_turn");
    assert_eq!(srv.requests().len(), 3);
    resumed.close();
    let changed: Vec<Value> = history(&p.session(&id)).into_iter().filter(|e| e["type"] == "changes").collect();
    assert_eq!(changed[0]["files"][0]["path"], "result.txt");
}

#[test]
fn a_running_command_is_cancelled_and_the_session_goes_on() {
    if no_bash() {
        return;
    }
    let p = place();
    let command = "printf started; sleep 5; touch should-not-exist";
    let srv = FakeResponses::new([vec![call("bash", 1, json!({ "command": command }))], vec![say("Again")]]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    let running = peer.prompt(&id, "wait");
    peer.until(|m| m["params"]["update"]["content"][0]["content"]["text"] == "started");
    let busy = peer.prompt(&id, "must not steer");
    assert_eq!(code(&peer.response(busy)), -32000);
    let start = Instant::now();
    peer.notify("session/cancel", json!({ "sessionId": id }));
    assert_eq!(peer.response(running)["result"], json!({"stopReason": "cancelled"}));
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(peer.updates("tool_call_update").last().unwrap()["status"], "failed");
    assert_eq!(peer.turn(&id, "continue"), "end_turn");
    std::thread::sleep(Duration::from_secs(5).saturating_sub(start.elapsed()));
    assert!(!p.work.join("should-not-exist").exists());
    peer.close();
}

#[test]
fn an_image_and_attached_texts_reach_the_model_and_the_reload() {
    let p = place();
    let srv = FakeResponses::new([vec![say("Saw context")]]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    let blocks = json!([{"type": "image", "mimeType": "image/png", "data": PNG},
        {"type": "resource", "resource": {"uri": "file:///demo.py", "text": "print('demo')"}},
        {"type": "resource_link", "uri": "file:///reference.md", "name": "reference"}]);
    peer.request("session/prompt", json!({"sessionId": id, "prompt": blocks}));
    let parts = srv.bodies()[0]["input"][0]["content"].clone();
    assert!(parts.as_array().unwrap().iter().any(|part| part["type"] == "input_image"));
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.contains("print('demo')") && text.contains("reference: file:///reference.md"), "{text}");
    peer.close();
    let mut peer = p.ready();
    peer.load(&id, &p.work);
    assert!(peer.updates("user_message_chunk").iter().any(|update| update["content"]["data"] == PNG));
    peer.close();
}

#[test]
fn a_history_longer_than_the_output_queue_is_told_whole() {
    let p = place();
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    peer.close();
    let kinds = [("user", "question", "user_message_chunk"), ("assistant", "answer", "agent_message_chunk")];
    let line = |n: usize, (kind, word, _): (&str, &str, &str)| {
        format!("{}\n", json!({"kind": kind, "text": format!("{word} {n}")}))
    };
    let journal: String = (0..150).flat_map(|n| kinds.map(|kind| line(n, kind))).collect();
    let mut file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(p.session(&id).join("log").join("journal.jsonl"))
        .unwrap();
    file.write_all(journal.as_bytes()).unwrap();
    let mut peer = p.ready();
    assert_eq!(peer.load(&id, &p.work)["result"], json!({}));
    for (_, word, chunk) in kinds {
        let told: Vec<Value> = peer.updates(chunk).iter().map(|update| update["content"]["text"].clone()).collect();
        assert_eq!(told, (0..150).map(|n| json!(format!("{word} {n}"))).collect::<Vec<_>>());
    }
    peer.close();
}

#[test]
fn bad_content_and_sessions_elsewhere_are_refused() {
    let p = place();
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    for blocks in [
        json!([]),
        json!([{"type": "audio", "data": "AA==", "mimeType": "audio/wav"}]),
        json!([{"type": "image", "data": "not base64", "mimeType": "image/png"}]),
        json!([{"type": "image", "data": PNG, "mimeType": "image/jpeg"}]),
        json!([{"type": "text", "text": 1}]),
        json!([{"type": "text", "text": " "}]),
        json!([{"type": "resource", "resource": {}}]),
    ] {
        assert_eq!(code(&peer.ask("session/prompt", json!({"sessionId": id, "prompt": blocks}))), -32602, "{blocks}");
    }
    let elsewhere = p.home.0.to_str().unwrap();
    for bad in ["../elsewhere", "..", elsewhere, "not-found"] {
        assert_eq!(code(&peer.load(bad, &p.work)), -32602);
    }
    assert_eq!(code(&peer.load(&id, &p.home.0)), -32602);
    let sent = peer.prompt(&id, "no credentials");
    let refused = peer.response(sent);
    assert!(code(&refused) == -32000 && refused["error"]["message"].as_str().unwrap().contains("rusthand login"));
    peer.close();
}

/// A service whose first answer says "partial" (or nothing), then waits until it is let go.
fn hesitating(speaks: bool) -> (Server, Receiver<()>, Sender<()>) {
    let (sender, entered) = channel();
    let (release, released) = channel::<()>();
    let (sender, released) = (Mutex::new(sender), Mutex::new(released));
    let server = Server::start(move |k, _, conn| {
        let answer = json!({"id": format!("resp{k}"), "status": "completed", "model": "fake",
            "output": [say(if k == 0 { "partial" } else { "complete" })],
            "usage": {"input_tokens": 10, "output_tokens": 5}});
        let wait = || {
            let _ = sender.lock().unwrap().send(());
            let _ = released.lock().unwrap().recv_timeout(LONG);
        };
        if k == 0 && !speaks {
            wait();
        }
        conn.head(200, &[("Content-Type", "text/event-stream")]);
        for event in stream_events(&answer) {
            conn.event(None, &event.to_string());
            if k == 0 && speaks && event["type"] == "response.output_text.delta" {
                wait();
            }
        }
    });
    (server, entered, release)
}

#[test]
fn a_model_that_streams_or_has_not_answered_yet_is_cancelled() {
    for speaks in [true, false] {
        let p = place();
        let (srv, entered, release) = hesitating(speaks);
        p.configure(&srv.url);
        let mut peer = p.ready();
        let id = peer.new_session(&p.work, json!([]));
        let sent = peer.prompt(&id, "stream");
        entered.recv_timeout(LONG).unwrap();
        if speaks {
            peer.until(|m| text_of(m) == "partial");
        }
        peer.notify("session/cancel", json!({ "sessionId": id }));
        assert_eq!(peer.response(sent)["result"]["stopReason"], "cancelled");
        release.send(()).unwrap();
        assert_eq!(peer.turn(&id, "again"), "end_turn");
        peer.close();
        // what the person read of the stopped reply is in the conversation
        let kept = history(&p.session(&id)).iter().any(|e| e["type"] == "assistant" && e["text"] == "partial");
        assert_eq!(kept, speaks);
    }
}

#[test]
fn the_end_of_the_input_stops_a_running_command() {
    if no_bash() {
        return;
    }
    let p = place();
    let command = json!({"command": "sleep 4; touch should-not-exist"});
    let srv = FakeResponses::new([vec![call("bash", 1, command)]]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    peer.prompt(&id, "wait");
    peer.until(|m| m["params"]["update"]["sessionUpdate"] == "tool_call");
    let start = Instant::now();
    peer.close();
    std::thread::sleep(Duration::from_millis(4500).saturating_sub(start.elapsed()));
    assert!(!p.work.join("should-not-exist").exists());
}

#[test]
fn bad_lines_notifications_and_a_line_too_long() {
    let p = place();
    let mut peer = p.peer();
    peer.write(b"{bad json}\n[]\n");
    assert_eq!(peer.until(|m| m["error"]["code"] == -32700)["id"], Value::Null);
    assert_eq!(peer.until(|m| m["error"]["code"] == -32600)["id"], Value::Null);
    peer.request("initialize", json!({"protocolVersion": 1}));
    peer.notify("unknown/notification", json!({}));
    peer.notify("session/cancel", json!({"sessionId": "not-found"}));
    let before = peer.seen.len();
    assert_eq!(code(&peer.ask("unknown/request", json!({}))), -32601);
    assert_eq!(peer.seen.len(), before + 1);
    let long = vec![b' '; 16 * 1024 * 1024 + 1];
    let _ = peer.stdin.as_mut().unwrap().write_all(&long);
    assert_eq!(peer.until(|m| m["error"]["code"] == -32600)["id"], Value::Null);
    peer.close();
}

#[test]
fn a_client_that_reads_nothing_cannot_hold_the_agent_open() {
    let p = place();
    let mut process = p.command().spawn().unwrap();
    let mut stdin = process.stdin.take().unwrap();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"unknown\"}\n".repeat(20_000));
        std::thread::sleep(Duration::from_secs(60)); // and the input stays open
    });
    // the first byte of an answer says that it runs; nothing is read after that
    let mut stdout = process.stdout.take().unwrap();
    let (sender, runs) = channel();
    std::thread::spawn(move || {
        let first = stdout.read_exact(&mut [0]);
        let _ = sender.send((first, stdout));
    });
    let Ok((Ok(()), _unread)) = runs.recv_timeout(LONG) else {
        process.kill().unwrap();
        panic!("it answered nothing");
    };
    let start = Instant::now();
    let status = loop {
        match process.try_wait().unwrap() {
            Some(status) => break status,
            None if start.elapsed() > Duration::from_secs(20) => {
                process.kill().unwrap();
                panic!("it waits for a client that does not read");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    assert!(status.success());
}

#[test]
fn a_session_that_another_process_works_on_takes_no_prompt() {
    let p = place();
    let srv = FakeResponses::new([vec![say("sent the second time")]]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([]));
    let lock = FileLock::take(&p.session(&id).join(".state").join("session.lock")).unwrap().unwrap();
    let sent = peer.prompt(&id, "never recorded");
    assert_eq!(code(&peer.response(sent)), -32000);
    let mut second = p.ready();
    assert_eq!(code(&second.load(&id, &p.work)), -32000);
    assert!(srv.requests().is_empty() && history(&p.session(&id)).is_empty());
    drop(lock);
    assert_eq!(peer.turn(&id, "never recorded"), "end_turn");
    let asked = history(&p.session(&id)).into_iter().filter(|e| e["type"] == "user").count();
    assert_eq!(asked, 1);
    peer.close();
    second.close();
}

#[test]
fn a_controller_tells_what_a_turn_does_and_a_retry_starts_the_text_again() {
    let p = place();
    let srv = FakeResponses::new([
        Output::Error(500, json!({"error": {"message": "private-credential"}})),
        vec![say("replacement")].into(),
    ]);
    p.configure(&srv.url);
    // the session signs its requests with nothing at all: this process has no key to offer
    p.home.save_setting("api_key_env", json!("")).unwrap();
    p.home.save_setting("auth", json!("none")).unwrap();
    let new = rusthand_app::session::New { cwd: Some(&p.work), interactive: true, ..Default::default() };
    let dir = p.home.create(new).unwrap();
    let ctl = Controller::open(&p.home, &dir, &p.work, None).unwrap();
    let told: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (sender, idle) = channel();
    let (seen, sender) = (told.clone(), Mutex::new(sender));
    ctl.listen(Arc::new(move |event| {
        seen.lock().unwrap().push(event.clone());
        if event["type"] == "idle" {
            let _ = sender.lock().unwrap().send(());
        }
    }));
    assert!(ctl.fresh() && ctl.send(" ", Vec::new(), Mode::Steer).is_err());
    assert_eq!(ctl.send("hello", Vec::new(), Mode::Steer), Ok(Sent::Started));
    idle.recv_timeout(LONG).unwrap();
    assert!(!ctl.fresh() && !ctl.busy());
    let told = told.lock().unwrap();
    let kinds: Vec<&str> = told.iter().filter_map(|event| event["type"].as_str()).collect();
    let wanted =
        ["user", "model_call", "retry", "retry_end", "block_end", "text", "block_end", "block_end", "turn_end", "idle"];
    assert_eq!(kinds, wanted, "{told:?}");
    assert_eq!((&told[8]["status"], &told[5]["delta"]), (&json!("replied"), &json!("replacement")));
}

#[test]
fn a_clients_mcp_server_is_reached_from_bash_and_stays_private() {
    if no_bash() {
        return;
    }
    let p = place();
    let command = json!({ "command": mcp_call("host") });
    let srv = FakeResponses::new([vec![call("bash", 1, command)], vec![say("Called host")]]);
    p.configure(&srv.url);
    let mut peer = p.ready();
    // the client's literal ${...} is not filled in from this program's environment
    let id = peer.new_session(&p.work, json!([server("host", "${ACP_TEST_KEY}")]));
    assert_eq!(peer.turn(&id, "use host"), "end_turn");
    let bodies = srv.bodies();
    let output = printed(&bodies[1]);
    assert!(output.contains("from ACP | ${ACP_TEST_KEY}"), "{output}");
    let first = bodies[0]["input"][0]["content"][0]["text"].as_str().unwrap();
    assert!(first.contains("\n- host\n") && !first.contains("FAKE_LABEL"), "{first}");
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1);
    let dir = p.session(&id);
    for file in ["config.json", "session.json", ".state/acp-mcp.json"] {
        assert!(!std::fs::read_to_string(dir.join(file)).unwrap().contains("FAKE_LABEL"), "{file}");
    }
    assert!(!p.home.load_settings().contains_key("mcp_servers"));
    let mcp = |args: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusthand"));
        command.arg("mcp").args(args).env("RUSTHAND_HOME", &p.home.0).env("RUSTHAND_SESSION", &dir);
        command.output().unwrap()
    };
    assert_eq!(String::from_utf8_lossy(&mcp(&["list"]).stdout).trim(), "host  ACP session server");
    peer.close();
    let gone = mcp(&["tools", "host"]);
    assert!(gone.status.code() == Some(1) && String::from_utf8_lossy(&gone.stderr).contains("reconnect"));
}

#[test]
fn a_load_tells_the_model_which_servers_there_are_now() {
    let p = place();
    let srv = FakeResponses::new(["First", "Second", "Third"].map(|text| vec![say(text)]));
    p.configure(&srv.url);
    let before = std::fs::read(p.home.settings_path()).unwrap();
    let mut peer = p.ready();
    let id = peer.new_session(&p.work, json!([server("old", "")]));
    peer.turn(&id, "one");
    assert_eq!(peer.load_with(&id, &p.work, json!([server("new", "")]))["result"], json!({}));
    peer.turn(&id, "two");
    assert_eq!(peer.load(&id, &p.work)["result"], json!({}));
    peer.turn(&id, "three");
    let last = |k: usize| {
        let body = &srv.bodies()[k]["input"];
        let asked = body.as_array().unwrap().iter().rev().find(|item| item["role"] == "user").unwrap();
        asked["content"][0]["text"].as_str().unwrap().to_string()
    };
    let (two, three) = (last(1), last(2));
    assert!(two.contains("\n- new\n") && !two.contains("\n- old\n") && two.ends_with("two"), "{two}");
    assert!(three.contains("No MCP servers.") && three.ends_with("three"), "{three}");
    assert_eq!(std::fs::read(p.home.settings_path()).unwrap(), before);
    peer.close();
}

#[test]
fn two_sessions_work_at_once_each_in_its_folder_with_its_server() {
    if no_bash() {
        return;
    }
    let p = place();
    let command = mcp_call("host") + "; touch was-here";
    let together = Arc::new(std::sync::Barrier::new(2));
    let service = |word: &str| {
        let (command, together) = (command.clone(), together.clone());
        let first = Output::Make(Box::new(move |_| {
            together.wait();
            vec![call("bash", 1, json!({ "command": command }))]
        }));
        FakeResponses::new([first, vec![say(word)].into()])
    };
    let services = [service("left finished"), service("right finished")];
    let mut peer = p.ready();
    let sessions = ["left", "right"].map(|name| (p.work.join(name), name));
    let mut waiting = Vec::new();
    let mut ids = Vec::new();
    for ((folder, name), srv) in sessions.iter().zip(&services) {
        std::fs::create_dir(folder).unwrap();
        p.configure(&srv.url);
        ids.push(peer.new_session(folder, json!([server("host", name)])));
    }
    for id in &ids {
        waiting.push(peer.prompt(id, "go"));
    }
    while !waiting.is_empty() {
        let answer = peer.until(|m| waiting.iter().any(|id| m["id"] == *id));
        assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
        waiting.retain(|id| answer["id"] != *id);
    }
    for ((folder, name), srv) in sessions.iter().zip(&services) {
        let output = printed(&srv.bodies()[1]);
        assert!(output.contains(&format!("from ACP | {name}")), "{output}");
        assert!(folder.join("was-here").exists());
    }
    peer.close();
}
