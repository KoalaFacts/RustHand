//! Switching APIs in mid-session (/model across Responses, Anthropic Messages and Chat Completions): a transcript in
//! one API's format as another's. Everything goes through the Responses format.

use super::*;
use crate::util::{dev_message, sha, text_part, user_message};
use std::collections::HashMap;

const OTHER_URL_IMAGE: &str =
    "[harness] an image that was not inline data was left out when the transcript changed format";

/// What an API is called in a note to the model.
pub fn format_name(provider: &str) -> &str {
    match provider {
        RESPONSES => "OpenAI Responses",
        ANTHROPIC => "Anthropic Messages",
        CHAT => "Chat Completions",
        other => other,
    }
}

/// `items` in the transcript format of `to`, or `None` when `from` or `to` is unknown.
pub fn convert(items: &[Value], from: &str, to: &str) -> Option<Vec<Value>> {
    if from == to && NAMES.contains(&from) {
        return Some(items.to_vec());
    }
    let common = match from {
        RESPONSES => items.to_vec(),
        ANTHROPIC => to_responses(items),
        CHAT | COPILOT => chat_to_responses(items),
        _ => return None,
    };
    match to {
        RESPONSES => Some(common),
        ANTHROPIC => Some(to_anthropic(&common)),
        CHAT | COPILOT => Some(responses_to_chat(&common)),
        _ => None,
    }
}

/// Anthropic rejects tool_use IDs outside `^[a-zA-Z0-9_-]{1,64}$` (Responses IDs may have `|` or more characters).
fn anthropic_id(raw: &Value, mapping: &mut HashMap<String, String>) -> String {
    let s = if truthy(raw) { py_str(raw) } else { String::new() };
    if let Some(known) = mapping.get(&s) {
        return known.clone();
    }
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let id = if (1..=64).contains(&s.len()) && s.chars().all(allowed) && !mapping.values().any(|v| *v == s) {
        s.clone()
    } else {
        let stem: String = s.chars().map(|c| if allowed(c) { c } else { '_' }).take(48).collect();
        let stem = stem.trim_matches('_');
        format!("{}_{}", if stem.is_empty() { "call" } else { stem }, &sha(s.as_bytes())[..12])
    };
    mapping.insert(s, id.clone());
    id
}

/// The URL of an image part, plain or wrapped.
fn image_url(part: &Value) -> Option<&str> {
    let raw = &part["image_url"];
    text(if raw.is_object() { &raw["url"] } else { raw })
}

fn anthropic_parts(content: &Value) -> Vec<Value> {
    if let Some(s) = content.as_str() {
        return if s.is_empty() { vec![] } else { vec![json!({"type": "text", "text": s})] };
    }
    let part = |p: &Value| match p["type"].as_str()? {
        "input_text" | "output_text" | "text" if truthy(&p["text"]) => Some(json!({"type": "text", "text": p["text"]})),
        "refusal" if truthy(&p["refusal"]) => Some(json!({"type": "text", "text": p["refusal"]})),
        "input_image" | "image_url" => Some(match image_url(p).and_then(data_url) {
            Some((media, data)) => {
                json!({"type": "image", "source": {"type": "base64", "media_type": media, "data": data}})
            }
            None => json!({"type": "text", "text": OTHER_URL_IMAGE}),
        }),
        _ => None,
    };
    list(content).iter().filter_map(part).collect()
}

/// A Responses transcript as Messages API messages. Encrypted reasoning only works for the model that wrote it, so it
/// is left out; calls and their outputs become tool_use / tool_result blocks with valid IDs.
fn to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut ids = HashMap::new();
    let push = |out: &mut Vec<Value>, role: &str, blocks: Vec<Value>| match out.last_mut() {
        _ if blocks.is_empty() => {}
        Some(last) if role == "assistant" && last["role"] == "assistant" => {
            last["content"].as_array_mut().into_iter().for_each(|c| c.extend(blocks.clone()));
        }
        _ => out.push(json!({"role": role, "content": blocks})),
    };
    for it in items {
        match (it["type"].as_str(), it["role"].as_str()) {
            (Some("function_call"), _) => {
                let input = pyjson::loads(text(&it["arguments"]).unwrap_or("{}")).ok().filter(Value::is_object);
                let id = anthropic_id(&it["call_id"], &mut ids);
                let input = input.unwrap_or_else(|| json!({}));
                push(
                    &mut out,
                    "assistant",
                    vec![json!({"type": "tool_use", "id": id, "name": it["name"], "input": input})],
                );
            }
            (Some("function_call_output"), _) => {
                let output = &it["output"];
                let content = match anthropic_parts(output) {
                    _ if output.is_string() => output.clone(),
                    parts if parts.is_empty() => "".into(),
                    parts => parts.into(),
                };
                let id = anthropic_id(&it["call_id"], &mut ids);
                push(&mut out, "user", vec![json!({"type": "tool_result", "tool_use_id": id, "content": content})]);
            }
            (Some("reasoning"), _) => {}
            (_, Some("developer" | "system")) => {
                out.push(json!({"role": "system", "content": plain(&it["content"])}));
            }
            (_, Some(role @ ("user" | "assistant"))) => push(&mut out, role, anthropic_parts(&it["content"])),
            _ => {}
        }
    }
    out
}

fn responses_parts(blocks: &[Value]) -> Vec<Value> {
    let image = |url: String| json!({"type": "input_image", "image_url": url});
    let part = |b: &Value| match b["type"].as_str()? {
        "text" | "input_text" | "output_text" if truthy(&b["text"]) => {
            Some(json!({"type": "input_text", "text": b["text"]}))
        }
        "image" => {
            let source = &b["source"];
            if source["type"] != "base64" {
                return Some(text_part(OTHER_URL_IMAGE));
            }
            Some(image(format!("data:{};base64,{}", py_str(&source["media_type"]), py_str(&source["data"]))))
        }
        "image_url" => image_url(b).map(|url| image(url.into())),
        "input_image" => text(&b["image_url"]).map(|url| image(url.into())),
        _ => None,
    };
    blocks.iter().filter_map(part).collect()
}

fn assistant_message(texts: Vec<Value>) -> Value {
    json!({"type": "message", "role": "assistant", "content": texts})
}

/// A Messages API transcript as Responses items. Thinking blocks only verify for the model that wrote them, so they
/// are left out; an image inside a tool result follows the output as a user message.
pub(crate) fn to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let content = &it["content"];
        let blocks = match content.as_str() {
            Some(s) => vec![json!({"type": "text", "text": s})],
            None => list(content).to_vec(),
        };
        match it["role"].as_str() {
            Some("system") => out.push(dev_message(&plain(content))),
            Some("assistant") => {
                let mut texts: Vec<Value> = Vec::new();
                for b in &blocks {
                    if b["type"] == "text" && truthy(&b["text"]) {
                        texts.push(json!({"type": "output_text", "text": b["text"]}));
                    } else if b["type"] == "tool_use" {
                        if !texts.is_empty() {
                            out.push(assistant_message(std::mem::take(&mut texts)));
                        }
                        let input = if truthy(&b["input"]) { pyjson::dumps(&b["input"]) } else { "{}".into() };
                        out.push(json!({"type": "function_call", "call_id": b["id"], "name": b["name"],
                            "arguments": input}));
                    }
                }
                if !texts.is_empty() {
                    out.push(assistant_message(texts));
                }
            }
            Some("user") => {
                let mut parts: Vec<Value> = Vec::new();
                for b in &blocks {
                    if b["type"] != "tool_result" {
                        parts.extend(responses_parts(std::slice::from_ref(b)));
                        continue;
                    }
                    let result = &b["content"];
                    let output = match result {
                        Value::Array(_) => plain(result),
                        other if truthy(other) => py_str(other),
                        _ => String::new(),
                    };
                    out.push(json!({"type": "function_call_output", "call_id": b["tool_use_id"], "output": output}));
                    let mut images = responses_parts(list(result));
                    images.retain(|p| p["type"] == "input_image");
                    if !images.is_empty() {
                        out.push(user_message(images));
                    }
                }
                if !parts.is_empty() {
                    out.push(user_message(parts));
                }
            }
            _ => {}
        }
    }
    out
}

/// A Responses transcript as Chat Completions messages. Encrypted reasoning is dropped.
fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        match (it["type"].as_str(), it["role"].as_str()) {
            (Some("reasoning"), _) => {}
            (Some("function_call"), _) => {
                let call = json!({"id": it["call_id"], "type": "function", "function": {
                    "name": if truthy(&it["name"]) { it["name"].clone() } else { json!("") },
                    "arguments": text(&it["arguments"]).unwrap_or("{}")}});
                match out.last_mut() {
                    Some(last) if last["role"] == "assistant" => match last["tool_calls"].as_array_mut() {
                        Some(calls) => calls.push(call),
                        None => last["tool_calls"] = json!([call]),
                    },
                    _ => out.push(json!({"role": "assistant", "content": "", "tool_calls": [call]})),
                }
            }
            (Some("function_call_output"), _) => {
                out.push(json!({"role": "tool", "tool_call_id": it["call_id"], "content": plain(&it["output"])}));
            }
            (_, Some("developer" | "system")) => out.push(json!({"role": "user", "content": plain(&it["content"])})),
            (_, Some("user")) => out.push(match it["content"].as_str() {
                Some(s) => json!({"role": "user", "content": s}),
                None => chat::Chat.user(&responses_parts(list(&it["content"]))),
            }),
            (_, Some("assistant")) => {
                let said = plain(&it["content"]);
                match out.last_mut() {
                    _ if said.is_empty() => {}
                    Some(last) if last["role"] == "assistant" && !truthy(&last["tool_calls"]) => {
                        last["content"] = (last["content"].as_str().unwrap_or_default().to_string() + &said).into();
                    }
                    _ => out.push(json!({"role": "assistant", "content": said})),
                }
            }
            _ => {}
        }
    }
    out
}

/// A Chat Completions transcript as Responses items. Vendor-specific reasoning fields are left out.
pub(crate) fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        let content = &it["content"];
        match it["role"].as_str() {
            Some("system" | "developer") => out.push(dev_message(&plain(content))),
            Some("user") => {
                let parts = match content.as_str() {
                    Some(s) => vec![text_part(s)],
                    None => responses_parts(list(content)),
                };
                if !parts.is_empty() {
                    out.push(user_message(parts));
                }
            }
            Some("assistant") => {
                let said = plain(content);
                if !said.is_empty() {
                    out.push(assistant_message(vec![json!({"type": "output_text", "text": said})]));
                }
                for tc in list(&it["tool_calls"]) {
                    out.push(json!({"type": "function_call", "call_id": tc["id"], "name": tc["function"]["name"],
                        "arguments": text(&tc["function"]["arguments"]).unwrap_or("{}")}));
                }
            }
            Some("tool") => {
                out.push(json!({"type": "function_call_output", "call_id": it["tool_call_id"],
                    "output": plain(content)}));
            }
            _ => {}
        }
    }
    out
}
