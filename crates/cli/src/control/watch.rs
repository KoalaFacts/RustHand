//! Another RustHand (the terminal, a second server) may run a turn of this session: it holds the session's lock, and
//! what it does goes into the journal. Here it is followed. Also here: the suggestion of a next question.

use super::{history, locked, Controller, State};
use rusthand_runtime::util::{now, read_json, truthy, write_json, FileLock};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// How often the journal is looked at.
const EVERY: Duration = Duration::from_millis(500);

/// Whether a process has the session's lock. It is let go at once here.
pub(super) fn is_locked(session: &Path) -> bool {
    matches!(FileLock::take(&session.join(".state").join("session.lock")), Ok(None))
}

pub(super) fn journal_size(session: &Path) -> u64 {
    std::fs::metadata(session.join("log").join("journal.jsonl")).map_or(0, |about| about.len())
}

/// Watch for as long as the controller is there.
pub(super) fn start(controller: &Arc<Controller>) {
    let own: Weak<Controller> = Arc::downgrade(controller);
    std::thread::spawn(move || loop {
        std::thread::sleep(EVERY);
        let Some(own) = own.upgrade().filter(|own| !own.closed()) else { return };
        own.look();
    });
}

impl Controller {
    /// What this process wrote to the journal is not another's work.
    pub(super) fn mine(&self, state: &mut State) {
        state.journal_size = journal_size(&self.dir);
    }

    /// When the journal has grown while nothing runs here, listeners get the session again as it now is ("external"),
    /// with whether that turn still runs. Once it ends, this agent takes up its transcript, so the next message here
    /// goes on from it.
    fn look(&self) {
        let mut state = locked(&self.state);
        let size = journal_size(&self.dir);
        let was = state.elsewhere;
        if state.agent.is_none() || size == state.journal_size && !was {
            return;
        }
        let still = is_locked(&self.dir);
        if size == state.journal_size && still == was {
            return;
        }
        self.forget_suggestion(false);
        let shown = history(&self.dir);
        (state.journal_size, state.elsewhere, state.elsewhere_since) = (size, still, None);
        if still {
            let asked = shown.iter().rev().find(|event| event["type"] == "user" && !truthy(&event["queued"]));
            state.elsewhere_since = asked.and_then(|event| event["at"].as_f64()).or_else(|| Some(now()));
        } else if let State { agent: Some(agent), fresh, .. } = &mut *state {
            let _ = agent.sync(); // a problem with the files is told when the next turn meets it
            *fresh = *fresh && agent.items.is_empty();
        }
        let event =
            json!({"type": "external", "state": self.describe(&state), "history": shown, "done": was && !still});
        drop(state);
        self.events.emit(&event);
    }

    // ---- the next question ------------------------------------------------------------------------------------------ //
    /// No suggestion for the last turn any more; with `persist`, not after a restart either.
    pub(super) fn forget_suggestion(&self, persist: bool) {
        self.suggestions.cancel(None);
        locked(&self.events.flow).suggestion_turn = None;
        let path = self.dir.join(".state").join("workbench.json");
        if let (true, Ok(Some(Value::Object(mut marker)))) = (persist, read_json(&path)) {
            if marker.shift_remove("turn_id").is_some() {
                let _ = write_json(&path, &marker.into());
            }
        }
    }

    /// What the person might ask next, after the turn that [`Controller::state`] names in "suggestion_turn": what is
    /// known of it, or a request in the background whose end is an event. `cancel`: none for this turn.
    pub fn suggest(&self, turn: &str, cancel: bool) -> Value {
        let none = |status: &str| json!({"turn": turn, "status": status, "text": ""});
        let state = locked(&self.state);
        if turn.is_empty() || locked(&self.events.flow).suggestion_turn.as_deref() != Some(turn) {
            return none("stale");
        }
        if cancel {
            self.suggestions.cancel(Some(turn));
            return none("cancelled");
        }
        let wanted = state.cfg.get("next_question").is_some_and(|on| *on == true);
        if self.closed() || state.agent.is_none() || state.elsewhere || !wanted {
            return none("disabled");
        }
        let cfg = state.cfg.clone().into();
        self.suggestions.request(turn, &cfg, &history(&self.dir)).unwrap_or_else(|_| none("failed"))
    }
}
