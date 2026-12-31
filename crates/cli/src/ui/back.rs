//! Going back: /undo for the files of the last turn, Esc Esc to before any message.

use super::ask::{ago, Pick, Picker};
use super::repl::Repl;
use super::rich::{Ink, Rich};
use super::text::fit;
use super::turn::{records_in, settled};
use crate::export;
use crate::session::Result;
use crate::snapshots::{Change, SnapshotError};
use rusthand_runtime::util::{clip, truthy, write_json};
use serde_json::{json, Value};

const SHOWN: usize = 20;

fn count(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

fn listing<'a>(paths: impl ExactSizeIterator<Item = &'a str>) -> String {
    let left = paths.len().saturating_sub(SHOWN);
    let shown: Vec<&str> = paths.take(SHOWN).collect();
    let more = if left > 0 { format!(" and {left} more") } else { String::new() };
    format!("{}{more}", shown.join(", "))
}

pub(crate) fn paths(changes: &[Change]) -> String {
    listing(changes.iter().map(|(_, path)| path.as_str()))
}

/// The text of a message the person sent, in any provider's format.
fn user_text(item: &Value) -> String {
    match &item["content"] {
        _ if item["role"] != "user" => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join(" "),
        _ => String::new(),
    }
}

/// Where the transcript goes back to: before the message's item. `None` when the message is no longer in it (a context
/// edit took it out). `nth`: which of several messages with the same words.
pub(crate) fn cut_point(items: &[Value], record: Option<&Value>, text: &str, nth: usize) -> Option<usize> {
    let snippet = clip(text.trim(), 200);
    if snippet.is_empty() {
        return None;
    }
    let found: Vec<usize> = (0..items.len()).filter(|i| user_text(&items[*i]).contains(snippet)).collect();
    if let Some(at) = record.and_then(|record| record["items"].as_u64()).map(|at| at as usize) {
        if found.iter().any(|i| (at..=at + 2).contains(i)) {
            return Some(at);
        }
    }
    found.get(nth.min(found.len().saturating_sub(1))).copied()
}

impl Repl {
    /// Wait for the checkpoint the last turn has begun with. False: the person stopped waiting, and nothing may go on
    /// without it.
    #[must_use]
    pub(super) fn settle_checkpoint(&mut self) -> bool {
        let Some(checkpoint) = self.checkpoint.clone().filter(|done| !done()) else { return true };
        self.wait("Recording the files of your last message", None, move || settled(Some(&checkpoint))).is_some()
    }

    fn note(&mut self, text: String) -> Result<()> {
        self.agent()?.notes.push(format!("[harness] {text}"));
        Ok(())
    }

    /// "No" first: Enter by habit must not overwrite the person's own work.
    fn overwrite(&mut self, why: &SnapshotError) -> bool {
        self.say(&why.to_string(), Ink::Warn);
        let rows = [
            ("No, keep my changes", "nothing is restored"),
            ("Yes, overwrite them", "/undo right after puts them back"),
        ];
        self.choose("Overwrite those changes too?", "", &rows) == Some(1)
    }

    /// Restore files with `restore(force)`; asks before it overwrites changes of the person's own. `None`: nothing was
    /// restored, which has been said.
    fn restoring<T>(&mut self, restore: impl Fn(bool) -> std::result::Result<T, SnapshotError>) -> Option<T> {
        let mut done = restore(false);
        if let Err(conflict @ SnapshotError::Conflict(_)) = &done {
            if !self.overwrite(conflict) {
                return None;
            }
            done = restore(true);
        }
        match done {
            Ok(done) => Some(done),
            Err(e) => {
                self.say(&format!("The files could not be restored: {e}"), Ink::Err);
                None
            }
        }
    }

    /// Esc Esc: to before one of the person's messages, with the conversation, the files or both. The message goes back
    /// into the input.
    pub(super) fn rewind(&mut self) -> Result<()> {
        if !self.settle_checkpoint() {
            return Ok(());
        }
        let sent = |entry: &Value| entry["kind"] == "user" && !truthy(&entry["queued"]);
        let shown: Vec<String> = (export::timeline(&self.dir).iter().filter(|entry| sent(entry)))
            .map(|entry| entry["text"].as_str().unwrap_or_default().to_string())
            .collect();
        if shown.is_empty() {
            self.say("Nothing to rewind yet.", Ink::Dim);
            return Ok(());
        }
        let records = records_in(&self.dir.join("messages.json"));
        // records line up with the newest messages
        let record = |i: usize| (i + records.len()).checked_sub(shown.len()).and_then(|at| records.get(at));
        let firsts: Vec<&str> = shown.iter().map(|text| text.trim().lines().next().unwrap_or_default()).collect();
        let row = |(i, first): (usize, &&str)| {
            let when = record(i).and_then(|record| record["time"].as_f64()).map(ago);
            (first.to_string(), when.unwrap_or_default())
        };
        let picker = Picker {
            at: firsts.len() - 1,
            subtitle: match self.cli() {
                Some(cli) => format!(
                    "Put the files back to before one of your messages; {} keeps its own conversation",
                    cli.label
                ),
                None => "Go back to before one of your messages: the conversation, the files, or both".into(),
            },
            ..Picker::new("Rewind", firsts.iter().enumerate().map(row).collect())
        };
        let Some(Pick::Row(pick)) = self.pick(picker) else { return Ok(()) };
        let nth = firsts[..pick].iter().filter(|first| **first == firsts[pick]).count();
        // what an agent program was told stays with it: only the files can go back
        let cut = match self.cli() {
            Some(_) => None,
            None => cut_point(&self.agent()?.items, record(pick), &shown[pick], nth),
        };
        let commit = record(pick).and_then(|record| record["commit"].as_str()).map(String::from);
        let snaps = self.snaps.clone().filter(|snaps| snaps.disabled().is_none());
        let changes = match (&snaps, &commit) {
            (Some(snaps), Some(commit)) => snaps.changes_since(commit).unwrap_or_default(),
            _ => Vec::new(),
        };
        let files = count(changes.len());
        // what to restore: (the conversation, the files)
        let mut options: Vec<(&str, String, (bool, bool))> = Vec::new();
        if cut.is_some() && !changes.is_empty() {
            let about = format!("{files} and everything from this message on");
            options.push(("Restore code and conversation", about, (true, true)));
        }
        if cut.is_some() {
            options.push(("Restore conversation", "keep the files as they are".into(), (true, false)));
        }
        if !changes.is_empty() {
            options.push(("Restore code", format!("{files}; keep the conversation"), (false, true)));
        }
        if let Some(cli) = self.cli().filter(|_| options.is_empty()) {
            let said = format!(
                "Nothing to restore: the files have not changed since, and {} keeps its own conversation.",
                cli.label
            );
            self.say(&said, Ink::Dim);
            return Ok(());
        }
        if options.is_empty() {
            let said =
                "Nothing to restore: the files have not changed since, and a context edit took this message out of \
                        the transcript.";
            self.say(said, Ink::Dim);
            return Ok(());
        }
        options.push(("Never mind", String::new(), (false, false)));
        let rows: Vec<(&str, &str)> = options.iter().map(|(label, about, _)| (*label, about.as_str())).collect();
        let title = format!("Rewind to before “{}”", fit(firsts[pick], 50));
        let Some((conversation, code)) = self.choose(&title, "", &rows).map(|at| options[at].2) else { return Ok(()) };
        if !conversation && !code {
            return Ok(());
        }
        if let (true, Some(snaps), Some(commit)) = (code, &snaps, &commit) {
            if self.restoring(|force| snaps.restore_to(commit, false, force)).is_none() {
                return Ok(());
            }
        }
        if let Some(cut) = cut.filter(|_| conversation) {
            let kept = (pick + records.len()).saturating_sub(shown.len());
            write_json(&self.dir.join("messages.json"), &records[..kept.min(records.len())].into())?;
            let agent = self.agent()?;
            agent.items.truncate(cut);
            agent.save_transcript(true)?;
            agent.link.journal("rewind", json!({ "users": pick }))?;
            agent.save_meta()?;
            self.fresh |= cut == 0;
            self.estimate = None;
            if !code && !changes.is_empty() {
                self.note(format!(
                    "the user rewound the conversation to before one of their messages; the files kept the changes made \
                     after it: {}.",
                    paths(&changes)
                ))?;
            }
            self.prefill = shown[pick].clone();
            self.draw_page(40);
        } else {
            self.note(format!(
                "the user put the files back as they were before their message “{}”: {}.",
                clip(firsts[pick], 80),
                paths(&changes)
            ))?;
        }
        let what = match (conversation, code) {
            (true, true) => format!("the conversation and {files}"),
            (true, false) => "the conversation; the files stay as they are".into(),
            _ => format!("{files}; the conversation stays"),
        };
        self.say(&format!("Rewound to before “{}”: {what}.", fit(firsts[pick], 60)), Ink::Ok);
        Ok(())
    }

    /// After a rewind that overwrote changes of the person's own: offer them back. True when that was the undo.
    fn put_back(&mut self) -> Result<bool> {
        let Some(snaps) = self.snaps.clone() else { return Ok(false) };
        let Some((before, overwritten)) = snaps.overwritten().filter(|(_, paths)| !paths.is_empty()) else {
            return Ok(false);
        };
        snaps.forget_overwritten();
        let names: Vec<&str> = overwritten.iter().map(String::as_str).collect();
        let named = fit(&listing(names.iter().copied()), 60);
        let title = format!("Put back your changes to {named} that the rewind replaced?");
        let rows = [("No, undo the last turn instead", ""), ("Yes, put them back", "")];
        if self.choose(&title, "", &rows) != Some(1) {
            return Ok(false);
        }
        if let Some(done) = self.restoring(|_| snaps.restore_paths(&before, &names)) {
            if !done.is_empty() {
                self.note(format!("the user put back their own changes to these files: {}.", paths(&done)))?;
            }
            self.say(&format!("Put back {}.", count(done.len())), Ink::Dim);
        }
        Ok(true)
    }

    pub(super) fn undo(&mut self) -> Result<()> {
        let Some(snaps) = self.snaps.clone() else { return Ok(()) };
        if !self.settle_checkpoint() {
            return Ok(());
        }
        if let Some(why) = snaps.disabled() {
            self.say(&why, Ink::Warn);
            return Ok(());
        }
        if self.put_back()? {
            return Ok(());
        }
        let Some(last) = snaps.entries().pop() else {
            self.say("Nothing to undo in this session.", Ink::Dim);
            return Ok(());
        };
        let changes = snaps.changes_since(&last.commit)?;
        if changes.is_empty() {
            snaps.undo(false, false)?; // nothing to restore: only the checkpoint goes
            let said = format!("No file changes since before “{}”. /undo again to go further back.", last.label);
            self.say(&said, Ink::Dim);
            return Ok(());
        }
        let mut list: Rich = vec![(Ink::Plain, format!("Restore the files to how they were before “{}”:", last.label))];
        for (status, path) in changes.iter().take(30) {
            let what = match status {
                'A' => "remove (added)",
                'D' => "restore (deleted)",
                _ => "restore",
            };
            list.push((Ink::Dim, format!("\n  {what:<18}")));
            list.push((Ink::Plain, path.clone()));
        }
        if changes.len() > 30 {
            list.push((Ink::Dim, format!("\n  … {} more", changes.len() - 30)));
        }
        self.renderer.info(list);
        // "No" first: Enter by habit must not put files back
        if self.choose("Undo these changes?", "", &[("No, keep them", ""), ("Yes, restore these files", "")]) != Some(1)
        {
            self.say("Kept.", Ink::Dim);
            return Ok(());
        }
        let Some(done) = self.restoring(|force| snaps.undo(false, force)) else { return Ok(()) };
        let done = done.map(|(_, changes)| changes).unwrap_or_default();
        self.note(format!(
            "the user undid the file changes made since their message “{}”; these files are back to their earlier state: \
             {}.",
            last.label,
            paths(&done)
        ))?;
        let said = format!("Undone: {} restored. The model will be told with your next message.", count(done.len()));
        self.say(&said, Ink::Ok);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_found_where_it_was_sent() {
        let user = |text: &str| json!({"role": "user", "content": [{"type": "input_text", "text": text}]});
        let items = [
            user("<context>x</context>\n\nagain"),
            json!({"role": "assistant", "content": "again"}),
            json!({"role": "user", "content": "again"}),
            user("other"),
        ];
        assert_eq!(cut_point(&items, None, "again", 0), Some(0));
        assert_eq!(cut_point(&items, None, "again", 1), Some(2));
        assert_eq!(cut_point(&items, Some(&json!({"items": 1})), "again", 0), Some(1)); // with the notes before it
        assert_eq!(cut_point(&items, Some(&json!({"items": 0})), "gone", 0), None);
    }

    #[test]
    fn long_lists_are_cut() {
        let changes: Vec<Change> = (0..23).map(|i| ('M', format!("f{i}"))).collect();
        assert!(paths(&changes).ends_with("f19 and 3 more"));
        assert_eq!((count(1), count(2)), ("1 file".into(), "2 files".into()));
    }
}
