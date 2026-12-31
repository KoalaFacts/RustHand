//! Scripted stand-ins for the services the runtime talks to, over real HTTP and WebSocket on this machine.
//! No test ever calls a real model API.
#![allow(dead_code)] // each test binary uses its own part

pub mod auth;
pub mod host;
pub mod programs;
pub mod providers;
pub mod scripted;
pub mod server;
pub mod session;
pub mod ws;

use serde_json::{json, Value};

/// A Responses tool call.
pub fn call(name: &str, k: u32, args: Value) -> Value {
    json!({"type": "function_call", "id": format!("fc_{name}_{k}"), "call_id": format!("call_{name}_{k}"),
        "name": name, "arguments": rusthand_runtime::pyjson::dumps(&args)})
}

/// A Responses assistant message.
pub fn say(text: &str) -> Value {
    json!({"type": "message", "id": "msg1", "role": "assistant", "status": "completed",
        "content": [{"type": "output_text", "text": text, "annotations": []}]})
}

/// Anthropic content blocks.
pub fn text(t: &str) -> Value {
    json!({"type": "text", "text": t})
}

pub fn thinking(t: &str, signature: &str) -> Value {
    json!({"type": "thinking", "thinking": t, "signature": signature})
}

pub fn tool_use(name: &str, n: u32, input: Value) -> Value {
    json!({"type": "tool_use", "id": format!("toolu_{name}_{n}"), "name": name, "input": input})
}
