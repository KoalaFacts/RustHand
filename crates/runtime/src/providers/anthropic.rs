//! Claude through the Messages API. The transcript is the `messages` list (assistant turns are kept exactly as
//! returned, thinking blocks and signatures included).
//!
//! Adaptive thinking without block_binding (thinking blocks are kept with their signatures, and an edited transcript
//! keeps them as it keeps reasoning items on GPT), the model's maximum output, harness notes as mid-conversation
//! system messages, and prompt-cache breakpoints where the last requests ended. Upstream uses Anthropic's Python SDK;
//! this is its wire format, streaming included (D4).

use super::*;
use crate::calltrace::mark_cache_points;
use crate::errors::{pattern, NetKind};
use crate::images::image_mime;
use crate::sse::iter_sse;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

pub struct Anthropic;

/// max_output_tokens null = the model's maximum
const MAX_TOKENS: i64 = 128_000;
/// The API's limit per request, the top-level automatic breakpoint included.
const CACHE_BREAKPOINTS: usize = 4;
/// Models that take mid-conversation system messages; the others get harness notes as user text.
const SYSTEM_MESSAGES: &[&str] = &[
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-sonnet-5-5",
    "claude-haiku-5-5",
    "claude-fable-5-2",
    "claude-fable-5-1",
    "claude-fable-5",
    "claude-mythos",
];
const NO_ADAPTIVE_THINKING: &[&str] = &[
    "claude-haiku-4-5",
    "claude-sonnet-4-5",
    "claude-opus-4-5",
    "claude-opus-4-1",
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-3",
];
const VERSION: &str = "2023-06-01";
const VERTEX_VERSION: &str = "vertex-2023-10-16";

/// The Claude model name inside a gateway's (my-gateway-claude-opus-5-5 -> claude-opus-5-5).
fn claude_name(model: &str) -> &str {
    model.find("claude-").map_or(model, |i| &model[i..])
}

pub fn takes_system(model: &str) -> bool {
    pattern!(NEWER, r"^claude-(?:opus|sonnet|haiku|fable)-(?:[6-9]|\d{2,})");
    let name = claude_name(model).to_lowercase();
    SYSTEM_MESSAGES.iter().any(|m| name.starts_with(m)) || NEWER.is_match(&name)
}

/// Where a Vertex AI address leads: (root, project, location).
pub fn vertex_parts(base: &str) -> Option<(&str, &str, &str)> {
    pattern!(VERTEX, r"^(https?://[^/]+/v1)/projects/([^/]+)/locations/([^/]+)/?$");
    let (_, [root, project, location]) = VERTEX.captures(base)?.extract();
    Some((root, project, location))
}

fn is_result(block: &Value) -> bool {
    block["type"] == "tool_result"
}

fn is_thinking(block: &Value) -> bool {
    matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking"))
}

/// The blocks of an assistant's (or a user's) content list.
fn blocks_of<'a>(items: &'a [Value], role: &'static str) -> impl Iterator<Item = &'a Value> {
    items.iter().filter(move |i| i["role"] == role).flat_map(|i| list(&i["content"]))
}

/// What of the transcript can go out; the transcript itself keeps everything. The API rejects a thinking block
/// without its signature (a reply cut off mid-thinking), redacted thinking without data and an empty text block, and a
/// message left with no content; any of them would fail every later request of the session.
fn sendable(items: &[Value]) -> Vec<Value> {
    let ok = |b: &Value| match b["type"].as_str() {
        Some("thinking") => truthy(&b["signature"]),
        Some("redacted_thinking") => truthy(&b["data"]),
        Some("text") => truthy(&b["text"]),
        _ => true,
    };
    let clean = |m: &Value| match &m["content"] {
        Value::Array(content) => {
            let kept: Vec<Value> = content.iter().filter(|b| ok(b)).cloned().collect();
            (!kept.is_empty()).then(|| with(m, "content", kept.into()))
        }
        content => truthy(content).then(|| m.clone()),
    };
    items.iter().filter_map(clean).collect()
}

/// Consecutive user messages made only of tool results go out as one; the transcript keeps one per result. Anthropic's
/// API joins them itself. An Anthropic-compatible endpoint that does not finds the later results of parallel calls
/// missing from the message after the calls and refuses every request of the session.
fn joined_results(messages: Vec<Value>) -> Vec<Value> {
    let results = |m: &Value| {
        let content = list(&m["content"]);
        m["role"] == "user" && !content.is_empty() && content.iter().all(is_result)
    };
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for m in messages {
        match out.last_mut() {
            Some(last) if results(&m) && results(last) => {
                let more = list(&m["content"]).to_vec();
                last["content"].as_array_mut().into_iter().for_each(|c| c.extend(more.clone()));
            }
            _ => out.push(m),
        }
    }
    out
}

/// A path as Python's `repr` shows a string.
fn quoted(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => out.extend(['\\', c]),
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Resolve a local image block only on the wire, so a bad attachment cannot poison later turns. `None`: the block is
/// already what the API takes.
fn materialize_image(block: &Value, workdir: &Path) -> Option<Value> {
    if valid_image_source(&block["source"]) {
        return None;
    }
    let mut out = match read_image(&block["path"], workdir) {
        Ok((mime, data)) => json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}),
        Err(why) => json!({"type": "text", "text": format!("[harness] image not sent: {why}")}),
    };
    if let Some(mark) = block.get("cache_control") {
        out["cache_control"] = mark.clone();
    }
    Some(out)
}

fn read_image(path: &Value, workdir: &Path) -> Result<(&'static str, String), String> {
    let raw = text(path).ok_or("missing or invalid source and no local image path.")?;
    if raw.contains('\0') {
        return Err("local image path contains a NUL byte.".into());
    }
    let path = match raw.strip_prefix('~') {
        Some("") => crate::brand::user_home(),
        Some(rest) if rest.starts_with(std::path::is_separator) => {
            crate::brand::user_home().join(rest.trim_start_matches(std::path::is_separator))
        }
        _ => workdir.join(raw), // an absolute path replaces the workdir
    };
    // Pipes and devices can block a model call indefinitely; only regular files are attachments.
    if !path.is_file() {
        return Err(format!("{} does not exist or is not a regular file.", quoted(raw)));
    }
    let read = || -> std::io::Result<Option<(&'static str, String)>> {
        let mut file = std::fs::File::open(&path)?;
        let mut data = Vec::new();
        file.by_ref().take(12).read_to_end(&mut data)?;
        let Some(mime) = image_mime(&data) else { return Ok(None) };
        file.read_to_end(&mut data)?;
        Ok(Some((mime, STANDARD.encode(&data))))
    };
    match read() {
        Ok(Some(image)) => Ok(image),
        Ok(None) => Err(format!("{} is not a supported PNG, JPEG, GIF or WEBP image.", quoted(raw))),
        Err(e) => Err(format!("could not read {}: {e}", quoted(raw))),
    }
}

/// Apply `change` to every image block of a message, those inside tool results included. Returns how many changed.
fn replace_images(content: &mut Value, change: &dyn Fn(&Value) -> Option<Value>) -> usize {
    let mut changed = 0;
    for block in content.as_array_mut().into_iter().flatten() {
        if block["type"] == "image" {
            if let Some(new) = change(block) {
                *block = new;
                changed += 1;
            }
        } else if is_result(block) {
            changed += replace_images(&mut block["content"], change);
        }
    }
    changed
}

impl Anthropic {
    /// Messages that get an explicit prompt-cache breakpoint: where each of the last three requests ended.
    ///
    /// The top-level automatic breakpoint caches every request whole, but a read only finds an entry written at an
    /// earlier breakpoint within about 20 blocks. When the transcript is edited near its end (the model swapping
    /// images in and out through transcript.json), the last request's entry no longer matches and the edit is usually
    /// further back than that, so the whole prefix would be written again at the cache-write price. A breakpoint where
    /// each earlier request ended leaves an entry from before the edit. Breakpoints already in the transcript count
    /// against the API's limit.
    pub fn cache_points(ends: &[usize], messages: &[Value]) -> Vec<usize> {
        let cacheable = |m: &Value| {
            let role = matches!(m["role"].as_str(), Some("user" | "assistant"));
            let Some(last) = m["content"].as_array().and_then(|c| c.last()) else { return false };
            let empty = last["type"] == "text" && !truthy(&last["text"]);
            role && last.is_object() && !is_thinking(last) && !empty && last.get("cache_control").is_none()
        };
        let marked = messages.iter().flat_map(|m| list(&m["content"])).filter(|b| b.get("cache_control").is_some());
        let room = (CACHE_BREAKPOINTS - 1).saturating_sub(marked.count());
        let mut ends = ends.to_vec();
        ends.sort_unstable();
        ends.dedup();
        let mut points: Vec<usize> = Vec::new();
        for end in ends.into_iter().rev() {
            if points.len() >= room {
                break;
            }
            // the final message has the automatic breakpoint
            let found = (0..end.min(messages.len().saturating_sub(1))).rev().find(|i| cacheable(&messages[*i]));
            points.extend(found.filter(|i| !points.contains(i)));
        }
        points.sort_unstable();
        points
    }

    /// The request, without the cache points.
    pub fn params(&self, call: &Call) -> Value {
        let cfg = call.cfg;
        let model = cfg["model"].as_str().unwrap_or_default();
        let old = NO_ADAPTIVE_THINKING.iter().any(|m| claude_name(model).starts_with(m));
        let max_tokens = whole(&cfg["max_output_tokens"]).unwrap_or(if old { 64_000 } else { MAX_TOKENS });
        let mut messages = joined_results(sendable(call.items));
        let workdir = Path::new(text(&cfg["workdir"]).unwrap_or("/app"));
        for m in &mut messages {
            replace_images(&mut m["content"], &|block| materialize_image(block, workdir));
        }
        // A system message must precede an assistant message or end the list. One that does not (the person's next
        // message, or an item the model appended to its transcript, follows it), and every one on a model that takes
        // none, goes as user text on the wire; the transcript keeps it as it is.
        let system = takes_system(model);
        for i in 0..messages.len() {
            let placed = system && messages.get(i + 1).is_none_or(|next| next["role"] == "assistant");
            if messages[i]["role"] == "system" && !placed {
                messages[i]["role"] = "user".into();
            }
        }
        // Streamed requests: tool inputs stream as generated; they are validated before running.
        let tool = |t: &Value| {
            json!({"name": t["name"], "description": t["description"], "input_schema": t["parameters"],
                "eager_input_streaming": true})
        };
        let mut params = json!({
            "model": deployment(cfg), "max_tokens": max_tokens, "system": call.prompt, "messages": messages,
            "tools": call.tools.iter().map(tool).collect::<Vec<_>>(), "cache_control": {"type": "ephemeral"},
        });
        let effort = &cfg["reasoning_effort"];
        let effort = if truthy(effort) { py_str(effort) } else { "medium".into() };
        if !old && (effort == "none" || effort == "off") {
            // Claude has no "none" effort: thinking is turned off instead
            params["thinking"] = json!({"type": "disabled"});
        } else if !old {
            params["thinking"] = json!({"type": "adaptive"});
            if truthy(&cfg["reasoning_summary"]) {
                params["thinking"]["display"] = "summarized".into();
            }
            params["output_config"] = json!({ "effort": effort });
        }
        if !flag(cfg, "parallel_tool_calls", true) {
            params["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
        }
        params
    }

    /// Assemble a streamed message, passing its events on in the Responses names the display understands.
    pub fn read_stream(&self, lines: impl BufRead, host: &mut dyn Host) -> Result<Value, CallError> {
        let mut message = Value::Null;
        let mut inputs: HashMap<usize, String> = HashMap::new();
        for event in iter_sse(lines) {
            let (name, data) = event?;
            match name.as_deref() {
                None | Some("ping") => continue,
                Some("error") => return Err(CallError::status(200, data)), // an error after the HTTP 200
                Some(_) if data.is_empty() => continue,
                Some(_) => {}
            }
            let d = pyjson::loads(&data).map_err(|e| CallError::Unreadable(e.to_string()))?;
            let index = d["index"].as_u64().unwrap_or(0) as usize;
            let nothing = json!({});
            match d["type"].as_str().unwrap_or_default() {
                "message_start" => {
                    message = d["message"].clone();
                    if !message["content"].is_array() {
                        message["content"] = json!([]);
                    }
                    host.check_cancel()?;
                }
                _ if message.is_null() => {
                    return Err(CallError::Unreadable("the stream did not begin with message_start".into()));
                }
                "content_block_start" => {
                    let block = &d["content_block"];
                    message["content"].as_array_mut().into_iter().for_each(|c| c.push(block.clone()));
                    if block["type"] == "thinking" {
                        host.on_stream("response.reasoning_summary_part.added", &nothing)?;
                    }
                }
                "content_block_delta" => {
                    let delta = &d["delta"];
                    let Some(block) = message["content"].get_mut(index) else { continue };
                    let mut add = |key: &str| {
                        let piece = delta[key].as_str().unwrap_or_default();
                        block[key] = (block[key].as_str().unwrap_or_default().to_string() + piece).into();
                        json!({ "delta": piece })
                    };
                    match delta["type"].as_str().unwrap_or_default() {
                        "text_delta" => {
                            let seen = add("text");
                            host.on_stream("response.output_text.delta", &seen)?;
                        }
                        "thinking_delta" => {
                            let seen = add("thinking");
                            host.on_stream("response.reasoning_summary_text.delta", &seen)?;
                        }
                        kind => {
                            match kind {
                                "signature_delta" => block["signature"] = delta["signature"].clone(),
                                "input_json_delta" => {
                                    let piece = delta["partial_json"].as_str().unwrap_or_default();
                                    inputs.entry(index).or_default().push_str(piece);
                                }
                                "citations_delta" => match block["citations"].as_array_mut() {
                                    Some(all) => all.push(delta["citation"].clone()),
                                    None => block["citations"] = json!([delta["citation"]]),
                                },
                                _ => {}
                            }
                            host.check_cancel()?;
                        }
                    }
                }
                "content_block_stop" => {
                    let thinking = message["content"][index]["type"] == "thinking";
                    let kind =
                        if thinking { "response.reasoning_summary_part.done" } else { "response.output_item.done" };
                    host.on_stream(kind, &nothing)?;
                }
                "message_delta" => {
                    for (key, value) in d["delta"].as_object().into_iter().flatten() {
                        message[key] = value.clone();
                    }
                    for key in ["context_management", "input_transformations"] {
                        if !d[key].is_null() {
                            message[key] = d[key].clone();
                        }
                    }
                    // cumulative totals: they replace, and one that is left out keeps its value
                    for (key, value) in d["usage"].as_object().into_iter().flatten().filter(|(_, v)| !v.is_null()) {
                        message["usage"][key] = value.clone();
                    }
                    host.check_cancel()?;
                }
                "message_stop" => {
                    host.on_stream("response.completed", &nothing)?;
                    break; // the last event: what the connection does after it does not matter
                }
                _ => host.check_cancel()?,
            }
        }
        for (index, raw) in inputs.into_iter().filter(|(_, raw)| !raw.is_empty()) {
            let input = partial_json(&raw).map_err(|e| {
                CallError::Unreadable(format!("the model sent a tool call whose input is not JSON ({e})"))
            })?;
            message["content"][index]["input"] = input;
        }
        if !truthy(&message["stop_reason"]) {
            // A stream cut before message_delta (a dropped connection, a proxy that closes cleanly on an upstream
            // failure) leaves a message with no stop reason, often a thinking block without its signature. It is not a
            // reply; retry rather than keep it.
            host.check_cancel()?;
            return Err(CallError::Interrupted("the stream ended before message_stop (no stop_reason)".into()));
        }
        Ok(message)
    }
}

/// JSON that may have been cut off: what is complete of it. An unfinished string or number is left out, and so is a
/// key without its value.
fn partial_json(raw: &str) -> Result<Value, String> {
    let whole = pyjson::loads(raw);
    match whole {
        Ok(v) => return Ok(v),
        Err(e) if !e.is_eof() => return Err(e.to_string()),
        Err(_) => {}
    }
    // Cut back to each place where a value ended, last first, and close what is open there.
    let (mut open, mut in_string, mut escaped) = (Vec::new(), false, false);
    let mut ends = Vec::new();
    for (i, c) in raw.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => {
                    in_string = false;
                    ends.push((i + 1, open.clone()));
                }
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' | '[' => {
                open.push(if c == '{' { '}' } else { ']' });
                ends.push((i + 1, open.clone()));
            }
            '}' | ']' => {
                open.pop();
                ends.push((i + 1, open.clone()));
            }
            c if c.is_ascii_alphanumeric() => ends.push((i + 1, open.clone())),
            _ => {}
        }
    }
    for (end, open) in ends.into_iter().rev() {
        let closed: String = raw[..end].chars().chain(open.into_iter().rev()).collect();
        if let Ok(v) = pyjson::loads(&closed) {
            return Ok(v);
        }
    }
    Err("nothing of it is complete".into())
}

impl Provider for Anthropic {
    fn name(&self) -> &'static str {
        ANTHROPIC
    }

    fn api_base(&self) -> &'static str {
        "https://api.anthropic.com"
    }

    fn api_key_env(&self) -> &'static str {
        "ANTHROPIC_API_KEY"
    }

    fn image_part(&self) -> &'static str {
        "an image block"
    }

    fn user(&self, parts: &[Value]) -> Value {
        let part = |p: &Value| {
            let image = p["image_url"].as_str().filter(|_| p["type"] == "input_image").and_then(data_url);
            match image {
                Some((media, data)) => {
                    json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}})
                }
                None => json!({"type": "text", "text": p.get("text").cloned().unwrap_or("".into())}),
            }
        };
        json!({"role": "user", "content": parts.iter().map(part).collect::<Vec<_>>()})
    }

    /// A mid-conversation system message where the model takes one: only after a user message (one right after a
    /// system message is merged into it). Anywhere else the note is user text.
    fn add_note(&self, items: &mut Vec<Value>, model: &str, text: &str) {
        let system = takes_system(model);
        match items.last_mut() {
            Some(last) if system && last["role"] == "system" && last["content"].is_string() => {
                last["content"] = format!("{}\n{text}", last["content"].as_str().unwrap_or_default()).into();
            }
            Some(last) if system && last["role"] == "user" => items.push(json!({"role": "system", "content": text})),
            // After the tool results, earlier copies left in place: append-only, so later thinking stays valid.
            _ => items.push(json!({"role": "user", "content": [{"type": "text", "text": text}]})),
        }
    }

    fn tool_result(&self, call_id: &Value, output: &str) -> Value {
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]})
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> Digest {
        let present = |b: &Value| {
            let kept = b.as_object().into_iter().flatten().filter(|(_, v)| !v.is_null());
            Value::Object(kept.map(|(k, v)| (k.clone(), v.clone())).collect())
        };
        let blocks: Vec<Value> =
            list(&reply.output).iter().filter(|b| keep_reasoning || !is_thinking(b)).map(present).collect();
        let cut = matches!(reply.stop_reason.as_str(), Some("max_tokens" | "refusal"));
        let call = |b: &Value| ToolCall {
            call_id: b["id"].clone(),
            name: b["name"].as_str().map(String::from),
            arguments: pyjson::dumps(&b["input"]),
            invalid: cut.then(|| "the response was cut off before this call was complete; it was not run".to_string()),
        };
        Digest {
            calls: blocks.iter().filter(|b| b["type"] == "tool_use").map(call).collect(),
            text: blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect(),
            items: if blocks.is_empty() { vec![] } else { vec![json!({"role": "assistant", "content": blocks})] },
        }
    }

    fn open_calls(&self, items: &[Value]) -> Vec<Value> {
        let answered: Vec<&Value> =
            blocks_of(items, "user").filter(|b| is_result(b)).map(|b| &b["tool_use_id"]).collect();
        let calls = blocks_of(items, "assistant").filter(|b| b["type"] == "tool_use").map(|b| &b["id"]);
        calls.filter(|id| !answered.contains(id)).cloned().collect()
    }

    /// Missing results go in a user message right after their assistant message. On the wire it is joined with the
    /// results that follow, and the API merges it with a user message after it, so the tool_result blocks come first,
    /// as they must.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let missing = self.open_calls(items);
        let mut out = Vec::with_capacity(items.len() + 1);
        let mut added = 0;
        for it in items.drain(..) {
            let calls = blocks_of(std::slice::from_ref(&it), "assistant").filter(|b| b["type"] == "tool_use");
            let results: Vec<Value> = calls
                .filter(|b| missing.contains(&b["id"]))
                .map(|b| json!({"type": "tool_result", "tool_use_id": b["id"], "content": text, "is_error": true}))
                .collect();
            out.push(it);
            if !results.is_empty() {
                added += results.len();
                out.push(json!({"role": "user", "content": results}));
            }
        }
        *items = out;
        added
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        let removed = |_: &Value| Some(json!({"type": "text", "text": IMAGE_REMOVED}));
        items.iter_mut().filter_map(|it| it.get_mut("content")).map(|c| replace_images(c, &removed)).sum()
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let mut removed = 0;
        for it in items.iter_mut().filter(|it| it["role"] == "assistant") {
            if let Some(content) = it.get_mut("content").and_then(Value::as_array_mut) {
                let before = content.len();
                content.retain(|b| !is_thinking(b));
                removed += before - content.len();
            }
        }
        removed
    }

    fn send(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError> {
        let Some(token) = call.token else {
            let variable = text(&call.cfg["api_key_env"]).unwrap_or(self.api_key_env());
            let error = json!({"type": "authentication_error", "message": format!("set {variable}")});
            return Err(CallError::status(401, error_body(error)));
        };
        let base = match call.api_base() {
            "" => self.api_base(),
            base => base,
        };
        let params = self.params(call);
        let messages = list(&params["messages"]);
        let points = Anthropic::cache_points(call.request_ends, messages);
        host.sending(&params, "messages", &points)?;
        let mut wire = with(&params, "messages", mark_cache_points(messages, &points).into());
        wire["stream"] = true.into();
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Accept".into(), "application/json".into()),
            ("anthropic-version".into(), VERSION.into()),
        ];
        let url = if call.cfg["auth"] == "google" {
            // Vertex AI puts the model in the path and the API version in the body.
            let Some((root, project, location)) = vertex_parts(base) else {
                let why = format!(
                    "{base} is not a Vertex AI address like \
                     https://aiplatform.googleapis.com/v1/projects/<project>/locations/global"
                );
                return Err(CallError::status(400, error_body(json!({ "message": why }))));
            };
            headers.push(("Authorization".into(), format!("Bearer {token}")));
            let model = py_str(&wire["model"]);
            wire = filtered(&wire, |k| k != "model");
            wire["anthropic_version"] = VERTEX_VERSION.into();
            format!(
                "{root}/projects/{project}/locations/{location}/publishers/anthropic/models/{model}:streamRawPredict"
            )
        } else {
            headers.push(("X-Api-Key".into(), token.into()));
            format!("{base}/v1/messages?beta=true")
        };
        let read = |lines, host: &mut dyn Host| self.read_stream(lines, host);
        let data = match post(call, host, &url, headers, &wire, read) {
            Ok(Posted::Stream(data) | Posted::Json(data)) => data,
            Err(CallError::Network(e)) if e.kind != NetKind::Local => {
                host.check_cancel()?; // a stream closed by a cancel surfaces as some transport error
                return Err(CallError::Network(e));
            }
            Err(e) => return Err(e),
        };
        if !truthy(&data["stop_reason"]) {
            return Err(CallError::Interrupted("the stream ended before message_stop (no stop_reason)".into()));
        }
        let usage = &data["usage"];
        let count = |key: &str| whole(&usage[key]).unwrap_or(0);
        let (read, written) = (count("cache_read_input_tokens"), count("cache_creation_input_tokens"));
        let stop = &data["stop_reason"];
        let full = matches!(stop.as_str(), Some("max_tokens" | "model_context_window_exceeded"));
        let refused = stop == "refusal";
        let mut details = json!({ "reason": stop });
        if truthy(&data["stop_details"]) {
            details["stop_details"] = data["stop_details"].clone();
        }
        let refusal = match truthy(&data["stop_details"]) {
            true => data["stop_details"].clone(),
            false => json!({"type": "refusal"}),
        };
        Ok(Reply {
            output: if truthy(&data["content"]) { data["content"].clone() } else { json!([]) },
            model: data["model"].clone(),
            stop_reason: stop.clone(),
            status: if full { "incomplete" } else { "completed" }.into(),
            incomplete_details: if full || refused { details } else { Value::Null },
            refusal: if refused { refusal } else { Value::Null },
            input_transformations: data["input_transformations"].clone(),
            usage: json!({"input_tokens": count("input_tokens") + read + written,
                "input_tokens_details": {"cached_tokens": read, "cache_write_tokens": written},
                "output_tokens": count("output_tokens"),
                "output_tokens_details": {"reasoning_tokens": 0}}),
            request_len: Some(messages.len()),
            ..Reply::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected values are what the parser in Anthropic's SDK gives.
    #[test]
    fn cut_off_json_keeps_what_is_complete() {
        for (raw, want) in [
            (r#"{"command": "ec"#, json!({})),
            (r#"{"a":1,"b"#, json!({"a": 1})),
            (r#"{"a":1,"b":"#, json!({"a": 1})),
            (r#"{"a": tr"#, json!({})),
            (r#"{"a": -"#, json!({})),
            (r#"{"a": [1, "x"#, json!({"a": [1]})),
            (r#"{"a": {"b": "c""#, json!({"a": {"b": "c"}})),
            (r#"{"a": "x","#, json!({"a": "x"})),
            (r#"{"a": "}\"]"#, json!({})),
            ("[", json!([])),
        ] {
            assert_eq!(partial_json(raw).unwrap(), want, "{raw}");
        }
        assert!(partial_json("nope").is_err() && partial_json("").is_err());
    }

    #[test]
    fn python_quoting() {
        assert_eq!(quoted(r"C:\a b.png"), r"'C:\\a b.png'");
        assert_eq!(quoted("it's"), "\"it's\"");
    }

    #[test]
    fn vertex_addresses() {
        let base = "https://aiplatform.googleapis.com/v1/projects/p/locations/global/";
        assert_eq!(vertex_parts(base), Some(("https://aiplatform.googleapis.com/v1", "p", "global")));
        assert_eq!(vertex_parts("https://api.anthropic.com"), None);
        assert!(takes_system("claude-fable-5-2") && takes_system("my-gw-claude-sonnet-6-5"));
        assert!(!takes_system("claude-3-5-sonnet") && !takes_system("gpt-6-astra"));
    }
}
