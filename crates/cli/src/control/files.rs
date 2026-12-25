//! Going back: what a turn changed, undo, rewind, and a copy of the conversation up to a reply.

use super::{locked, refused, ControlError, Controller, State, WAITS};
use crate::session::Kept;
use crate::snapshots::{Change, Diff, Preview, SnapshotError};
use crate::ui::back::{cut_point, paths};
use crate::ui::turn::records_in;
use rusthand_runtime::util::{clip, write_json};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::MutexGuard;
use std::time::Duration;

/// What goes back with a rewind.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum What {
    Conversation,
    Code,
    Both,
}

/// What a rewind did.
#[derive(Clone, Debug, PartialEq)]
pub struct Rewound {
    /// The message, for the input; empty when the conversation stayed.
    pub text: String,
    /// How many files were put back.
    pub files: usize,
    /// The files whose changes by someone else were overwritten: [`Controller::put_back`] restores them.
    pub overwritten: Vec<String>,
}

const NO_MESSAGE: &str = "There is no such message to go back to.";

fn unrestored(e: SnapshotError) -> ControlError {
    ControlError(format!("The files could not be restored: {e}"))
}

fn wrong(e: impl std::fmt::Display) -> ControlError {
    ControlError(e.to_string())
}

fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

/// The person's messages, and the records of the newest of them.
struct Asked {
    texts: Vec<String>,
    records: Vec<Value>,
}

impl Asked {
    /// The record of message `n`, if there is one.
    fn record(&self, n: usize) -> Option<&Value> {
        (n + self.records.len()).checked_sub(self.texts.len()).and_then(|at| self.records.get(at))
    }

    /// The records of the messages before `n`.
    fn before(&self, n: usize) -> Value {
        let kept = (n + self.records.len()).saturating_sub(self.texts.len());
        self.records[..kept.min(self.records.len())].into()
    }

    fn commit(&self, n: usize) -> Option<&str> {
        self.record(n)?["commit"].as_str()
    }

    /// Where the transcript is cut to go back to before message `n`.
    fn cut(&self, items: &[Value], n: usize) -> Option<usize> {
        let first = first_line(&self.texts[n]);
        let nth = self.texts[..n].iter().filter(|text| first_line(text) == first).count();
        cut_point(items, self.record(n), &self.texts[n], nth)
    }
}

impl Controller {
    /// The session at rest, held so that nothing starts meanwhile, and the last checkpoint made.
    fn at_rest(&self) -> Result<MutexGuard<'_, State>, ControlError> {
        let state = locked(&self.state);
        if state.agent.is_none() {
            return refused(WAITS);
        }
        while state.checkpoint.as_ref().is_some_and(|done| !done()) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(state)
    }

    fn with_snapshots(&self) -> Result<MutexGuard<'_, State>, ControlError> {
        let state = self.at_rest()?;
        self.forget_suggestion(true);
        self.snaps.disabled().map_or(Ok(state), |why| Err(ControlError(why)))
    }

    fn messages(&self) -> Asked {
        let text = |entry: &Value| entry["text"].as_str().unwrap_or_default().to_string();
        Asked { texts: self.asked().iter().map(text).collect(), records: records_in(&self.dir.join("messages.json")) }
    }

    /// What changed in the working directory: between two checkpoints of a turn, or (with neither) since the person's
    /// last message, which is what [`Controller::undo`] would put back. `None`: there is no checkpoint.
    pub fn changes(&self, commit: Option<&str>, to: Option<&str>) -> Result<Option<Diff>, ControlError> {
        const MOST: usize = 400_000;
        if self.snaps.disabled().is_some() {
            return Ok(None);
        }
        let last = self.snaps.entries().pop().map(|last| last.commit);
        let Some(commit) = commit.map(String::from).or(last) else { return Ok(None) };
        let unreadable = |_| {
            ControlError(
                "The saved checkpoint for these changes could not be read, so they cannot be shown here. The Git panel \
                 still shows the folder's uncommitted changes."
                    .into(),
            )
        };
        self.snaps.diff(&commit, to, MOST, "").map(Some).map_err(unreadable)
    }

    /// Put the files back as they were before the person's last message; the model is told with the next one. Returns
    /// that message's first line and the files.
    pub fn undo(&self) -> Result<(String, Vec<Change>), ControlError> {
        let mut state = self.with_snapshots()?;
        match self.snaps.undo(true, false).map_err(unrestored)? {
            Some((last, done)) => {
                tell_undone(&mut state, &last.label, &done);
                Ok((last.label, done))
            }
            None => refused("Nothing to undo in this session."),
        }
    }

    /// Put some of the files back as they were before the person's last message: a part of [`Controller::undo`].
    pub fn revert_files(&self, files: &[&str]) -> Result<(String, Vec<Change>), ControlError> {
        let mut state = self.with_snapshots()?;
        let Some(last) = self.snaps.entries().pop() else {
            return refused("There is no checkpoint to put these files back to.");
        };
        let done = self.snaps.restore_paths(&last.commit, files).map_err(unrestored)?;
        tell_undone(&mut state, &last.label, &done);
        Ok((last.label, done))
    }

    /// What [`Controller::rewind`] would do to the files; or why they would stay as they are.
    pub fn rewind_preview(&self, n: usize) -> Result<Result<Vec<Preview>, String>, ControlError> {
        let state = locked(&self.state);
        if state.agent.is_none() {
            return refused(WAITS);
        }
        let asked = self.messages();
        if n >= asked.texts.len() {
            return refused(NO_MESSAGE);
        }
        if state.checkpoint.as_ref().is_some_and(|done| !done()) {
            return Ok(Err("The file checkpoint is still being saved. Only the conversation will be undone.".into()));
        }
        if let Some(why) = self.snaps.disabled() {
            return Ok(Err(why));
        }
        let Some(commit) = asked.commit(n) else {
            return Ok(Err("No saved file checkpoint for this message.".into()));
        };
        Ok(self.snaps.preview_restore_to(commit).map_err(|e| e.to_string()))
    }

    /// Back to before the person's message number `n`. `force` overwrites what someone else changed in the files.
    pub fn rewind(&self, n: usize, what: What, force: bool) -> Result<Rewound, ControlError> {
        let mut state = self.at_rest()?;
        self.forget_suggestion(true);
        let State { agent: Some(agent), fresh, journal_size, .. } = &mut *state else { return refused(WAITS) };
        let asked = self.messages();
        let Some(text) = asked.texts.get(n) else { return refused(NO_MESSAGE) };
        let cut = asked.cut(&agent.items, n);
        let commit = asked.commit(n).filter(|_| self.snaps.disabled().is_none());
        let mut changes = commit.and_then(|commit| self.snaps.changes_since(commit).ok()).unwrap_or_default();
        let (code, talk) = (what != What::Conversation, what != What::Code);
        if talk && cut.is_none() {
            return refused("A context edit took this message out of the transcript; only the files can go back.");
        }
        if code && !talk && changes.is_empty() {
            return refused("The files have not changed since this message.");
        }
        let mut overwritten = Vec::new();
        if let (true, Some(commit), false) = (code, commit, changes.is_empty()) {
            changes = self.snaps.restore_to(commit, true, force).map_err(unrestored)?;
            overwritten = self.snaps.overwritten().map(|(_, paths)| paths).unwrap_or_default();
        }
        if let Some(cut) = cut.filter(|_| talk) {
            agent.items.truncate(cut);
            agent.save_transcript(true).map_err(wrong)?;
            agent.link.journal("rewind", json!({ "users": n })).map_err(wrong)?;
            agent.save_meta().map_err(wrong)?;
            write_json(&self.dir.join("messages.json"), &asked.before(n)).map_err(wrong)?;
            *fresh |= cut == 0;
            *journal_size = super::watch::journal_size(&self.dir);
            if !code && !changes.is_empty() {
                agent.notes.push(format!(
                    "[harness] the user rewound the conversation to before one of their messages; the files kept the \
                     changes made after it: {}.",
                    paths(&changes)
                ));
            }
        } else if !changes.is_empty() {
            agent.notes.push(format!(
                "[harness] the user put the files back as they were before their message “{}”: {}.",
                clip(first_line(text), 80),
                paths(&changes)
            ));
        }
        let files = if code { changes.len() } else { 0 };
        Ok(Rewound { text: if talk { text.clone() } else { String::new() }, files, overwritten })
    }

    /// Put back the person's own changes that a forced rewind overwrote.
    pub fn put_back(&self) -> Result<Vec<Change>, ControlError> {
        let mut state = self.at_rest()?;
        let Some((before, files)) = self.snaps.overwritten().filter(|(_, files)| !files.is_empty()) else {
            return refused("There are no overwritten changes to put back.");
        };
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let done = self.snaps.restore_paths(&before, &files).map_err(unrestored)?;
        self.snaps.forget_overwritten();
        if let (Some(agent), false) = (&mut state.agent, done.is_empty()) {
            let files = paths(&done);
            agent.notes.push(format!("[harness] the user put back their own changes to these files: {files}."));
        }
        Ok(done)
    }

    /// A new session holding this one up to the end of the turn that the person's message number `n` started. This one
    /// is left as it is, and so are the files in the folder: both sessions work on them.
    pub fn branch(&self, n: usize) -> Result<PathBuf, ControlError> {
        let state = self.at_rest()?;
        let Some(agent) = &state.agent else { return refused(WAITS) };
        let asked = self.messages();
        if n >= asked.texts.len() {
            return refused("There is no such reply to branch from.");
        }
        let mut kept =
            Kept { items: Some(agent.items.clone()), messages: Some(asked.before(n + 1)), rewind_users: None };
        if n + 1 < asked.texts.len() {
            // a reply before the last: cut before the next message
            let Some(cut) = asked.cut(&agent.items, n + 1) else {
                return refused(
                    "A context edit took the next message out of the transcript, so the conversation cannot be cut after \
                     this reply.",
                );
            };
            kept.items = Some(agent.items[..cut].to_vec());
            kept.rewind_users = Some(n + 1);
        }
        self.home.fork(&self.dir, kept).map_err(wrong)
    }
}

fn tell_undone(state: &mut State, label: &str, done: &[Change]) {
    if let (Some(agent), false) = (&mut state.agent, done.is_empty()) {
        agent.notes.push(format!(
            "[harness] the user undid the file changes made since their message “{label}”; these files are back to their \
             earlier state: {}.",
            paths(done)
        ));
    }
}
