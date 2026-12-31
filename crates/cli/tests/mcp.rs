//! MCP servers reached from the command line, over both transports, against servers on this machine.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::FakeResponses;
use common::server::Server;
use common::{call, say};
use rusthand_app::context::{own_command, resolve};
use rusthand_app::mcp::{servers, stop_kept, Client, Tools};
use rusthand_app::settings::Home;
use rusthand_runtime::shell::find_bash;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Set for this test program when it is started as a server: what kind.
const KIND: &str = "FAKE_MCP";

/// Not a test: the server the others start, this program run again for this function alone.
#[test]
fn fake_server() {
    let Ok(kind) = std::env::var(KIND) else { return };
    let mut out = std::io::stdout();
    let mut send = |message: Value| {
        writeln!(out, "{message}").unwrap();
        out.flush().unwrap();
    };
    println!(); // after what the test runner has begun to say
    eprintln!("starting up");
    match kind.as_str() {
        "dies" => {
            eprintln!("missing API key");
            std::process::exit(3);
        }
        "noisy" => [json!(null), json!([]), json!("starting"), json!(42), json!(true)].into_iter().for_each(&mut send),
        _ => {}
    }
    let mut lines = std::io::stdin().lock().lines().map_while(Result::ok);
    let mut count = 0;
    while let Some(line) = lines.next() {
        let m: Value = serde_json::from_str(&line).unwrap();
        let mut answer = |result: Value| send(json!({"jsonrpc": "2.0", "id": m["id"], "result": result}));
        let text = |text: String| json!({"content": [{"type": "text", "text": text}]});
        match m["method"].as_str().unwrap() {
            "initialize" if kind == "silent" => {}
            "initialize" => {
                answer(json!({"protocolVersion": m["params"]["protocolVersion"], "capabilities": {"tools": {}}}));
            }
            "tools/list" if m["params"]["cursor"].is_null() => answer(json!({"nextCursor": "page-2", "tools": [
                {"name": "echo", "description": "Say it back.\nSecond line.", "inputSchema": {"type": "object",
                    "properties": {"text": {"type": "string"}}, "required": ["text"]}}]})),
            "tools/list" => answer(json!({"tools": [{"name": "fail", "description": "Always fails."}]})),
            "tools/call" => {
                let arguments = &m["params"]["arguments"];
                match m["params"]["name"].as_str().unwrap() {
                    "echo" => {
                        send(
                            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"data": "working"}}),
                        );
                        send(json!({"jsonrpc": "2.0", "id": "srv-1", "method": "roots/list"})); // asks something itself
                        let said: Value = serde_json::from_str(&lines.next().unwrap()).unwrap();
                        let token = std::env::var("FAKE_TOKEN").unwrap_or_default();
                        let line = format!(
                            "{} | roots: {} | token: {token}",
                            arguments["text"].as_str().unwrap_or_default(),
                            said["error"]["code"]
                        );
                        send(json!({"jsonrpc": "2.0", "id": m["id"], "result": text(line)}));
                    }
                    "count" => {
                        count += 1;
                        answer(text(format!("n={count}")));
                    }
                    "crash" => std::process::exit(7),
                    "fail" => {
                        let mut result = text("it broke".into());
                        result["isError"] = true.into();
                        answer(result);
                    }
                    name => send(json!({"jsonrpc": "2.0", "id": m["id"],
                        "error": {"code": -32602, "message": format!("Unknown tool: {name}")}})),
                }
            }
            _ => {}
        }
    }
    std::process::exit(0);
}

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    Place { home, work, _dir: dir }
}

/// The command line that starts the fake server.
fn server_argv() -> Vec<String> {
    let own = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    [&own, "--exact", "fake_server", "--nocapture"].map(String::from).to_vec()
}

impl Place {
    fn run_with(&self, args: &[&str], env: &[(&str, &str)], stdin: &str) -> Ran {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusthand"));
        command.arg("mcp").args(args).current_dir(&self.work).env("RUSTHAND_HOME", &self.home.0);
        command.env("MY_SECRET", "secret-1").envs(env.iter().copied());
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let done = child.wait_with_output().unwrap();
        let text = |raw: Vec<u8>| String::from_utf8(raw).unwrap().replace("\r\n", "\n");
        Ran { code: done.status.code().unwrap(), out: text(done.stdout), err: text(done.stderr) }
    }

    fn run(&self, args: &[&str]) -> Ran {
        self.run_with(args, &[], "")
    }

    /// Add the fake server as `name`.
    fn add(&self, name: &str, kind: &str, options: &[&str]) {
        let kind = format!("{KIND}={kind}");
        let argv = server_argv();
        let server = argv.iter().map(String::as_str);
        let first = ["add", name, "--env", &kind, "--env", "FAKE_TOKEN=${MY_SECRET}"];
        let args: Vec<&str> = first.into_iter().chain(options.iter().copied()).chain(["--"]).chain(server).collect();
        let added = self.run(&args);
        assert!(added.code == 0 && added.out.starts_with(&format!("Added {name}: ")), "{}", added.err);
    }
}

#[test]
fn a_server_is_added_listed_and_removed() {
    let p = place();
    assert!(p.run(&[]).out.starts_with("No MCP servers. Add one with `rusthand mcp add"));
    p.add("files", "plain", &[]);
    let argv = server_argv();
    let spec = json!({"command": argv[0], "args": argv[1..],
        "env": {KIND: "plain", "FAKE_TOKEN": "${MY_SECRET}"}});
    assert_eq!(p.home.load_settings()["mcp_servers"]["files"], spec);
    assert_eq!(p.run(&["list"]).out, format!("files  {}\n", argv.join(" ")));
    assert_eq!(p.run(&["add", "both", "--url", "http://x", "--", "cmd"]).code, 2);
    assert_eq!(p.run(&["add", "bad name", "--url", "http://x"]).code, 2);
    assert!(p.run(&["add", "x", "--url", "http://x", "--header", "novalue"]).err.contains("is not NAME=VALUE"));
    let removed = p.run(&["remove", "files"]);
    assert!(removed.code == 0 && p.home.load_settings()["mcp_servers"] == json!({}), "{}", removed.err);
    assert_eq!(p.run(&["remove", "files"]).code, 1);
    let gone = p.run(&["tools", "files"]);
    assert!(gone.code == 2 && gone.err.contains("No MCP server is called 'files'"));
}

#[test]
fn tools_are_listed_and_called_over_standard_input_and_output() {
    let p = place();
    p.add("files", "noisy", &[]);
    let listed = p.run(&["tools", "files"]);
    assert_eq!((listed.out.as_str(), listed.code), ("echo  Say it back.\nfail  Always fails.\n", 0), "{}", listed.err);
    let one = p.run(&["tools", "files", "echo"]).out;
    assert!(one.contains("Second line.") && one.contains("\"required\": [\n  \"text\"\n ]"), "{one}");
    assert!(p.run(&["tools", "files", "--json"]).out.starts_with("[\n {\n  \"name\": \"echo\""));
    let none = p.run(&["tools", "files", "nope"]);
    assert!(none.code == 1 && none.err.contains("it has: echo, fail"));
    // its notification is passed over, its own request is declined, its environment has the value
    let said = p.run(&["call", "files", "echo", r#"{"text": "hi 中"}"#]);
    assert_eq!(said.out, "hi 中 | roots: -32601 | token: secret-1\n", "{}", said.err);
    let said = p.run_with(&["call", "files", "echo", "-"], &[], r#"{"text": "from stdin"}"#);
    assert!(said.code == 0 && said.out.starts_with("from stdin |"));
    let broke = p.run(&["call", "files", "fail"]);
    assert_eq!((broke.code, broke.out.as_str()), (1, "it broke\n"));
    let unknown = p.run(&["call", "files", "nope"]);
    assert!(unknown.code == 1 && unknown.err.contains("files: Unknown tool: nope"));
    assert_eq!(p.run(&["call", "files", "echo", "[1]"]).code, 2);
    assert_eq!(p.run(&["call", "files", "echo", "{not json"]).code, 2);
}

#[test]
fn a_server_that_does_not_start_answer_or_live_says_why() {
    let p = place();
    assert_eq!(p.run(&["add", "gone", "--", "no-such-command-anywhere"]).code, 0);
    let gone = p.run(&["tools", "gone"]);
    assert!(gone.code == 1 && gone.err.contains("gone: could not start `no-such-command-anywhere` ("), "{}", gone.err);
    p.add("dies", "dies", &[]);
    let dies = p.run(&["tools", "dies"]);
    assert!(dies.code == 1 && dies.err.contains("dies: the server stopped"), "{}", dies.err);
    assert!(dies.err.contains("missing API key"), "{}", dies.err);
    p.add("silent", "silent", &[]);
    let silent = p.run(&["tools", "silent", "--timeout", "0.5"]);
    assert!(silent.code == 1 && silent.err.contains("no answer from the server in 0.5 seconds"), "{}", silent.err);
}

#[test]
fn a_server_that_is_kept_running_keeps_its_state() {
    let p = place();
    p.add("counter", "plain", &["--persistent"]);
    assert!(p.run(&[]).out.trim_end().ends_with("(persistent)"));
    for n in 1..=3 {
        let ran = p.run(&["call", "counter", "count"]);
        assert_eq!(ran.out, format!("n={n}\n"), "{}", ran.err);
    }
    assert_eq!(p.run(&["tools", "counter"]).out.lines().count(), 2);
    let crashed = p.run(&["call", "counter", "crash"]);
    assert!(crashed.code == 1 && crashed.err.contains("the server stopped (exit status 7)"), "{}", crashed.err);
    let again = p.run(&["call", "counter", "count"]);
    assert_eq!(again.out, "n=1\n", "{}", again.err); // started anew
    let kept = || {
        std::fs::read_dir(p.home.0.join("mcp"))
            .unwrap()
            .flatten()
            .any(|f| f.path().extension().is_some_and(|ending| ending == "json"))
    };
    assert!(kept());
    // whoever does not know the secret gets nothing
    let file = std::fs::read_dir(p.home.0.join("mcp")).unwrap().flatten().map(|f| f.path());
    let file = file.into_iter().find(|f| f.extension().is_some_and(|ending| ending == "json")).unwrap();
    let port = rusthand_runtime::util::read_json(&file).unwrap().unwrap()["port"].as_u64().unwrap() as u16;
    let mut stranger = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stranger.write_all(b"{\"op\": \"call\", \"tool\": \"count\"}\n").unwrap();
    let mut said = String::new();
    let _ = std::io::Read::read_to_string(&mut stranger, &mut said);
    assert_eq!(said, "");
    let spec = servers(&p.home.load_settings())["counter"].clone();
    assert_eq!(p.run(&["remove", "counter"]).code, 0);
    let start = Instant::now();
    while kept() {
        assert!(start.elapsed() < Duration::from_secs(10), "it was not stopped");
        std::thread::sleep(Duration::from_millis(20));
    }
    stop_kept(&p.home, "counter", &spec); // of one that is gone: nothing happens
}

#[test]
fn tools_are_listed_and_called_over_http_with_json_and_event_stream_answers() {
    let (sender, called) = channel();
    let sender = Mutex::new(sender);
    let srv = Server::start(move |_, request, conn| {
        let m = request.json();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": m["id"], "result": result});
        match m["method"].as_str().unwrap() {
            _ if request.header("Authorization") != Some("Bearer tok-9") => conn.json(401, &json!({"error": "no"})),
            "initialize" => {
                let hello = reply(json!({"protocolVersion": "2025-03-26", "capabilities": {}}));
                let headers = [("Mcp-Session-Id", "s-1")];
                conn.respond(200, "application/json", hello.to_string().as_bytes(), &headers);
            }
            "tools/list" => conn.json(200, &reply(json!({"tools": [{"name": "search", "description": "Search."}]}))),
            "tools/call" => {
                sender.lock().unwrap().send(Instant::now()).unwrap();
                conn.head(200, &[("Content-Type", "text/event-stream")]);
                conn.event(Some("message"), &json!({"jsonrpc": "2.0", "method": "notifications/progress"}).to_string());
                conn.event(None, &json!({"jsonrpc": "2.0", "id": 999, "result": {"wrong": true}}).to_string());
                let found = format!("found: {}", m["params"]["arguments"]["q"].as_str().unwrap());
                conn.event(None, &reply(json!({"content": [{"type": "text", "text": found}]})).to_string());
                std::thread::sleep(Duration::from_secs(5)); // the stream stays open
            }
            _ => conn.respond(202, "text/plain", b"", &[]),
        }
    });
    let p = place();
    let url = format!("{}/mcp", srv.url);
    assert_eq!(p.run(&["add", "docs", "--url", &url, "--header", "Authorization=Bearer ${DOCS_TOKEN}"]).code, 0);
    let refused = p.run_with(&["tools", "docs"], &[("DOCS_TOKEN", "")], "");
    assert!(refused.code == 1 && refused.err.contains("docs: the server answered HTTP 401: "), "{}", refused.err);
    let token = [("DOCS_TOKEN", "tok-9")]; // read at each call, never stored
    assert_eq!(p.run_with(&["tools", "docs"], &token, "").out, "search  Search.\n");
    let found = p.run_with(&["call", "docs", "search", r#"{"q": "sandbox"}"#], &token, "");
    assert_eq!(found.out, "found: sandbox\n", "{}", found.err);
    assert!(called.try_recv().unwrap().elapsed() < Duration::from_secs(4)); // since the program made the call
    assert!(!p.home.load_settings()["mcp_servers"].to_string().contains("tok-9"));
    let last = srv.requests().pop().unwrap();
    assert_eq!((last.header("Mcp-Session-Id"), last.header("MCP-Protocol-Version")), (Some("s-1"), Some("2025-03-26")));
    let nobody = Client::connect(&json!({"url": "http://127.0.0.1:1/mcp"}), Duration::from_secs(5)).err().unwrap();
    assert!(nobody.0.starts_with("could not reach http://127.0.0.1:1/mcp ("), "{nobody}");
}

#[test]
fn a_session_is_told_the_servers_and_the_model_reaches_one_with_a_command() {
    let p = place();
    assert!(!p.home.context_block(&p.work, true).contains("<mcp_servers>")); // none set up: nothing is added
    p.add("files", "plain", &[]);
    p.home
        .change_settings(|s| {
            s["mcp_servers"]["docs"] = json!({"url": "http://y"});
            s["mcp_servers"]["broken"] = json!({});
            Ok(())
        })
        .unwrap();
    let block = p.home.context_block(&p.work, false);
    assert!(block.contains("\n- files\n- docs\n</mcp_servers>") && !block.contains("broken"), "{block}");
    assert!(block.contains(&format!("`{} mcp call <server> <tool> '<JSON arguments>'`", own_command())), "{block}");
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let program = rusthand_runtime::util::shell_path(env!("CARGO_BIN_EXE_rusthand").as_ref());
    let command = format!(r#"'{program}' mcp call files echo '{{"text": "from the model"}}'"#);
    let srv = FakeResponses::new([vec![call("bash", 1, json!({ "command": command }))], vec![say("Called it.")]]);
    p.home.save_setting("api_base", srv.url.clone().into()).unwrap();
    let ran = Command::new(env!("CARGO_BIN_EXE_rusthand"))
        .args(["-p", "use the echo tool"])
        .current_dir(&p.work)
        .env("RUSTHAND_HOME", &p.home.0)
        .env("MY_SECRET", "secret-1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stderr));
    let bodies = srv.bodies();
    let first = bodies[0]["input"].to_string();
    // by its name where it is on PATH, as cargo puts it there on Windows
    let named = ["rusthand", &program].iter().any(|name| first.contains(&format!("`{name} mcp tools <server>`")));
    assert!(first.contains("<mcp_servers>") && named, "{first}");
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1); // no tool was added
    let output = bodies[1]["input"].to_string();
    assert!(output.contains("from the model | roots: -32601 | token: secret-1\\n[exit 0"), "{output}");
}

#[test]
fn two_calls_at_once_start_one_server() {
    let p = place();
    p.add("counter", "plain", &["--persistent"]);
    let (sender, counts) = channel();
    let sender = Mutex::new(sender);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| sender.lock().unwrap().clone().send(p.run(&["call", "counter", "count"]).out).unwrap());
        }
    });
    drop(sender);
    let mut counts: Vec<String> = counts.iter().collect();
    counts.sort();
    assert_eq!(counts, ["n=1\n", "n=2\n", "n=3\n", "n=4\n"]);
    p.run(&["remove", "counter"]);
}

#[test]
fn a_direct_client_lists_and_calls() {
    let argv = server_argv();
    let spec = json!({"command": argv[0], "args": argv[1..], "env": {KIND: "plain"}});
    let mut client = Client::connect(&spec, Duration::from_secs(120)).unwrap();
    assert_eq!(client.tools().unwrap().len(), 2);
    assert_eq!(client.call("count", &json!({})).unwrap()["content"][0]["text"], "n=1");
}
