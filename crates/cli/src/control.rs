//! A session driven by a program instead of the terminal interface: an ACP client, and later the web interface.
//!
//! A [`Controller`] owns one session's agent. It runs each turn in a thread, as the terminal interface does (a
//! checkpoint of the files first, the environment and instructions in front of the first message), and reports what
//! happens as plain JSON events to whoever listens. What has happened before is read back from the journal with
//! [`history`], in the same shapes.

use crate::export::{self, bash_output, compaction_note, edit_note, journal, stored_images, timeline, viewed_note};
use crate::hooks;
use crate::settings::Home;
use crate::snapshots::{Diff, Snapshots};
use crate::titles;
use crate::ui::render::bash_parts;
use crate::ui::turn::{self, Ended, Job, Outcome};
use rusthand_runtime::agent::Agent;
use rusthand_runtime::control::Control;
use rusthand_runtime::util::{commas, py_str, truthy, FileLock};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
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

pub type Listener = Arc<dyn Fn(&Value) + Send + Sync>;

/// What listeners get, and what has to be known to tell them.
struct Events {
    listeners: Mutex<Vec<Listener>>,
    /// What the model has said of the reply being streamed.
    said: Arc<Mutex<String>>,
    retrying: AtomicBool,
    out_dir: PathBuf,
    /// Set to stop reading the running command's output.
    tail: Mutex<Option<Arc<AtomicBool>>>,
}

impl Events {
    fn emit(&self, event: &Value) {
        let listeners = locked(&self.listeners).clone();
        listeners.iter().for_each(|listener| listener(event));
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
                self.emit(&json!({"type": "compaction", "note": compaction_note(data)}));
            }
            "transcript_edit" => self.emit(&edit_event(data, data["when"] == "between turns")),
            "retry" | "transport_fallback" => {
                locked(&self.said).clear(); // the call streams the whole reply again
                self.retrying.store(kind == "retry", Ordering::Relaxed);
                self.emit(&with(kind));
            }
            _ => {}
        }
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
}

impl Controller {
    pub fn open(
        home: &Home,
        dir: &Path,
        cwd: &Path,
        servers: Option<Vec<String>>,
    ) -> crate::session::Result<Arc<Controller>> {
        let mut agent = Agent::new(dir)?;
        agent.link.log_to_stderr = false;
        agent.store = home.store();
        agent.link.steerable = true; // a message can steer a running response
        hooks::attach(home, &mut agent, cwd);
        let resumed = agent.start()?;
        let events = Arc::new(Events {
            listeners: Mutex::default(),
            said: Arc::default(),
            retrying: AtomicBool::new(false),
            out_dir: agent.out_dir.clone(),
            tail: Mutex::default(),
        });
        let observer = events.clone();
        agent.link.observer = Some(Box::new(move |kind, data| observer.observe(kind, data)));
        let workdir = agent.cfg["workdir"].as_str().filter(|d| !d.is_empty()).map_or(cwd.to_path_buf(), PathBuf::from);
        Ok(Arc::new(Controller {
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
                agent: Some(agent),
            }),
        }))
    }

    pub fn id(&self) -> String {
        self.dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    pub fn listen(&self, listener: Listener) {
        locked(&self.events.listeners).push(listener);
    }

    /// Nobody is told anything any more.
    pub fn close(&self) {
        self.events.stop_tail();
        locked(&self.events.listeners).clear();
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

    /// Whether another process runs a turn of this session now: it holds the session's lock, which is let go at once
    /// here.
    pub fn locked_elsewhere(&self) -> bool {
        !self.busy() && matches!(FileLock::take(&self.dir.join(".state").join("session.lock")), Ok(None))
    }

    /// What is missing to sign this session's requests with.
    pub fn credentials_problem(&self) -> Option<String> {
        let state = locked(&self.state);
        self.home.credentials_problem(state.agent.as_ref()?.cfg.as_object()?)
    }

    /// Start a turn.
    pub fn send(self: &Arc<Self>, text: &str, images: Vec<Vec<u8>>) -> Result<(), ControlError> {
        let refused = |why: &str| Err(ControlError(why.into()));
        if text.trim().is_empty() && images.is_empty() {
            return refused("The message is empty.");
        }
        if self.locked_elsewhere() {
            return refused(
                "The model is working on this session in another RustHand window or terminal. Your message stays in the \
                 input: send it once that turn is done.",
            );
        }
        if let Some(problem) = self.credentials_problem() {
            return Err(ControlError(problem));
        }
        self.begin(text, images)
    }

    fn begin(self: &Arc<Self>, text: &str, images: Vec<Vec<u8>>) -> Result<(), ControlError> {
        let text = if text.trim().is_empty() { "(see the image)" } else { text.trim() };
        let (agent, context) = {
            let mut state = locked(&self.state);
            let Some(agent) = state.agent.take() else {
                return Err(ControlError("This waits until the model is done.".into()));
            };
            self.control.reset();
            state.stopping = false;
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
        let shown = timeline(&self.dir).iter().filter(|e| e["kind"] == "user" && !truthy(&e["queued"])).count();
        self.events.emit(&json!({"type": "user", "text": text, "images": images.len(), "n": shown}));
        let (own, message) = (self.clone(), text.to_string());
        std::thread::Builder::new()
            .name("turn".into())
            .spawn(move || own.work(agent, message, images, context))
            .map(drop)
            .map_err(|e| ControlError(e.to_string()))
    }

    fn work(&self, mut agent: Agent, message: String, images: Vec<Vec<u8>>, context: Option<turn::Context>) {
        let synced = agent.sync(); // turns run meanwhile by another RustHand on this session come first
        let job = Job {
            checkpoint: Some(turn::checkpoint(&self.snaps, &self.dir, &self.records, agent.items.len(), &message)),
            message: message.clone(),
            images,
            context,
            snaps: Some(self.snaps.clone()),
            dir: self.dir.clone(),
            said: self.events.said.clone(),
        };
        let Ended { mut agent, outcome, seconds, changes } = turn::run(agent, synced, job);
        self.events.stop_tail();
        if let Some(changes) = changes.filter(|changes| !changes.files.is_empty()) {
            self.changed(&mut agent, &changes);
        }
        let taken = !matches!(outcome, Outcome::Busy(_));
        let end = match outcome {
            Outcome::Replied { status, summary } => {
                let summary = if status == "replied" { String::new() } else { summary };
                let seconds = (seconds * 10.0).round() / 10.0;
                let end = json!({"type": "turn_end", "status": status, "summary": summary, "elapsed_s": seconds});
                self.events.emit(&end);
                self.after(&status, seconds);
                None
            }
            // told once the agent is back: a visible "stopped" must mean that the session is at rest
            Outcome::Interrupted => Some(json!({"type": "turn_end", "status": "interrupted", "summary": ""})),
            Outcome::Failed(why) => Some(json!({"type": "turn_end", "status": "error", "summary": why})),
            Outcome::Busy(_) => Some(json!({"type": "turn_end", "status": "error", "not_sent": [message],
                "summary": "The model is working on this session in another RustHand window or terminal; your message \
                            was not sent."})),
        };
        {
            let mut state = locked(&self.state);
            state.fresh = state.fresh && (!taken || agent.items.is_empty());
            state.stopping = false;
            state.agent = Some(agent);
        }
        end.iter().for_each(|end| self.events.emit(end));
        self.events.emit(&json!({"type": "idle"}));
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
        let fine = matches!(status, "replied" | "done");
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

    /// Stop the running turn.
    pub fn interrupt(&self) {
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
