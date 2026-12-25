//! ACP v1 (Agent Client Protocol): an editor drives sessions with JSON-RPC, one message per line over standard input
//! and output. The agent's tools and its loop are the same as anywhere else.

use crate::acp_mcp::{self, Broker};
use crate::commands::Outcome;
use crate::context::{own_command, resolve};
use crate::control::{history, ControlError, Controller, Mode, IMAGES_MAX, OUTPUT_MAX};
use crate::mcp;
use crate::session::New;
use crate::settings::{Config, Home};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rusthand_runtime::brand::{COMMAND, VERSION};
use rusthand_runtime::images::{image_mime, image_part};
use rusthand_runtime::pyjson::{dumps_unicode, loads_bytes};
use rusthand_runtime::util::{clip, py_str, read_json, truthy, uuid4_hex};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

const MAX_BYTES: usize = 16 * 1024 * 1024;
const MOST_SESSIONS: usize = 64;

const PARSE: i64 = -32700;
const INVALID: i64 = -32600;
const NO_METHOD: i64 = -32601;
const PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;
/// The session is busy, or there is nothing to sign its requests with.
const UNAVAILABLE: i64 = -32000;
const TOO_MANY: i64 = -32001;

#[derive(Debug, PartialEq)]
struct RpcError(i64, String);

type Result<T> = std::result::Result<T, RpcError>;

fn refuse<T>(code: i64, why: impl Into<String>) -> Result<T> {
    Err(RpcError(code, why.into()))
}

impl From<RpcError> for Value {
    fn from(RpcError(code, message): RpcError) -> Value {
        json!({"error": {"code": code, "message": message}})
    }
}

impl From<ControlError> for RpcError {
    fn from(_: ControlError) -> RpcError {
        RpcError(UNAVAILABLE, "Session is busy or unavailable.".into())
    }
}

/// What a provider, a file or a client's MCP server says may hold a secret: diagnostics must not repeat it.
fn unsaid(_: impl std::fmt::Display) -> RpcError {
    RpcError(INTERNAL, "RustHand could not complete the request.".into())
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn string<'a>(object: &'a Value, key: &str) -> Result<&'a str> {
    match object[key].as_str() {
        Some(text) if !text.is_empty() && !text.contains('\0') => Ok(text),
        _ => refuse(PARAMS, format!("{key} must be a nonempty string.")),
    }
}

/// A prompt's text and images.
fn content(blocks: &Value) -> Result<(String, Vec<Vec<u8>>)> {
    let Some(blocks) = blocks.as_array().filter(|blocks| !blocks.is_empty()) else {
        return refuse(PARAMS, "prompt must be a nonempty list of content blocks.");
    };
    let (mut texts, mut images) = (Vec::new(), Vec::new());
    for block in blocks {
        if !block.is_object() {
            return refuse(PARAMS, "Content blocks must be objects.");
        }
        let kind = block["type"].as_str().unwrap_or_default();
        match kind {
            "text" => match block["text"].as_str() {
                Some(text) => texts.push(text.to_string()),
                None => return refuse(PARAMS, "Text content must be a string."),
            },
            "resource_link" => texts.push(format!("{}: {}", string(block, "name")?, string(block, "uri")?)),
            "image" => images.push(image(&block["mimeType"], decoded(block, "data")?)?),
            "resource" => {
                let resource = &block["resource"];
                if !resource.is_object() {
                    return refuse(PARAMS, "resource must be an object.");
                }
                let label = string(resource, "uri")?;
                if let Some(text) = resource["text"].as_str() {
                    texts.push(format!("{label}:\n{text}"));
                    continue;
                }
                let data = decoded(resource, "blob")?;
                if resource["mimeType"].as_str().is_some_and(|mime| mime.starts_with("image/")) {
                    images.push(image(&resource["mimeType"], data)?);
                    continue;
                }
                match String::from_utf8(data) {
                    Ok(text) => texts.push(format!("{label}:\n{text}")),
                    Err(_) => return refuse(PARAMS, "Binary resources other than images are not supported."),
                }
            }
            _ => return refuse(PARAMS, "Unsupported prompt content type."),
        }
    }
    let text = texts.join("\n\n");
    if images.len() > IMAGES_MAX || (text.trim().is_empty() && images.is_empty()) {
        return refuse(PARAMS, format!("The prompt is empty or contains too many images (maximum {IMAGES_MAX})."));
    }
    Ok((text, images))
}

fn decoded(from: &Value, key: &str) -> Result<Vec<u8>> {
    STANDARD.decode(string(from, key)?).or_else(|_| refuse(PARAMS, "Invalid base64 content."))
}

fn image(mime: &Value, data: Vec<u8>) -> Result<Vec<u8>> {
    let Some(mime) = mime.as_str().filter(|mime| mime.starts_with("image/")) else {
        return refuse(PARAMS, "Image content requires a supported image MIME type.");
    };
    match image_part(&data).is_some() && image_mime(&data) == Some(mime) {
        true => Ok(data),
        false => refuse(PARAMS, "Unsupported image format or mismatched MIME type."),
    }
}

/// Where messages to the client go.
type Send = Arc<dyn Fn(&Value) + std::marker::Send + Sync>;

/// The requests that are not answered yet, by the JSON of their IDs.
struct Answers {
    send: Send,
    pending: Mutex<HashSet<String>>,
}

impl Answers {
    /// `reply` holds the result or the error.
    fn finish(&self, id: &Value, reply: Value) {
        let mut message = json!({"jsonrpc": "2.0", "id": id});
        if let (Some(message), Value::Object(reply)) = (message.as_object_mut(), reply) {
            message.extend(reply);
        }
        // the ID is free before the client can read the answer
        locked(&self.pending).remove(&id.to_string());
        (self.send)(&message);
    }
}

/// Where the prompt that runs stands.
#[derive(Default)]
struct Turn {
    /// The request being worked on.
    request: Option<Value>,
    cancelled: bool,
    status: String,
    /// The turn ended before the prompt was recorded.
    not_sent: bool,
    /// The running tool's ID, and what it printed.
    tool: Option<String>,
    output: String,
}

impl Turn {
    /// How the prompt is answered.
    fn reply(&self) -> Value {
        let stopped = |reason: &str| json!({"result": {"stopReason": reason}});
        match self.status.as_str() {
            // the client may send it again: nothing was recorded
            _ if self.not_sent => {
                RpcError(UNAVAILABLE, "Session is running in another RustHand process; the prompt was not sent.".into())
                    .into()
            }
            _ if self.cancelled => stopped("cancelled"),
            "interrupted" => stopped("cancelled"),
            "replied" | "done" => stopped("end_turn"),
            "stopped_refusal" => stopped("refusal"),
            "stopped_max_turns" => stopped("max_turn_requests"),
            "context_full" => stopped("max_tokens"),
            _ => RpcError(INTERNAL, "The RustHand turn failed or reached a usage limit.".into()).into(),
        }
    }
}

struct Conversation {
    ctl: Arc<Controller>,
    /// The client's MCP servers; none once it is closed.
    broker: Mutex<Option<Broker>>,
    answers: Arc<Answers>,
    turn: Mutex<Turn>,
    /// Held while a turn is cancelled: its answer waits, so that the client's next prompt is not cut by the rest of the
    /// cancellation.
    cancelling: Mutex<()>,
    /// No prompt runs, and the last one is answered.
    rests: (Mutex<bool>, Condvar),
}

impl Conversation {
    fn new(ctl: Arc<Controller>, broker: Broker, answers: Arc<Answers>) -> Arc<Conversation> {
        let conversation = Arc::new(Conversation {
            ctl,
            broker: Mutex::new(Some(broker)),
            answers,
            turn: Mutex::default(),
            cancelling: Mutex::default(),
            rests: (Mutex::new(true), Condvar::new()),
        });
        let own: Weak<Conversation> = Arc::downgrade(&conversation);
        conversation.ctl.listen(Arc::new(move |event| {
            if let Some(own) = own.upgrade() {
                own.event(event);
            }
        }));
        conversation
    }

    fn update(&self, kind: &str, fields: Value) {
        let mut update = json!({ "sessionUpdate": kind });
        if let (Some(update), Value::Object(fields)) = (update.as_object_mut(), fields) {
            update.extend(fields);
        }
        let params = json!({"sessionId": self.ctl.id(), "update": update});
        (self.answers.send)(&json!({"jsonrpc": "2.0", "method": "session/update", "params": params}));
    }

    fn text(&self, kind: &str, text: &Value) {
        if let Some(text) = text.as_str().filter(|text| !text.is_empty()) {
            self.update(kind, json!({"content": {"type": "text", "text": text}}));
        }
    }

    fn start_tool(&self, turn: &mut Turn, event: &Value) {
        let id = uuid4_hex();
        let name = event["name"].as_str().unwrap_or("tool");
        let args = if event["args"].is_object() { event["args"].clone() } else { json!({}) };
        let title = Some(&args["description"]).filter(|d| truthy(d)).map_or_else(|| name.to_string(), py_str);
        let kind = if name == "bash" { "execute" } else { "other" };
        self.update(
            "tool_call",
            json!({"toolCallId": id, "title": title, "kind": kind, "status": "in_progress", "rawInput": args}),
        );
        (turn.tool, turn.output) = (Some(id), String::new());
    }

    fn tool_update(&self, turn: &Turn, text: &str, status: &str) {
        if let Some(id) = &turn.tool {
            let content = json!([{"type": "content", "content": {"type": "text", "text": text}}]);
            self.update("tool_call_update", json!({"toolCallId": id, "status": status, "content": content}));
        }
    }

    fn end_tool(&self, turn: &mut Turn, event: &Value) {
        let status = if truthy(&event["ok"]) { "completed" } else { "failed" };
        self.tool_update(turn, event["output"].as_str().unwrap_or_default(), status);
        turn.tool = None;
    }

    fn event(&self, event: &Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "idle" {
            return self.answer();
        }
        let mut turn = locked(&self.turn);
        if turn.request.is_none() {
            return;
        }
        match kind {
            "text" => self.text("agent_message_chunk", &event["delta"]),
            "reasoning" => self.text("agent_thought_chunk", &event["delta"]),
            // What was sent cannot be taken back: a line parts it from what comes again.
            "retry" | "transport_fallback" => {
                let notice = "\n\n[Retrying the model request; partial output may repeat.]\n\n";
                self.text("agent_message_chunk", &notice.into());
            }
            "tool_start" => self.start_tool(&mut turn, event),
            "tool_output" if turn.tool.is_some() => {
                turn.output += event["delta"].as_str().unwrap_or_default();
                turn.output = clip(&turn.output, OUTPUT_MAX).into();
                self.tool_update(&turn, &turn.output, "in_progress");
            }
            "tool_end" => self.end_tool(&mut turn, event),
            "turn_end" => {
                turn.status = py_str(&event["status"]);
                turn.not_sent = truthy(&event["not_sent"]);
                if !matches!(turn.status.as_str(), "replied" | "interrupted" | "error") {
                    self.text("agent_message_chunk", &event["summary"]);
                }
            }
            _ => {}
        }
    }

    /// The turn is over.
    fn answer(&self) {
        let (request, reply) = {
            let _cancelled = locked(&self.cancelling);
            let mut turn = locked(&self.turn);
            let Some(request) = turn.request.take() else { return };
            self.tool_update(&turn, &turn.output, "failed");
            turn.tool = None;
            (request, turn.reply())
        };
        self.answers.finish(&request, reply);
        *locked(&self.rests.0) = true;
        self.rests.1.notify_all();
    }

    fn prompt(&self, id: &Value, blocks: &Value) -> Result<()> {
        let (text, images) = content(blocks)?;
        {
            let mut turn = locked(&self.turn);
            if turn.request.is_some() {
                return refuse(UNAVAILABLE, "A prompt is already running in this session.");
            }
            if self.ctl.credentials_problem().is_some() {
                return refuse(
                    UNAVAILABLE,
                    format!("Authentication required. Run `{COMMAND} login` in a terminal first."),
                );
            }
            *turn = Turn { request: Some(id.clone()), status: "error".into(), ..Turn::default() };
            *locked(&self.rests.0) = false;
        }
        let images = images.into_iter().map(|data| ("image".into(), data)).collect();
        self.ctl.send(&text, images, Mode::Steer).inspect_err(|_| {
            locked(&self.turn).request = None;
            *locked(&self.rests.0) = true;
        })?;
        Ok(())
    }

    fn working(&self) -> bool {
        locked(&self.turn).request.is_some()
    }

    fn cancel(&self) {
        let _cancelling = locked(&self.cancelling);
        {
            let mut turn = locked(&self.turn);
            if turn.request.is_none() {
                return;
            }
            turn.cancelled = true;
        }
        self.ctl.interrupt();
        if let Some(broker) = &*locked(&self.broker) {
            broker.cancel();
        }
    }

    /// Tell the client what has happened in the session so far.
    fn replay(&self) {
        let mut turn = Turn::default();
        for event in history(&self.ctl.dir) {
            match event["type"].as_str().unwrap_or_default() {
                "user" => {
                    self.text("user_message_chunk", &event["text"]);
                    let names = event["pictures"].as_array().into_iter().flatten().filter_map(Value::as_str);
                    for data in names.filter_map(|name| self.ctl.picture(name)) {
                        let Some(mime) = image_mime(&data) else { continue };
                        let content = json!({"type": "image", "mimeType": mime, "data": STANDARD.encode(data)});
                        self.update("user_message_chunk", json!({ "content": content }));
                    }
                }
                "assistant" => self.text("agent_message_chunk", &event["text"]),
                "thought" => self.text("agent_thought_chunk", &event["text"]),
                "tool" => {
                    self.start_tool(&mut turn, &event);
                    self.end_tool(&mut turn, &event);
                }
                _ => {}
            }
        }
    }

    fn close(&self) {
        self.cancel();
        let rests = locked(&self.rests.0);
        let waited = self.rests.1.wait_timeout_while(rests, Duration::from_secs(10), |rests| !*rests);
        drop(waited);
        *locked(&self.broker) = None;
        self.ctl.close();
    }
}

struct Server {
    home: Home,
    overrides: Config,
    initialized: bool,
    sessions: HashMap<String, Arc<Conversation>>,
    answers: Arc<Answers>,
}

impl Server {
    fn new(home: &Home, overrides: Config, send: Send) -> Server {
        let answers = Arc::new(Answers { send, pending: Mutex::default() });
        Server { home: home.clone(), overrides, initialized: false, sessions: HashMap::new(), answers }
    }

    fn receive(&mut self, raw: &[u8]) {
        let nobody = |code: i64, why: &str| {
            let mut message = json!({"jsonrpc": "2.0", "id": null});
            message["error"] = json!({"code": code, "message": why});
            (self.answers.send)(&message);
        };
        let Ok(message) = loads_bytes(raw) else { return nobody(PARSE, "Parse error") };
        let id = message.get("id");
        let plain = id.is_none_or(|id| id.is_null() || id.is_string() || id.is_i64() || id.is_u64());
        let (true, true, Some(method)) = (message["jsonrpc"] == "2.0", plain, message["method"].as_str()) else {
            return nobody(INVALID, "Invalid request");
        };
        let none = json!({});
        let params = message.get("params").unwrap_or(&none);
        let Some(id) = id else {
            if method == "session/cancel" {
                let _ = self.dispatch(method, params, &Value::Null); // a notification has no answer
            }
            return;
        };
        if !locked(&self.answers.pending).insert(id.to_string()) {
            // not a second answer with the ID of the request that still runs
            return nobody(INVALID, "Duplicate outstanding request id");
        }
        match self.dispatch(method, params, id) {
            Ok(None) => {} // it is answered when its turn ends
            Ok(Some(result)) => self.answers.finish(id, json!({ "result": result })),
            Err(e) => self.answers.finish(id, e.into()),
        }
    }

    fn dispatch(&mut self, method: &str, params: &Value, id: &Value) -> Result<Option<Value>> {
        if !params.is_object() {
            return refuse(PARAMS, "params must be an object.");
        }
        if method == "initialize" {
            return self.initialize(params).map(Some);
        }
        if !self.initialized {
            return refuse(INVALID, "Initialize the connection first.");
        }
        match method {
            "session/new" => self.open(params, false).map(Some),
            "session/load" => self.open(params, true).map(Some),
            "session/prompt" => self.known(params)?.prompt(id, &params["prompt"]).map(|()| None),
            "session/cancel" => {
                self.known(params)?.cancel();
                Ok(Some(json!({})))
            }
            _ => refuse(NO_METHOD, "Method not found"),
        }
    }

    fn known(&self, params: &Value) -> Result<&Arc<Conversation>> {
        let id = string(params, "sessionId")?;
        let unknown = || RpcError(PARAMS, "Unknown sessionId; create or load the session first.".into());
        self.sessions.get(id).ok_or_else(unknown)
    }

    fn initialize(&mut self, params: &Value) -> Result<Value> {
        if self.initialized {
            return refuse(INVALID, "Already initialized.");
        }
        if params["protocolVersion"].as_u64().is_none_or(|version| version < 1) {
            return refuse(PARAMS, "protocolVersion must be a positive integer.");
        }
        if params.get("clientCapabilities").is_some_and(|able| !able.is_object()) {
            return refuse(PARAMS, "clientCapabilities must be an object.");
        }
        self.initialized = true;
        Ok(json!({"protocolVersion": 1, "agentInfo": {"name": COMMAND, "version": VERSION},
            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true, "embeddedContext": true},
                "mcpCapabilities": {"http": true, "sse": false}}, "authMethods": []}))
    }

    fn open(&mut self, params: &Value, load: bool) -> Result<Value> {
        let again = load && params["sessionId"].as_str().is_some_and(|id| self.sessions.contains_key(id));
        if self.sessions.len() >= MOST_SESSIONS && !again {
            return refuse(TOO_MANY, "Too many open sessions; start another ACP connection.");
        }
        let cwd = PathBuf::from(string(params, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return refuse(PARAMS, "cwd must be an existing absolute directory.");
        }
        let cwd = resolve(&cwd);
        let wrong = |_: String| RpcError(PARAMS, "Invalid session or MCP configuration.".into());
        let specs = acp_mcp::validate(&params["mcpServers"], &cwd, &self.home).map_err(wrong)?;
        let dir = match load {
            true => self.saved(string(params, "sessionId")?, &cwd)?,
            false => {
                let new =
                    New { cwd: Some(&cwd), interactive: true, overrides: self.overrides.clone(), ..New::default() };
                self.home.create(new).map_err(unsaid)?
            }
        };
        let broker = Broker::open(&dir, specs).map_err(|why| RpcError::from(ControlError(why)))?;
        let known = acp_mcp::servers(&self.home.load_settings(), &dir).map_err(unsaid)?;
        let known = known.into_iter().filter(|(_, spec)| !truthy(&spec["_acp_removed"]));
        let names: Vec<String> = known.map(|(name, _)| name).collect();
        let ctl = Controller::open(&self.home, &dir, &cwd, Some(names.clone())).map_err(unsaid)?;
        if ctl.locked_elsewhere() {
            return refuse(UNAVAILABLE, "Session is running in another RustHand process.");
        }
        if load && !ctl.fresh() {
            let list = match names.is_empty() {
                true => "No MCP servers.".into(),
                false => mcp::note(&names, &format!("{} mcp", own_command())),
            };
            ctl.say_first(format!(
                "<context>\nMCP connections have been refreshed for this session. The current server list replaces the \
                 earlier list.\n{list}\n</context>"
            ));
        }
        let id = ctl.id();
        let conversation = Conversation::new(ctl, broker, self.answers.clone());
        if load {
            conversation.replay();
        }
        self.sessions.insert(id.clone(), conversation);
        Ok(if load { json!({}) } else { json!({ "sessionId": id }) })
    }

    /// The folder of a session that is to be loaded; one that is open here is closed first.
    fn saved(&mut self, id: &str, cwd: &Path) -> Result<PathBuf> {
        let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
        if !id.starts_with(|c: char| c.is_ascii_alphanumeric()) || !id.chars().all(plain) {
            return refuse(PARAMS, "Invalid sessionId.");
        }
        let dir = self.home.sessions_dir().join(id);
        if dir.is_symlink() || !dir.join("config.json").is_file() {
            return refuse(PARAMS, "Session not found.");
        }
        let config = read_json(&dir.join("config.json")).map_err(unsaid)?.unwrap_or_default();
        if resolve(Path::new(config["workdir"].as_str().unwrap_or_default())) != cwd {
            return refuse(PARAMS, "cwd does not match the saved session directory.");
        }
        if let Some(open) = self.sessions.get(id) {
            if open.working() {
                return refuse(UNAVAILABLE, "Cannot load a session while a prompt is running.");
            }
            open.close();
            self.sessions.remove(id);
        }
        Ok(dir)
    }

    fn close(&mut self) {
        self.sessions.values().for_each(|conversation| conversation.cancel());
        self.sessions.drain().for_each(|(_, conversation)| conversation.close());
    }
}

/// The way to the client. What waits to be written is bounded, however slowly the client reads; one that stops reading
/// holds up a sender (and with it a cancellation) for a while only, and then counts as gone.
struct Wire {
    queue: SyncSender<Vec<u8>>,
    /// Since when the client has left the same piece unread.
    since: Mutex<Option<Instant>>,
    gone: AtomicBool,
    patience: Duration,
}

impl Wire {
    fn start(to: impl Write + std::marker::Send + 'static, patience: Duration) -> (Arc<Wire>, Receiver<()>) {
        let (queue, lines) = sync_channel::<Vec<u8>>(128);
        let (sender, written) = sync_channel(1);
        let wire = Arc::new(Wire { queue, since: Mutex::default(), gone: AtomicBool::new(false), patience });
        let own = wire.clone();
        std::thread::spawn(move || {
            let mut to = to;
            for line in lines {
                if line.is_empty() {
                    break; // the last one
                }
                for piece in line.chunks(4096) {
                    *locked(&own.since) = Some(Instant::now());
                    if to.write_all(piece).and_then(|()| to.flush()).is_err() {
                        own.gone.store(true, Ordering::Release);
                        return;
                    }
                }
                *locked(&own.since) = None;
            }
            let _ = sender.send(());
        });
        (wire, written)
    }

    fn gone(&self) -> bool {
        if locked(&self.since).is_some_and(|since| since.elapsed() > self.patience) {
            self.gone.store(true, Ordering::Release);
        }
        self.gone.load(Ordering::Acquire)
    }

    fn put(&self, mut line: Vec<u8>) {
        // A burst, such as the replay of a long session, outruns the writer even while the client reads: wait for room.
        while !self.gone() {
            match self.queue.try_send(line) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(back)) => line = back,
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn send(&self, message: &Value) {
        self.put((dumps_unicode(message) + "\n").into_bytes());
    }
}

/// What standard input brings, in pieces, until it ends.
fn read_input() -> Receiver<Vec<u8>> {
    let (sender, pieces) = sync_channel(16);
    std::thread::spawn(move || {
        let mut from = std::io::stdin().lock();
        let mut piece = vec![0; 65536];
        while let Ok(n @ 1..) = from.read(&mut piece) {
            if sender.send(piece[..n].to_vec()).is_err() {
                return;
            }
        }
    });
    pieces
}

/// `rusthand acp`: until the client closes our input, stops reading, or this process is asked to end.
pub fn run(home: &Home, overrides: Config) -> Outcome {
    let (wire, written) = Wire::start(std::io::stdout(), Duration::from_secs(5));
    let sender = wire.clone();
    let mut server = Server::new(home, overrides, Arc::new(move |message| sender.send(message)));
    let ending = Arc::new(AtomicBool::new(false));
    let asked = ending.clone();
    let _ = ctrlc::set_handler(move || asked.store(true, Ordering::Release));
    let pieces = read_input();
    let mut buffer: Vec<u8> = Vec::new();
    'read: while !ending.load(Ordering::Acquire) && !wire.gone() {
        let piece = match pieces.recv_timeout(Duration::from_millis(100)) {
            Ok(piece) => piece,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut searched = buffer.len();
        buffer.extend(piece);
        while let Some(end) = buffer[searched..].iter().position(|b| *b == b'\n').map(|i| searched + i) {
            if end > MAX_BYTES {
                break;
            }
            let rest = buffer.split_off(end + 1);
            let line = std::mem::replace(&mut buffer, rest);
            searched = 0;
            server.receive(&line[..end]);
            if ending.load(Ordering::Acquire) || wire.gone() {
                break 'read;
            }
        }
        if buffer.len() > MAX_BYTES {
            let error: Value = RpcError(INVALID, "ACP message exceeds 16 MiB.".into()).into();
            wire.send(&json!({"jsonrpc": "2.0", "id": null, "error": error["error"]}));
            break;
        }
    }
    server.close();
    wire.put(Vec::new());
    let _ = written.recv_timeout(Duration::from_secs(6));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_is_answered_by_how_its_turn_ended() {
        let reply = |status: &str, cancelled: bool, not_sent: bool| {
            Turn { status: status.into(), cancelled, not_sent, ..Turn::default() }.reply()
        };
        let reason = |status: &str| reply(status, false, false)["result"]["stopReason"].clone();
        assert_eq!(reason("replied"), "end_turn");
        assert_eq!(reason("interrupted"), "cancelled");
        assert_eq!(reason("context_full"), "max_tokens");
        assert_eq!(reply("replied", true, false)["result"]["stopReason"], "cancelled");
        assert_eq!(reply("stopped_usage_limit", false, false)["error"]["code"], INTERNAL);
        // as for a prompt that found the session busy: the client may send it again
        let lost = reply("error", false, true);
        assert_eq!(lost["error"]["code"], UNAVAILABLE);
        assert!(lost["error"]["message"].as_str().unwrap().contains("not sent"));
    }

    #[test]
    fn a_sender_waiting_for_room_is_let_go_when_the_client_stops_reading() {
        /// A client that never reads.
        struct Stuck;
        impl Write for Stuck {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                loop {
                    std::thread::park();
                }
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (wire, _written) = Wire::start(Stuck, Duration::from_millis(300));
        let start = Instant::now();
        for n in 0..1000 {
            wire.send(&json!({ "n": n }));
        }
        assert!(wire.gone() && start.elapsed() < Duration::from_secs(5));
    }
}
