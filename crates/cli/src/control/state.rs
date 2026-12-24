//! What an interface shows around the conversation: the session's state, what a turn is at, the context item by item.

use super::{locked, Controller, State};
use crate::services::SERVICES;
use crate::session::{info, transcript_items};
use crate::settings::{address, provider_of, text, Config};
use crate::ui::actions::account;
use rusthand_runtime::errors::url_host;
use rusthand_runtime::providers::responses::Responses;
use rusthand_runtime::providers::{ANTHROPIC, CHAT, COPILOT, RESPONSES};
use rusthand_runtime::pyjson::{dumps, dumps_unicode, dumps_with, loads, Style};
use rusthand_runtime::util::{clip, py_str, read_json, sha, truthy};
use serde_json::{json, Value};

/// What a turn is at after `event`: thinking, writing, running a command (its first line) or another tool, retrying,
/// compacting; null once it ended. Events that say nothing new keep `was`. "label" is the description of the turn's
/// latest step, kept while the model thinks between steps.
pub(super) fn doing(event: &Value, was: &Value) -> Value {
    let with = |kind: &str| {
        let mut now = json!({ "kind": kind });
        if truthy(&was["label"]) {
            now["label"] = was["label"].clone();
        }
        now
    };
    match event["type"].as_str().unwrap_or_default() {
        "reasoning" if was["kind"] == "thinking" => was.clone(),
        "text" if was["kind"] == "writing" => was.clone(),
        "model_call" | "reasoning" | "tool_end" | "retry_end" => with("thinking"),
        "text" => with("writing"),
        "tool_start" => {
            let args = &event["args"];
            let words =
                args["description"].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
            let label = clip(&words, 120);
            let command = args["command"].as_str().unwrap_or_default();
            let line = command.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
            let mut now = match event["name"] == "bash" {
                true => {
                    let mut now = with("command");
                    now["text"] = clip(if label.is_empty() { line } else { label }, 160).into();
                    now
                }
                false => {
                    let mut now = with("tool");
                    now["text"] = event["name"].as_str().unwrap_or_default().into();
                    now
                }
            };
            if !label.is_empty() {
                now["label"] = label.into();
            }
            now
        }
        "retry" => with("retrying"),
        "compaction_start" => with("compacting"),
        "turn_end" | "idle" | "interrupt" => Value::Null,
        _ => was.clone(),
    }
}

/// The service a session's requests go to, in a few words: whose plan or key is being used. `kind` is the credential
/// its last call was signed with, when it has made one.
pub(crate) fn service_text(config: &Config, kind: &str, plan: bool) -> String {
    let provider = provider_of(config);
    let plain = |base: &str| base.trim_end_matches('/').to_string();
    let base = plain(text(config, "api_base").unwrap_or_default());
    let own = plain(address(provider).unwrap_or_default().0);
    match provider {
        COPILOT => "GitHub Copilot".into(),
        // a server of the person's own is one service, whichever API it is spoken to in
        _ if !base.is_empty() && !own.is_empty() && base != own => url_host(&base),
        ANTHROPIC => "Anthropic API".into(),
        CHAT => match SERVICES.iter().find(|s| s.provider == CHAT && plain(s.api_base) == base && !base.is_empty()) {
            Some(service) => format!("{} API", service.label),
            None if base.is_empty() => "No service set".into(),
            None => url_host(&base),
        },
        _ if kind == "chatgpt" || kind.is_empty() && plan => "ChatGPT plan".into(),
        _ => "OpenAI API".into(),
    }
}

/// An opaque identity of what a list of models belongs to: it changes with the connection and shows nothing of it.
pub(crate) fn models_scope(config: &Config) -> String {
    let of = |key: &str| text(config, key).unwrap_or_default().to_string();
    let key = match config.get("gateway").filter(|gateway| truthy(gateway)) {
        Some(gateway) => {
            let part = |key: &str| gateway[key].as_str().unwrap_or_default();
            let whole = dumps_with(gateway, Style { sort_keys: true, ..Style::default() });
            json!(["gateway", part("api_base"), part("api_key_env"), whole])
        }
        None => {
            let auth = text(config, "auth").unwrap_or("auto");
            json!([provider_of(config), of("api_base"), of("api_key_env"), auth])
        }
    };
    let connection = text(config, "connection_id").filter(|id| !id.is_empty()).unwrap_or("current");
    sha(dumps(&json!([connection, key])).as_bytes())
}

/// One item of the transcript for the context view: what it is, how big, and how it starts. The three APIs keep
/// different shapes; this reads all of them.
fn item_summary(item: &Value) -> Value {
    let size = dumps_unicode(item).chars().count();
    let (role, kind_of) = (item["role"].as_str().unwrap_or_default(), item["type"].as_str().unwrap_or_default());
    let blocks = item["content"].as_array().map(Vec::as_slice).unwrap_or_default();
    let has = |names: &[&str]| blocks.iter().any(|b| b["type"].as_str().is_some_and(|t| names.contains(&t)));
    let kind = match (role, kind_of) {
        (_, "reasoning") => "reasoning",
        _ if has(&["thinking", "redacted_thinking"]) && !has(&["text", "tool_use"]) => "reasoning",
        (_, "function_call") => "call",
        ("assistant", _) if truthy(&item["tool_calls"]) || has(&["tool_use"]) => "call",
        (_, "function_call_output") | ("tool", _) => "result",
        _ if has(&["tool_result"]) => "result",
        ("user", _) => "user",
        ("assistant", _) => "assistant",
        _ => "note",
    };
    let shown = |v: &Value| if truthy(v) { py_str(v) } else { String::new() };
    let mut texts = vec![item["content"].as_str().unwrap_or_default().to_string()];
    for block in blocks {
        let parts = [&block["text"], &block["content"], &block["input"]["command"]];
        texts.push(parts.into_iter().find(|part| truthy(part)).map(shown).unwrap_or_default());
    }
    texts.push(shown(&item["output"]));
    texts.extend(item["summary"].as_array().into_iter().flatten().map(|part| shown(&part["text"])));
    if kind_of == "function_call" {
        let raw = item["arguments"].as_str().unwrap_or_default();
        let command = loads(raw).ok().map(|args| shown(&args["command"])).filter(|command| !command.is_empty());
        texts.push(command.unwrap_or_else(|| raw.into()));
    }
    let calls = item["tool_calls"].as_array().into_iter().flatten();
    texts.extend(calls.map(|call| shown(&call["function"]["arguments"])));
    let images = blocks.iter().filter(|b| matches!(b["type"].as_str(), Some("input_image" | "image" | "image_url")));
    let words = texts.iter().flat_map(|text| text.split_whitespace()).collect::<Vec<_>>().join(" ");
    let preview = clip(&words, 160);
    let kind = if kind == "user" && preview.starts_with("[harness]") { "note" } else { kind };
    json!({"kind": kind, "chars": size, "preview": preview, "images": images.count()})
}

impl Controller {
    /// What an interface shows around the conversation: the model, the context, the cost.
    pub fn state(&self) -> Value {
        self.describe(&locked(&self.state))
    }

    pub(super) fn describe(&self, state: &State) -> Value {
        let cfg = &state.cfg;
        let busy = state.agent.is_none();
        let kept = || read_json(&self.dir.join(".state").join("meta.json")).ok().flatten().unwrap_or_default();
        // while a turn runs its agent is away; it saves its counters after every call
        let meta = state.agent.as_ref().map_or_else(kept, |agent| agent.meta.clone());
        let about = info(&self.dir);
        let (title, data) = about.map(|about| (about.title, about.data)).unwrap_or_default();
        let folder = self.cwd.to_string_lossy();
        let model = text(cfg, "model").unwrap_or_default();
        let pending = state.pending.get("model").and_then(Value::as_str);
        let provider = provider_of(cfg);
        let count = |key: &str| meta[key].as_i64().unwrap_or(0);
        let window = cfg.get("context_window").and_then(Value::as_f64).filter(|window| *window > 0.0);
        let used = count("last_context_tokens");
        let share = window.filter(|_| used > 0).map(|window| (used as f64 / window).min(1.0));
        let cost = match meta["cost_known"] == false || count("input_tokens") == 0 {
            true => String::new(),
            false => {
                let sign = if meta["auth"] == "chatgpt" { "≈" } else { "" };
                format!("{sign}${:.2}", meta["cost_usd"].as_f64().unwrap_or(0.0))
            }
        };
        let since = match busy {
            true => state.asked_at,
            false => state.elsewhere_since.filter(|_| state.elsewhere),
        };
        let signed = meta["auth"].as_str().unwrap_or_default();
        let steer = provider == RESPONSES && Responses.steerable(&cfg.clone().into());
        let set = |key: &str| cfg.get(key).is_some_and(|on| *on == true);
        let flow = locked(&self.events.flow);
        json!({"id": self.id(), "title": title, "cwd": folder, "busy": busy, "stopping": state.stopping,
            "project": data.get("project").unwrap_or(&json!(folder)),
            "retry": flow.retry, "transport_notice": flow.notice, "doing": flow.doing,
            "elsewhere": state.elsewhere && !busy,
            "pinned": truthy(&data["pinned"]), "archived": truthy(&data["archived"]),
            "model": model, "reasoning_effort": cfg.get("reasoning_effort"),
            "efforts": self.home.model_efforts(cfg, pending.unwrap_or(model)),
            "compaction": cfg.get("compaction"), "progress_updates": set("progress_updates"),
            "next_question": set("next_question"), "suggestion_turn": flow.suggestion_turn,
            "provider": provider, "models_scope": models_scope(cfg),
            // which saved connection it runs on: recent and favorite models are kept per connection
            "connection": text(cfg, "connection_id").filter(|id| !id.is_empty()).unwrap_or("current"),
            "account": self.account(cfg, &meta),
            "service": service_text(cfg, signed, self.home.uses_plan(cfg)),
            "context_tokens": used, "context_window": cfg.get("context_window"), "context_share": share,
            "cost": cost, "model_calls": count("model_calls"), "commands": count("bash_calls"), "since": since,
            "steer": steer, "items": state.agent.as_ref().map(|agent| agent.items.len()),
            "undo_off": self.snaps.disabled(), "queued_messages": self.waiting(), "pending": state.pending})
    }

    /// How this session signs its requests, in the words of a page: the terminal's commands are not where a person in
    /// the browser signs in, and a service of its own address that needs no key is not "not signed in".
    fn account(&self, cfg: &Config, meta: &Value) -> String {
        let said = account(&self.home, cfg, meta);
        let unsigned = said.starts_with("Not signed in") || said.contains("no API key");
        if unsigned && self.home.credentials_problem(cfg).is_none() {
            return format!("Using {}", text(cfg, "api_base").unwrap_or("the configured service"));
        }
        said.replace("/login, or set", "sign in under Settings, or set")
            .replace("no key: /login", "no key: add one under Settings")
    }

    /// The transcript the model edits, item by item, for looking at.
    pub fn context(&self) -> Value {
        let (items, tokens, window) = {
            let state = locked(&self.state);
            let items = state.agent.as_ref().map(|agent| agent.items.clone());
            let shown = self.describe(&state);
            (items, shown["context_tokens"].as_f64().unwrap_or(0.0), shown["context_window"].clone())
        };
        let mut rows: Vec<Value> =
            items.unwrap_or_else(|| transcript_items(&self.dir)).iter().map(item_summary).collect();
        let size = |row: &Value| row["chars"].as_f64().unwrap_or(0.0);
        let total = rows.iter().map(size).sum::<f64>().max(1.0);
        for row in &mut rows {
            // the API counts tokens for the whole; an item gets its share
            let share = if tokens > 0.0 { tokens * size(row) / total } else { size(row) / 4.0 };
            row["tokens"] = (share.round() as i64).into();
        }
        json!({"items": rows, "tokens": tokens as i64, "window": window,
            "path": self.dir.join("transcript.json").to_string_lossy()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_turn_is_at_follows_its_events() {
        let mut now = Value::Null;
        let mut after = |event: Value| {
            now = doing(&event, &now);
            now.clone()
        };
        assert_eq!(after(json!({"type": "model_call"})), json!({"kind": "thinking"}));
        let command = json!({"type": "tool_start", "name": "bash", "args": {"command": "\n  ls -a\npwd"}});
        assert_eq!(after(command), json!({"kind": "command", "text": "ls -a"}));
        let told =
            json!({"type": "tool_start", "name": "bash", "args": {"command": "ls", "description": "Look  round"}});
        assert_eq!(after(told), json!({"kind": "command", "text": "Look round", "label": "Look round"}));
        assert_eq!(after(json!({"type": "tool_end"})), json!({"kind": "thinking", "label": "Look round"}));
        assert_eq!(after(json!({"type": "tool_output"}))["kind"], "thinking");
        assert_eq!(after(json!({"type": "text"}))["kind"], "writing");
        assert_eq!(after(json!({"type": "retry"}))["kind"], "retrying");
        assert_eq!(after(json!({"type": "turn_end"})), Value::Null);
    }

    #[test]
    fn items_of_every_api_are_summed_up() {
        let kind = |item: Value| item_summary(&item)["kind"].clone();
        assert_eq!(kind(json!({"type": "reasoning", "summary": [{"text": "hm"}]})), "reasoning");
        assert_eq!(kind(json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "x"}]})), "reasoning");
        assert_eq!(kind(json!({"role": "assistant", "content": "x", "tool_calls": [{"function": {}}]})), "call");
        assert_eq!(kind(json!({"role": "user", "content": [{"type": "tool_result", "content": "x"}]})), "result");
        assert_eq!(kind(json!({"role": "user", "content": "[harness] note"})), "note");
        let call = item_summary(&json!({"type": "function_call", "arguments": "{\"command\": \"ls  -a\\npwd\"}"}));
        assert_eq!((&call["kind"], &call["preview"]), (&json!("call"), &json!("ls -a pwd")));
        let image =
            json!({"role": "user", "content": [{"type": "input_text", "text": "see"}, {"type": "input_image"}]});
        assert_eq!((&item_summary(&image)["images"], &item_summary(&image)["preview"]), (&json!(1), &json!("see")));
    }

    #[test]
    fn a_service_is_named_by_who_is_asked() {
        let named = |cfg: Value, kind: &str, plan: bool| service_text(cfg.as_object().unwrap(), kind, plan);
        assert_eq!(named(json!({}), "", true), "ChatGPT plan");
        assert_eq!(named(json!({}), "api_key", true), "OpenAI API");
        assert_eq!(named(json!({"api_base": "https://gw.example/v1"}), "", true), "gw.example");
        assert_eq!(named(json!({"provider": "anthropic"}), "", false), "Anthropic API");
        assert_eq!(named(json!({"provider": "openai-chat"}), "", false), "No service set");
        let router = json!({"provider": "openai-chat", "api_base": "https://openrouter.ai/api/v1/"});
        assert_eq!(named(router, "", false), "OpenRouter API");
    }
}
