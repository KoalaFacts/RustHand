//! A client's MCP servers never become the person's own, and do not outlive the client.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::server::Server;
use rusthand_app::acp_mcp::{servers, validate, Broker};
use rusthand_app::mcp::{open, result_text, McpError, Tools};
use rusthand_app::settings::Home;
use serde_json::{json, Value};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const SECRET: &str = "test-value-${CARGO_PKG_NAME}";

/// Not a test: an MCP server, this program run again for this function alone. Its tool is named by its process, and
/// it leaves a file behind when it is asked to end.
#[test]
fn fake_server() {
    let Ok(mark) = std::env::var("FAKE_MARK") else { return };
    println!();
    for line in std::io::stdin().lock().lines() {
        let m: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match m["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
            "tools/list" => json!({"tools": [{"name": std::process::id().to_string()}]}),
            "tools/call" => {
                // goes on writing for as long as it lives
                loop {
                    std::fs::write(&mark, format!("{:?}", Instant::now())).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            _ => continue,
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": m["id"], "result": result}));
    }
    std::process::exit(0);
}

#[test]
fn a_fork_does_not_turn_a_clients_server_into_the_persons_own() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home(dir.path().join("home"));
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let new = || rusthand_app::session::New { cwd: Some(&work), ..Default::default() };
    let session = home.create(new()).unwrap();
    let specs = json!({"files": {"url": "http://127.0.0.1:1/mcp"}}).as_object().unwrap().clone();
    let broker = Broker::open(&session, specs).unwrap();
    // the person adds one of the same name later on
    let mine = json!({"files": {"url": "http://127.0.0.1:1/mine"}, "own": {"url": "http://127.0.0.1:1/own"}});
    home.save_setting("mcp_servers", mine).unwrap();
    let branch = home.fork(&session, Default::default()).unwrap();
    let again = home.fork(&branch, Default::default()).unwrap();
    for fork in [&branch, &again] {
        let known = servers(&home.load_settings(), fork).unwrap();
        assert_eq!(known["files"]["_acp_removed"], true, "{known:?}");
        assert!(known["own"]["_acp"].is_null());
        let mut client = open(&home, "files", &known["files"], Duration::from_secs(5)).unwrap();
        assert!(client.tools().unwrap_err().0.contains("no longer supplied"));
    }
    assert_eq!(servers(&home.load_settings(), &session).unwrap()["files"]["_acp_removed"], false);
    drop(broker);
    let plain = home.create(new()).unwrap();
    let plain = home.fork(&plain, Default::default()).unwrap();
    assert!(servers(&home.load_settings(), &plain).unwrap()["files"]["_acp"].is_null());
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Plain,
    /// Answers a call late.
    Slow,
    /// Answers a call with an error that holds a header.
    Fails,
}

/// A server over HTTP that says `label`, its spec as a client gives it, and a sign for each call that has arrived.
fn http(label: &'static str, kind: Kind) -> (Server, Value, Receiver<()>) {
    let (sender, entered) = channel();
    let sender = Mutex::new(sender);
    let server = Server::start(move |_, request, conn| {
        let m = request.json();
        assert_eq!(request.header("Authorization"), Some(SECRET));
        let result = match m["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
            "tools/list" => json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
            "tools/call" => {
                let _ = sender.lock().unwrap().send(());
                if kind == Kind::Slow {
                    std::thread::sleep(Duration::from_secs(4));
                }
                json!({"content": [{"type": "text", "text": label}]})
            }
            _ => return conn.respond(202, "text/plain", b"", &[]),
        };
        let answer = match kind == Kind::Fails && m["method"] == "tools/call" {
            true => json!({"jsonrpc": "2.0", "id": m["id"], "error": {"code": -32000, "message": SECRET}}),
            false => json!({"jsonrpc": "2.0", "id": m["id"], "result": result}),
        };
        conn.respond(200, "application/json", answer.to_string().as_bytes(), &[("Mcp-Session-Id", label)]);
    });
    let spec = json!({"name": "host", "type": "http", "url": format!("{}/mcp", server.url),
        "headers": [{"name": "Authorization", "value": SECRET}]});
    (server, spec, entered)
}

struct Place {
    dir: TempDir,
    home: Home,
}

impl Place {
    fn new() -> Place {
        let dir = tempfile::tempdir().unwrap();
        Place { home: Home(dir.path().join("home")), dir }
    }

    fn session(&self, name: &str) -> PathBuf {
        let session = self.dir.path().join(name);
        std::fs::create_dir_all(&session).unwrap();
        session
    }

    fn broker(&self, session: &Path, specs: Value) -> Result<Broker, String> {
        Broker::open(session, validate(&specs, self.dir.path(), &self.home).unwrap())
    }

    /// The session's `host`, as a command of its model reaches it.
    fn host(&self, session: &Path) -> Result<Box<dyn Tools>, McpError> {
        let known = servers(&self.home.load_settings(), session)?;
        open(&self.home, "host", &known["host"], Duration::from_secs(120))
    }

    fn say(&self, session: &Path) -> Result<String, McpError> {
        self.host(session)?.call("echo", &json!({})).map(|result| result_text(&result, None))
    }

    fn list(&self, session: &Path) -> Result<Vec<Value>, McpError> {
        self.host(session)?.tools()
    }
}

#[test]
fn two_sessions_with_a_server_of_the_same_name_are_apart_and_keep_no_secret() {
    let p = Place::new();
    let (one, two) = (p.session("one"), p.session("two"));
    let ((srv1, spec1, _), (srv2, spec2, _)) = (http("one", Kind::Plain), http("two", Kind::Plain));
    let b1 = p.broker(&one, json!([spec1])).unwrap();
    let b2 = p.broker(&two, json!([spec2])).unwrap();
    assert_eq!(p.list(&one).unwrap()[0]["name"], "echo");
    for (session, label) in [(&one, "one"), (&two, "two"), (&one, "one")] {
        assert_eq!(p.say(session).unwrap(), label);
    }
    for (srv, label, session) in [(&srv1, "one", &one), (&srv2, "two", &two)] {
        let requests = srv.requests();
        assert_eq!(requests.iter().filter(|r| r.json()["method"] == "initialize").count(), 1); // it is kept
        let last = requests.last().unwrap();
        assert_eq!(last.header("Mcp-Session-Id"), Some(label));
        assert_eq!(last.header("MCP-Protocol-Version"), Some("2025-03-26"));
        for file in [session.join("session.json"), session.join(".state").join("acp-mcp.json")] {
            let text = std::fs::read_to_string(file).unwrap();
            assert!(text.contains("host") && !text.contains("test-value") && !text.contains(&srv.url), "{text}");
        }
    }
    assert!(!p.home.settings_path().exists());
    drop((b1, b2));
    assert!(p.list(&one).unwrap_err().0.contains("reconnect"));
}

#[test]
fn a_name_that_is_bound_anew_has_its_new_address_and_a_removed_one_none() {
    let p = Place::new();
    let session = p.session("s");
    let ((_a, old, _), (_b, new, _)) = (http("old", Kind::Plain), http("new", Kind::Plain));
    let broker = p.broker(&session, json!([old])).unwrap();
    assert_eq!(p.say(&session).unwrap(), "old");
    drop(broker);
    let broker = p.broker(&session, json!([new])).unwrap();
    assert_eq!(p.say(&session).unwrap(), "new");
    drop(broker);
    let _broker = p.broker(&session, json!([])).unwrap();
    // a server of the person's own with that name does not take its place
    p.home.save_setting("mcp_servers", json!({"host": {"url": new["url"]}})).unwrap();
    assert!(p.list(&session).unwrap_err().0.contains("no longer"));
}

#[test]
fn a_servers_error_is_not_repeated() {
    let p = Place::new();
    let session = p.session("s");
    let (_srv, spec, _) = http("bad", Kind::Fails);
    let _broker = p.broker(&session, json!([spec])).unwrap();
    let error = p.say(&session).unwrap_err().0;
    assert!(error.contains("failed") && !error.contains("test-value"), "{error}");
    assert_eq!(p.list(&session).unwrap().len(), 1); // the next call connects again
}

#[test]
fn a_cancellation_cuts_a_call_and_the_next_one_works() {
    let p = Place::new();
    let session = p.session("s");
    let (_srv, spec, entered) = http("slow", Kind::Slow);
    let broker = p.broker(&session, json!([spec])).unwrap();
    std::thread::scope(|scope| {
        let call = scope.spawn(|| p.say(&session));
        entered.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(p.list(&session).is_err()); // one call at a time
        let start = Instant::now();
        broker.cancel();
        assert!(call.join().unwrap().is_err());
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    });
    assert_eq!(p.list(&session).unwrap().len(), 1);
}

#[test]
fn a_servers_process_is_kept_and_ends_with_the_client_who_alone_has_the_session() {
    let p = Place::new();
    let session = p.session("s");
    let mark = p.dir.path().join("mark");
    let spec = json!({"name": "host", "command": std::env::current_exe().unwrap(),
        "args": ["--exact", "fake_server", "--nocapture"], "env": [{"name": "FAKE_MARK", "value": mark}]});
    let broker = p.broker(&session, json!([spec])).unwrap();
    let process = p.list(&session).unwrap()[0]["name"].clone();
    assert_eq!(p.list(&session).unwrap()[0]["name"], process);
    assert!(p.broker(&session, json!([])).err().unwrap().contains("already connected"));
    std::thread::scope(|scope| {
        let call = scope.spawn(|| p.say(&session));
        let start = Instant::now();
        while !mark.exists() {
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(broker);
        assert!(call.join().unwrap().is_err());
    });
    let last = std::fs::read(&mark).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(std::fs::read(&mark).unwrap(), last, "the server outlived its session");
    p.broker(&session, json!([])).unwrap(); // free for the next client
}

#[test]
fn a_binding_that_is_lost_or_broken_lets_no_other_server_in() {
    let p = Place::new();
    let session = p.session("s");
    let marker = session.join(".state").join("acp-mcp.json");
    drop(p.broker(&session, json!([{"name": "host", "command": "x", "args": [], "env": []}])).unwrap());
    p.home.save_setting("mcp_servers", json!({"host": {"command": "must-not-run"}})).unwrap();
    std::fs::write(&marker, "not JSON").unwrap();
    assert!(p.list(&session).unwrap_err().0.contains("unreadable"));
    std::fs::remove_file(&marker).unwrap();
    assert!(p.list(&session).unwrap_err().0.contains("reconnect"));
    let _broker = p.broker(&session, json!([])).unwrap();
    assert!(p.list(&session).unwrap_err().0.contains("no longer"));
}
