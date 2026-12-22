//! Scripted Responses, Messages and Chat Completions services. Past its script each says "script exhausted".

use super::server::{Conn, Server};
use super::{say, text};
use rusthand_runtime::pyjson::dumps;
use serde_json::{json, Map, Value};
use std::ops::Deref;

type Make<T> = Box<dyn Fn(&Value) -> T + Send + Sync>;

/// The event sequence a streamed Responses call produces for `resp`. The final event carries usage but an empty
/// output list, so the client has to assemble the output from the completed items.
pub fn stream_events(resp: &Value) -> Vec<Value> {
    let with = |v: &Value, key: &str, value: Value| {
        let mut v = v.clone();
        v[key] = value;
        v
    };
    let mut events = vec![json!({"type": "response.created",
        "response": {"id": resp["id"], "status": "in_progress", "output": []}})];
    for (i, item) in resp["output"].as_array().unwrap().iter().enumerate() {
        events.push(json!({"type": "response.output_item.added", "output_index": i,
            "item": with(item, "status", json!("in_progress"))}));
        if item["type"] == "message" {
            for part in item["content"].as_array().unwrap() {
                events.push(json!({"type": "response.output_text.delta", "output_index": i, "delta": part["text"]}));
            }
        }
        events.push(json!({"type": "response.output_item.done", "output_index": i, "item": item}));
    }
    events.push(json!({"type": "response.completed", "response": with(resp, "output", json!([]))}));
    events
}

/// One answer of [`FakeResponses`]: output items, or a function of the request that makes them.
pub enum Output {
    Items(Vec<Value>),
    Make(Make<Vec<Value>>),
    Error(u16, Value),
}

impl From<Vec<Value>> for Output {
    fn from(items: Vec<Value>) -> Self {
        Output::Items(items)
    }
}

pub struct FakeResponses(Server);

impl FakeResponses {
    pub fn new(script: impl IntoIterator<Item = impl Into<Output>>) -> Self {
        let script: Vec<Output> = script.into_iter().map(Into::into).collect();
        FakeResponses(Server::start(move |k, request, conn| {
            let body = request.json();
            let items = match script.get(k) {
                None => vec![say("script exhausted")],
                Some(Output::Items(items)) => items.clone(),
                Some(Output::Make(make)) => make(&body),
                Some(Output::Error(status, payload)) => return conn.json(*status, payload),
            };
            let reasoning = json!({"type": "reasoning", "id": format!("rs{k}"), "summary": [],
                "encrypted_content": format!("enc{k}")});
            let resp = json!({"id": format!("resp{k}"), "status": "completed", "model": "fake",
                "output": ([vec![reasoning], items].concat()),
                "usage": {"input_tokens": 1000 + k, "input_tokens_details": {"cached_tokens": 900},
                    "output_tokens": 50, "output_tokens_details": {"reasoning_tokens": 20}}});
            if body["stream"] == true {
                conn.sse(&stream_events(&resp));
            } else {
                conn.json(200, &resp);
            }
        }))
    }
}

/// One answer of [`FakeAnthropic`].
pub enum Message {
    Blocks(Vec<Value>),
    /// Blocks, the stop reason, and its details (or null).
    Stop(Vec<Value>, &'static str, Value),
    Error(u16, Value),
    /// A stream that ends cleanly but early (no signatures, no closing events), as a dropped upstream behind a proxy
    /// looks.
    Cut(Vec<Value>),
    Make(Make<Message>),
}

impl From<Vec<Value>> for Message {
    fn from(blocks: Vec<Value>) -> Self {
        Message::Blocks(blocks)
    }
}

pub struct FakeAnthropic(Server);

impl FakeAnthropic {
    pub fn new(script: impl IntoIterator<Item = impl Into<Message>>) -> Self {
        let script: Vec<Message> = script.into_iter().map(Into::into).collect();
        FakeAnthropic(Server::start(move |k, request, conn| {
            let body = request.json();
            match script.get(k) {
                None => answer_message(&Message::Blocks(vec![text("script exhausted")]), &body, conn),
                Some(entry) => answer_message(entry, &body, conn),
            }
        }))
    }
}

fn answer_message(entry: &Message, body: &Value, conn: &mut Conn) {
    let stop_of =
        |blocks: &[Value]| if blocks.iter().any(|b| b["type"] == "tool_use") { "tool_use" } else { "end_turn" };
    let events = match entry {
        Message::Make(make) => return answer_message(&make(body), body, conn),
        Message::Error(status, payload) => return conn.json(*status, payload),
        Message::Blocks(blocks) => message_events(blocks, stop_of(blocks), &Value::Null, &body["model"]),
        Message::Stop(blocks, stop, details) => message_events(blocks, stop, details, &body["model"]),
        Message::Cut(blocks) => {
            let mut events = message_events(blocks, "end_turn", &Value::Null, &body["model"]);
            events.retain(|e| {
                e["type"] != "message_delta" && e["type"] != "message_stop" && e["delta"]["type"] != "signature_delta"
            });
            events
        }
    };
    conn.sse(&events);
}

/// The Messages API events of a reply.
pub fn message_events(blocks: &[Value], stop: &str, details: &Value, model: &Value) -> Vec<Value> {
    let mut events = vec![json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": model, "content": [],
        "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 100, "cache_creation_input_tokens": 50, "cache_read_input_tokens": 850,
            "output_tokens": 1}}})];
    for (i, b) in blocks.iter().enumerate() {
        let (start, deltas) = match b["type"].as_str().unwrap() {
            "text" => (json!({"type": "text", "text": ""}), vec![json!({"type": "text_delta", "text": b["text"]})]),
            "thinking" => (
                json!({"type": "thinking", "thinking": "", "signature": ""}),
                vec![
                    json!({"type": "thinking_delta", "thinking": b["thinking"]}),
                    json!({"type": "signature_delta", "signature": b["signature"]}),
                ],
            ),
            "tool_use" => {
                let raw = dumps(&b["input"]); // ASCII, so it can be cut anywhere
                let (first, second) = raw.split_at(raw.len() / 2);
                (
                    json!({"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}),
                    [first, second].map(|p| json!({"type": "input_json_delta", "partial_json": p})).to_vec(),
                )
            }
            _ => (b.clone(), vec![]),
        };
        events.push(json!({"type": "content_block_start", "index": i, "content_block": start}));
        for delta in deltas {
            events.push(json!({"type": "content_block_delta", "index": i, "delta": delta}));
        }
        events.push(json!({"type": "content_block_stop", "index": i}));
    }
    let mut delta = json!({"stop_reason": stop, "stop_sequence": null});
    if !details.is_null() {
        delta["stop_details"] = details.clone();
    }
    events.push(json!({"type": "message_delta", "delta": delta, "usage": {"output_tokens": 40}}));
    events.push(json!({"type": "message_stop"}));
    events
}

/// One answer of [`FakeChat`]: `{"content", "tool_calls": [[name, args, extra fields?]], "reasoning",
/// "reasoning_details"}`.
pub enum Chat {
    Stream(Value),
    /// The same as one JSON response, whatever the request asked for.
    Json(Value),
    Error(u16, Value),
    Make(Make<Chat>),
}

impl From<Value> for Chat {
    fn from(entry: Value) -> Self {
        Chat::Stream(entry)
    }
}

pub struct FakeChat(Server);

impl FakeChat {
    pub fn new(script: impl IntoIterator<Item = impl Into<Chat>>) -> Self {
        Self::with_usage(script, None)
    }

    pub fn with_usage(script: impl IntoIterator<Item = impl Into<Chat>>, usage: Option<Value>) -> Self {
        let script: Vec<Chat> = script.into_iter().map(Into::into).collect();
        FakeChat(Server::start(move |k, request, conn| {
            let body = request.json();
            let usage = usage.clone().unwrap_or_else(|| {
                json!({"prompt_tokens": 1000 + k, "completion_tokens": 30,
                    "prompt_tokens_details": {"cached_tokens": 800},
                    "completion_tokens_details": {"reasoning_tokens": 5}})
            });
            match script.get(k) {
                None => answer_chat(&Chat::Stream(json!({"content": "script exhausted"})), k, &body, usage, conn),
                Some(entry) => answer_chat(entry, k, &body, usage, conn),
            }
        }))
    }
}

fn answer_chat(entry: &Chat, k: usize, body: &Value, usage: Value, conn: &mut Conn) {
    let calls = |e: &Value| e["tool_calls"].as_array().cloned().unwrap_or_default();
    let finish = |e: &Value| if calls(e).is_empty() { "stop" } else { "tool_calls" };
    let extended = |mut v: Value, extra: &Value| {
        v.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_else(Map::new));
        v
    };
    let chunk = |delta: Value| json!({"choices": [{"index": 0, "delta": delta}]});
    match entry {
        Chat::Make(make) => answer_chat(&make(body), k, body, usage, conn),
        Chat::Error(status, payload) => conn.json(*status, payload),
        Chat::Json(e) => {
            let mut msg = json!({"role": "assistant", "content": e["content"]});
            let made: Vec<Value> = (calls(e).iter().enumerate())
                .map(|(n, t)| {
                    let v = json!({"id": format!("call_{k}_{n}"), "type": "function",
                        "function": {"name": t[0], "arguments": dumps(&t[1])}});
                    extended(v, &t[2])
                })
                .collect();
            if !made.is_empty() {
                msg["tool_calls"] = made.into();
            }
            conn.json(
                200,
                &json!({"model": body["model"], "usage": usage,
                    "choices": [{"index": 0, "message": msg, "finish_reason": finish(e)}]}),
            );
        }
        Chat::Stream(e) => {
            let mut chunks = Vec::new();
            for (from, to) in [("reasoning", "reasoning_content"), ("reasoning_details", "reasoning_details")] {
                if !e[from].is_null() {
                    chunks.push(chunk(json!({ to: e[from] })));
                }
            }
            if e["content"].as_str().is_some_and(|c| !c.is_empty()) {
                chunks.push(chunk(json!({"role": "assistant", "content": e["content"]})));
            }
            for (n, t) in calls(e).iter().enumerate() {
                let raw = dumps(&t[1]);
                let (first, rest) = raw.split_at(raw.len().min(5));
                let start = json!({"index": n, "id": format!("call_{k}_{n}"), "type": "function",
                    "function": {"name": t[0], "arguments": first}});
                chunks.push(chunk(json!({"tool_calls": [extended(start, &t[2])]})));
                chunks.push(chunk(json!({"tool_calls": [{"index": n, "function": {"arguments": rest}}]})));
            }
            chunks.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish(e)}]}));
            chunks.push(json!({"choices": [], "usage": usage, "model": body["model"]}));
            conn.head(200, &[("Content-Type", "text/event-stream")]);
            chunks.iter().for_each(|c| conn.event(None, &dumps(c)));
            conn.event(None, "[DONE]");
        }
    }
}

macro_rules! is_a_server {
    ($($name:ident),*) => { $(
        impl Deref for $name {
            type Target = Server;
            fn deref(&self) -> &Server {
                &self.0
            }
        }
    )* };
}
is_a_server!(FakeResponses, FakeAnthropic, FakeChat);
