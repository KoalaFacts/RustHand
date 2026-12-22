//! Opt-in progress communication; reminders ride existing model requests, never start their own.

use std::time::Instant;

pub const PROMPT: &str = "
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
";
pub const REMINDER: &str = "[harness] The user hasn't heard from you in a while. As you continue, keep them updated \
when there's something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't narrate \
internal deliberation or invent progress. If work remains, include the update with your next tool call in the same \
response.";
const SILENT_RESPONSES: u32 = 5;
const SILENT_SECONDS: f64 = 60.0;
const MAX_REMINDERS: u32 = 3;

/// One user turn's silence budget. Tool output and reasoning are not user-facing progress reports.
pub struct Reminder {
    clock: Box<dyn Fn() -> f64 + Send>,
    since: f64,
    pub silent: u32,
    pub sent: u32,
}

impl Default for Reminder {
    fn default() -> Self {
        let start = Instant::now();
        Reminder::with_clock(move || start.elapsed().as_secs_f64())
    }
}

impl Reminder {
    /// A reminder on a clock of the caller's (seconds, never going back).
    pub fn with_clock(clock: impl Fn() -> f64 + Send + 'static) -> Self {
        Reminder { since: clock(), clock: Box::new(clock), silent: 0, sent: 0 }
    }

    /// Take in a response's text: what the person saw, if anything.
    pub fn observe(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.silent += 1;
        } else {
            self.since = (self.clock)();
            self.silent = 0;
            self.sent = 0;
        }
    }

    /// The reminder to add to the next request, when one is due.
    pub fn note(&mut self) -> Option<&'static str> {
        if self.silent == 0 || self.sent >= MAX_REMINDERS {
            return None;
        }
        let now = (self.clock)();
        if self.silent < SILENT_RESPONSES && now - self.since < SILENT_SECONDS {
            return None;
        }
        self.sent += 1;
        // Re-arm from this reminder, not from the original update, so time-based reminders cannot pile up.
        self.silent = 0;
        self.since = now;
        Some(REMINDER)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn the_texts_are_upstreams() {
        assert_eq!(
            crate::util::sha(PROMPT.as_bytes()),
            "09b753398feb13122e8a2b08e3d81a4c478489f8443d6a9851be0fd5e66836be"
        );
        assert_eq!(
            crate::util::sha(REMINDER.as_bytes()),
            "772fac37ff02c4a8fef046bfede2eb73a6364fa994dc043c842ff430b213a7e5"
        );
    }

    #[test]
    fn reminders_wait_for_silence_rearm_and_stop_after_three() {
        let time = Arc::new(Mutex::new(0.0));
        let clock = time.clone();
        let mut r = Reminder::with_clock(move || *clock.lock().unwrap());
        *time.lock().unwrap() = 100.0;
        assert_eq!(r.note(), None); // no reminder before the first response
        r.observe("");
        assert_eq!(r.note(), Some(REMINDER)); // elapsed time after at least one silent response
        assert_eq!(r.note(), None);
        for n in 0..2 {
            for _ in 0..4 {
                r.observe("  ");
                assert_eq!(r.note(), None);
            }
            r.observe("");
            assert_eq!(r.note(), Some(REMINDER));
            assert_eq!(r.sent, n + 2);
        }
        for _ in 0..10 {
            r.observe("");
            *time.lock().unwrap() += 60.0;
            assert_eq!(r.note(), None);
        }
        r.observe("Found the cause; checking the fix.");
        assert_eq!((r.sent, r.silent), (0, 0));
        *time.lock().unwrap() += 59.0;
        r.observe("");
        assert_eq!(r.note(), None);
        *time.lock().unwrap() += 1.0;
        assert_eq!(r.note(), Some(REMINDER));
    }
}
