//! `rusthand check`: a live check of a provider or the ChatGPT sign-in. The model list, then a tiny agent run that
//! streams, calls bash, carries reasoning and harness notes across requests, and finishes.

use crate::agentcli;
use crate::assets::PROMPT;
use crate::cli::Check;
use crate::commands::{discovery_error, Outcome};
use crate::services::{self, service};
use crate::settings::{address, provider_of, text, Config, Home, DEFAULT_MODEL};
use rusthand_runtime::agent::Agent;
use rusthand_runtime::auth::{api_key, USAGE_URL};
use rusthand_runtime::brand::{make_private, user_agent, COMMAND, VERSION};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::http::{send, Request};
use rusthand_runtime::pyjson::dumps;
use rusthand_runtime::sse::read_stream;
use rusthand_runtime::util::{clip, commas, text_part, user_message, uuid4_hex, write_json};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TASK: &str = "This is a connectivity check of the RustHand harness. Call the bash tool with command \
'echo rusthand-check && cat check_token.txt' right now, then reply with its output.";

struct Report(bool);

impl Report {
    fn row(&mut self, passed: bool, text: String) {
        self.0 &= passed;
        println!("  {} {text}", if passed { '✓' } else { '✗' });
    }
}

/// A folder for the run, gone when the check has ended.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run(home: &Home, args: &Check) -> Outcome {
    let preset = args.service.as_deref().and_then(service);
    let mut overrides = Config::new();
    if let Some(preset) = preset {
        overrides.insert("provider".into(), preset.provider.into());
        match services::settings(preset, &[], None) {
            Ok(settings) => overrides.extend(settings),
            // an Azure resource: only the person can name it
            Err(why) if args.api_base.is_none() => {
                eprintln!("{why} Pass --api-base with the service's address.");
                return Ok(2);
            }
            Err(_) => {
                overrides.insert("api_key_env".into(), preset.api_key_env.into());
                overrides.insert("model".into(), preset.model.into());
            }
        }
    }
    for (key, value) in [
        ("provider", &args.provider),
        ("api_base", &args.api_base),
        ("api_key_env", &args.api_key_env),
        ("model", &args.model),
    ] {
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            overrides.insert(key.into(), value.into());
        }
    }
    let mut cfg = home.new_config(&std::env::current_dir()?, false, &overrides)?;
    if let Some(cli) = agentcli::of(&cfg) {
        eprintln!("{} makes its own model calls; try it with `{COMMAND} -p \"Say hello\"`.", cli.label);
        return Ok(2);
    }
    if let Some(problem) = home.credentials_problem(&cfg) {
        eprintln!("{problem}");
        return Ok(1);
    }
    let store = home.store();
    let plan = home.uses_plan(&cfg) && !overrides.contains_key("api_key_env");
    let provider = provider_of(&cfg).to_string();
    let base = text(&cfg, "api_base").unwrap_or(address(&provider)?.0).to_string();
    let key = if plan {
        let account = store.active()?.unwrap_or_default();
        let name = account["email"].as_str().or(account["subject"].as_str()).unwrap_or("unknown");
        println!("RustHand {VERSION} check: Sign in with ChatGPT as {name}");
        println!("  Using ChatGPT plan · Manage usage: {USAGE_URL}");
        println!("  This sends a few small requests on your ChatGPT plan.");
        store.access_token(false)?
    } else {
        println!("RustHand {VERSION} check: {provider} at {base}");
        match cfg["auth"] == "google" {
            true => rusthand_runtime::google::token(false)?,
            false => api_key(&store, text(&cfg, "api_key_env")).unwrap_or_default(),
        }
    };
    let mut report = Report(true);
    let listed = home.refresh_models(&key, &base, &provider, Duration::from_secs(60));
    let mut slugs = Vec::new();
    match listed {
        Ok(models) => {
            slugs = models.iter().filter_map(|m| Some(m["slug"].as_str()?.to_string())).collect::<Vec<_>>();
            let sample = if slugs.is_empty() { "none".into() } else { slugs[..slugs.len().min(6)].join(", ") };
            report.row(!slugs.is_empty(), format!("{} models listed (sample: {sample})", slugs.len()));
        }
        Err(e) if plan => {
            report.row(false, format!("listing models failed: {}", discovery_error(&e)));
            return Ok(1);
        }
        Err(e) => println!("  · model list skipped ({})", discovery_error(&e)),
    }
    if plan && args.model.is_none() && slugs.iter().any(|s| s == DEFAULT_MODEL) {
        cfg.insert("model".into(), DEFAULT_MODEL.into()); // not the person's, which may be a large one
    }
    let Some(model) = text(&cfg, "model").map(String::from).or_else(|| slugs.first().cloned()) else {
        return Err("Pass --model MODEL (none configured and model list returned none).".into());
    };
    cfg.insert("model".into(), model.as_str().into());
    cfg.insert("reasoning_effort".into(), args.effort.as_str().into());
    cfg.insert("max_turns".into(), 6.into());
    println!("  model for the run: {model} (reasoning effort {})", args.effort);
    let ran = agent_run(home, cfg, &mut report)?;
    let calls = ran.meta["model_calls"].as_i64().unwrap_or(0);
    if plan {
        match reasoning_round_trip(&store.access_token(false)?, &model, &base) {
            Ok(kept) => {
                report.row(true, format!("encrypted reasoning round trip: {kept} item(s) returned and accepted"))
            }
            Err(why) => report.row(false, format!("encrypted reasoning round trip: {why}")),
        }
    }
    report.row(ran.done && calls >= 2, format!("multi-turn tool + status round trip accepted ({calls} model calls)"));
    let count = |key: &str| commas(ran.meta[key].as_i64().unwrap_or(0));
    let (input, cached, output) = (count("input_tokens"), count("cached_tokens"), count("output_tokens"));
    println!("  tokens: input {input} (cached {cached}), output {output}");
    println!("{}", if report.0 { "All checks passed." } else { "Some checks failed." });
    Ok(i32::from(!report.0))
}

struct Ran {
    done: bool,
    meta: Value,
}

fn agent_run(
    home: &Home,
    mut cfg: Config,
    report: &mut Report,
) -> Result<Ran, Box<dyn std::error::Error + Send + Sync>> {
    let scratch = Scratch(std::env::temp_dir().join(format!("rusthand-check-{}", uuid4_hex())));
    let (session, work) = (scratch.0.join("session"), scratch.0.join("work"));
    std::fs::create_dir_all(&session)?;
    std::fs::create_dir_all(&work)?;
    make_private(&scratch.0);
    std::fs::write(work.join("check_token.txt"), "ok\n")?;
    std::fs::write(session.join("prompt.md"), PROMPT)?;
    std::fs::write(session.join("task.md"), format!("{}{TASK}\n", home.context_block(&work, false)))?;
    cfg.insert("workdir".into(), work.to_string_lossy().into());
    write_json(&session.join("config.json"), &cfg.into())?;
    let mut agent = Agent::new(&session)?;
    agent.link.log_to_stderr = false;
    agent.store = home.store();
    let events = Arc::new(Mutex::new((0, 0)));
    let counted = events.clone();
    let outputs = Arc::new(Mutex::new(Vec::<String>::new()));
    let shown = outputs.clone();
    agent.link.observer = Some(Box::new(move |kind, data| match kind {
        "stream" => {
            let mut counts = counted.lock().unwrap_or_else(|e| e.into_inner());
            counts.0 += 1;
            counts.1 += i32::from(data["event"] == "response.output_text.delta");
        }
        "tool_end" => {
            let result = data["result"].as_str().unwrap_or_default().to_string();
            shown.lock().unwrap_or_else(|e| e.into_inner()).push(result);
        }
        _ => {}
    }));
    let code = agent.run()?;
    let meta = agent.meta.clone();
    let done = meta["status"] == "done" && code == 0;
    let status = meta["status"].as_str().unwrap_or_default();
    let why = match done {
        true => String::new(),
        false => format!(" — {}", clip(meta["finish_summary"].as_str().unwrap_or_default(), 600)),
    };
    report.row(done, format!("agent run: status {status} after {} model calls{why}", meta["model_calls"]));
    let (all, texts) = *events.lock().unwrap_or_else(|e| e.into_inner());
    report.row(texts >= 1, format!("streaming: {all} events, {texts} with text"));
    let ran = outputs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|o| o.starts_with("rusthand-check\nok\n"));
    report.row(ran, "function tool call (bash) accepted and executed".into());
    Ok(Ran { done, meta })
}

/// Two direct calls: one that needs some reasoning, then one that sends its encrypted reasoning back. Returns how many
/// reasoning items went both ways.
fn reasoning_round_trip(token: &str, model: &str, base: &str) -> Result<usize, String> {
    let user = |text: &str| user_message(vec![text_part(text)]);
    let mut items = vec![user(
        "A train leaves at 09:47 and arrives at 14:12; a second leg takes 2h55m after a 38-minute wait. At what time \
         does the trip end? Answer with the time only.",
    )];
    let first = respond(token, model, base, &items).map_err(|e| e.to_string())?;
    let output = first["output"].as_array().cloned().unwrap_or_default();
    let kept: Vec<Value> = output
        .iter()
        .filter(|it| it["type"] == "reasoning" && it["encrypted_content"].as_str().is_some_and(|c| !c.is_empty()))
        .map(|it| {
            let keys = ["type", "id", "summary", "encrypted_content"];
            keys.iter().filter_map(|k| Some((k.to_string(), it.get(*k)?.clone()))).collect::<Config>().into()
        })
        .collect();
    if kept.is_empty() {
        return Err("no encrypted reasoning item was returned".into());
    }
    let count = kept.len();
    items.extend(kept);
    let said = output.iter().filter(|it| it["type"] == "message");
    items.extend(said.map(|it| json!({"type": "message", "role": "assistant", "content": it["content"]})));
    items.push(user("Add 1 hour 5 minutes to that. Time only."));
    let second = respond(token, model, base, &items).map_err(|e| e.to_string())?;
    match second["status"] == "completed" {
        true => Ok(count),
        false => Err(format!("the second request ended as {}", second["status"])),
    }
}

fn respond(token: &str, model: &str, base: &str, items: &[Value]) -> Result<Value, CallError> {
    let body = dumps(&json!({"model": model, "instructions": "You are a careful assistant.", "store": false,
        "stream": true, "reasoning": {"effort": "high"}, "include": ["reasoning.encrypted_content"], "input": items}));
    let headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Authorization".into(), format!("Bearer {token}")),
        ("User-Agent".into(), user_agent()),
    ];
    let url = format!("{}/responses", base.trim_end_matches('/'));
    let timeout = Duration::from_secs(300);
    let answer = send(Request { url: &url, headers, body: Some(body.as_bytes()), timeout, abort: None })?;
    if !answer.ok() {
        return Err(CallError::status(answer.status, answer.text()?));
    }
    read_stream(answer.body, &mut |_, _| Ok(()))
}
