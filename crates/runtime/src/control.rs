//! What other threads can do to a running turn: stop it, and send it messages.

use crate::errors::CallError;
use crate::net::Abort;
use crate::proc::Killer;
use crate::providers::Steer;
use serde_json::Value;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A message the person sent while a turn was running, with its image parts.
pub type Message = (String, Vec<Value>);

/// A handle on a running [`crate::agent::Agent`]. Clones share it.
#[derive(Clone, Default)]
pub struct Control(Arc<Shared>);

#[derive(Default)]
struct Shared {
    running: Mutex<Running>,
    cancelled: Condvar,
    inbox: Mutex<Inbox>,
}

/// Who stopped a turn.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stop {
    Person,
    /// The time it may take was up.
    Time,
}

#[derive(Default)]
struct Running {
    stopped: Option<Stop>,
    /// The running bash command.
    command: Option<Killer>,
    /// The model call under way.
    call: Option<Abort>,
}

#[derive(Default)]
struct Inbox {
    messages: Vec<Message>,
    /// While a steerable call runs: sends a message into it.
    steer: Option<Steer>,
}

impl Control {
    fn running(&self) -> MutexGuard<'_, Running> {
        self.0.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn inbox(&self) -> MutexGuard<'_, Inbox> {
        self.0.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop the running turn: cut the model's response and kill the running command. The turn ends with
    /// [`CallError::Cancelled`].
    pub fn cancel(&self) {
        self.stop(Stop::Person);
    }

    /// Stop the turn as [`Control::cancel`] does, because its time is up.
    pub fn time_out(&self) {
        self.stop(Stop::Time);
    }

    fn stop(&self, by: Stop) {
        let (command, call) = {
            let mut running = self.running();
            running.stopped.get_or_insert(by); // the first one is the reason
            (running.command.clone(), running.call.clone())
        };
        self.0.cancelled.notify_all();
        if let Some(command) = command {
            command.kill();
        }
        if let Some(call) = call {
            call.abort();
        }
    }

    pub fn reset(&self) {
        self.running().stopped = None;
    }

    pub fn stopped_by(&self) -> Option<Stop> {
        self.running().stopped
    }

    pub fn is_cancelled(&self) -> bool {
        self.stopped_by().is_some()
    }

    pub fn check(&self) -> Result<(), CallError> {
        if self.is_cancelled() {
            Err(CallError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Wait, or stop waiting when the turn is cancelled.
    pub fn sleep(&self, seconds: f64) -> Result<(), CallError> {
        let end = Instant::now() + Duration::from_secs_f64(seconds.clamp(0.0, 1e9));
        let mut running = self.running();
        while running.stopped.is_none() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            running = self.0.cancelled.wait_timeout(running, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        Err(CallError::Cancelled)
    }

    /// The command that a cancel has to kill; it is killed at once when the turn was already cancelled.
    pub fn set_command(&self, command: Option<Killer>) {
        let kill = {
            let mut running = self.running();
            running.command = command.clone();
            running.stopped.is_some()
        };
        if let (true, Some(command)) = (kill, command) {
            command.kill();
        }
    }

    /// The call that a cancel has to cut; it is cut at once when the turn was already cancelled.
    pub(crate) fn set_call(&self, call: Option<Abort>) {
        let cut = {
            let mut running = self.running();
            running.call = call.clone();
            running.stopped.is_some()
        };
        if let (true, Some(call)) = (cut, call) {
            call.abort();
        }
    }

    pub(crate) fn set_steer(&self, steer: Option<Steer>) {
        self.inbox().steer = steer;
    }

    /// Keep a whole message for the next call. Only messages without images use the live steering transport.
    pub fn queue_message(&self, text: &str, images: Vec<Value>) {
        let steer = {
            let mut inbox = self.inbox();
            inbox.messages.push((text.to_string(), images));
            // Do not let a later text steer overtake an image waiting for the next call.
            let waiting = inbox.messages.iter().any(|(_, images)| !images.is_empty());
            inbox.steer.clone().filter(|_| !waiting)
        };
        if let Some(steer) = steer {
            steer(text);
        }
    }

    /// Take a text the running response took in out of the inbox.
    pub(crate) fn delivered(&self, text: &str) {
        let mut inbox = self.inbox();
        if let Some(i) = inbox.messages.iter().position(|(t, images)| t == text && images.is_empty()) {
            inbox.messages.remove(i);
        }
    }

    /// Take back the latest matching message, unless the live transport may already have it.
    pub fn unqueue(&self, text: &str) -> bool {
        let mut inbox = self.inbox();
        let Some(i) = inbox.messages.iter().rposition(|(t, _)| t == text) else { return false };
        if inbox.steer.is_some() && inbox.messages[i].1.is_empty() {
            return false;
        }
        inbox.messages.remove(i);
        true
    }

    /// Take queued messages with their images, in delivery order.
    pub fn take_pending(&self, limit: Option<usize>) -> Vec<Message> {
        let mut inbox = self.inbox();
        let n = limit.unwrap_or(usize::MAX).min(inbox.messages.len());
        inbox.messages.drain(..n).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_cancel_ends_a_wait_and_reaches_what_is_registered_later() {
        let control = Control::default();
        control.sleep(0.01).unwrap();
        let other = control.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            other.cancel();
        });
        let start = Instant::now();
        assert_eq!(control.sleep(30.0), Err(CallError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(5));
        let late = Abort::default();
        control.set_call(Some(late.clone()));
        assert!(late.is_aborted());
        control.reset();
        assert_eq!(control.check(), Ok(()));
    }

    #[test]
    fn the_first_to_stop_a_turn_is_the_reason() {
        let control = Control::default();
        control.cancel();
        control.time_out();
        assert_eq!(control.stopped_by(), Some(Stop::Person));
        control.reset();
        control.time_out();
        control.cancel();
        assert_eq!((control.stopped_by(), control.check()), (Some(Stop::Time), Err(CallError::Cancelled)));
    }

    #[test]
    fn image_messages_wait_whole_and_later_text_does_not_overtake_them() {
        let control = Control::default();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let seen = sent.clone();
        control.set_steer(Some(Arc::new(move |text| {
            seen.lock().unwrap().push(text.to_string());
            true
        })));
        let image = json!({"type": "input_image"});
        control.queue_message("same", vec![]);
        control.queue_message("same", vec![image.clone()]);
        control.delivered("same");
        control.queue_message("after the screenshot", vec![]);
        assert_eq!(*sent.lock().unwrap(), ["same"]);
        let pending = control.take_pending(None);
        assert_eq!(pending, [("same".into(), vec![image.clone()]), ("after the screenshot".into(), vec![])]);
        control.queue_message("withdraw", vec![image]);
        assert!(control.unqueue("withdraw")); // an image was never handed to the live transport
        assert!(control.take_pending(None).is_empty() && !control.unqueue("withdraw"));
        control.queue_message("sent", vec![]);
        assert!(!control.unqueue("sent"));
    }
}
