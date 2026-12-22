//! OpenAI Responses API (also the ChatGPT sign-in route). The transcript is the `input` item list.

use super::*;
use crate::errors::{pattern, url_host};
use crate::sse::{self, check_json_reply, read_stream, OutputItems};
use crate::util::{dev_message, text_part, user_message};
use crate::wsclient::{Options, WebSocket, WsError};
use std::collections::VecDeque;
use std::sync::Mutex;

pub struct Responses;

/// Output items go back without their IDs: with store=false nothing refers to them, and an upstream that pools
/// connections rejects an ID minted on another connection.
fn has_unsent_id(item: &Value) -> bool {
    matches!(item["type"].as_str(), Some("message" | "reasoning" | "function_call")) && item.get("id").is_some()
}

impl Responses {
    /// The request. With a ChatGPT sign-in (`plan`) streaming is required and an output limit is refused.
    pub fn body(&self, call: &Call, plan: bool) -> Value {
        let cfg = call.cfg;
        // With store=false a reasoning item verifies only by its encrypted content, so one without it (cut off, or
        // written by hand) would fail every later request; it stays in the transcript.
        let sendable = call.items.iter().filter(|it| it["type"] != "reasoning" || truthy(&it["encrypted_content"]));
        let input: Vec<Value> =
            sendable.map(|it| if has_unsent_id(it) { filtered(it, |k| k != "id") } else { it.clone() }).collect();
        let effort = if truthy(&cfg["reasoning_effort"]) { cfg["reasoning_effort"].clone() } else { json!("medium") };
        let mut body = json!({
            "model": deployment(cfg), "instructions": call.prompt, "input": input, "tools": call.tools,
            "parallel_tool_calls": flag(cfg, "parallel_tool_calls", true),
            "reasoning": {"effort": effort},
            "store": false, "include": ["reasoning.encrypted_content"],
            "stream": flag(cfg, "stream", true) || plan,
        });
        if !cfg["service_tier"].is_null() {
            body["service_tier"] = cfg["service_tier"].clone();
        }
        if truthy(&cfg["reasoning_summary"]) {
            body["reasoning"]["summary"] = cfg["reasoning_summary"].clone();
        }
        if flag(cfg, "prompt_cache_key", true) {
            body["prompt_cache_key"] = call.session_id.into();
        }
        if let (Some(limit), false) = (whole(&cfg["max_output_tokens"]), plan) {
            body["max_output_tokens"] = limit.into();
        }
        body
    }

    /// Whether a call goes over the WebSocket mode, where a message typed while the model works steers the running
    /// response (`response.steer`) instead of waiting for the next call. Only for an interface someone types into
    /// (the host says so), and by default only where it exists: the GPT-6 family at OpenAI itself.
    /// `mid_turn_steering`: "auto", true or false.
    pub fn steerable(&self, cfg: &Value) -> bool {
        pattern!(FAMILY, r"^gpt-(?:[6-9]|\d{2,})(?:[.\-]|$)");
        match &cfg["mid_turn_steering"] {
            Value::Bool(on) => *on,
            Value::String(s) if s == "on" || s == "off" => s == "on",
            _ => {
                let model = cfg["model"].as_str().unwrap_or_default().to_lowercase();
                url_host(cfg["api_base"].as_str().unwrap_or_default()) == "api.openai.com"
                    && FAMILY.is_match(model.rsplit('/').next().unwrap_or_default())
            }
        }
    }

    /// One model call over a WebSocket, steerable while it runs. A message the person sends meanwhile goes out as
    /// `response.steer`; once accepted, the service ends the response at its current item and continues in a new one
    /// that has the message. The responses of such a chain come back as one: their output items in order, with each
    /// steered message as a user message where it went in (`steered` lists them, so the agent takes them out of its
    /// inbox), and the last one's status and usage (the host counts the others'). A response that ends in a tool call
    /// is not continued by the service: what was steered at it stays in the inbox for the next call.
    fn send_ws(
        &self,
        call: &Call,
        host: &mut dyn Host,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<Reply, WsFailure> {
        host.transport("websocket");
        let abort = host.new_abort();
        let options = Options {
            headers: headers.to_vec(),
            timeout: call.timeout(),
            abort: Some(&abort),
            proxy: crate::net::proxy_for(url),
            ..Options::default()
        };
        let address = url.strip_prefix("http").map_or(url.to_string(), |rest| format!("ws{rest}"));
        let ws = Arc::new(WebSocket::connect(&address, options).map_err(WsFailure::Connect)?);
        host.response_started(true);
        let mut request = filtered(body, |k| k != "stream" && k != "background");
        request["type"] = "response.create".into();
        let state = Arc::new(Mutex::new(Steering { open: true, ..Steering::default() }));
        let (socket, shared) = (ws.clone(), state.clone());
        // before the request: a message typed at once is not lost
        host.set_steer(Some(Arc::new(move |text| {
            let mut state = lock(&shared);
            if !state.open {
                return false;
            }
            if state.current.is_none() {
                state.early.push(text.to_string()); // before the response has an id: sent as soon as it has one
                return true;
            }
            state.send(&socket, text)
        })));
        let done = match ws.send_json(&request) {
            Ok(()) => receive(self, host, &ws, &state).map_err(WsFailure::Call),
            Err(e) => Err(WsFailure::Connect(e)),
        };
        lock(&state).open = false;
        host.set_steer(None);
        ws.close();
        done
    }
}

/// The WebSocket did not get as far as the request, or the call itself failed.
enum WsFailure {
    Connect(WsError),
    Call(CallError),
}

/// Messages on their way into the running response.
#[derive(Default)]
struct Steering {
    /// The running response's id, once it has one.
    current: Option<Value>,
    /// Sent, not yet answered.
    pending: VecDeque<String>,
    /// Taken in: the next response of the chain has them.
    accepted: Vec<String>,
    /// Typed before the response had an id.
    early: Vec<String>,
    open: bool,
}

impl Steering {
    fn send(&mut self, ws: &WebSocket, text: &str) -> bool {
        let event = json!({"type": "response.steer", "previous_response_id": self.current, "input": text});
        if ws.send_json(&event).is_err() {
            return false; // not steered: it waits in the inbox for the next call
        }
        self.pending.push_back(text.to_string());
        true
    }
}

fn lock(state: &Mutex<Steering>) -> std::sync::MutexGuard<'_, Steering> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn receive(api: &Responses, host: &mut dyn Host, ws: &WebSocket, state: &Mutex<Steering>) -> Result<Reply, CallError> {
    let mut output: Vec<Value> = Vec::new();
    let mut steered: Vec<String> = Vec::new();
    let mut items = OutputItems::default();
    let mut last: Option<Value> = None;
    let mut streaming = true; // a response of the chain is under way
    loop {
        let event = ws
            .recv_json()
            .map_err(|e| CallError::Interrupted(format!("the WebSocket closed before the response finished ({e})")))?;
        let Some(d) = event.filter(Value::is_object) else { continue };
        let kind = d["type"].as_str().unwrap_or_default().to_string();
        let mut ended = false;
        match kind.as_str() {
            "response.steer.accepted" => {
                let mut state = lock(state);
                let taken = state.pending.pop_front();
                state.accepted.extend(taken);
            }
            "response.steer.failed" => {
                lock(state).pending.pop_front();
            }
            _ => {
                if kind == "response.created" {
                    let mut state = lock(state);
                    if state.current.is_some() {
                        // a continuation: it carries what was steered in
                        output.extend(state.accepted.iter().map(|t| api.user(&[text_part(t)])));
                        steered.append(&mut state.accepted);
                    }
                    state.current = Some(d["response"]["id"].clone());
                    for text in std::mem::take(&mut state.early) {
                        state.send(ws, &text);
                    }
                    drop(state);
                    items = OutputItems::default();
                    streaming = true;
                }
                host.on_stream(&kind, &d)?;
                match kind.as_str() {
                    "response.output_item.done" => items.push(&d),
                    "response.completed" | "response.incomplete" => {
                        let done = Value::Object(items.finish(&d));
                        output.extend_from_slice(list(&done["output"]));
                        if let Some(earlier) = last.replace(done) {
                            host.account(reply_of(earlier));
                        }
                        streaming = false;
                        ended = true;
                    }
                    _ => {
                        if let Some(failure) = sse::failure(&kind, &d, || pyjson::dumps(&d)) {
                            return Err(failure.into());
                        }
                    }
                }
            }
        }
        if !streaming && (ended || kind.starts_with("response.steer.")) {
            let mut state = lock(state);
            let done = last.as_ref().unwrap_or(&Value::Null);
            let calls = list(&done["output"]).iter().any(|it| it["type"] == "function_call");
            if calls || (state.pending.is_empty() && state.accepted.is_empty()) {
                state.open = false; // what is left waits in the inbox
                state.current = None;
                break;
            }
            // else a steer is still to be answered, or its continuation is still to come
        }
    }
    Ok(Reply { output: output.into(), steered, ..reply_of(last.unwrap_or_default()) })
}

/// A Responses object as the agent takes it.
fn reply_of(mut resp: Value) -> Reply {
    let mut take = |key: &str| resp.get_mut(key).map(Value::take).unwrap_or_default();
    Reply {
        output: take("output"),
        usage: take("usage"),
        status: take("status"),
        incomplete_details: take("incomplete_details"),
        model: take("model"),
        refusal: take("refusal"),
        ..Reply::default()
    }
}

impl Provider for Responses {
    fn name(&self) -> &'static str {
        RESPONSES
    }

    fn api_base(&self) -> &'static str {
        "https://api.openai.com/v1"
    }

    fn api_key_env(&self) -> &'static str {
        "OPENAI_API_KEY"
    }

    fn image_part(&self) -> &'static str {
        "an input_image part"
    }

    fn user(&self, parts: &[Value]) -> Value {
        user_message(parts.to_vec())
    }

    fn add_note(&self, items: &mut Vec<Value>, _model: &str, text: &str) {
        items.push(dev_message(text));
    }

    fn tool_result(&self, call_id: &Value, output: &str) -> Value {
        json!({"type": "function_call_output", "call_id": call_id, "output": output})
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> Digest {
        let mut digest = Digest::default();
        for it in list(&reply.output) {
            let kept = match it["type"].as_str() {
                Some("reasoning") if keep_reasoning && truthy(&it["encrypted_content"]) => {
                    picked(it, &["type", "id", "summary", "encrypted_content", "content"])
                }
                Some("reasoning") => continue,
                Some("message") if it["role"] == "user" => it.clone(), // steered in mid-turn: the person's words
                Some("message") => {
                    digest.text += &reply_text(&it["content"]);
                    json!({"type": "message", "role": it.get("role").cloned().unwrap_or("assistant".into()),
                        "id": it["id"], "content": it.get("content").cloned().unwrap_or(json!([]))})
                }
                Some("function_call") => {
                    digest.calls.push(ToolCall {
                        call_id: it["call_id"].clone(),
                        name: it["name"].as_str().map(String::from),
                        arguments: text(&it["arguments"]).unwrap_or("{}").to_string(),
                        invalid: None,
                    });
                    picked(it, &["type", "id", "call_id", "name", "arguments"])
                }
                _ => it.clone(),
            };
            digest.items.push(kept);
        }
        digest
    }

    fn open_calls(&self, items: &[Value]) -> Vec<Value> {
        let of = |kind: &'static str| items.iter().filter(move |i| i["type"] == kind).map(|i| &i["call_id"]);
        let answered: Vec<&Value> = of("function_call_output").collect();
        of("function_call").filter(|id| !answered.contains(id)).cloned().collect()
    }

    /// Each output goes after the run of calls and outputs its call belongs to.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let open = self.open_calls(items);
        let mut out = Vec::with_capacity(items.len() + open.len());
        let mut pending: Vec<Value> = Vec::new();
        let mut added = 0;
        let mut close = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
            added += pending.len();
            out.extend(pending.drain(..).map(|id| self.tool_result(&id, text)));
        };
        for it in items.drain(..) {
            let call = it["type"] == "function_call";
            if !call && it["type"] != "function_call_output" {
                close(&mut pending, &mut out);
            }
            if call && open.contains(&it["call_id"]) {
                pending.push(it["call_id"].clone());
            }
            out.push(it);
        }
        close(&mut pending, &mut out);
        *items = out;
        added
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        replace_parts(items, |p| (p["type"] == "input_image").then(|| text_part(IMAGE_REMOVED)))
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        crate::images::strip_reasoning_items(items)
    }

    fn send(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError> {
        let body = self.body(call, call.credential == "chatgpt");
        let mut headers = call.json_headers();
        if flag(call.cfg, "prompt_cache_key", true) {
            // Session affinity: without this header the ChatGPT sign-in route sends each call to a different cache.
            headers.push(("session_id".into(), call.session_uuid()));
        }
        let url = format!("{}/responses", call.api_base());
        host.sending(&body, "input", &[])?;
        if host.steerable() && self.steerable(call.cfg) {
            match self.send_ws(call, host, &url, &headers, &body) {
                Ok(reply) => return Ok(reply),
                Err(WsFailure::Call(e)) => return Err(e),
                Err(WsFailure::Connect(WsError::Handshake { status, body, headers }))
                    if status == 401 || status == 429 || status >= 500 =>
                {
                    let wait = retry_after(headers.get("Retry-After"));
                    return Err(CallError::Status(HttpStatusError { status, body, retry_after: wait }));
                }
                Err(WsFailure::Connect(WsError::Handshake { status, .. })) => {
                    host.fallback_http(&format!("WebSocket mode refused (HTTP {status})."));
                }
                Err(WsFailure::Connect(e)) => {
                    host.check_cancel()?;
                    // Corporate proxies or firewalls often block WebSocket upgrades; HTTP may still pass.
                    host.fallback_http(&format!("WebSocket connection failed ({e})."));
                }
            }
        }
        host.transport("http");
        host.response_started(false);
        let read = |lines, host: &mut dyn Host| read_stream(lines, &mut |kind, data| host.on_stream(kind, data));
        let (Posted::Stream(out) | Posted::Json(out)) = post(call, host, &url, headers, &body, read)?;
        // read_stream returns only a completed or incomplete response; a service that ignored "stream" (or a JSON
        // route) answers with one object, which must be one too.
        let whole = check_json_reply(out, |d| {
            matches!(d["status"].as_str(), Some("completed" | "incomplete"))
                && d.get("output").is_none_or(Value::is_array)
        })?;
        Ok(reply_of(whole))
    }
}
