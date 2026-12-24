//! The server of the web interface, asked over real connections as a page asks it.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::{FakeResponses, Output};
use common::{call, say};
use rusthand_app::context::resolve;
use rusthand_app::settings::Home;
use rusthand_app::web::{Hub, Server};
use rusthand_runtime::shell::find_bash;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;
use tempfile::TempDir;

/// The smallest PNG.
const DOT: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
const LONG: Duration = Duration::from_secs(30);

struct Page {
    server: Server,
    work: PathBuf,
    srv: FakeResponses,
    _dir: TempDir,
}

struct Reply {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// One answer from `stream`: its body is as long as it says.
fn read_reply(stream: &mut impl BufRead) -> Reply {
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(stream.read_line(&mut head).unwrap() > 0, "cut: {head}");
    }
    let length = head.lines().find_map(|line| line.strip_prefix("Content-Length: "));
    let mut body = vec![0; length.map_or(0, |n| n.parse().unwrap())];
    stream.read_exact(&mut body).unwrap();
    Reply { status: head.split(' ').nth(1).unwrap().parse().unwrap(), head, body }
}

impl Page {
    fn new(script: Vec<Output>) -> Page {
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
        home.set_trust(&work, true).unwrap();
        let server = Server::start(Hub::new(home, &work), 0).unwrap();
        Page { server, work, srv, _dir: dir }
    }

    fn connect(&self) -> TcpStream {
        let stream = TcpStream::connect(("127.0.0.1", self.server.port())).unwrap();
        stream.set_read_timeout(Some(LONG)).unwrap();
        stream
    }

    /// Ask with exactly these headers.
    fn raw(&self, line: &str, headers: &[(&str, &str)], body: &str) -> Reply {
        let mut stream = self.connect();
        let headers: String = headers.iter().map(|(name, value)| format!("{name}: {value}\r\n")).collect();
        let length = body.len();
        write!(stream, "{line} HTTP/1.1\r\n{headers}Content-Length: {length}\r\n\r\n{body}").unwrap();
        read_reply(&mut BufReader::new(stream))
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.server.port())
    }

    fn get(&self, path: &str) -> Reply {
        let (host, token) = (self.host(), format!("Bearer {}", self.server.hub.token));
        self.raw(&format!("GET {path}"), &[("Host", &host), ("Authorization", &token)], "")
    }

    /// As the browser itself asks: with a ticket at most.
    fn plain(&self, path: &str) -> u16 {
        self.raw(&format!("GET {path}"), &[("Host", &self.host())], "").status
    }

    fn post(&self, path: &str, data: Value) -> Reply {
        let (host, token) = (self.host(), format!("Bearer {}", self.server.hub.token));
        let headers = [("Host", &*host), ("Authorization", &token), ("Content-Type", "application/json")];
        self.raw(&format!("POST {path}"), &headers, &data.to_string())
    }

    /// Something done that has to go well.
    fn act(&self, id: &str, action: &str, data: Value) -> Value {
        let reply = self.post(&format!("/api/sessions/{id}/{action}"), data);
        assert_eq!(reply.status, 200, "{action}: {}", reply.text());
        reply.json()
    }

    fn session(&self) -> String {
        let reply = self.post("/api/sessions", json!({}));
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply.json()["id"].as_str().unwrap().into()
    }

    /// The events of a session, from a thread of their own; the first has come.
    fn events(&self, id: &str, more: &str) -> Events {
        let ticket = self.get(&format!("/api/sessions/{id}")).json()["asset_ticket"].as_str().unwrap().to_string();
        let mut stream = self.connect();
        write!(stream, "GET /api/sessions/{id}/events?ticket={ticket} HTTP/1.1\r\nHost: {}\r\n{more}\r\n", self.host())
            .unwrap();
        let (sender, events) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if let Some(data) = line.strip_prefix("data: ") {
                    if sender.send(serde_json::from_str(data).unwrap()).is_err() {
                        return;
                    }
                }
            }
        });
        let mut events = Events { events, seen: Vec::new() };
        events.until("hello");
        events
    }
}

struct Events {
    events: Receiver<Value>,
    seen: Vec<Value>,
}

impl Events {
    fn until(&mut self, kind: &str) -> Value {
        loop {
            let event = self.events.recv_timeout(LONG).unwrap_or_else(|e| panic!("no {kind}: {e}; {:?}", self.seen));
            self.seen.push(event.clone());
            if event["type"] == kind {
                return event;
            }
        }
    }

    fn kinds(&self) -> Vec<&str> {
        self.seen.iter().map(|event| event["type"].as_str().unwrap()).collect()
    }
}

fn no_bash() -> bool {
    let missing = find_bash().is_none();
    if missing {
        eprintln!("skipped: no bash");
    }
    missing
}

fn bash(command: &str) -> Output {
    vec![call("bash", 1, json!({ "command": command }))].into()
}

#[test]
fn a_session_is_created_run_and_read_back() {
    if no_bash() {
        return;
    }
    let script = vec![bash("echo hi > made.txt && cat made.txt"), vec![say("Made **made.txt**.")].into()];
    let page = Page::new(script);
    let id = page.session();
    let mut events = page.events(&id, "");
    assert_eq!(page.act(&id, "message", json!({"text": "make a file"})), json!({"result": "started"}));
    let idle = events.until("idle");
    assert_eq!((&idle["state"]["busy"], &idle["state"]["model_calls"]), (&json!(false), &json!(2)));
    let kinds = events.kinds();
    assert!(kinds.starts_with(&["hello", "user"]) && kinds.contains(&"tool_start"), "{kinds:?}");
    assert!(kinds.ends_with(&["turn_end", "idle"]), "{kinds:?}");
    let ended = events.seen.iter().find(|event| event["type"] == "tool_end").unwrap();
    assert_eq!((&ended["output"], &ended["ok"]), (&json!("hi"), &json!(true)));
    let numbers: Vec<u64> = events.seen[1..].iter().map(|event| event["seq"].as_u64().unwrap()).collect();
    assert!(numbers.windows(2).all(|two| two[0] < two[1]), "{numbers:?}");
    let first = page.srv.bodies()[0]["input"][0]["content"][0]["text"].as_str().unwrap().to_string();
    assert!(first.starts_with("<context>") && first.ends_with("make a file"), "{first}");

    let read = page.get(&format!("/api/sessions/{id}")).json();
    let kinds: Vec<&Value> = read["history"].as_array().unwrap().iter().map(|event| &event["type"]).collect();
    assert_eq!(kinds, ["user", "tool", "assistant", "changes"]);
    assert_eq!(read["state"]["title"], "make a file");
    let context = page.get(&format!("/api/sessions/{id}/context")).json();
    assert_eq!(context["items"][0]["kind"], "user");
    let changes = page.get(&format!("/api/sessions/{id}/changes")).json();
    assert_eq!((&changes["files"][0]["path"], &changes["files"][0]["status"]), (&json!("made.txt"), &json!("A")));
    assert_eq!(page.get(&format!("/api/sessions/{id}/changes?commit=HEAD")).status, 400);

    // a page that was away gets what it missed; one that was away too long is told to read the whole again
    let last = *numbers.last().unwrap();
    let mut again = page.events(&id, &format!("Last-Event-ID: {}\r\n", last - 1));
    assert_eq!(again.until("idle")["seq"], last);
    assert_eq!((again.kinds(), &again.seen[0]["resumed"]), (vec!["hello", "idle"], &json!(true)));
    assert_eq!(page.events(&id, "Last-Event-ID: 99999\r\n").seen[0]["resumed"], false);
    assert_eq!(page.events(&id, "").seen[0]["resumed"], false);

    let undone = page.act(&id, "undo", json!({}));
    assert_eq!(undone["files"], json!([{"status": "A", "path": "made.txt"}]));
    assert!(!page.work.join("made.txt").exists());
    let refused = page.post(&format!("/api/sessions/{id}/undo"), json!({}));
    assert_eq!((refused.status, &refused.json()["code"]), (409, &json!("refused")));
}

#[test]
fn only_the_page_that_holds_the_token_is_answered() {
    let page = Page::new(vec![]);
    let (host, token) = (page.host(), format!("Bearer {}", page.server.hub.token));
    let ask = |headers: &[(&str, &str)]| page.raw("GET /api/ping", headers, "").status;
    assert_eq!(ask(&[("Host", &host), ("Authorization", &token)]), 200);
    let local = format!("localhost:{}", page.server.port());
    assert_eq!(ask(&[("Host", &local), ("Authorization", &token)]), 200);
    assert_eq!(ask(&[("Host", &host)]), 403);
    assert_eq!(ask(&[("Host", &host), ("Authorization", "Bearer wrong")]), 403);
    assert_eq!(ask(&[("Host", &host), ("Authorization", "Bearer ")]), 403);
    assert_eq!(ask(&[("Host", &host), ("Cookie", &token)]), 403);
    for foreign in ["evil.example:80", "127.0.0.1", ""] {
        assert_eq!(ask(&[("Host", foreign), ("Authorization", &token)]), 403, "{foreign}");
        // DNS rebinding
    }
    assert_eq!(ask(&[("Host", &host), ("Authorization", &token), ("Origin", "https://evil.example")]), 403);

    let own = format!("http://{host}");
    let trust = |kind: &str, origin: &str| {
        let headers = [("Host", &*host), ("Authorization", &token), ("Content-Type", kind), ("Origin", origin)];
        page.raw("POST /api/trust", &headers, "{\"trusted\": false}").status
    };
    assert_eq!(trust("application/json", "https://evil.example"), 403);
    assert_eq!(trust("application/json", "null"), 403);
    assert_eq!(trust("text/plain", &own), 403); // what a form of another page can send
    assert_eq!(page.server.hub.home.trust(&page.work), Some(true));
    assert_eq!(trust("application/json; charset=utf-8", &own), 200);
    assert_eq!(page.server.hub.home.trust(&page.work), Some(false));

    // brands are no secret, but the host is checked for them too
    assert_eq!(page.plain("/api/model-icons/anthropic.svg"), 200);
    assert_eq!(page.raw("GET /api/model-icons/anthropic.svg", &[("Host", "evil.example")], "").status, 403);
    assert_eq!(page.raw("PUT /api/trust", &[("Host", &host), ("Authorization", &token)], "").status, 405);

    let other = Page::new(vec![]);
    assert_ne!(other.server.hub.token, page.server.hub.token);
    assert!(page.server.address().ends_with(&format!("/?token={}", page.server.hub.token)));
}

#[test]
fn a_ticket_opens_what_the_browser_loads_and_nothing_else() {
    let page = Page::new(vec![vec![say("A dot.")].into()]);
    let (id, other) = (page.session(), page.session());
    let mut events = page.events(&id, "");
    page.act(&id, "message", json!({"text": "what is it?", "images": [{"name": "dot.png", "data": DOT}]}));
    events.until("idle");
    let read = page.get(&format!("/api/sessions/{id}")).json();
    assert_eq!(read["history"][0]["pictures"], json!(["0001.png"]));
    let ticket = read["asset_ticket"].as_str().unwrap();
    let image = page.get(&format!("/api/sessions/{id}/images/0001.png"));
    assert!(image.body.starts_with(b"\x89PNG") && image.head.contains("Content-Type: image/png"));
    assert_eq!(page.plain(&format!("/api/sessions/{id}/images/0001.png?ticket={ticket}")), 200);
    assert_eq!(page.plain(&format!("/api/sessions/{id}/images/0001.png")), 403);
    assert_eq!(page.plain(&format!("/api/sessions/{id}/images/0002.png?ticket={ticket}")), 404);
    assert_eq!(page.plain(&format!("/api/sessions/{id}/images/..%2Fconfig.json?ticket={ticket}")), 404);
    for path in [format!("/api/sessions/{id}"), format!("/api/sessions/{id}/export"), "/api/ping".into()] {
        assert_eq!(page.plain(&format!("{path}?ticket={ticket}")), 403, "{path}");
    }
    assert_eq!(page.plain(&format!("/api/sessions/{other}/images/0001.png?ticket={ticket}")), 403);

    // only the page can have it prolonged
    let scope = format!("/api/ticket?scope=%2Fapi%2Fsessions%2F{id}%2F&held={ticket}");
    assert_eq!(page.get(&scope).json()["ticket"], ticket);
    assert_eq!(page.plain(&format!("{scope}&ticket={ticket}")), 403);
    assert_eq!(page.get("/api/ticket?scope=/api/settings").status, 400);
}

#[test]
fn a_message_is_taken_back_with_its_files_and_images() {
    if no_bash() {
        return;
    }
    let page = Page::new(vec![bash("echo new > a.txt"), vec![say("Done.")].into(), vec![say("Again.")].into()]);
    std::fs::write(page.work.join("a.txt"), "old\n").unwrap();
    let id = page.session();
    let mut events = page.events(&id, "");
    page.act(&id, "message", json!({"text": "change it", "images": [{"name": "dot.png", "data": DOT}]}));
    events.until("idle");
    let branch = page.act(&id, "branch", json!({"n": 0}))["id"].as_str().unwrap().to_string();
    assert_ne!(branch, id);
    let preview = page.get(&format!("/api/sessions/{id}/rewind-preview?n=0")).json();
    assert_eq!((&preview["files"][0]["path"], &preview["files"][0]["conflict"]), (&json!("a.txt"), &json!(false)));
    assert_eq!(page.get(&format!("/api/sessions/{id}/rewind-preview?n=7")).status, 409);
    assert_eq!(page.post(&format!("/api/sessions/{id}/rewind"), json!({"n": 0, "what": "all"})).status, 400);
    let done = page.act(&id, "rewind", json!({"n": 0, "what": "both"}));
    assert_eq!((&done["text"], &done["files"], &done["conversation"]), (&json!("change it"), &json!(1), &json!(true)));
    assert_eq!((&done["pictures"], &done["history"]), (&json!(["0001.png"]), &json!([])));
    assert_eq!(std::fs::read_to_string(page.work.join("a.txt")).unwrap(), "old\n");
    // the image goes with the message again, by its name
    page.act(&id, "message", json!({"text": "look", "pictures": ["0001.png"]}));
    events.until("idle");
    assert!(page.srv.bodies()[2].to_string().contains("input_image"));
    assert_eq!(page.post(&format!("/api/sessions/{id}/message"), json!({"pictures": ["../a.png"]})).status, 404);
    assert_eq!(page.get(&format!("/api/sessions/{branch}")).json()["history"][0]["text"], "change it");
}

#[test]
fn a_session_is_named_pinned_exported_and_put_in_the_trash() {
    let page = Page::new(vec![vec![say("Hello.")].into()]);
    let id = page.session();
    let mut events = page.events(&id, "");
    page.act(&id, "message", json!({"text": "hi"}));
    events.until("idle");
    let named = page.act(&id, "title", json!({"title": "  Über: a/b \n plan. "}));
    assert_eq!(named["state"]["title"], "Über: a/b plan.");
    assert_eq!(events.until("title")["title"], "Über: a/b plan.");
    assert_eq!(page.act(&id, "flag", json!({"name": "pinned", "on": true}))["state"]["pinned"], true);
    let state = page.act(&id, "flag", json!({"name": "archived", "on": true}))["state"].clone();
    assert_eq!((&state["pinned"], &state["archived"]), (&json!(false), &json!(true)));
    assert_eq!(page.post(&format!("/api/sessions/{id}/flag"), json!({"name": "cwd", "on": true})).status, 400);

    let sheet = page.get(&format!("/api/sessions/{id}/export?format=md"));
    assert!(sheet.text().contains("Hello."));
    let name = "filename=\"rusthand-ber-ab-plan.md\"; filename*=UTF-8''rusthand-%C3%9Cber-ab-plan.md";
    assert!(sheet.head.contains(name), "{}", sheet.head);
    assert!(page.get(&format!("/api/sessions/{id}/export")).head.contains("Content-Security-Policy: sandbox"));

    page.act(&id, "delete", json!({}));
    events.until("deleted");
    assert_eq!(page.get(&format!("/api/sessions/{id}")).status, 404);
    assert!(page.server.hub.home.0.join("trash").join(&id).join("transcript.json").is_file());
    assert_eq!(page.get("/api/sessions/..%2F..").status, 404);
}

#[test]
fn a_folder_nobody_has_decided_about_is_asked_about_first() {
    let page = Page::new(vec![]);
    let folder = page.work.join("new");
    std::fs::create_dir(&folder).unwrap();
    let asked = json!({"cwd": folder.to_string_lossy()});
    let refused = page.post("/api/sessions", asked.clone());
    assert_eq!((refused.status, &refused.json()["code"]), (409, &json!("needs_trust")));
    assert_eq!(page.post("/api/trust", json!({"cwd": "new", "trusted": true})).status, 200);
    let id = page.post("/api/sessions", asked).json()["id"].as_str().unwrap().to_string();
    let state = page.get(&format!("/api/sessions/{id}")).json()["state"].clone();
    assert_eq!(state["cwd"], json!(folder.to_string_lossy()));
    assert_eq!(page.post("/api/sessions", json!({"cwd": "nowhere"})).status, 400);
    let loose = page.post("/api/sessions", json!({"no_project": true})).json()["id"].as_str().unwrap().to_string();
    assert_eq!(page.get(&format!("/api/sessions/{loose}")).json()["state"]["project"], Value::Null);
    let commands = page.get(&format!("/api/commands?session={id}")).json();
    assert!(commands["commands"].as_array().unwrap().iter().all(|command| command["name"] != "model"));
}

#[test]
fn a_refused_request_is_not_read_as_the_next_one() {
    let page = Page::new(vec![]);
    let (host, token) = (page.host(), &page.server.hub.token);
    // two requests on one connection
    let mut stream = page.connect();
    let ping = format!("GET /api/ping HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\r\n");
    write!(stream, "{ping}{ping}").unwrap();
    let mut answers = BufReader::new(stream);
    assert_eq!([read_reply(&mut answers).status, read_reply(&mut answers).status], [200, 200]);
    // a body that is refused unread would be read as a request of its own
    let mut stream = page.connect();
    let length = ping.len();
    write!(stream, "POST /api/trust HTTP/1.1\r\nHost: {host}\r\nContent-Length: {length}\r\n\r\n{ping}").unwrap();
    let mut answers = BufReader::new(stream);
    let refused = read_reply(&mut answers);
    assert!(refused.status == 403 && refused.head.contains("Connection: close"), "{}", refused.head);
    let mut rest = Vec::new();
    let _ = answers.read_to_end(&mut rest); // the connection may be reset: what was sent is not read
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));

    let headers =
        [("Host", &*host), ("Authorization", &*format!("Bearer {token}")), ("Content-Type", "application/json")];
    for bad in ["not json", "[1]"] {
        assert_eq!(page.raw("POST /api/trust", &headers, bad).status, 400, "{bad}");
    }
    let mut stream = page.connect();
    let head: String = headers.iter().map(|(name, value)| format!("{name}: {value}\r\n")).collect();
    write!(stream, "POST /api/trust HTTP/1.1\r\n{head}Content-Length: 64000001\r\n\r\n").unwrap();
    assert_eq!(read_reply(&mut BufReader::new(stream)).status, 413);
    assert_eq!(page.post("/api/nothing", json!({})).status, 404);
}

#[test]
fn a_server_ends_with_its_streams() {
    let page = Page::new(vec![]);
    let id = page.session();
    let events = page.events(&id, "");
    assert!(page.server.hub.idle_for() < Duration::from_secs(5) && !page.server.hub.busy());
    let port = page.server.port();
    drop(page);
    while events.events.recv_timeout(LONG).is_ok() {}
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}

/// Send a message and wait for the turn to end.
fn turn(page: &Page, id: &str, text: &str) {
    let mut events = page.events(id, "");
    page.act(id, "message", json!({ "text": text }));
    events.until("idle");
}

fn listed(page: &Page, query: &str) -> Vec<(String, Vec<String>)> {
    let state = page.get(&format!("/api/state{query}")).json();
    let names = |rows: &Value| rows.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().into()).collect();
    let projects = state["projects"].as_array().unwrap().iter();
    projects.map(|p| (p["path"].as_str().unwrap().into(), names(&p["sessions"]))).collect()
}

#[test]
fn projects_are_listed_with_their_sessions_and_one_is_added_and_taken_off() {
    let page = Page::new((0..4).map(|_| vec![say("yes")].into()).collect());
    let [other, bare] = ["other", "bare"].map(|name| page.work.join(name));
    let path = |folder: &PathBuf| folder.to_string_lossy().into_owned();
    for folder in [&other, &bare] {
        std::fs::create_dir(folder).unwrap();
        page.server.hub.home.set_trust(folder, true).unwrap();
    }
    let (here, there, bare) = (path(&page.work), path(&other), path(&bare));
    let start = |cwd: &str| {
        let made = page.post("/api/sessions", json!({ "cwd": cwd })).json();
        made["id"].as_str().unwrap().to_string()
    };
    let first = start(&here);
    assert_eq!(listed(&page, ""), [(here.clone(), vec![])]); // not before the first message
    turn(&page, &first, "hello");
    let second = start(&there);
    turn(&page, &second, "hello there");
    let both = [(there.clone(), vec![second.clone()]), (here.clone(), vec![first.clone()])];
    assert_eq!(listed(&page, ""), both); // the one written to last first
    turn(&page, &first, "again");
    assert_eq!(listed(&page, "")[0].0, here);
    let state = page.get("/api/state").json();
    assert_eq!((&state["model"], &state["ready"], &state["trust"]), (&json!("offline"), &json!(true), &json!(true)));
    assert_eq!(
        (&state["projects"][0]["sessions"][0]["title"], &state["service"]),
        (&json!("hello"), &json!("127.0.0.1"))
    );

    assert_eq!(page.post("/api/projects", json!({ "path": bare })).json(), json!({ "path": bare }));
    assert_eq!(listed(&page, "").last().unwrap(), &(bare.clone(), vec![])); // nothing in it yet: after the others
    assert_eq!(page.post("/api/projects", json!({"path": "nowhere"})).status, 400);
    assert_eq!(page.post("/api/projects", json!({"path": there, "remove": true})).status, 200);
    assert_eq!(listed(&page, "").iter().map(|(path, _)| path.as_str()).collect::<Vec<_>>(), [&*here, &*bare]);
    assert_eq!(page.get(&format!("/api/sessions/{second}")).status, 200); // off the list, but there
    assert!(listed(&page, "?cwd=other").iter().any(|(path, _)| *path == there)); // looked at, it is shown
    start(&there); // worked in again, it is back
    assert!(listed(&page, "").iter().any(|(path, _)| *path == there));

    page.act(&second, "flag", json!({"name": "archived", "on": true}));
    assert!(listed(&page, "").contains(&(there.clone(), vec![])));
    let path = there.replace('\\', "%5C").replace(' ', "%20");
    assert_eq!(page.get(&format!("/api/archived?path={path}")).json()["hits"][0]["id"], json!(second));
    page.act(&first, "flag", json!({"name": "pinned", "on": true}));
    assert_eq!(page.get("/api/state").json()["pinned"][0]["id"], json!(first));
}

#[test]
fn folders_of_one_name_are_told_apart_and_sessions_without_a_project_are_listed_alone() {
    let page = Page::new(vec![vec![say("yes")].into()]);
    for folder in ["work/proj", "play/proj"] {
        std::fs::create_dir_all(page.work.join(folder)).unwrap();
        assert_eq!(page.post("/api/projects", json!({ "path": folder })).status, 200);
    }
    let loose = page.post("/api/sessions", json!({"no_project": true})).json()["id"].as_str().unwrap().to_string();
    turn(&page, &loose, "hi");
    let state = page.get("/api/state").json();
    let names: Vec<&Value> = state["projects"].as_array().unwrap().iter().map(|p| &p["name"]).collect();
    assert_eq!(names, ["work", "play/proj", "work/proj"]); // the folder looked at, then the last one added
    assert_eq!((&state["no_project"]["count"], &state["no_project"]["sessions"][0]["id"]), (&json!(1), &json!(loose)));
    assert_eq!(page.get("/api/state?no_project=1").json()["cwd"], Value::Null);
}

#[test]
fn the_search_finds_what_was_said_and_files_are_found_for_a_mention() {
    let page = Page::new(vec![vec![say("The parser lives in src/zebra_parse.py.")].into()]);
    std::fs::create_dir(page.work.join("src")).unwrap();
    std::fs::write(page.work.join("src").join("zebra_parse.py"), "").unwrap();
    let id = page.session();
    turn(&page, &id, "where is the parser?");
    let search = |words: &str| page.get(&format!("/api/search?q={words}")).json();
    let hits = search("ZEBRA_parse")["hits"].clone();
    assert_eq!((&hits[0]["id"], &hits[0]["line"]), (&json!(id), &json!("The parser lives in src/zebra_parse.py.")));
    assert_eq!(search("where+is")["hits"][0]["line"], ""); // in its name
    assert_eq!((&search("nowhere")["hits"], &search("+")["hits"]), (&json!([]), &json!([])));
    assert_eq!(search("work")["projects"][0]["name"], "work");
    assert_eq!(page.get("/api/files?q=zebra").json(), json!({"files": ["src/zebra_parse.py"]}));
    assert_eq!(page.get("/api/files?no_project=1").json(), json!({"files": []}));
}

/// The row of a credential.
fn credential(shown: &Value, id: &str) -> Value {
    let rows = shown["credentials"].as_array().unwrap();
    rows.iter().find(|row| row["id"] == id).unwrap_or_else(|| panic!("no {id}")).clone()
}

#[test]
fn settings_are_changed_from_the_page_and_a_saved_key_is_never_sent_back() {
    // a service whose variable no computer has set
    if std::env::var_os("ZHIPU_API_KEY").is_some() {
        return eprintln!("skipped: the key is in the environment");
    }
    let page = Page::new(vec![]);
    let set = |key: &str, value: Value| page.post("/api/settings", json!({"key": key, "value": value}));
    assert_eq!(set("web_theme", json!("light")).json()["values"]["web_theme"], "light");
    assert_eq!(page.get("/api/state").json()["theme"], "light");
    assert_eq!(set("web_theme", Value::Null).json()["values"]["web_theme"], Value::Null);
    assert!(!page.server.hub.home.load_settings().contains_key("web_theme"));
    for (key, value) in [("api_base", json!("http://elsewhere.example")), ("model", json!("x")), ("notify", json!(1))] {
        assert_eq!(set(key, value).status, 400, "{key}");
    }
    assert_eq!(page.get("/api/settings").json()["current"], Value::Null); // an address of the person's own

    let login = |data: Value| page.post("/api/login", data);
    let secret = "a-key-typed-into-the-page";
    let shown = login(json!({"service": "zhipu", "key": format!("  {secret} "), "default": true}));
    assert!(shown.status == 200 && !shown.text().contains(secret), "{}", shown.text());
    let shown = shown.json();
    assert_eq!((&credential(&shown, "zhipu")["source"], &shown["current"]), (&json!("saved"), &json!("zhipu")));
    assert_eq!(shown["model"], "glm-5.3");
    assert!(!page.get("/api/settings").text().contains(secret));
    let store = page.server.hub.home.store();
    assert_eq!(store.api_keys()["ZHIPU_API_KEY"], secret);
    assert_eq!(page.post("/api/provider", json!({"service": "openai"})).json()["current"], "openai");
    assert_eq!(page.post("/api/provider", json!({"service": "azure"})).status, 400); // it has to be asked for a place
    assert_eq!(page.post("/api/provider", json!({"service": "nowhere"})).status, 400);
    assert_eq!(login(json!({"service": "zhipu", "key": " "})).status, 400);
    assert_eq!(login(json!({"service": "vertex", "key": "x"})).status, 400);
    let gone = page.post("/api/logout", json!({"service": "zhipu"})).json();
    assert_eq!(credential(&gone, "zhipu")["present"], false);
    assert_eq!(page.post("/api/logout", json!({"service": "elsewhere"})).status, 400);
}

#[test]
fn mcp_servers_are_added_and_removed_from_the_page() {
    let page = Page::new(vec![]);
    let change = |data: Value| page.post("/api/mcp", data);
    assert_eq!(change(json!({"name": "bad name", "argv": ["x"]})).status, 400);
    for nothing in
        [json!({"name": "files"}), json!({"name": "files", "argv": ["x", 1]}), json!({"name": "a", "url": "x"})]
    {
        assert_eq!(change(nothing).status, 400);
    }
    let command = json!({"name": "files", "argv": ["no-such-program", "-v"], "pairs": {"TOKEN": "${MY_SECRET}"}});
    let shown = change(command).json();
    assert_eq!(shown["mcp"], json!([{"name": "files", "target": "no-such-program -v", "kind": "command"}]));
    let saved = page.server.hub.home.load_settings()["mcp_servers"]["files"].clone();
    assert_eq!(saved, json!({"command": "no-such-program", "args": ["-v"], "env": {"TOKEN": "${MY_SECRET}"}}));
    let failed = page.get("/api/mcp/files/tools");
    assert!(failed.status == 502 && failed.text().contains("files: "), "{}", failed.text());
    assert_eq!(page.get("/api/mcp/nothing/tools").status, 404);
    let shown = change(json!({"name": "docs", "url": "https://mcp.example/mcp"})).json();
    assert_eq!((&shown["mcp"][1]["name"], &shown["mcp"][1]["kind"]), (&json!("docs"), &json!("url")));
    let left = change(json!({"name": "files", "remove": true})).json();
    assert_eq!(left["mcp"], json!([{"name": "docs", "target": "https://mcp.example/mcp", "kind": "url"}]));
}
