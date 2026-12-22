//! One turn of the model, in a thread of its own.

use crate::export;
use crate::settings::Home;
use crate::snapshots::Snapshots;
use rusthand_runtime::agent::{Agent, Gate, RunError};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::images::image_part;
use rusthand_runtime::providers::{ANTHROPIC, CHAT, RESPONSES};
use serde_json::{json, Value};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct Job {
    pub message: String,
    pub images: Vec<Vec<u8>>,
    /// The first message of a session carries the folder's context: whose, which folder, and whether it is trusted.
    pub context: Option<(Home, PathBuf, bool)>,
    pub checkpoint: Option<Gate>,
    pub snaps: Option<Arc<Snapshots>>,
    pub dir: PathBuf,
    /// What the model has said of the reply being streamed.
    pub said: Arc<Mutex<String>>,
}

pub enum Outcome {
    Replied {
        status: String,
        summary: String,
    },
    /// The person stopped it.
    Interrupted,
    Failed(String),
}

pub struct Ended {
    pub agent: Agent,
    pub outcome: Outcome,
    pub seconds: f64,
}

pub fn run(mut agent: Agent, synced: Result<bool, CallError>, job: Job) -> Ended {
    let start = Instant::now();
    let outcome = match synced {
        Err(e) => Outcome::Failed(format!("error: {e}")),
        Ok(_) => catch_unwind(AssertUnwindSafe(|| submit(&mut agent, &job)))
            .unwrap_or_else(|_| Outcome::Failed("error: something went wrong in this program; see /export".into())),
    };
    agent.tools_gate = None;
    Ended { agent, outcome, seconds: start.elapsed().as_secs_f64() }
}

fn settled(checkpoint: Option<&Gate>) {
    while checkpoint.is_some_and(|done| !done()) {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn submit(agent: &mut Agent, job: &Job) -> Outcome {
    // the snapshot of the files is taken while the model is first called: commands wait for it, the model does not
    agent.tools_gate = job.checkpoint.clone();
    let mut parts = Vec::new();
    for image in &job.images {
        if let Err(e) = export::store_image(&job.dir, image) {
            agent.link.log(&format!("an image was not kept for the exports: {e}"));
        }
        parts.extend(image_part(image));
    }
    let message = match &job.context {
        Some((home, cwd, trusted)) => home.context_block(cwd, *trusted) + &job.message,
        None => job.message.clone(),
    };
    match agent.submit(&message, &parts, false) {
        Ok((status, summary)) => {
            settled(job.checkpoint.as_ref());
            if let Some(snaps) = &job.snaps {
                finish(snaps);
            }
            Outcome::Replied { status, summary }
        }
        Err(RunError::Stopped(CallError::Cancelled)) => {
            let said = job.said.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
            match interrupted(agent, &said) {
                Ok(()) => Outcome::Interrupted,
                Err(e) => Outcome::Failed(format!("error: {e}")),
            }
        }
        Err(RunError::Busy(e)) => Outcome::Failed(e.to_string()),
        Err(e) => Outcome::Failed(format!("error: {e}")),
    }
}

/// The turn's end: undo and rewind then take back only the turn's own edits.
fn finish(snaps: &Snapshots) {
    if snaps.disabled().is_some() {
        return;
    }
    if let Some(last) = snaps.entries().pop().filter(|last| last.end.is_none()) {
        // without it an undo is refused, which says so
        let _ = snaps.diff(&last.commit, None, 0, "").and_then(|diff| snaps.finish(&last.commit, &diff.to));
    }
}

/// What the person read of a stopped reply is what the model goes on from.
fn interrupted(agent: &mut Agent, said: &str) -> Result<(), CallError> {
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
