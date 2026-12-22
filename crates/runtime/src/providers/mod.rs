//! Model providers: how the transcript is sent to an API and how the reply is added back to it.
//!
//! Each provider keeps the transcript in its own API's native format, so what the model edits in transcript.json is
//! what is sent. The agent loop only uses the [`Provider`] trait, and a provider reaches the agent only through
//! [`Host`].

pub mod anthropic;
pub mod chat;
pub mod convert;
pub mod responses;

use crate::errors::{retry_after, CallError, HttpStatusError};
use crate::http::{self, Request};
use crate::net::Abort;
use crate::pyjson;
use crate::util::{py_str, truthy, uuid_text};
use serde_json::{json, Map, Value};
use std::io::BufRead;
use std::sync::Arc;
use std::time::Duration;

pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CHAT: &str = "openai-chat";
pub const COPILOT: &str = "copilot";
/// In the order they are offered.
pub const NAMES: [&str; 4] = [RESPONSES, CHAT, ANTHROPIC, COPILOT];

pub(crate) const IMAGE_REMOVED: &str =
    "[harness] an attached image was removed because the API rejected it as invalid image data]";

/// What one call sends: the agent's state, borrowed.
pub struct Call<'a> {
    pub cfg: &'a Value,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [Value],
    pub session_id: &'a str,
    /// Message counts of the last requests (Claude's cache points).
    pub request_ends: &'a [usize],
    /// The secret, when there is one, and whose it is: "chatgpt", "google", "api_key" or "none".
    pub token: Option<&'a str>,
    pub credential: &'a str,
}

impl Call<'_> {
    pub fn api_base(&self) -> &str {
        self.cfg["api_base"].as_str().unwrap_or_default().trim_end_matches('/')
    }

    /// The longest silence before a call is given up.
    fn timeout(&self) -> Duration {
        let ms = self.cfg["stream_idle_timeout_ms"].as_f64().unwrap_or(300_000.0);
        Duration::from_secs_f64((ms / 1000.0).clamp(0.001, 1e9))
    }

    fn session_uuid(&self) -> String {
        uuid_text(self.session_id).unwrap_or_else(|| self.session_id.to_string())
    }

    fn json_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        if let Some(token) = self.token {
            headers.push(("Authorization".into(), format!("Bearer {token}")));
        }
        headers
    }
}

/// Sends a message into the running response; whether it was taken.
pub type Steer = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// What a provider needs from the agent while a call runs.
pub trait Host {
    /// The request exactly as it is about to go out; `key` names its item list, and `cache_points` the items sent
    /// with a prompt-cache breakpoint on their last block (Claude).
    fn sending(&mut self, body: &Value, key: &str, cache_points: &[usize]) -> Result<(), CallError>;
    /// A streamed event, in the Responses names the display understands.
    fn on_stream(&mut self, kind: &str, data: &Value) -> Result<(), CallError>;
    fn check_cancel(&self) -> Result<(), CallError>;
    /// A new handle that cancelling the turn uses to cut this call; the last one is let go.
    fn new_abort(&mut self) -> Abort;
    /// The service has begun to answer: a failure from here on is the stream's, not the request's.
    fn response_started(&mut self, started: bool);
    /// How this attempt goes out: "http" or "websocket".
    fn transport(&mut self, name: &'static str);
    /// WebSocket mode did not work: use HTTP for the rest of the session.
    fn fallback_http(&mut self, detail: &str);
    /// Whether someone is typing at an interface, and WebSocket mode has not been given up.
    fn steerable(&self) -> bool;
    /// How to send a message into the running response; `None` when it is over.
    fn set_steer(&mut self, steer: Option<Steer>);
    /// Whether the service refused `stream_options` before.
    fn no_stream_options(&self) -> bool;
    fn set_no_stream_options(&mut self);
}

/// A normalized response. `usage` is in the Responses shape (input_tokens incl. cached,
/// input_tokens_details.cached_tokens / cache_write_tokens, output_tokens).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reply {
    /// Provider-native output.
    pub output: Value,
    pub usage: Value,
    /// "completed" or "incomplete".
    pub status: Value,
    pub incomplete_details: Value,
    pub model: Value,
    pub refusal: Value,
    pub stop_reason: Value,
    /// Anthropic: thinking blocks the API dropped (e.g. after edits).
    pub input_transformations: Value,
    /// Messages the response took in while it ran.
    pub steered: Vec<String>,
    /// (model, usage, status, incomplete_details) of the responses before the last in a steered chain, each to be
    /// accounted for like this one.
    pub earlier: Vec<Reply>,
    /// Messages the request had (Claude): where the next request may put a cache point.
    pub request_len: Option<usize>,
    pub latency_s: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub call_id: Value,
    pub name: Option<String>,
    /// JSON text.
    pub arguments: String,
    /// Why it must not be run, if so.
    pub invalid: Option<String>,
}

/// What a reply adds to the transcript, the tool calls in it, and its text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Digest {
    pub items: Vec<Value>,
    pub calls: Vec<ToolCall>,
    pub text: String,
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    /// Empty when there is no default: `api_base` has to be set.
    fn api_base(&self) -> &'static str;
    fn api_key_env(&self) -> &'static str;
    /// What an image is called in this API's transcript format (fills `{image_part}` in the prompt).
    fn image_part(&self) -> &'static str;
    /// A user message from Responses-style parts (input_text / input_image).
    fn user(&self, parts: &[Value]) -> Value;
    /// Append a harness note or status line where the API allows one.
    fn add_note(&self, items: &mut Vec<Value>, model: &str, text: &str);
    fn tool_result(&self, call_id: &Value, output: &str) -> Value;
    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> Digest;
    /// Call IDs that have no result yet (after an interrupt).
    fn open_calls(&self, items: &[Value]) -> Vec<Value>;
    /// Give every call without a result an error result in place (after a crash); returns how many.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize;
    /// Recovery after the API rejects an image; returns how many were taken out.
    fn strip_images(&self, items: &mut [Value]) -> usize;
    /// Recovery after the API rejects earlier reasoning; returns how many pieces were taken out.
    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize;
    /// One model call.
    fn send(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError>;
}

pub fn get(name: Option<&str>) -> Result<Box<dyn Provider>, String> {
    match name.filter(|n| !n.is_empty()).unwrap_or(RESPONSES) {
        RESPONSES => Ok(Box::new(responses::Responses)),
        CHAT => Ok(Box::new(chat::Chat)),
        ANTHROPIC => Ok(Box::new(anthropic::Anthropic)),
        COPILOT => Err("the GitHub Copilot provider is not ported yet (PLAN.md, Phase 10)".into()),
        other => Err(format!("unknown provider '{other}'; choose one of {}", NAMES.join(", "))),
    }
}

/// The name a request carries for `model`. `accounts` (config "accounts") maps a gateway prefix to one account behind
/// it; LiteLLM names that deployment `<prefix without its dash>/<model>@<account>`: {"gw-": "team-a"} sends
/// gw-gpt-6-astra as gw/gpt-6-astra@team-a. Everything else (display, price, context window) keeps the configured
/// name; a model under no listed prefix goes as it is.
pub fn deployment(cfg: &Value) -> String {
    let name = if truthy(&cfg["model"]) { py_str(&cfg["model"]) } else { String::new() };
    for (prefix, account) in cfg["accounts"].as_object().into_iter().flatten() {
        if let (false, true, Some(rest)) = (prefix.is_empty(), truthy(account), name.strip_prefix(prefix.as_str())) {
            if !rest.is_empty() {
                return format!("{}/{rest}@{}", prefix.trim_end_matches('-'), py_str(account));
            }
        }
    }
    name
}

/// `cfg[key]` as Python's `bool(cfg.get(key, default))`.
pub(crate) fn flag(cfg: &Value, key: &str, default: bool) -> bool {
    cfg.get(key).map_or(default, truthy)
}

/// A number as Python's `int()` reads it; `None` when it is absent, zero or no number.
pub(crate) fn whole(v: &Value) -> Option<i64> {
    let n = v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str()?.trim().parse().ok());
    n.filter(|n| *n != 0)
}

/// `v` as text when it is a string that is not empty.
pub(crate) fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// The entries of a list; none when it is not one.
pub(crate) fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// `v` with one field set.
pub(crate) fn with(v: &Value, key: &str, value: Value) -> Value {
    let mut v = v.clone();
    v[key] = value;
    v
}

/// The fields of `v` that `keep` accepts, in their order.
pub(crate) fn filtered(v: &Value, keep: impl Fn(&str) -> bool) -> Value {
    let kept: Map<String, Value> =
        v.as_object().into_iter().flatten().filter(|(k, _)| keep(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
    Value::Object(kept)
}

/// The fields of `v` named in `keys`, in that order.
pub(crate) fn picked(v: &Value, keys: &[&str]) -> Value {
    let kept: Map<String, Value> = keys.iter().filter_map(|k| Some((k.to_string(), v.get(*k)?.clone()))).collect();
    Value::Object(kept)
}

/// The text of a reply's content.
pub(crate) fn reply_text(content: &Value) -> String {
    joined(content, &["text", "output_text"])
}

/// Content as plain text, whatever format its parts are in.
pub(crate) fn plain(content: &Value) -> String {
    joined(content, &["text", "input_text", "output_text"])
}

fn joined(content: &Value, kinds: &[&str]) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let parts = list(content).iter().filter(|p| p["type"].as_str().is_some_and(|t| kinds.contains(&t)));
    parts.filter_map(|p| p["text"].as_str()).collect()
}

/// (media type, base64 data) from a data: URL.
pub(crate) fn data_url(url: &str) -> Option<(&str, &str)> {
    url.strip_prefix("data:")?.split_once(";base64,")
}

/// Whether a source block is one the Messages API takes. Checks the schema, not the payload.
pub(crate) fn valid_image_source(source: &Value) -> bool {
    match source["type"].as_str() {
        Some("url") => text(&source["url"]).is_some(),
        Some("base64") => {
            matches!(source["media_type"].as_str(), Some("image/png" | "image/jpeg" | "image/gif" | "image/webp"))
                && text(&source["data"]).is_some()
        }
        _ => false,
    }
}

/// Take pieces out of every item's content list: `replace` returns what goes in place of a part, or `None` to keep it.
pub(crate) fn replace_parts(items: &mut [Value], replace: impl Fn(&Value) -> Option<Value>) -> usize {
    let mut removed = 0;
    for part in items.iter_mut().filter_map(|it| it.get_mut("content")?.as_array_mut()).flatten() {
        if let Some(new) = replace(part) {
            removed += 1;
            *part = new;
        }
    }
    removed
}

/// What a POST came back with.
pub(crate) enum Posted<T> {
    Stream(T),
    Json(Value),
}

/// POST a JSON body; read a stream when one was asked for (the ChatGPT route sends no Content-Type), else JSON.
pub(crate) fn post<T>(
    call: &Call,
    host: &mut dyn Host,
    url: &str,
    headers: Vec<(String, String)>,
    body: &Value,
    read: impl FnOnce(Box<dyn BufRead + Send>, &mut dyn Host) -> Result<T, CallError>,
) -> Result<Posted<T>, CallError> {
    let raw = pyjson::dumps(body);
    let abort = host.new_abort();
    let request = Request { url, headers, body: Some(raw.as_bytes()), timeout: call.timeout(), abort: Some(&abort) };
    let response = http::send(request)?;
    let wait = retry_after(response.headers.get("Retry-After"));
    if !response.ok() {
        let status = response.status;
        let body = response.text().unwrap_or_default();
        return Err(CallError::Status(HttpStatusError { status, body, retry_after: wait }));
    }
    host.response_started(true);
    let kind = response.headers.get("Content-Type").unwrap_or_default();
    if kind.contains("event-stream") || (truthy(&body["stream"]) && !kind.contains("json")) {
        return match read(response.body, host) {
            Err(CallError::Stream(mut failure)) => {
                failure.retry_after = failure.retry_after.or(wait);
                Err(CallError::Stream(failure))
            }
            done => done.map(Posted::Stream),
        };
    }
    http::json(&response.bytes()?).map(Posted::Json).map_err(CallError::Unreadable)
}

/// An `error` body in the shape every service uses.
pub(crate) fn error_body(error: Value) -> String {
    pyjson::dumps(&json!({ "error": error }))
}
