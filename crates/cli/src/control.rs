//! A session driven by a program instead of the terminal interface: an ACP client, and later the web interface.
//!
//! A [`Controller`] owns one session's agent. It runs each turn in a thread, as the terminal interface does (a
//! checkpoint of the files first, the environment and instructions in front of the first message), and reports what
//! happens as plain JSON events to whoever listens. What has happened before is read back from the journal with
//! [`history`], in the same shapes.

pub mod files;
mod settings;
pub(crate) mod state;
pub(crate) mod watch;

use crate::agentcli;
use crate::export::{self, bash_output, compaction_note, edit_note, journal, stored_images, timeline, viewed_note};
use crate::hooks;
use crate::inputs::{run_shell, Output};
use crate::settings::{text, Config, Home};
use crate::snapshots::{Diff, Snapshots};
use crate::suggestions::Suggestions;
use crate::titles;
use crate::ui::render::bash_parts;
use crate::ui::turn::{self, Ended, Job, Outcome};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rusthand_runtime::agent::{Agent, Gate};
use rusthand_runtime::control::Control;
use rusthand_runtime::images::image_part;
use rusthand_runtime::proc::Killer;
use rusthand_runtime::util::{commas, now, py_str, read_json, truthy, uuid4_hex, write_json};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

/// Characters of a command's output sent to an interface; the whole is in the session.
pub const OUTPUT_MAX: usize = 20_000;
pub const IMAGES_MAX: usize = 8;
/// How often a running command's output file is read.
const TAIL_EVERY: Duration = Duration::from_millis(200);

/// Something the person has to know about before a turn can start.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlError(pub String);

impl fmt::Display for ControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ControlError {}

fn refused<T>(why: &str) -> Result<T, ControlError> {
    Err(ControlError(why.into()))
}

const WAITS: &str = "This waits until the model is done.";

fn is_fine(status: &str) -> bool {
    matches!(status, "replied" | "done")
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The two ends of a long text.
pub fn clip(text: &str) -> String {
    let count = text.chars().count();
    if count <= OUTPUT_MAX {
        return text.into();
    }
    let at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    let (head, tail) = (&text[..at(OUTPUT_MAX / 2)], &text[at(count - OUTPUT_MAX / 2)..]);
    format!("{head}\n… {} characters …\n{tail}", commas((count - OUTPUT_MAX) as i64))
}

/// A change to the context as an event; `you` made it, or the model.
fn edit_event(data: &Value, you: bool) -> Value {
    if truthy(&data["viewed"]) {
        return json!({"type": "context_edit", "viewed": true, "note": viewed_note(&data["viewed"])});
    }
    json!({"type": "context_edit", "you": you, "note": edit_note(data), "tokens_before": data["tokens_before"],
        "tokens_after": data["tokens_after_est"]})
}

/// The session so far as the events an interface shows. "at" is when each happened, where the journal says.
pub fn history(dir: &Path) -> Vec<Value> {
    // The images sent with each message, stored in order: matched to the messages by when they were sent (a rewound
    // message keeps its images in the folder, so counting the messages shown would go wrong after a rewind).
    let mut stored = stored_images(dir).into_iter();
    let mut pictures: HashMap<String, Vec<String>> = HashMap::new();
    for event in journal(dir).iter().filter(|event| event["kind"] == "user") {
        let count = event["images"].as_u64().unwrap_or(0) as usize;
        let names = stored.by_ref().take(count).filter_map(|p| Some(p.file_name()?.to_string_lossy().into_owned()));
        pictures.insert(event["ts"].to_string(), names.collect());
    }
    let mut out: Vec<Value> = Vec::new();
    let mut asked = 0;
    for entry in timeline(dir) {
        let (kind, at) = (entry["kind"].as_str().unwrap_or_default(), &entry["ts"]);
        let event = match kind {
            "user" => {
                let queued = truthy(&entry["queued"]);
                let names = pictures.get(&at.to_string()).cloned().unwrap_or_default();
                let mut event = json!({"type": "user", "text": entry["text"], "queued": queued,
                    "images": entry["images"], "at": at, "pictures": names});
                if !queued {
                    event["n"] = asked.into(); // which of the person's messages this is: what a rewind names
                    asked += 1;
                }
                event
            }
            "shared" => json!({"type": kind, "text": clip(&py_str(&entry["text"]))}),
            "assistant" => json!({"type": kind, "text": entry["text"], "at": at}),
            "reasoning" => json!({"type": "thought", "text": entry["text"], "at": at}),
            "finish" => json!({"type": kind, "summary": entry["summary"], "at": at}),
            "edit" => edit_event(&entry, truthy(&entry["you"])),
            "compaction" | "compaction_failed" => json!({"type": "compaction", "note": compaction_note(&entry)}),
            "interrupt" => {
                if let Some(last) = out.last_mut().filter(|last| last["type"] == "assistant") {
                    last["cut"] = true.into(); // what the model was writing when it was stopped
                }
                json!({"type": kind, "at": at})
            }
            "refusal" => json!({"type": "turn_end", "status": "stopped_refusal", "summary": ""}),
            "turn_end" => {
                json!({"type": kind, "status": entry["status"], "summary": entry["summary"], "at": at})
            }
            "changes" => {
                json!({"type": kind, "files": entry["files"], "commit": entry["commit"], "to": entry["to"]})
            }
            "bash" | "apply_patch" | "view_image" => past_tool(kind, &entry),
            _ => continue,
        };
        out.push(event);
    }
    out
}

fn past_tool(name: &str, entry: &Value) -> Value {
    let (args, result) = (&entry["args"], &entry["result"]);
    let args = args.get("_truncated").map_or_else(|| args.clone(), |cut| json!({ "command": cut }));
    let done = truthy(result);
    let mut event = json!({"type": "tool", "name": name, "args": args, "done": done, "ok": done, "status": "",
        "at": result["ts"]});
    if !done {
        event["status"] = if truthy(&entry["stopped"]) { "stopped" } else { "no result" }.into();
    } else if name == "bash" {
        let took = format!("{:.1}s", result["duration_s"].as_f64().unwrap_or(0.0));
        let killed = truthy(&result["killed"]);
        let ok = result["exit_code"] == 0 && !killed;
        event["output"] = clip(bash_output(entry).trim_end_matches('\n')).into();
        event["ok"] = ok.into();
        event["status"] = match () {
            () if killed => format!("killed after {took}"),
            () if ok => took,
            () => format!("exit {} · {took}", result["exit_code"]),
        }
        .into();
    }
    event
}

/// An image and what it is called.
pub type Picture = (String, Vec<u8>);

/// What becomes of a message that is sent while a turn runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// The model reads it at its next step.
    Steer,
    /// It starts a turn of its own afterwards.
    Queue,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sent {
    Started,
    Queued,
}

/// A message that waits.
struct Waiting {
    id: String,
    text: String,
    mode: Mode,
    images: Vec<Picture>,
}

impl Waiting {
    fn shown(&self) -> Value {
        let mode = if self.mode == Mode::Steer { "steer" } else { "queue" };
        let names: Vec<&String> = self.images.iter().map(|(name, _)| name).collect();
        json!({"id": self.id, "text": self.text, "mode": mode, "images": names})
    }
}

pub type Listener = Arc<dyn Fn(&Value) + Send + Sync>;

/// Events an interface can have again after it was away for a while.
const KEPT_EVENTS: usize = 500;

/// Where the events stand.
#[derive(Default)]
struct Flow {
    /// The number of the last one, and the recent ones.
    seq: u64,
    recent: VecDeque<Value>,
    doing: Value,
    /// The last retry, and the last change of transport, while they are news.
    retry: Value,
    notice: Value,
    /// The last turn, when it ended well: a next question can be suggested.
    suggestion_turn: Option<String>,
}

impl Flow {
    fn after(&self, seq: u64) -> Option<Vec<Value>> {
        let first = self.recent.front().and_then(|event| event["seq"].as_u64()).unwrap_or(self.seq + 1);
        if seq > self.seq || seq + 1 < first {
            return None;
        }
        Some(self.recent.iter().filter(|event| event["seq"].as_u64() > Some(seq)).cloned().collect())
    }
}

/// The events of a session as they happen, for as long as this is kept.
pub struct Following {
    /// What was missed; `None` when it is not all known any more, or nothing was asked for.
    pub missed: Option<Vec<Value>>,
    /// The number of the last event before the ones to come.
    pub seq: u64,
    events: Receiver<Value>,
    listener: Weak<dyn Fn(&Value) + Send + Sync>,
    of: Arc<Events>,
}

impl Following {
    /// The next event; "disconnected" once the session is closed.
    pub fn next(&self, wait: Duration) -> Result<Value, RecvTimeoutError> {
        self.events.recv_timeout(wait)
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        locked(&self.of.listeners).retain(|listener| !Weak::ptr_eq(&Arc::downgrade(listener), &self.listener));
    }
}

/// What listeners get, and what has to be known to tell them.
struct Events {
    listeners: Mutex<Vec<Listener>>,
    dir: PathBuf,
    waiting: Mutex<Vec<Waiting>>,
    flow: Mutex<Flow>,
    /// Whose events these are.
    owner: OnceLock<Weak<Controller>>,
    closed: AtomicBool,
    /// What the model has said of the reply being streamed.
    said: Arc<Mutex<String>>,
    retrying: AtomicBool,
    out_dir: PathBuf,
    /// Set to stop reading the running command's output.
    tail: Mutex<Option<Arc<AtomicBool>>>,
}

impl Events {
    fn emit(&self, event: &Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        let mut event = event.clone();
        {
            let mut flow = locked(&self.flow);
            match kind {
                "retry" => flow.retry = event.clone(),
                "model_call" | "text" | "reasoning" | "tool_start" | "retry_end" => flow.retry = Value::Null,
                "transport_fallback" => (flow.retry, flow.notice) = (Value::Null, event.clone()),
                "turn_end" => {
                    flow.retry = Value::Null;
                    flow.suggestion_turn = is_fine(event["status"].as_str().unwrap_or_default()).then(uuid4_hex);
                    let summary = event["summary"].as_str().unwrap_or_default();
                    let marker = json!({"outcome": event["status"], "time": now(), "turn_id": flow.suggestion_turn,
                        "summary": rusthand_runtime::util::clip(summary, 300)});
                    // a mark for the inbox: a turn does not fail for it
                    let _ = write_json(&self.dir.join(".state").join("workbench.json"), &marker);
                }
                _ => {}
            }
            if matches!(kind, "model_call" | "turn_end") {
                flow.notice = Value::Null;
            }
            flow.doing = state::doing(&event, &flow.doing);
            flow.seq += 1;
            event["seq"] = flow.seq.into();
            if flow.recent.len() == KEPT_EVENTS {
                flow.recent.pop_front();
            }
            flow.recent.push_back(event.clone());
        }
        let listeners = locked(&self.listeners).clone();
        listeners.iter().for_each(|listener| listener(&event));
    }

    /// The session's state, for an event that changes much of it.
    fn state(&self) -> Value {
        let owner = self.owner.get().and_then(Weak::upgrade);
        // the agent tells of an edit also while its session is held, e.g. to take in the output of a `!command`
        owner.and_then(|owner| Some(owner.describe(&*owner.state.try_lock().ok()?))).unwrap_or_default()
    }

    fn observe(self: &Arc<Self>, kind: &str, data: &Value) {
        let with = |name: &str| {
            let mut event = data.clone();
            event["type"] = name.into();
            event
        };
        match kind {
            "model_call" => {
                locked(&self.said).clear();
                self.emit(&json!({"type": kind, "turn": data["turn"]}));
            }
            "stream" => {
                if self.retrying.swap(false, Ordering::Relaxed) {
                    self.emit(&json!({"type": "retry_end"}));
                }
                let delta = data["data"]["delta"].as_str().unwrap_or_default();
                match data["event"].as_str().unwrap_or_default() {
                    "response.output_text.delta" => {
                        *locked(&self.said) += delta;
                        self.emit(&json!({"type": "text", "delta": delta}));
                    }
                    "response.reasoning_summary_text.delta" => {
                        self.emit(&json!({"type": "reasoning", "delta": delta}));
                    }
                    "response.output_item.done" | "response.completed" | "response.reasoning_summary_part.done" => {
                        self.emit(&json!({"type": "block_end"}))
                    }
                    _ => {}
                }
            }
            "tool_start" => {
                self.emit(&json!({"type": kind, "name": data["name"], "args": data["args"]}));
                if data["name"] == "bash" {
                    self.follow_output();
                }
            }
            "tool_end" => {
                self.stop_tail();
                let result = py_str(&data["result"]);
                let (output, ok, status) = match data["name"] == "bash" {
                    true => bash_parts(&result),
                    false => (result.as_str(), true, String::new()),
                };
                self.emit(&json!({"type": kind, "name": data["name"], "output": clip(output), "ok": ok,
                    "status": status}));
            }
            "compaction_start" => self.emit(&json!({ "type": kind })),
            "compaction" | "compaction_failed" => {
                self.emit(&json!({"type": "compaction", "note": compaction_note(data), "state": self.state()}));
            }
            "transcript_edit" => {
                let mut event = edit_event(data, data["when"] == "between turns");
                event["state"] = self.state();
                self.emit(&event);
            }
            "delivered" => {
                let text = data["text"].as_str().unwrap_or_default();
                let entry = self.forget(text, Mode::Steer);
                let images = entry.iter().flat_map(|entry| &entry.images);
                let stored = images.filter_map(|(_, data)| export::store_image(&self.dir, data).ok());
                let names: Vec<String> =
                    stored.filter_map(|path| Some(path.file_name()?.to_string_lossy().into_owned())).collect();
                self.emit(&json!({"type": "user", "text": text, "queued": true, "queue_id": entry.map(|e| e.id),
                    "images": names.len(), "pictures": names}));
            }
            "retry" | "transport_fallback" => {
                locked(&self.said).clear(); // the call streams the whole reply again
                self.retrying.store(kind == "retry", Ordering::Relaxed);
                self.emit(&with(kind));
            }
            _ => {}
        }
    }

    /// Take the first waiting message with these words and this mode off the list.
    fn forget(&self, text: &str, mode: Mode) -> Option<Waiting> {
        let mut waiting = locked(&self.waiting);
        let at = waiting.iter().position(|entry| entry.text == text && entry.mode == mode)?;
        Some(waiting.remove(at))
    }

    fn stop_tail(&self) {
        if let Some(stop) = locked(&self.tail).take() {
            stop.store(true, Ordering::Release);
        }
    }

    /// While a command runs, pass on what it prints. The runtime writes a command's output to a file of its own as it
    /// comes; that file is read here, so the runtime does not have to know anybody is watching.
    fn follow_output(self: &Arc<Self>) {
        let files = |dir: &Path| -> HashSet<OsString> {
            std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.file_name()).collect()
        };
        self.stop_tail();
        let before = files(&self.out_dir);
        let stop = Arc::new(AtomicBool::new(false));
        *locked(&self.tail) = Some(stop.clone());
        let events = self.clone();
        std::thread::spawn(move || {
            let (mut path, mut at, mut sent, mut skipped) = (None, 0, 0, false);
            let mut rest = Vec::new();
            while sent < OUTPUT_MAX {
                std::thread::sleep(TAIL_EVERY);
                if stop.load(Ordering::Acquire) {
                    return; // the whole output comes with the command's end
                }
                if path.is_none() {
                    path = files(&events.out_dir).difference(&before).max().map(|name| events.out_dir.join(name));
                }
                let Some(path) = &path else { continue };
                let read = std::fs::File::open(path).and_then(|mut file| {
                    file.seek(SeekFrom::Start(at))?;
                    file.take(4 * OUTPUT_MAX as u64).read_to_end(&mut rest)
                });
                at += read.unwrap_or(0) as u64;
                let mut text = whole_letters(&mut rest);
                if !skipped {
                    // the file's first line is the command itself
                    let Some((_, output)) = text.split_once('\n') else { continue };
                    (text, skipped) = (output.to_string(), true);
                }
                if !text.is_empty() && !stop.load(Ordering::Acquire) {
                    sent += text.chars().count();
                    events.emit(&json!({"type": "tool_output", "delta": text}));
                }
            }
        });
    }
}

/// Take the text out of `raw`; a letter of which only a part has come stays.
fn whole_letters(raw: &mut Vec<u8>) -> String {
    let cut = match std::str::from_utf8(raw) {
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        _ => raw.len(),
    };
    let rest = raw.split_off(cut);
    String::from_utf8_lossy(&std::mem::replace(raw, rest)).into_owned()
}

/// What a turn needs, and leaves behind.
struct State {
    /// `None` while a turn runs: its thread has it.
    agent: Option<Agent>,
    stopping: bool,
    /// The next message is the first of the session: it carries the folder's context.
    fresh: bool,
    /// Goes before the next message.
    before_next: Option<String>,
    titled: bool,
    /// The configuration, for when the agent is away.
    cfg: Config,
    /// Settings chosen while the model works, which take effect once it is done.
    pending: Config,
    /// The checkpoint of the last turn: whether it is made.
    checkpoint: Option<Gate>,
    /// When the person last sent a message that started a turn.
    asked_at: Option<f64>,
    /// Another process runs a turn of the session, and since when.
    elsewhere: bool,
    elsewhere_since: Option<f64>,
    /// How much of the journal this process has accounted for.
    journal_size: u64,
}

/// The person's own command that runs.
#[derive(Default)]
struct Shell {
    running: bool,
    stopped: bool,
    killer: Option<Killer>,
}

pub struct Controller {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    home: Home,
    control: Control,
    snaps: Arc<Snapshots>,
    records: Arc<Mutex<()>>,
    events: Arc<Events>,
    /// The MCP servers this session reaches; the person's own when it does not say.
    servers: Option<Vec<String>>,
    trusted: bool,
    state: Mutex<State>,
    shell: Mutex<Shell>,
    suggestions: Suggestions,
}

impl Controller {
    pub fn open(
        home: &Home,
        dir: &Path,
        cwd: &Path,
        servers: Option<Vec<String>>,
    ) -> crate::session::Result<Arc<Controller>> {
        let mut agent = Agent::new(dir)?;
        let config = read_json(&dir.join("config.json"))?.unwrap_or_default();
        if let Some(program) = config.as_object().and_then(agentcli::of) {
            return Err(program.only_headless().into());
        }
        agent.link.log_to_stderr = false;
        agent.store = home.store();
        agent.link.steerable = true; // a message can steer a running response
        hooks::attach(home, &mut agent, cwd);
        let resumed = agent.start()?;
        let events = Arc::new(Events {
            listeners: Mutex::default(),
            dir: dir.into(),
            waiting: Mutex::default(),
            flow: Mutex::default(),
            owner: OnceLock::new(),
            closed: AtomicBool::new(false),
            said: Arc::default(),
            retrying: AtomicBool::new(false),
            out_dir: agent.out_dir.clone(),
            tail: Mutex::default(),
        });
        let observer = events.clone();
        agent.link.observer = Some(Box::new(move |kind, data| observer.observe(kind, data)));
        let workdir = agent.cfg["workdir"].as_str().filter(|d| !d.is_empty()).map_or(cwd.to_path_buf(), PathBuf::from);
        let state = dir.join(".state");
        let marker = read_json(&state.join("workbench.json")).ok().flatten().unwrap_or_default();
        if marker["outcome"].as_str().is_some_and(is_fine) {
            locked(&events.flow).suggestion_turn = marker["turn_id"].as_str().map(String::from);
        }
        let teller = Arc::downgrade(&events);
        let suggestions = Suggestions::new(&state.join("suggestion.json"), move |result| {
            let Some(events) = teller.upgrade().filter(|events| !events.closed.load(Ordering::Acquire)) else { return };
            // a turn that has begun meanwhile has taken the place of this one
            if locked(&events.flow).suggestion_turn.as_deref() == result["turn"].as_str() {
                let mut event = result.clone();
                event["type"] = "suggestion".into();
                events.emit(&event);
            }
        });
        let controller = Arc::new(Controller {
            dir: dir.into(),
            cwd: cwd.into(),
            home: home.clone(),
            control: agent.control.clone(),
            snaps: Arc::new(Snapshots::new(home, dir, &workdir)),
            records: Arc::default(),
            events,
            servers,
            trusted: agent.cfg["project_instructions"] != false,
            state: Mutex::new(State {
                stopping: false,
                fresh: !resumed || agent.items.is_empty(),
                before_next: None,
                titled: false,
                cfg: agent.cfg.as_object().cloned().unwrap_or_default(),
                pending: Config::new(),
                checkpoint: None,
                asked_at: None,
                elsewhere: watch::is_locked(dir),
                elsewhere_since: None,
                journal_size: watch::journal_size(dir),
                agent: Some(agent),
            }),
            shell: Mutex::default(),
            suggestions,
        });
        let _ = controller.events.owner.set(Arc::downgrade(&controller));
        watch::start(&controller);
        Ok(controller)
    }

    pub fn id(&self) -> String {
        self.dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    pub fn listen(&self, listener: Listener) {
        locked(&self.events.listeners).push(listener);
    }

    /// Tell every listener of something this file knows nothing of: a new title, say.
    pub(crate) fn tell(&self, event: &Value) {
        self.events.emit(event);
    }

    /// Someone listens.
    pub fn watched(&self) -> bool {
        !locked(&self.events.listeners).is_empty()
    }

    /// The events from here on, one after another; with `after`, first those since that number ([`Self::events_after`]).
    pub fn follow(&self, after: Option<u64>) -> Following {
        let (sender, events) = channel();
        // held while the listener is added: an event is either in what came before, or told
        let flow = locked(&self.events.flow);
        let seq = flow.seq;
        let listener: Listener = Arc::new(move |event| {
            if event["seq"].as_u64() > Some(seq) {
                let _ = sender.send(event.clone());
            }
        });
        let own = Arc::downgrade(&listener);
        self.listen(listener);
        let missed = after.and_then(|after| flow.after(after));
        Following { missed, seq, events, listener: own, of: self.events.clone() }
    }

    /// The session's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// Where its commands run.
    pub fn workdir(&self) -> PathBuf {
        let state = locked(&self.state);
        text(&state.cfg, "workdir").filter(|dir| !dir.is_empty()).map_or(self.cwd.clone(), PathBuf::from)
    }

    /// Nobody is told anything any more.
    pub fn close(&self) {
        self.events.closed.store(true, Ordering::Release);
        self.suggestions.cancel(None);
        self.events.stop_tail();
        locked(&self.events.listeners).clear();
    }

    fn closed(&self) -> bool {
        self.events.closed.load(Ordering::Acquire)
    }

    /// The events after number `seq`; `None` when they are not all kept any more, and the history is to be read again.
    pub fn events_after(&self, seq: u64) -> Option<Vec<Value>> {
        locked(&self.events.flow).after(seq)
    }

    /// No message has been sent in this session.
    pub fn fresh(&self) -> bool {
        locked(&self.state).fresh
    }

    /// Put `text` before the next message.
    pub fn say_first(&self, text: String) {
        locked(&self.state).before_next = Some(text);
    }

    pub fn busy(&self) -> bool {
        locked(&self.state).agent.is_none()
    }

    /// A turn runs, here or in another process.
    pub fn working(&self) -> bool {
        let state = locked(&self.state);
        state.agent.is_none() || state.elsewhere
    }

    /// Whether another process runs a turn of this session now: it holds the session's lock, which is let go at once
    /// here.
    pub fn locked_elsewhere(&self) -> bool {
        !self.busy() && watch::is_locked(&self.dir)
    }

    /// What is missing to sign this session's requests with.
    pub fn credentials_problem(&self) -> Option<String> {
        self.home.credentials_problem(&locked(&self.state).cfg)
    }

    /// The messages that wait, oldest first.
    pub fn waiting(&self) -> Vec<Value> {
        locked(&self.events.waiting).iter().map(Waiting::shown).collect()
    }

    /// The messages the person sent as turns (not the ones delivered during one), oldest first.
    fn asked(&self) -> Vec<Value> {
        let mut entries = timeline(&self.dir);
        entries.retain(|entry| entry["kind"] == "user" && !truthy(&entry["queued"]));
        entries
    }

    /// Start a turn, or let the message wait for the one that runs.
    pub fn send(self: &Arc<Self>, text: &str, images: Vec<Picture>, mode: Mode) -> Result<Sent, ControlError> {
        let text = match (text.trim(), images.is_empty()) {
            ("", true) => return refused("The message is empty."),
            ("", false) => "(see the image)",
            (text, _) => text,
        };
        {
            let state = locked(&self.state);
            if state.agent.is_none() {
                let parts = images.iter().filter_map(|(_, data)| image_part(data)).collect();
                let entry = Waiting { id: uuid4_hex(), text: text.into(), mode, images };
                locked(&self.events.waiting).push(entry);
                if mode == Mode::Steer {
                    self.control.queue_message(text, parts);
                }
                drop(state);
                self.events.emit(&json!({"type": "queue_changed", "state": self.state()}));
                return Ok(Sent::Queued);
            }
        }
        if self.locked_elsewhere() {
            locked(&self.state).elsewhere = true;
            return refused(
                "The model is working on this session in another RustHand window or terminal. Your message stays in the \
                 input: send it once that turn is done.",
            );
        }
        if let Some(problem) = self.credentials_problem() {
            return Err(ControlError(problem));
        }
        self.begin(text, images).map(|()| Sent::Started)
    }

    /// Take back a message that waits.
    pub fn unqueue(&self, id: &str) -> Result<String, ControlError> {
        let text = {
            let mut waiting = locked(&self.events.waiting);
            let Some(at) = waiting.iter().position(|entry| entry.id == id) else {
                return refused("The model has read it already.");
            };
            if waiting[at].mode == Mode::Steer {
                // the agent knows a message by its words
                let same = |entry: &Waiting| entry.mode == Mode::Steer && entry.text == waiting[at].text;
                if waiting[at + 1..].iter().any(same) {
                    return refused("Take back the newest matching message first.");
                }
                if !self.control.unqueue(&waiting[at].text) {
                    return refused("The model has read it already.");
                }
            }
            waiting.remove(at).text
        };
        self.events.emit(&json!({"type": "unqueued", "text": text, "queue_id": id, "state": self.state()}));
        Ok(text)
    }

    fn begin(self: &Arc<Self>, text: &str, images: Vec<Picture>) -> Result<(), ControlError> {
        let (agent, context) = {
            let mut state = locked(&self.state);
            let Some(agent) = state.agent.take() else {
                return refused(WAITS);
            };
            self.control.reset();
            self.forget_suggestion(true);
            (state.stopping, state.elsewhere, state.asked_at) = (false, false, Some(now()));
            let before = state.before_next.take();
            let context = match state.fresh {
                true => {
                    let (home, cwd, trusted, servers) =
                        (self.home.clone(), self.cwd.clone(), self.trusted, self.servers.clone());
                    Some(Box::new(move || match servers {
                        Some(servers) => home.context_with(&cwd, trusted, &servers),
                        None => home.context_block(&cwd, trusted),
                    }) as turn::Context)
                }
                false => before.map(|before| Box::new(move || before + "\n\n") as turn::Context),
            };
            (agent, context)
        };
        self.events.emit(&json!({"type": "user", "text": text, "images": images.len(), "n": self.asked().len()}));
        let (own, message) = (self.clone(), text.to_string());
        std::thread::Builder::new()
            .name("turn".into())
            .spawn(move || own.work(agent, message, images, context))
            .map(drop)
            .map_err(|e| ControlError(e.to_string()))
    }

    /// Run a turn, and those of the messages that waited for it.
    fn work(
        &self,
        mut agent: Agent,
        mut message: String,
        mut images: Vec<Picture>,
        mut context: Option<turn::Context>,
    ) {
        loop {
            let ended = self.turn(agent, &message, images, context.take());
            agent = ended.agent;
            let fine = matches!(&ended.outcome, Outcome::Replied { status, .. } if is_fine(status));
            let end = self.told(ended.outcome, ended.seconds, &message);
            let mut state = locked(&self.state);
            if !matches!(end["not_sent"], Value::Array(_)) {
                state.fresh = state.fresh && agent.items.is_empty();
            }
            let next = if fine { self.next_message() } else { None };
            let Some((text, pictures, id)) = next else {
                state.agent = Some(agent);
                return self.rest(state, end);
            };
            drop(state);
            let urls: Vec<Value> =
                pictures.iter().filter_map(|(_, data)| Some(image_part(data)?["image_url"].take())).collect();
            self.events.emit(&json!({"type": "user", "text": text, "images": pictures.len(), "queue_id": id,
                "pics": urls, "n": self.asked().len()}));
            (message, images) = (text, pictures);
        }
    }

    /// One turn; its agent comes back in what it leaves.
    fn turn(&self, mut agent: Agent, message: &str, images: Vec<Picture>, context: Option<turn::Context>) -> Ended {
        let synced = agent.sync(); // turns run meanwhile by another RustHand on this session come first
        let checkpoint = turn::checkpoint(&self.snaps, &self.dir, &self.records, agent.items.len(), message);
        locked(&self.state).checkpoint = Some(checkpoint.clone());
        let job = Job {
            checkpoint: Some(checkpoint),
            message: message.into(),
            images: images.into_iter().map(|(_, data)| data).collect(),
            context,
            snaps: Some(self.snaps.clone()),
            dir: self.dir.clone(),
            said: self.events.said.clone(),
        };
        let mut ended = turn::run(agent, synced, job);
        self.events.stop_tail();
        if let Some(changes) = ended.changes.take().filter(|changes| !changes.files.is_empty()) {
            self.changed(&mut ended.agent, &changes);
        }
        ended
    }

    /// Tell how a turn ended; what is told only once the session is at rest comes back.
    fn told(&self, outcome: Outcome, seconds: f64, message: &str) -> Value {
        let end = |status: &str, summary: String| json!({"type": "turn_end", "status": status, "summary": summary});
        match outcome {
            Outcome::Replied { status, summary } => {
                let mut end = end(&status, if status == "replied" { String::new() } else { summary });
                let seconds = (seconds * 10.0).round() / 10.0;
                end["elapsed_s"] = seconds.into();
                self.events.emit(&end);
                self.after(&status, seconds);
                Value::Null
            }
            Outcome::Interrupted => end("interrupted", String::new()),
            Outcome::Failed(why) => end("error", why),
            Outcome::Busy(_) => {
                let why =
                    "The model is working on this session in another RustHand window or terminal; your message was \
                           not sent.";
                let mut end = end("error", why.into());
                end["not_sent"] = json!([message]);
                end
            }
        }
    }

    /// The next message: one the turn that ended did not get to read, or one that waited for its end.
    fn next_message(&self) -> Option<(String, Vec<Picture>, Option<String>)> {
        if let Some((text, _)) = self.control.take_pending(Some(1)).pop() {
            let (images, id) =
                self.events.forget(&text, Mode::Steer).map(|e| (e.images, Some(e.id))).unwrap_or_default();
            return Some((text, images, id));
        }
        let mut waiting = locked(&self.events.waiting);
        let next = waiting.iter().position(|entry| entry.mode == Mode::Queue).map(|at| waiting.remove(at))?;
        Some((next.text, next.images, Some(next.id)))
    }

    /// The turns are over and the agent is back. What still waits was never started: it goes back to the person.
    fn rest(&self, mut state: MutexGuard<'_, State>, mut end: Value) {
        state.stopping = false;
        let mut events = Vec::new();
        let left = std::mem::take(&mut *locked(&self.events.waiting));
        for (text, images) in self.control.take_pending(None) {
            if !left.iter().any(|entry| entry.mode == Mode::Steer && entry.text == text) {
                self.control.queue_message(&text, images); // the output of a `!command`: the next turn's to read
            }
        }
        let texts: Vec<&String> = left.iter().map(|entry| &entry.text).collect();
        let image = |(name, data): &Picture| {
            let url = image_part(data)?["image_url"].take();
            Some(json!({"name": name, "data": STANDARD.encode(data), "url": url}))
        };
        let images: Vec<Value> = left.iter().flat_map(|entry| &entry.images).filter_map(image).collect();
        if end["status"] == "interrupted" {
            (end["not_sent"], end["give_back"], end["returned_images"]) = (json!(texts), json!(texts), json!(images));
        } else if !texts.is_empty() {
            events.push(json!({"type": "returned", "texts": texts, "images": images}));
        }
        let problem = self.apply_pending(&mut state);
        self.mine(&mut state);
        state.elsewhere = !end["not_sent"].is_null() && end["status"] == "error";
        let shown = self.describe(&state);
        drop(state); // from here on another turn may start
        if !end.is_null() {
            end["state"] = shown.clone();
            events.push(end);
        }
        let mut idle = json!({"type": "idle", "state": shown});
        if let Err(problem) = problem {
            idle["problem"] = problem.0.into();
        }
        events.push(idle);
        events.iter().for_each(|event| self.events.emit(event));
    }

    /// Which files the turn changed, kept in the journal so that the conversation shows it again later.
    fn changed(&self, agent: &mut Agent, changes: &Diff) {
        let file = |f: &crate::snapshots::FileDiff| {
            json!({"path": f.path, "status": f.status.to_string(), "binary": f.binary, "added": f.added,
                "deleted": f.deleted})
        };
        let files: Vec<Value> = changes.files.iter().take(200).map(file).collect();
        let mut event = json!({"files": files, "commit": changes.commit, "to": changes.to});
        let _ = agent.link.journal("changes", event.clone());
        event["type"] = "changes".into();
        self.events.emit(&event);
    }

    /// The person's own command for a turn's end, and the session's name.
    fn after(&self, status: &str, seconds: f64) {
        let fine = is_fine(status);
        // one try per opened session: a failed one is not repeated
        let title = fine && titles::enabled(&self.home) && !std::mem::replace(&mut locked(&self.state).titled, true);
        let about = json!({"session": self.id(), "cwd": self.cwd.to_string_lossy(), "status": status,
            "elapsed_s": seconds});
        let (home, dir, cwd, events) = (self.home.clone(), self.dir.clone(), self.cwd.clone(), self.events.clone());
        std::thread::spawn(move || {
            hooks::run_event(&home.hooks("post_turn"), "post_turn", about, &cwd, false);
            if let Some(title) = title.then(|| titles::auto_title(&home, &dir)).flatten() {
                events.emit(&json!({"type": "title", "title": title}));
            }
        });
    }

    /// Stop the person's own command, or the running turn.
    pub fn interrupt(&self) {
        {
            let mut shell = locked(&self.shell);
            if shell.running {
                shell.stopped = true;
                if let Some(killer) = &shell.killer {
                    killer.kill();
                }
                return;
            }
        }
        {
            let mut state = locked(&self.state);
            if state.agent.is_some() {
                return;
            }
            if std::mem::replace(&mut state.stopping, true) {
                return self.control.cancel();
            }
        }
        self.events.emit(&json!({"type": "stopping"}));
        self.control.cancel();
    }

    /// `!command`: run in the person's shell, in the working directory; the model gets the output with the next message
    /// unless `share` is off.
    pub fn shell(&self, command: &str, share: bool) -> crate::session::Result<Value> {
        let command = command.trim();
        if command.is_empty() {
            return Err(ControlError("There is no command.".into()).into());
        }
        {
            let mut shell = locked(&self.shell);
            if shell.running {
                let why = "A shell command is already running. Stop it before starting another.";
                return Err(ControlError(why.into()).into());
            }
            *shell = Shell { running: true, ..Shell::default() };
        }
        self.forget_suggestion(true);
        self.events.emit(&json!({"type": "shell_start", "command": command}));
        let most = locked(&self.state).cfg.get("tool_output_max_chars").and_then(Value::as_u64).unwrap_or(40_000);
        let started = |killer: Killer| {
            let mut shell = locked(&self.shell);
            if shell.stopped {
                killer.kill();
            }
            shell.killer = Some(killer);
        };
        let ran = run_shell(command, &self.cwd, most as usize, started, &Output::default());
        let stopped = std::mem::take(&mut *locked(&self.shell)).stopped;
        let (code, mut output) = ran?;
        if stopped {
            output += "\n[stopped]";
        }
        if share {
            let shared = format!("I ran this command myself:\n$ {command}\n{}\n[exit {code}]", output.trim_end());
            let mut state = locked(&self.state);
            match state.agent.as_mut() {
                Some(agent) => {
                    agent.add_user_context(&shared)?;
                    self.mine(&mut state);
                }
                None => self.control.queue_message(&shared, Vec::new()),
            }
        }
        let event = json!({"type": "shell", "command": command, "rc": code, "shared": share,
            "output": clip(output.trim_end_matches('\n'))});
        self.events.emit(&event);
        Ok(event)
    }

    /// An image of this session by the name [`history`] gives it.
    pub fn picture(&self, name: &str) -> Option<Vec<u8>> {
        export::stored_images(&self.dir)
            .into_iter()
            .find(|p| p.file_name().is_some_and(|n| n == name))
            .and_then(|path| std::fs::read(path).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_cut_in_the_middle_and_letters_stay_whole() {
        assert_eq!(clip("短"), "短");
        let long = clip(&"é".repeat(OUTPUT_MAX + 1234));
        assert!(long.contains("\n… 1,234 characters …\n") && long.starts_with('é') && long.ends_with('é'));
        let mut raw = "a中".as_bytes()[..3].to_vec();
        assert_eq!((whole_letters(&mut raw).as_str(), raw.len()), ("a", 2));
        raw.push("中".as_bytes()[2]);
        assert_eq!((whole_letters(&mut raw).as_str(), raw.len()), ("中", 0));
        raw.extend(b"\xffb");
        assert_eq!(whole_letters(&mut raw), "\u{fffd}b");
    }
}
