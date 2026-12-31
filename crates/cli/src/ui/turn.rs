//! One turn of the model, in a thread of its own.

use super::text::fit;
use crate::agentcli::{self, AgentCli, Usage};
use crate::export;
use crate::snapshots::{Diff, Snapshots};
use rusthand_runtime::agent::{Agent, Gate, RunError};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::images::image_part;
use rusthand_runtime::providers::{ANTHROPIC, CHAT, RESPONSES};
use rusthand_runtime::util::{now, read_json, write_json};
use serde_json::{json, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Context = Box<dyn FnOnce() -> String + Send>;

pub struct Job {
    pub message: String,
    pub images: Vec<Vec<u8>>,
    /// What goes before the message: the folder's context, in the first one of a session. Collected in the turn's
    /// thread, since it asks Git.
    pub context: Option<Context>,
    pub checkpoint: Option<Gate>,
    pub snaps: Option<Arc<Snapshots>>,
    pub dir: PathBuf,
    /// What the model has said of the reply being streamed.
    pub said: Arc<Mutex<String>>,
    /// The program that answers in the place of a model, with a loop and tools of its own.
    pub cli: Option<&'static AgentCli>,
}

pub enum Outcome {
    Replied {
        status: String,
        summary: String,
    },
    /// The person stopped it.
    Interrupted,
    Failed(String),
    /// Another process works on the session: the message was not taken.
    Busy(String),
}

pub struct Ended {
    pub agent: Agent,
    pub outcome: Outcome,
    pub seconds: f64,
    /// Which files the turn changed.
    pub changes: Option<Diff>,
    /// What an agent program says the turn used.
    pub usage: Option<Usage>,
}

pub fn run(mut agent: Agent, synced: Result<bool, CallError>, mut job: Job) -> Ended {
    let start = Instant::now();
    let mut usage = None;
    let outcome = match synced {
        Err(e) => Outcome::Failed(format!("error: {e}")),
        Ok(_) => catch_unwind(AssertUnwindSafe(|| match job.cli {
            Some(cli) => delegate(&mut agent, &job, cli, &mut usage),
            None => submit(&mut agent, &mut job),
        }))
        .unwrap_or_else(|_| Outcome::Failed("error: something went wrong in this program; see /export".into())),
    };
    agent.tools_gate = None;
    let changes = match (&outcome, &job.snaps) {
        (Outcome::Replied { .. }, Some(snaps)) => {
            settled(job.checkpoint.as_ref());
            finish(snaps)
        }
        _ => None,
    };
    Ended { agent, outcome, seconds: start.elapsed().as_secs_f64(), changes, usage }
}

fn settled(checkpoint: Option<&Gate>) {
    while checkpoint.is_some_and(|done| !done()) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn submit(agent: &mut Agent, job: &mut Job) -> Outcome {
    // the snapshot of the files is taken while the model is first called: commands wait for it, the model does not
    agent.tools_gate = job.checkpoint.clone();
    let mut parts = Vec::new();
    for image in &job.images {
        if let Err(e) = export::store_image(&job.dir, image) {
            agent.link.log(&format!("an image was not kept for the exports: {e}"));
        }
        parts.extend(image_part(image));
    }
    let message = job.context.take().map(|context| context()).unwrap_or_default() + &job.message;
    match agent.submit(&message, &parts, false) {
        Ok((status, summary)) => Outcome::Replied { status, summary },
        Err(e) => stopped(agent, job, &e),
    }
}

/// Have an agent program answer the message.
fn delegate(agent: &mut Agent, job: &Job, cli: &AgentCli, usage: &mut Option<Usage>) -> Outcome {
    let Some(program) = cli.find() else { return Outcome::Failed(cli.missing()) };
    // its tools run without asking here first: the files are recorded before it starts
    settled(job.checkpoint.as_ref());
    match agentcli::run(cli, &program, agent, &job.message) {
        Ok(ended) => {
            *usage = Some(ended.usage);
            if !ended.ok {
                return Outcome::Failed(ended.summary);
            }
            if !ended.shown {
                let data = json!({"event": "response.output_text.delta", "data": {"delta": ended.summary}});
                agent.link.observe("stream", data);
            }
            Outcome::Replied { status: "replied".into(), summary: ended.summary }
        }
        Err(e) => stopped(agent, job, &e),
    }
}

fn stopped(agent: &mut Agent, job: &Job, why: &RunError) -> Outcome {
    match why {
        RunError::Stopped(CallError::Cancelled) => {
            let said = job.said.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
            match interrupted(agent, &said) {
                Ok(()) => Outcome::Interrupted,
                Err(e) => Outcome::Failed(format!("error: {e}")),
            }
        }
        RunError::Busy(e) => Outcome::Busy(e.to_string()),
        e => Outcome::Failed(format!("error: {e}")),
    }
}

/// The turn's end: undo and rewind then take back only the turn's own edits.
fn finish(snaps: &Snapshots) -> Option<Diff> {
    if snaps.disabled().is_some() {
        return None;
    }
    let last = snaps.entries().pop().filter(|last| last.end.is_none())?;
    // without it an undo is refused, which says so
    let changes = snaps.diff(&last.commit, None, 0, "").ok()?;
    snaps.finish(&last.commit, &changes.to).ok()?;
    Some(changes)
}

/// Take the checkpoint of the files that a turn for `message` can be taken back to, and note both in messages.json:
/// each message that started a turn, where the transcript (`items` long) stood before it, and the checkpoint.
pub fn checkpoint(snaps: &Arc<Snapshots>, dir: &Path, records: &Arc<Mutex<()>>, items: usize, message: &str) -> Gate {
    let first = fit(message.trim().lines().next().unwrap_or_default(), 80);
    let (path, lock) = (dir.join("messages.json"), records.clone());
    let kept: String = message.chars().take(4000).collect();
    let mut record = json!({"items": items, "commit": null, "text": kept, "time": now()});
    snaps.checkpoint_in_background(&first, move |commit| {
        let _one = lock.lock();
        record["commit"] = json!(commit);
        let mut all = records_in(&path);
        all.push(record);
        let _ = write_json(&path, &all.into());
    })
}

/// What messages.json holds.
pub fn records_in(path: &Path) -> Vec<Value> {
    match read_json(path) {
        Ok(Some(Value::Array(records))) => records,
        _ => Vec::new(),
    }
}

/// What the person read of a stopped reply is what the model goes on from.
pub fn interrupted(agent: &mut Agent, said: &str) -> Result<(), CallError> {
    let known = agent.items.iter().rev().take(3).any(|item| holds(item, said));
    let kept =
        Some(said).filter(|said| !said.is_empty() && !known).and_then(|said| said_item(agent.provider.name(), said));
    if kept.is_some() {
        agent.link.journal("assistant", json!({ "text": said }))?;
    }
    agent.interrupted()?;
    if let Some(kept) = kept {
        agent.items.push(kept);
        agent.save_transcript(true)?;
        agent.save_meta()?;
    }
    Ok(())
}

fn holds(item: &Value, text: &str) -> bool {
    match item {
        Value::String(s) => s.contains(text),
        Value::Array(parts) => parts.iter().any(|part| holds(part, text)),
        Value::Object(map) => map.values().any(|part| holds(part, text)),
        _ => false,
    }
}

/// What the model had written of a reply, as an item of its transcript.
fn said_item(provider: &str, text: &str) -> Option<Value> {
    match provider {
        RESPONSES => Some(json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]})),
        CHAT => Some(json!({"role": "assistant", "content": text})),
        ANTHROPIC => Some(json!({"role": "assistant", "content": [{"type": "text", "text": text}]})),
        _ => None,
    }
}
