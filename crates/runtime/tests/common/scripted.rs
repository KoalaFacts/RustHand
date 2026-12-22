//! A provider whose calls are scripted in the test, for what happens around a call (retries, summaries).

use rusthand_runtime::errors::CallError;
use rusthand_runtime::providers::{responses::Responses, Call, Digest, Host, Provider, Reply};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

type Step = Box<dyn FnOnce(&Call, &mut dyn Host) -> Result<Reply, CallError> + Send>;

/// What a call was given.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub items: Vec<Value>,
    pub prompt: String,
    pub tools: usize,
    pub cfg: Value,
}

/// The transcript is in the Responses format. Each call takes the next step; none left is a test's mistake.
#[derive(Clone, Default)]
pub struct Scripted {
    steps: Arc<Mutex<VecDeque<Step>>>,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl Scripted {
    pub fn then(&self, step: impl FnOnce(&Call, &mut dyn Host) -> Result<Reply, CallError> + Send + 'static) -> &Self {
        self.steps.lock().unwrap().push_back(Box::new(step));
        self
    }

    pub fn fail(&self, times: usize, error: CallError) -> &Self {
        for _ in 0..times {
            let error = error.clone();
            self.then(move |_, _| Err(error));
        }
        self
    }

    pub fn answer(&self, output: Vec<Value>) -> &Self {
        self.then(move |_, _| Ok(reply(output)))
    }

    pub fn sent(&self) -> Vec<Sent> {
        self.sent.lock().unwrap().clone()
    }
}

/// A completed response.
pub fn reply(output: Vec<Value>) -> Reply {
    let usage = json!({"input_tokens": 100, "output_tokens": 20});
    Reply { output: output.into(), status: "completed".into(), usage, ..Reply::default() }
}

impl Provider for Scripted {
    fn name(&self) -> &'static str {
        Responses.name()
    }

    fn api_base(&self) -> &'static str {
        Responses.api_base()
    }

    fn api_key_env(&self) -> &'static str {
        Responses.api_key_env()
    }

    fn image_part(&self) -> &'static str {
        Responses.image_part()
    }

    fn user(&self, parts: &[Value]) -> Value {
        Responses.user(parts)
    }

    fn add_note(&self, items: &mut Vec<Value>, model: &str, text: &str) {
        Responses.add_note(items, model, text);
    }

    fn tool_result(&self, call_id: &Value, output: &str) -> Value {
        Responses.tool_result(call_id, output)
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> Digest {
        Responses.digest(reply, keep_reasoning)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<Value> {
        Responses.open_calls(items)
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        Responses.pair_calls(items, text)
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        Responses.strip_images(items)
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        Responses.strip_reasoning(items)
    }

    fn send(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError> {
        self.sent.lock().unwrap().push(Sent {
            items: call.items.to_vec(),
            prompt: call.prompt.into(),
            tools: call.tools.len(),
            cfg: call.cfg.clone(),
        });
        let step = self.steps.lock().unwrap().pop_front().expect("one more scripted call");
        step(call, host)
    }
}
