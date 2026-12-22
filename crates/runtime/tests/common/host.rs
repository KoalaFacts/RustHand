//! A [`Host`] that records what a provider tells it.

use rusthand_runtime::errors::CallError;
use rusthand_runtime::net::Abort;
use rusthand_runtime::providers::{Host, Reply, Steer};
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub struct FakeHost {
    pub sent: Vec<(Value, String, Vec<usize>)>,
    pub events: Vec<(String, Value)>,
    pub transports: Vec<&'static str>,
    pub fallbacks: Vec<String>,
    pub accounted: Vec<Reply>,
    pub steerable: bool,
    pub no_stream_options: bool,
    /// Where the running call can be reached from another thread.
    pub live: Live,
}

#[derive(Clone, Default)]
pub struct Live(Arc<Mutex<(Abort, bool, Option<Steer>)>>);

impl Live {
    /// Cancel the call, as another thread does.
    pub fn cancel(&self) {
        let abort = {
            let mut state = self.0.lock().unwrap();
            state.1 = true;
            state.0.clone()
        };
        abort.abort();
    }

    pub fn steer(&self, text: &str) -> bool {
        let steer = self.0.lock().unwrap().2.clone();
        steer.is_some_and(|steer| steer(text))
    }
}

impl Host for FakeHost {
    fn sending(&mut self, body: &Value, key: &str, cache_points: &[usize]) -> Result<(), CallError> {
        self.sent.push((body.clone(), key.into(), cache_points.to_vec()));
        Ok(())
    }

    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), CallError> {
        self.check_cancel()?;
        self.events.push((kind.into(), data.clone()));
        Ok(())
    }

    fn check_cancel(&self) -> Result<(), CallError> {
        if self.live.0.lock().unwrap().1 {
            Err(CallError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn new_abort(&mut self) -> Abort {
        let mut state = self.live.0.lock().unwrap();
        state.0 = Abort::default();
        state.0.clone()
    }

    fn response_started(&mut self, _started: bool) {}

    fn transport(&mut self, name: &'static str) {
        self.transports.push(name);
    }

    fn fallback_http(&mut self, detail: &str) {
        self.steerable = false;
        self.fallbacks.push(detail.into());
    }

    fn steerable(&self) -> bool {
        self.steerable
    }

    fn set_steer(&mut self, steer: Option<Steer>) {
        self.live.0.lock().unwrap().2 = steer;
    }

    fn account(&mut self, earlier: Reply) {
        self.accounted.push(earlier);
    }

    fn no_stream_options(&self) -> bool {
        self.no_stream_options
    }

    fn set_no_stream_options(&mut self) {
        self.no_stream_options = true;
    }
}
