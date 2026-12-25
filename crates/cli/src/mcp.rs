//! MCP servers, reached from the command line: `rusthand mcp tools <server>`, `rusthand mcp call <server> <tool>`.
//!
//! The model has one tool, bash, and that does not change here. A session whose person has set up MCP servers is told
//! their names and these two commands in its first message; the model lists a server's tools when it wants them and
//! calls one like any other command. No tool schema is in the context until the model asks for it.
//!
//! Servers are named under "mcp_servers" in config.json:
//!
//! ```json
//! {"mcp_servers": {"files": {"command": "npx", "args": ["-y", "some-mcp-server"], "env": {"TOKEN": "${MY_TOKEN}"}},
//!                  "docs":  {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}}}}
//! ```
//!
//! A server with "command" is started for each call and spoken to over its standard input and output; one with "url" is
//! spoken to over HTTP (a POST per message, answered as JSON or as an event stream). `${NAME}` in env and headers is
//! taken from the environment, so no secret has to be in the file. A repository cannot add servers.
//!
//! This client asks for tools and nothing else: a server's own requests (sampling, roots, elicitation) are answered
//! "not supported".

use crate::acp_mcp::Relayed;
use crate::settings::{Config, Home};
use base64::Engine;
use regex::Regex;
use rusthand_runtime::brand::{self, COMMAND, VERSION};
use rusthand_runtime::http::{self, Request};
use rusthand_runtime::net::Abort;
use rusthand_runtime::proc::{return_code, spawn_detached, Tree};
use rusthand_runtime::pyjson::{dumps, dumps_unicode, dumps_with, loads, Style};
use rusthand_runtime::shell::find_program;
use rusthand_runtime::sse::iter_sse;
use rusthand_runtime::util::{clip, general, py_str, read_json, sha, truthy, uuid4_hex, write_json, FileLock};
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const PROTOCOL: &str = "2025-06-18";
pub const TIMEOUT: Duration = Duration::from_secs(120);
/// How long a server that is kept running waits for another call.
pub const IDLE: Duration = Duration::from_secs(300);
const MOST_PAGES: usize = 50;

/// What went wrong with a server, in words for whoever ran the command.
#[derive(Clone, Debug, PartialEq)]
pub struct McpError(pub String);

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for McpError {}

type Result<T> = std::result::Result<T, McpError>;

fn failed<T>(why: impl Into<String>) -> Result<T> {
    Err(McpError(why.into()))
}

/// `${NAME}` from the environment; a name that is not set becomes nothing.
fn expand(value: &Value) -> String {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("a valid pattern"));
    let set = |found: &regex::Captures| std::env::var(&found[1]).unwrap_or_default();
    NAME.replace_all(&py_str(value), set).into_owned()
}

/// The names and values of an object, the values expanded; as they are in a spec that says so.
fn expanded(spec: &Value, key: &str) -> Vec<(String, String)> {
    let value = |v: &Value| if spec["_literal"] == true { py_str(v) } else { expand(v) };
    spec[key].as_object().into_iter().flatten().map(|(name, v)| (name.clone(), value(v))).collect()
}

/// The servers that are set up and say how they are reached, in their order.
pub fn servers(settings: &Config) -> Map<String, Value> {
    let found = settings.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
    found.into_iter().filter(|(_, spec)| truthy(&spec["command"]) || truthy(&spec["url"])).collect()
}

fn argv(spec: &Value) -> Vec<String> {
    let args = spec["args"].as_array().into_iter().flatten().map(py_str);
    std::iter::once(py_str(&spec["command"])).chain(args).collect()
}

pub fn describe(spec: &Value) -> String {
    match truthy(&spec["url"]) {
        true => py_str(&spec["url"]),
        false => argv(spec).join(" "),
    }
}

// ---- transports --------------------------------------------------------------------------------------------------- //
/// A server started as a process: one JSON message per line, in and out.
struct Process {
    tree: Tree,
    stdin: Option<ChildStdin>,
    inbox: Receiver<Value>,
    /// The last lines it wrote that are no messages.
    said: Arc<Mutex<VecDeque<String>>>,
}

fn keep(said: &Mutex<VecDeque<String>>, line: String) {
    let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() == 40 {
        said.pop_front();
    }
    said.push_back(line);
}

/// The lines of `from`, whatever their encoding.
fn each_line(from: impl Read, mut line: impl FnMut(String)) {
    let mut from = BufReader::new(from);
    let mut raw = Vec::new();
    while from.read_until(b'\n', &mut raw).is_ok_and(|n| n > 0) {
        line(String::from_utf8_lossy(&raw).trim_end().into());
        raw.clear();
    }
}

impl Process {
    fn start(spec: &Value) -> Result<Process> {
        let argv = argv(spec);
        let shown = argv.join(" ");
        // `npx` is npx.cmd on Windows, which the system does not find by the name alone
        let program = find_program(&argv[0]).unwrap_or_else(|| PathBuf::from(&argv[0]));
        let mut command = Command::new(program);
        command.args(&argv[1..]).envs(expanded(spec, "env"));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(folder) = spec["cwd"].as_str().filter(|folder| !folder.is_empty()) {
            command.current_dir(folder);
        }
        let mut tree = Tree::spawn(command).or_else(|e| failed(format!("could not start `{shown}` ({e})")))?;
        let said: Arc<Mutex<VecDeque<String>>> = Arc::default();
        let (sender, inbox) = channel();
        if let Some(stdout) = tree.child.stdout.take() {
            let said = said.clone();
            std::thread::spawn(move || {
                each_line(stdout, |line| match loads(&line) {
                    _ if line.trim().is_empty() => {}
                    Ok(message @ Value::Object(_)) => drop(sender.send(message)),
                    _ => keep(&said, line), // a server that prints something else there
                });
            });
        }
        if let Some(stderr) = tree.child.stderr.take() {
            let said = said.clone();
            std::thread::spawn(move || each_line(stderr, |line| keep(&said, line)));
        }
        Ok(Process { stdin: tree.child.stdin.take(), tree, inbox, said })
    }

    /// `why`, and what the server said last.
    fn stopped<T>(&self, why: impl Into<String>) -> Result<T> {
        std::thread::sleep(Duration::from_millis(50)); // its last words may still be on their way
        let said = self.said.lock().unwrap_or_else(|e| e.into_inner());
        let said = said.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        let said = said.trim();
        let from = said.char_indices().rev().nth(1999).map_or(0, |(i, _)| i);
        failed(why.into() + &if said.is_empty() { String::new() } else { format!("; it said:\n{}", &said[from..]) })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let line = dumps(message) + "\n";
        let sent = self.stdin.as_mut().map(|stdin| stdin.write_all(line.as_bytes()).and_then(|()| stdin.flush()));
        match sent {
            Some(Ok(())) => Ok(()),
            _ => self.stopped("the server stopped"),
        }
    }

    fn receive(&mut self, limit: Duration) -> Result<Value> {
        match self.inbox.recv_timeout(limit) {
            Ok(message) => Ok(message),
            Err(RecvTimeoutError::Timeout) => {
                self.stopped(format!("no answer from the server in {} seconds", general(limit.as_secs_f64())))
            }
            Err(RecvTimeoutError::Disconnected) => match self.tree.wait(Some(Duration::from_millis(200))) {
                Ok(Some(status)) => self.stopped(format!("the server stopped (exit status {})", return_code(status))),
                _ => self.stopped("the server closed its output before replying"),
            },
        }
    }
}

impl Drop for Process {
    /// Its input ends, which is how a server is asked to stop; one that does not is stopped.
    fn drop(&mut self) {
        self.stdin = None;
        if !matches!(self.tree.wait(Some(Duration::from_secs(3))), Ok(Some(_))) {
            let _ = self.tree.kill();
        }
    }
}

/// A server at a URL: each message is a POST; its answer is one JSON message, or an event stream of them.
struct Remote {
    url: String,
    headers: Vec<(String, String)>,
    session: Option<String>,
    version: Option<String>,
    inbox: VecDeque<Value>,
    limit: Duration,
    abort: Abort,
}

impl Remote {
    fn new(spec: &Value, limit: Duration, abort: Abort) -> Remote {
        let (url, headers) = (py_str(&spec["url"]), expanded(spec, "headers"));
        Remote { url, headers, session: None, version: None, inbox: VecDeque::new(), limit, abort }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Accept".into(), "application/json, text/event-stream".into()),
        ];
        headers.extend(self.session.iter().map(|id| ("Mcp-Session-Id".to_string(), id.clone())));
        headers.extend(self.version.iter().map(|v| ("MCP-Protocol-Version".to_string(), v.clone())));
        // the person's own headers win over these
        headers.retain(|(name, _)| !self.headers.iter().any(|(own, _)| own.eq_ignore_ascii_case(name)));
        headers.extend(self.headers.iter().cloned());
        let body = dumps(message);
        let request = Request {
            url: &self.url,
            headers,
            body: Some(body.as_bytes()),
            timeout: self.limit,
            abort: Some(&self.abort),
        };
        let unreachable = |e: &dyn fmt::Display| McpError(format!("could not reach {} ({e})", self.url));
        let response = http::send(request).map_err(|e| unreachable(&e))?;
        if !response.ok() {
            let status = response.status;
            let detail = response.text().unwrap_or_default();
            let detail = clip(detail.trim(), 500);
            let detail = if detail.is_empty() { String::new() } else { format!(": {detail}") };
            return failed(format!("the server answered HTTP {status}{detail}"));
        }
        if let Some(id) = response.headers.get("Mcp-Session-Id").filter(|id| !id.is_empty()) {
            self.session = Some(id.into());
        }
        let kind = response.headers.get("Content-Type").unwrap_or_default();
        if kind.split(';').next().unwrap_or_default().trim() != "text/event-stream" {
            let body = response.text().map_err(|e| unreachable(&e))?;
            self.inbox.extend(messages(&body));
            return Ok(());
        }
        let wanted = if message["method"].is_null() { &Value::Null } else { &message["id"] };
        for event in iter_sse(response.body) {
            let (_, data) = event.map_err(|e| unreachable(&e))?;
            let new = messages(&data);
            // the reply is complete, though the stream may stay open
            let done = !wanted.is_null() && new.iter().any(|m| m["id"] == *wanted && is_reply(m));
            self.inbox.extend(new);
            if done {
                break;
            }
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Value> {
        let next = self.inbox.pop_front();
        next.map_or_else(|| failed("the server's answer did not hold the reply that was asked for"), Ok)
    }
}

fn is_reply(message: &Value) -> bool {
    message.get("method").is_none() && (message.get("result").is_some() || message.get("error").is_some())
}

/// One message, or a list of them.
fn messages(text: &str) -> Vec<Value> {
    let all = match loads(text) {
        Ok(Value::Array(all)) => all,
        Ok(one) => vec![one],
        Err(_) => Vec::new(),
    };
    all.into_iter().filter(Value::is_object).collect()
}

enum Transport {
    Process(Box<Process>),
    Http(Remote),
}

// ---- client ------------------------------------------------------------------------------------------------------- //
/// What can be asked of a server.
pub trait Tools {
    fn tools(&mut self) -> Result<Vec<Value>>;
    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value>;
}

/// A connection of our own to a server.
pub struct Client {
    transport: Transport,
    limit: Duration,
    sent: u64,
}

impl Client {
    pub fn connect(spec: &Value, limit: Duration) -> Result<Client> {
        Client::connect_with(spec, limit, &Abort::default())
    }

    /// `abort` cuts the connection, or kills the server with everything it started, at any time.
    pub fn connect_with(spec: &Value, limit: Duration, abort: &Abort) -> Result<Client> {
        let mut client = Client::unmet(spec, limit, abort)?;
        let hello = client.request(
            "initialize",
            json!({"protocolVersion": PROTOCOL, "capabilities": {},
                "clientInfo": {"name": COMMAND, "version": VERSION}}),
        )?;
        if let Transport::Http(remote) = &mut client.transport {
            remote.version = Some(hello["protocolVersion"].as_str().unwrap_or(PROTOCOL).into());
        }
        client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(client)
    }

    fn unmet(spec: &Value, limit: Duration, abort: &Abort) -> Result<Client> {
        let transport = match truthy(&spec["url"]) {
            true => Transport::Http(Remote::new(spec, limit, abort.clone())),
            false => {
                let process = Process::start(spec)?;
                let killer = process.tree.killer();
                abort.on_abort(move || killer.kill());
                Transport::Process(Box::new(process))
            }
        };
        Ok(Client { transport, limit, sent: 0 })
    }

    /// How long the next answers may take.
    pub fn wait_at_most(&mut self, limit: Duration) {
        self.limit = limit;
        if let Transport::Http(remote) = &mut self.transport {
            remote.limit = limit;
        }
    }

    /// The server's process has ended.
    fn ended(&mut self) -> bool {
        match &mut self.transport {
            Transport::Process(process) => !matches!(process.tree.try_wait(), Ok(None)),
            Transport::Http(_) => false,
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        match &mut self.transport {
            Transport::Process(process) => process.send(message),
            Transport::Http(remote) => remote.send(message),
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sent += 1;
        let wanted = self.sent;
        let mut message = json!({"jsonrpc": "2.0", "id": wanted, "method": method});
        if truthy(&params) {
            message["params"] = params;
        }
        self.send(&message)?;
        loop {
            let message = match &mut self.transport {
                Transport::Process(process) => process.receive(self.limit)?,
                Transport::Http(remote) => remote.receive()?,
            };
            if let Some(method) = message.get("method") {
                // the server's own request or notification, not our answer
                if let Some(id) = message.get("id") {
                    let mut reply = json!({"jsonrpc": "2.0", "id": id});
                    match method == "ping" {
                        true => reply["result"] = json!({}),
                        false => reply["error"] = json!({"code": -32601, "message": "not supported by this client"}),
                    }
                    self.send(&reply)?;
                }
                continue;
            }
            if message["id"] != wanted {
                continue;
            }
            let error = &message["error"];
            if truthy(error) {
                return failed(py_str(error.get("message").unwrap_or(error)));
            }
            return Ok(if message["result"].is_object() { message["result"].clone() } else { json!({}) });
        }
    }
}

impl Tools for Client {
    fn tools(&mut self) -> Result<Vec<Value>> {
        all_pages(|params| self.request("tools/list", params))
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        self.request("tools/call", json!({"name": tool, "arguments": arguments}))
    }
}

/// The tools of every page of a list. One that never ends must not look complete.
fn all_pages(mut page: impl FnMut(Value) -> Result<Value>) -> Result<Vec<Value>> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut params = Value::Null;
    for _ in 0..MOST_PAGES {
        let got = page(std::mem::take(&mut params))?;
        found.extend(got["tools"].as_array().into_iter().flatten().filter(|tool| truthy(&tool["name"])).cloned());
        let next = &got["nextCursor"];
        if !truthy(next) {
            return Ok(found);
        }
        let Some(cursor) = next.as_str().filter(|cursor| seen.insert(cursor.to_string())) else {
            return failed("the server returned an invalid or repeated tools/list cursor");
        };
        params = json!({ "cursor": cursor });
    }
    failed(format!("the server's tool list exceeded {MOST_PAGES} pages; the list is incomplete"))
}

// ---- a server that is kept running ---------------------------------------------------------------------------------- //
/// Where a kept server says how it is reached: a port of this machine, and a secret that only this account can read.
/// Another file when its command, arguments or environment change.
fn kept_path(home: &Home, name: &str, spec: &Value) -> PathBuf {
    let what = json!([argv(spec), spec["cwd"], expanded(spec, "env")]);
    let plain = |c: char| if c.is_ascii_alphanumeric() || "_.-".contains(c) { c } else { '_' };
    let short: String = name.chars().take(20).map(plain).collect();
    home.0.join("mcp").join(format!("{short}-{}.json", &sha(dumps(&what).as_bytes())[..12]))
}

/// Ask a kept server for something: one line of JSON each way.
pub(crate) fn ask_kept(path: &Path, mut question: Value, limit: Duration) -> Result<Value> {
    let gone = |e: &dyn fmt::Display| McpError(format!("the kept server does not answer ({e})"));
    let at = read_json(path).map_err(|e| gone(&e))?.unwrap_or_default();
    let port = at["port"].as_u64().and_then(|port| u16::try_from(port).ok()).ok_or_else(|| gone(&"no address"))?;
    question["secret"] = at["secret"].clone();
    let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), limit).map_err(|e| gone(&e))?;
    let _ = stream.set_read_timeout(Some(limit));
    let mut line = dumps(&question) + "\n";
    stream.write_all(line.as_bytes()).map_err(|e| gone(&e))?;
    line.clear();
    BufReader::new(stream).read_line(&mut line).map_err(|e| gone(&e))?;
    if line.trim().is_empty() {
        return failed("the kept server closed without answering");
    }
    let answer = loads(&line).map_err(|e| gone(&e))?;
    if truthy(&answer["error"]) {
        return failed(py_str(&answer["error"]));
    }
    Ok(answer)
}

/// Keep one server alive for later calls until nobody has asked for `idle`: what `rusthand mcp _daemon` does.
pub fn keep_running(home: &Home, name: &str, spec: &Value, idle: Duration) -> Result<()> {
    let wrong = |e: std::io::Error| McpError(e.to_string());
    let path = kept_path(home, name, spec);
    let mut client = Client::connect(spec, TIMEOUT)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(wrong)?;
    listener.set_nonblocking(true).map_err(wrong)?;
    let secret = uuid4_hex();
    let port = listener.local_addr().map_err(wrong)?.port();
    let at = json!({"port": port, "secret": secret, "pid": std::process::id()});
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(wrong)?;
        brand::make_private(folder);
    }
    write_json(&path, &at).map_err(wrong)?;
    let mut last = Instant::now();
    let mut stop = false;
    while !stop && last.elapsed() < idle {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        // whoever connects and says nothing must not hold up the others for long
        let _ = stream.set_nonblocking(false).and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(5))));
        let mut line = String::new();
        if BufReader::new(&stream).take(64_000_000).read_line(&mut line).is_err() {
            continue;
        }
        let question = loads(&line).unwrap_or_default();
        if question["secret"] != secret.as_str() {
            continue;
        }
        let answer = match question["op"].as_str().unwrap_or_default() {
            "ping" => Ok(json!({"ok": true})),
            "tools" => client.tools().map(|tools| json!({ "tools": tools })),
            "call" => {
                let tool = question["tool"].as_str().unwrap_or_default();
                client.call(tool, &question["arguments"]).map(|result| json!({ "result": result }))
            }
            "stop" => {
                stop = true;
                Ok(json!({"ok": true}))
            }
            op => failed(format!("unknown op '{op}'")),
        };
        let answer = answer.unwrap_or_else(|e| json!({"error": e.0}));
        stop |= client.ended(); // the next call starts it again
        let _ = (&stream).write_all((dumps(&answer) + "\n").as_bytes());
        last = Instant::now();
    }
    let own = read_json(&path).ok().flatten().is_some_and(|at| at["secret"] == secret.as_str());
    if own {
        let _ = std::fs::remove_file(&path);
    }
    Ok(())
}

/// A server that is kept running, started when it is first asked.
struct Kept {
    path: PathBuf,
    limit: Duration,
}

impl Kept {
    fn reach(home: &Home, name: &str, spec: &Value, limit: Duration) -> Result<Kept> {
        const QUICK: Duration = Duration::from_secs(2);
        let kept = Kept { path: kept_path(home, name, spec), limit };
        let answers = || ask_kept(&kept.path, json!({"op": "ping"}), QUICK);
        if answers().is_ok() {
            return Ok(kept);
        }
        let wrong = |e: std::io::Error| McpError(format!("the server could not be kept running ({e})"));
        // two calls at once must not start two
        let _one = FileLock::wait(&kept.path.with_extension("lock")).map_err(wrong)?;
        if answers().is_ok() {
            return Ok(kept);
        }
        let mut command = Command::new(std::env::current_exe().map_err(wrong)?);
        command.args(["mcp", "_daemon", name]).env(brand::HOME_ENV, &home.0);
        spawn_detached(command).map_err(wrong)?;
        let until = Instant::now() + Duration::from_secs(15).min(limit);
        while Instant::now() < until {
            if answers().is_ok() {
                return Ok(kept);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        failed("the kept server did not start in time")
    }
}

impl Tools for Kept {
    fn tools(&mut self) -> Result<Vec<Value>> {
        let mut answer = ask_kept(&self.path, json!({"op": "tools"}), self.limit)?;
        Ok(match answer["tools"].take() {
            Value::Array(tools) => tools,
            _ => Vec::new(),
        })
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value> {
        let question = json!({"op": "call", "tool": tool, "arguments": arguments});
        Ok(ask_kept(&self.path, question, self.limit)?["result"].take())
    }
}

/// Stop a server that is kept running, if it is.
pub fn stop_kept(home: &Home, name: &str, spec: &Value) {
    let _ = ask_kept(&kept_path(home, name, spec), json!({"op": "stop"}), Duration::from_secs(2));
}

pub fn open(home: &Home, name: &str, spec: &Value, limit: Duration) -> Result<Box<dyn Tools>> {
    if truthy(&spec["_acp"]) {
        return Ok(Box::new(Relayed::new(name, spec, limit)));
    }
    Ok(match truthy(&spec["persistent"]) && !truthy(&spec["url"]) {
        true => Box::new(Kept::reach(home, name, spec, limit)?),
        false => Box::new(Client::connect(spec, limit)?),
    })
}

// ---- what the model reads --------------------------------------------------------------------------------------------- //
/// A tool's result as text: its text parts, and for anything else (an image, a resource) where it was saved, or what
/// it is. `folder`: where to save; a new temporary one when there is none.
pub fn result_text(result: &Value, folder: Option<&Path>) -> String {
    let mut out: Vec<String> = Vec::new();
    for part in result["content"].as_array().into_iter().flatten().filter(|part| part.is_object()) {
        let kind = part["type"].as_str().unwrap_or_default();
        out.push(match kind {
            "text" => part.get("text").map(py_str).unwrap_or_default(),
            "image" | "audio" if truthy(&part["data"]) => {
                let mime = part["mimeType"].as_str().filter(|m| !m.is_empty()).unwrap_or("application/octet-stream");
                match save(kind, mime, out.len() + 1, &part["data"], folder) {
                    Ok(path) => format!("[{kind} ({mime}) saved to {}]", path.display()),
                    Err(e) => format!("[{kind} ({mime}) could not be saved: {e}]"),
                }
            }
            "resource" if part["resource"].is_object() => {
                let resource = &part["resource"];
                match &resource["text"] {
                    Value::Null => format!("[resource {}]", py_str(&resource["uri"])),
                    text => py_str(text),
                }
            }
            "resource_link" => format!("[resource {}]", py_str(&part["uri"])),
            _ => dumps_unicode(part),
        });
    }
    if out.is_empty() && !result["structuredContent"].is_null() {
        out.push(indented(&result["structuredContent"]));
    }
    out.join("\n")
}

fn save(kind: &str, mime: &str, n: usize, data: &Value, folder: Option<&Path>) -> std::io::Result<PathBuf> {
    // the server names the type: only a plain one becomes a file's ending
    let named = mime.split_once('/').map_or(mime, |(_, sub)| sub);
    let named = named.split(['+', ';']).next().unwrap_or_default().trim().to_lowercase();
    let plain = (1..=10).contains(&named.len()) && named.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let ending = if plain { named.as_str() } else { "bin" };
    let bytes = base64::engine::general_purpose::STANDARD.decode(data.as_str().unwrap_or_default());
    let bytes = bytes.map_err(std::io::Error::other)?;
    let folder = match folder {
        Some(folder) => folder.to_path_buf(),
        None => {
            let new = std::env::temp_dir().join(format!("{COMMAND}-mcp-{}", uuid4_hex()));
            std::fs::create_dir(&new)?;
            brand::make_private(&new);
            new
        }
    };
    let path = folder.join(format!("{kind}-{n}.{ending}"));
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// As `json.dumps(value, ensure_ascii=False, indent=1)` writes it.
pub fn indented(value: &Value) -> String {
    dumps_with(value, Style { ensure_ascii: false, indent: Some(1), ..Style::default() })
}

/// What a session's first message says about the servers: their names, and how bash reaches them.
pub fn note(names: &[String], command: &str) -> String {
    let names: String = names.iter().map(|name| format!("- {name}\n")).collect();
    format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a \
         server's tools, `{command} tools <server> <tool>` shows one with its input schema, and `{command} call \
         <server> <tool> '<JSON arguments>'` calls it.\n{names}</mcp_servers>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_that_repeats_or_never_ends_is_not_taken_for_whole() {
        let same = |_| Ok(json!({"tools": [{"name": "echo"}], "nextCursor": "same"}));
        assert!(all_pages(same).unwrap_err().0.contains("cursor"));
        let count = |last: usize| {
            let mut n = 0;
            move |_: Value| {
                n += 1;
                let next = if n == last { Value::Null } else { json!(n.to_string()) };
                Ok(json!({"tools": [{"name": format!("tool-{n}")}, {"name": ""}], "nextCursor": next}))
            }
        };
        assert!(all_pages(count(51)).unwrap_err().0.contains("50 pages"));
        assert_eq!(all_pages(count(50)).unwrap().len(), 50);
    }

    #[test]
    fn a_tools_image_is_saved_and_its_path_is_what_the_model_gets() {
        let dir = tempfile::tempdir().unwrap();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let image = |mime: &str| json!({"type": "image", "data": png, "mimeType": mime});
        let content = json!({"content": [{"type": "text", "text": "a chart"}, image("image/png"),
            image("image/../../evil;x=1"), {"type": "resource", "resource": {"uri": "file:///x"}}, {"type": "new"}]});
        let text = result_text(&content, Some(dir.path()));
        let (first, second) = (dir.path().join("image-2.png"), dir.path().join("image-3.bin"));
        let expected = format!(
            "a chart\n[image (image/png) saved to {}]\n[image (image/../../evil;x=1) saved to {}]\n[resource file:///x]\n\
             {{\"type\": \"new\"}}",
            first.display(),
            second.display()
        );
        assert_eq!(text, expected);
        assert!(std::fs::read(first).unwrap().starts_with(b"\x89PNG"));
        assert_eq!(result_text(&json!({"content": [], "structuredContent": {"n": 1}}), None), "{\n \"n\": 1\n}");
    }

    #[test]
    fn servers_without_an_address_or_a_command_are_passed_over() {
        let settings = json!({"mcp_servers": {"b": {"command": "x", "args": ["-y", 1]}, "a": {"url": "http://y"},
            "broken": {}, "worse": 3}});
        let found = servers(settings.as_object().unwrap());
        assert_eq!(found.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!((describe(&found["b"]), describe(&found["a"])), ("x -y 1".into(), "http://y".into()));
        let spec = json!({"env": {"A": "${CARGO_PKG_NAME}-${NOT_SET_ANYWHERE}$X"}});
        assert_eq!(expanded(&spec, "env"), [("A".to_string(), "rusthand-$X".to_string())]);
        let literal = json!({"_literal": true, "env": {"A": "${CARGO_PKG_NAME}"}});
        assert_eq!(expanded(&literal, "env")[0].1, "${CARGO_PKG_NAME}");
    }

    #[test]
    fn a_kept_server_has_another_place_when_it_is_set_up_differently() {
        let home = Home("/h".into());
        let path = |name: &str, spec: Value| kept_path(&home, name, &spec);
        let one = path("a server/名", json!({"command": "x"}));
        assert!(one.file_name().unwrap().to_str().unwrap().starts_with("a_server__-"));
        assert_ne!(one, path("a server/名", json!({"command": "x", "args": ["y"]})));
        assert_ne!(one, path("a server/名", json!({"command": "x", "env": {"A": "b"}})));
    }
}
