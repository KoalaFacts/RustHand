//! OpenAI-compatible Chat Completions (OpenRouter, Gemini, DeepSeek, Kimi, Qwen, vLLM, Ollama, ...). The transcript is
//! the `messages` list without the system message, which comes from prompt.md.

use super::*;
use crate::errors::{pattern, url_host, StreamFailure};
use crate::sse::{check_json_reply, error_object, iter_sse};
use crate::util::sha;
use std::collections::{BTreeMap, HashMap};

pub struct Chat;

const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_details"];

const INTERLEAVED_HOSTS: &[&str] = &[
    "deepseek.com",
    "moonshot.ai",
    "moonshot.cn",
    "kimi.ai",
    "kimi.com",
    "bigmodel.cn",
    "z.ai",
    "minimax.io",
    "minimax.cn",
    "minimaxi.com",
    "aliyuncs.com",
    "qwencloud.com",
];
const FILL_HOSTS: &[&str] =
    &["deepseek.com", "moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com", "bigmodel.cn", "z.ai"];
const MISTRAL_MODELS: &[&str] = &["mistral", "codestral", "devstral", "ministral", "pixtral"];

pattern!(
    INTERLEAVED,
    r"^(?:deepseek-(?:reasoner|r\d|v3\.2|v[4-9]|flash)|kimi-k[2-9]|glm-(?:4\.[5-9]|[5-9])|minimax-m[2-9]|qwen[3-9]|qwq)"
);
pattern!(FILL_EMPTY, r"^(?:deepseek-(?:reasoner|r\d|v[4-9])|kimi-k[2-9]|glm-)");
pattern!(GLM_ALWAYS_THINKS, r"^glm-(?:5\.[3-9]|[6-9])");

fn starts(s: &str, any: &[&str]) -> bool {
    any.iter().any(|p| s.starts_with(p))
}

fn ends(s: &str, any: &[&str]) -> bool {
    any.iter().any(|p| s.ends_with(p))
}

/// The service and the model a request is for, in lowercase: host, whole model name, model name alone.
struct Target {
    host: String,
    raw: String,
    slug: String,
}

impl Target {
    fn of(cfg: &Value) -> Target {
        let raw = cfg["model"].as_str().unwrap_or_default().to_lowercase();
        let slug = raw.rsplit('/').next().unwrap_or_default().split('@').next().unwrap_or_default().to_string();
        Target { host: url_host(cfg["api_base"].as_str().unwrap_or_default()), raw, slug }
    }

    fn openrouter(&self) -> bool {
        self.host.contains("openrouter.ai")
    }

    /// (send earlier reasoning, fill an empty field on tool calls). DeepSeek, Moonshot/Kimi, Z.ai/GLM, MiniMax and
    /// Qwen expect earlier `reasoning_content` back during tool-call turns (DeepSeek and Kimi reject a missing field
    /// with HTTP 400); OpenRouter verifies `reasoning_details`. Generic compatible servers often reject unknown fields
    /// on assistant messages.
    fn sends_reasoning(&self, setting: Option<&Value>, items: &[Value]) -> (bool, bool) {
        let fill = ends(&self.host, FILL_HOSTS) || FILL_EMPTY.is_match(&self.slug);
        match setting {
            Some(Value::Bool(true)) => return (true, fill),
            Some(Value::Bool(false)) => return (false, false),
            Some(Value::String(s)) if matches!(s.as_str(), "on" | "true" | "always") => return (true, fill),
            Some(Value::String(s)) if matches!(s.as_str(), "off" | "false" | "never") => return (false, false),
            _ => {}
        }
        let interleaved = ends(&self.host, INTERLEAVED_HOSTS)
            || INTERLEAVED.is_match(&self.slug)
            || items.iter().any(|i| truthy(&i["reasoning_details"]));
        (interleaved || self.openrouter(), fill)
    }

    /// The provider's field names for an effort, without changing the level. `request_extra` overrides these fields.
    fn effort(&self, effort: &Value) -> Value {
        let (host, slug) = (self.host.as_str(), self.slug.as_str());
        if !truthy(effort) {
            return json!({});
        }
        let eff = py_str(effort);
        let off = eff == "none" || eff == "off";
        let or_none = || if off { "none".to_string() } else { eff.clone() };
        let thinking = |kind: &str| json!({"thinking": {"type": kind}});
        let switch = || thinking(if off { "disabled" } else { "enabled" });
        let level = || json!({ "reasoning_effort": eff });
        let level_unless_off = || if off { json!({}) } else { level() };
        if host.contains("openrouter.ai") {
            return json!({"reasoning": {"effort": or_none()}});
        }
        if host.ends_with(".mistral.ai") && slug.starts_with("deepseek-v4") {
            // Hosted DeepSeek takes Mistral's effort field, not the native DeepSeek thinking toggle.
            return json!({"reasoning_effort": or_none()});
        }
        if host.ends_with("deepseek.com") || starts(slug, &["deepseek-reasoner", "deepseek-v3.2", "deepseek-v4"]) {
            let mut out = switch();
            if !off && starts(slug, &["deepseek-v4", "deepseek-flash"]) {
                out["reasoning_effort"] = eff.into();
            }
            return out;
        }
        if ends(host, &["moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com"]) || starts(slug, &["kimi-k2", "kimi-k3"]) {
            return match slug {
                _ if slug.starts_with("kimi-k3") => level_unless_off(),
                _ if slug.starts_with("kimi-k2.7") => thinking("enabled"),
                _ if starts(slug, &["kimi-k2.5", "kimi-k2.6"]) => switch(),
                _ => json!({}),
            };
        }
        if ends(host, &["bigmodel.cn", "z.ai"]) || starts(slug, &["glm-4.5", "glm-4.6", "glm-4.7", "glm-5"]) {
            // GLM-5.3 and later always think; disabled is an error there
            let always = GLM_ALWAYS_THINKS.is_match(slug);
            if !off && (always || slug.starts_with("glm-5.2")) {
                return json!({"thinking": {"type": "enabled"}, "reasoning_effort": eff});
            }
            return if always { thinking("enabled") } else { switch() };
        }
        if slug == "minimax-m4" && ["api.minimax.io", "api.minimax.cn", "api.minimaxi.com"].contains(&host) {
            // M4 always reasons adaptively; off/none are not valid effort values.
            let known = ["low", "medium", "high", "xhigh", "max"].contains(&eff.as_str());
            return if known { level() } else { json!({}) };
        }
        if ends(host, &["minimax.io", "minimax.cn", "minimaxi.com"]) || starts(slug, &["minimax-m2", "minimax-m3"]) {
            return match slug {
                _ if slug.starts_with("minimax-m3.1") => level_unless_off(), // always thinks, low to max
                _ if slug.starts_with("minimax-m3") => thinking(if off { "disabled" } else { "adaptive" }),
                _ => json!({}), // MiniMax-M2.x always thinks
            };
        }
        if ends(host, &["aliyuncs.com", "qwencloud.com"]) {
            let mut out = json!({ "enable_thinking": !off });
            if !off && starts(slug, &["qwen3.8", "qwen4"]) {
                out["reasoning_effort"] = eff.into();
            }
            return out;
        }
        let medium = starts(slug, &["mistral-medium-26", "mistral-medium-3"]);
        if host.ends_with("mistral.ai") || medium || slug.starts_with("mistral-large-4") {
            return match slug {
                _ if slug.starts_with("mistral-large-4") => level_unless_off(),
                _ if medium => json!({"reasoning_effort": or_none()}),
                _ => json!({}),
            };
        }
        if host.ends_with("groq.com") && starts(slug, &["gpt-oss", "qwen3"]) {
            return if off && slug.starts_with("qwen3") {
                json!({"reasoning_effort": "none"})
            } else {
                level_unless_off()
            };
        }
        let google = host.contains("generativelanguage.googleapis.com");
        let known = &[
            "gemini-2.5",
            "gemini-3",
            "gemini-4",
            "o1",
            "o3",
            "o4",
            "gpt-5",
            "gpt-6",
            "grok-3-mini",
            "grok-4",
            "qwen3",
            "qwen4",
        ];
        if google || starts(slug, known) {
            return if google { level_unless_off() } else { level() };
        }
        json!({})
    }
}

/// Mistral takes only 9-character alphanumeric call IDs.
fn mistral_id(raw: &Value, mapping: &mut HashMap<String, String>) -> String {
    let s = if truthy(raw) { py_str(raw) } else { String::new() };
    if let Some(known) = mapping.get(&s) {
        return known.clone();
    }
    let clean: String = s.chars().filter(|c| c.is_alphanumeric()).collect();
    let mut id: String = (clean + &sha(s.as_bytes())).chars().take(9).collect();
    while mapping.values().any(|used| *used == id) {
        id = sha((id + "x").as_bytes())[..9].to_string();
    }
    mapping.insert(s, id.clone());
    id
}

/// Accumulate streamed indexed dicts (such as OpenRouter `reasoning_details`).
fn merge_stream_list(acc: &mut Vec<Value>, incoming: &Value) {
    for item in list(incoming).iter().filter(|i| i.is_object()) {
        let slot = item["index"].as_u64().and_then(|i| acc.get_mut(i as usize)).filter(|a| a["type"] == item["type"]);
        let Some(slot) = slot else {
            acc.push(item.clone());
            continue;
        };
        for (k, v) in item.as_object().into_iter().flatten() {
            match v {
                Value::String(more) if matches!(k.as_str(), "text" | "summary" | "data" | "signature") => {
                    slot[k] = (slot[k].as_str().unwrap_or_default().to_string() + more).into();
                }
                Value::Null => {}
                v => slot[k] = v.clone(),
            }
        }
    }
}

/// OpenRouter forwards Anthropic `cache_control` breakpoints on `anthropic/*` models.
fn mark_anthropic_cache(messages: &mut [Value]) {
    let mark = json!({"type": "ephemeral"});
    let last = messages.len() - 1;
    for i in if last > 0 { vec![0, last] } else { vec![0] } {
        match &mut messages[i]["content"] {
            Value::String(s) if !s.is_empty() => {
                messages[i]["content"] = json!([{"type": "text", "text": s, "cache_control": mark}]);
            }
            Value::Array(blocks) => {
                if let Some(block) = blocks.last_mut().and_then(Value::as_object_mut) {
                    block.entry("cache_control").or_insert(mark.clone());
                }
            }
            _ => {}
        }
    }
}

/// Repair known image wrappers on send; the editable transcript keeps the original attachments.
fn normalize_image(block: &Value) -> Option<Value> {
    let kind = block["type"].as_str().filter(|t| matches!(*t, "image_url" | "input_image" | "image"))?;
    if kind == "image_url" && text(&block["image_url"]["url"]).is_some() {
        return None;
    }
    let mut detail = &block["detail"];
    let source = &block["source"];
    let url = if kind == "image" {
        valid_image_source(source).then(|| match text(&source["url"]) {
            Some(url) if source["type"] == "url" => url.to_string(),
            _ => format!("data:{};base64,{}", py_str(&source["media_type"]), py_str(&source["data"])),
        })
    } else {
        // Models sometimes paste an entire image block into its own image_url field.
        let mut raw = &block["image_url"];
        while raw.is_object() {
            detail = raw.get("detail").unwrap_or(detail);
            raw = if text(&raw["url"]).is_some() { &raw["url"] } else { &raw["image_url"] };
        }
        text(raw).map(String::from)
    };
    let mut out = match url {
        Some(url) => {
            let mut image = json!({ "url": url });
            if matches!(detail.as_str(), Some("auto" | "low" | "high")) {
                image["detail"] = detail.clone();
            }
            json!({"type": "image_url", "image_url": image})
        }
        None => {
            json!({"type": "text", "text": "[harness] image not sent: missing or invalid image URL or source."})
        }
    };
    if let Some(mark) = block.get("cache_control") {
        out["cache_control"] = mark.clone();
    }
    Some(out)
}

fn normalized(item: &Value) -> Value {
    let mut item = item.clone();
    replace_parts(std::slice::from_mut(&mut item), normalize_image);
    item
}

fn usage_of(u: &Value) -> Value {
    let count = |v: &Value| whole(v).unwrap_or(0);
    let details = &u["prompt_tokens_details"];
    let cached = whole(&details["cached_tokens"]).unwrap_or_else(|| count(&u["prompt_cache_hit_tokens"]));
    let mut out = json!({
        "input_tokens": count(&u["prompt_tokens"]),
        "input_tokens_details": {"cached_tokens": cached, "cache_write_tokens": count(&details["cache_write_tokens"])},
        "output_tokens": count(&u["completion_tokens"]),
        "output_tokens_details": {"reasoning_tokens": count(&u["completion_tokens_details"]["reasoning_tokens"])},
    });
    if let Some(cost) = u["cost"].as_f64() {
        out["cost_usd"] = cost.into();
    }
    out
}

fn reply_of(output: Value, usage: &Value, model: Value, finish: &Value, refused: bool) -> Reply {
    let cut = finish == "length";
    Reply {
        output,
        usage: usage_of(usage),
        model,
        status: if cut { "incomplete" } else { "completed" }.into(),
        refusal: if refused || finish == "content_filter" { json!({"type": "refusal"}) } else { Value::Null },
        incomplete_details: if cut { json!({"reason": "length"}) } else { Value::Null },
        ..Reply::default()
    }
}

fn first_choice(data: &Value) -> &Value {
    data["choices"].get(0).unwrap_or(&Value::Null)
}

impl Chat {
    pub fn body(&self, call: &Call, stream_options: bool) -> Value {
        let cfg = call.cfg;
        let target = Target::of(cfg);
        let (send_reasoning, fill_empty) = target.sends_reasoning(cfg.get("send_reasoning"), call.items);
        let mistral = target.host.ends_with("mistral.ai") || starts(&target.slug, MISTRAL_MODELS);
        let mut ids = HashMap::new();
        let mut messages = vec![json!({"role": "system", "content": call.prompt})];
        for it in call.items.iter().map(normalized) {
            match it["role"].as_str() {
                Some("assistant") => {
                    let mut m = if send_reasoning { it } else { filtered(&it, |k| !REASONING_FIELDS.contains(&k)) };
                    let calls = truthy(&m["tool_calls"]);
                    let has_reasoning = REASONING_FIELDS.iter().any(|k| truthy(&m[*k]));
                    if !truthy(&m["content"]) && !calls && !(send_reasoning && has_reasoning) {
                        continue; // nothing to send (a cut-off reply); most APIs reject it
                    }
                    if m["content"].is_null() {
                        m["content"] = "".into(); // several OpenAI-compatible gateways reject null content
                    }
                    if send_reasoning && fill_empty && calls && m.get("reasoning_content").is_none() {
                        let reasoning = &m["reasoning"];
                        let filled = if truthy(reasoning) { py_str(reasoning) } else { String::new() };
                        m["reasoning_content"] = filled.into();
                    }
                    if mistral && calls {
                        for tc in m["tool_calls"].as_array_mut().into_iter().flatten() {
                            tc["id"] = mistral_id(&tc["id"], &mut ids).into();
                        }
                    }
                    messages.push(m);
                }
                Some("tool") if mistral => {
                    let id = mistral_id(&it["tool_call_id"], &mut ids);
                    messages.push(with(&it, "tool_call_id", id.into()));
                }
                // A tool result the model wrote as content parts is refused by a gateway that wants a string there;
                // the transcript keeps what the model wrote.
                Some("tool") => {
                    let content = plain(&it["content"]);
                    messages.push(with(&it, "content", content.into()));
                }
                role => {
                    if mistral && role == Some("user") && messages.last().is_some_and(|m| m["role"] == "tool") {
                        messages.push(json!({"role": "assistant", "content": "Done."}));
                    }
                    messages.push(it);
                }
            }
        }
        if target.openrouter() && (target.raw.contains("anthropic/") || target.slug.starts_with("claude-")) {
            mark_anthropic_cache(&mut messages);
        }
        let stream = flag(cfg, "stream", true);
        let tool =
            |t: &Value| json!({"type": "function", "function": picked(t, &["name", "description", "parameters"])});
        let tools: Vec<Value> = call.tools.iter().map(tool).collect();
        let mut body = json!({"model": deployment(cfg), "messages": messages, "tools": tools, "stream": stream});
        if stream && stream_options {
            body["stream_options"] = json!({"include_usage": true});
        }
        if let Some(limit) = whole(&cfg["max_output_tokens"]) {
            let newer = starts(&target.slug, &["o1", "o3", "o4", "gpt-5", "gpt-6"]);
            body[if newer { "max_completion_tokens" } else { "max_tokens" }] = limit.into();
        }
        // explicit user fields always win
        for extra in [&target.effort(&cfg["reasoning_effort"]), &cfg["request_extra"]] {
            for (k, v) in extra.as_object().into_iter().flatten() {
                body[k] = v.clone();
            }
        }
        body
    }

    fn whole_reply(&self, data: &Value) -> Reply {
        let choice = first_choice(data);
        let msg = &choice["message"];
        let mut out = json!({"role": "assistant",
            "content": if truthy(&msg["content"]) { msg["content"].clone() } else { json!("") }});
        let reasoning = if truthy(&msg["reasoning_content"]) { &msg["reasoning_content"] } else { &msg["reasoning"] };
        for (key, value) in [
            ("tool_calls", &msg["tool_calls"]),
            ("reasoning_content", reasoning),
            ("reasoning_details", &msg["reasoning_details"]),
        ] {
            if truthy(value) {
                out[key] = value.clone();
            }
        }
        reply_of(out, &data["usage"], data["model"].clone(), &choice["finish_reason"], truthy(&msg["refusal"]))
    }

    /// Assemble a streamed reply.
    pub fn read_stream(&self, lines: impl BufRead, host: &mut dyn Host) -> Result<Reply, CallError> {
        let (mut content, mut reasoning) = (String::new(), String::new());
        let (mut model, mut finish, mut usage) = (Value::Null, Value::Null, Value::Null);
        let mut details: Vec<Value> = Vec::new();
        let mut calls: BTreeMap<i64, Value> = BTreeMap::new();
        let (mut done, mut thinking, mut refused) = (false, false, false);
        for event in iter_sse(lines) {
            let (_, data) = event?;
            if data.trim() == "[DONE]" {
                done = true;
                break;
            }
            let Ok(chunk) = pyjson::loads(&data) else { continue };
            if truthy(&chunk["error"]) {
                return Err(StreamFailure::from_error(&error_object(&chunk["error"]), true).into());
            }
            if truthy(&chunk["model"]) {
                model = chunk["model"].clone();
            }
            if truthy(&chunk["usage"]) {
                usage = chunk["usage"].clone();
            }
            for choice in list(&chunk["choices"]) {
                let delta = &choice["delta"];
                refused |= truthy(&delta["refusal"]);
                merge_stream_list(&mut details, &delta["reasoning_details"]);
                let piece =
                    if truthy(&delta["reasoning_content"]) { &delta["reasoning_content"] } else { &delta["reasoning"] };
                if let Some(piece) = text(piece) {
                    if !thinking {
                        thinking = true;
                        host.on_stream("response.reasoning_summary_part.added", &json!({}))?;
                    }
                    reasoning += piece;
                    host.on_stream("response.reasoning_summary_text.delta", &json!({ "delta": piece }))?;
                }
                if let Some(piece) = text(&delta["content"]) {
                    content += piece;
                    host.on_stream("response.output_text.delta", &json!({ "delta": piece }))?;
                }
                for tc in list(&delta["tool_calls"]) {
                    let next = calls.len() as i64;
                    let slot = calls.entry(tc["index"].as_i64().unwrap_or(next)).or_insert_with(
                        || json!({"id": null, "type": "function", "function": {"name": "", "arguments": ""}}),
                    );
                    add_call_delta(slot, tc);
                }
                if truthy(&choice["finish_reason"]) {
                    finish = choice["finish_reason"].clone();
                }
            }
        }
        if !done && finish.is_null() {
            return Err(CallError::Interrupted("the stream ended before its final chunk".into()));
        }
        if thinking {
            host.on_stream("response.reasoning_summary_part.done", &json!({}))?;
        }
        host.on_stream("response.output_item.done", &json!({}))?;
        host.on_stream("response.completed", &json!({}))?;
        let empty = content.is_empty() && calls.is_empty();
        let mut msg = json!({"role": "assistant", "content": if empty { Value::Null } else { content.into() }});
        if !calls.is_empty() {
            let mut made: Vec<Value> = calls.into_values().collect();
            for (n, c) in made.iter_mut().enumerate().filter(|(_, c)| !truthy(&c["id"])) {
                c["id"] = format!("call_{n}").into();
            }
            msg["tool_calls"] = made.into();
        }
        if !reasoning.is_empty() {
            msg["reasoning_content"] = reasoning.into();
        }
        if !details.is_empty() {
            msg["reasoning_details"] = details.into();
        }
        Ok(reply_of(msg, &usage, model, &finish, refused))
    }

    fn attempt(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError> {
        let mut headers = call.json_headers();
        if url_host(call.api_base()).contains("openrouter.ai") {
            headers.push(("x-session-id".into(), call.session_uuid()));
        }
        let url = format!("{}/chat/completions", call.api_base());
        let body = self.body(call, !host.no_stream_options());
        host.sending(&body, "messages", &[])?;
        let read = |lines, host: &mut dyn Host| self.read_stream(lines, host);
        match post(call, host, &url, headers, &body, read)? {
            Posted::Stream(reply) => Ok(reply),
            // A service that ignored "stream" answers with one JSON response, which must be a finished one.
            Posted::Json(data) => {
                let finished = |d: &Value| {
                    let choice = first_choice(d);
                    choice["message"].is_object() && !choice["finish_reason"].is_null()
                };
                Ok(self.whole_reply(&check_json_reply(data, finished)?))
            }
        }
    }
}

/// Add a streamed piece of a tool call to the call it belongs to.
fn add_call_delta(slot: &mut Value, tc: &Value) {
    if truthy(&tc["id"]) {
        slot["id"] = tc["id"].clone();
    }
    for key in ["name", "arguments"] {
        if let Some(more) = text(&tc["function"][key]) {
            let so_far = slot["function"][key].as_str().unwrap_or_default().to_string();
            slot["function"][key] = (so_far + more).into();
        }
    }
    // Keep vendor tool-call fields (e.g. Gemini's `extra_content.google.thought_signature`).
    let own = |k: &str| matches!(k, "index" | "id" | "type" | "function");
    for (k, v) in tc.as_object().into_iter().flatten().filter(|(k, v)| !own(k) && !v.is_null()) {
        match (slot.get_mut(k).and_then(Value::as_object_mut), v.as_object()) {
            (Some(had), Some(more)) => had.extend(more.clone()),
            _ => slot[k] = v.clone(),
        }
    }
}

impl Provider for Chat {
    fn name(&self) -> &'static str {
        CHAT
    }

    fn api_base(&self) -> &'static str {
        ""
    }

    fn api_key_env(&self) -> &'static str {
        "OPENAI_API_KEY"
    }

    fn image_part(&self) -> &'static str {
        "an image_url part"
    }

    fn user(&self, parts: &[Value]) -> Value {
        let words = |p: &Value| p["text"].as_str().unwrap_or_default().to_string();
        if parts.iter().all(|p| p["type"] == "input_text") {
            return json!({"role": "user", "content": parts.iter().map(words).collect::<String>()});
        }
        let part = |p: &Value| match p["type"] == "input_image" {
            true => json!({"type": "image_url", "image_url": {"url": p["image_url"]}}),
            false => json!({"type": "text", "text": words(p)}),
        };
        json!({"role": "user", "content": parts.iter().map(part).collect::<Vec<_>>()})
    }

    fn add_note(&self, items: &mut Vec<Value>, _model: &str, text: &str) {
        items.push(json!({"role": "user", "content": text}));
    }

    fn tool_result(&self, call_id: &Value, output: &str) -> Value {
        json!({"role": "tool", "tool_call_id": call_id, "content": output})
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> Digest {
        let msg = match truthy(&reply.output) {
            true => reply.output.clone(),
            false => json!({"role": "assistant", "content": ""}),
        };
        let msg = if keep_reasoning { msg } else { filtered(&msg, |k| !REASONING_FIELDS.contains(&k)) };
        let call = |c: &Value| ToolCall {
            call_id: c["id"].clone(),
            name: c["function"]["name"].as_str().map(String::from),
            arguments: text(&c["function"]["arguments"]).unwrap_or("{}").to_string(),
            invalid: None,
        };
        let calls = list(&msg["tool_calls"]).iter().map(call).collect();
        Digest { calls, text: reply_text(&msg["content"]), items: vec![msg] }
    }

    fn open_calls(&self, items: &[Value]) -> Vec<Value> {
        let answered: Vec<&Value> = items.iter().filter(|i| i["role"] == "tool").map(|i| &i["tool_call_id"]).collect();
        let calls = items.iter().filter(|i| i["role"] == "assistant").flat_map(|i| list(&i["tool_calls"]));
        calls.map(|c| &c["id"]).filter(|id| !answered.contains(id)).cloned().collect()
    }

    /// Missing tool messages go right after their assistant message, which must be followed by tool messages.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let missing = self.open_calls(items);
        let before = items.len();
        let mut out = Vec::with_capacity(before + missing.len());
        for it in items.drain(..) {
            let ids: Vec<Value> = match it["role"] == "assistant" {
                true => list(&it["tool_calls"]).iter().map(|c| c["id"].clone()).collect(),
                false => vec![],
            };
            out.push(it);
            out.extend(ids.iter().filter(|id| missing.contains(id)).map(|id| self.tool_result(id, text)));
        }
        *items = out;
        items.len() - before
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        let image = |p: &Value| matches!(p["type"].as_str(), Some("image_url" | "input_image" | "image"));
        replace_parts(items, |p| image(p).then(|| json!({"type": "text", "text": IMAGE_REMOVED})))
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let fields = items.iter_mut().filter_map(Value::as_object_mut);
        fields.map(|it| REASONING_FIELDS.iter().filter(|k| it.shift_remove(**k).is_some()).count()).sum()
    }

    fn send(&self, call: &Call, host: &mut dyn Host) -> Result<Reply, CallError> {
        if call.api_base().is_empty() {
            let message = "openai-chat needs api_base, e.g. https://openrouter.ai/api/v1";
            return Err(CallError::status(400, error_body(json!({ "message": message }))));
        }
        match self.attempt(call, host) {
            Err(CallError::Status(e))
                if e.status == 400 && e.body.contains("stream_options") && !host.no_stream_options() =>
            {
                host.set_no_stream_options();
                self.attempt(call, host)
            }
            done => done,
        }
    }
}
