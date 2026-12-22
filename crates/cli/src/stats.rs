//! Token use over a period: RustHand's sessions, and for comparison Codex and Claude Code from their local logs.
//!
//! Codex: `~/.codex/sessions/**/rollout-*.jsonl`, the last `token_count` event of each rollout (cumulative usage;
//! input includes cached). Claude Code: `~/.claude/projects/*/*.jsonl`, assistant entries' `message.usage`, counted
//! once per message and request ID (input excludes cache reads and writes, which are added here). Costs are estimates
//! at API prices; models without a price are counted but not priced.

use crate::agentcli::{self, Kind};
use crate::commands::Outcome;
use crate::settings::Home;
use rusthand_runtime::brand::user_home;
use rusthand_runtime::pricing::lookup;
use rusthand_runtime::util::{commas, general, read_json, truthy};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Use {
    pub calls: i64,
    /// All input tokens, cached included.
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Totals {
    pub sessions: HashSet<String>,
    pub used: Use,
    pub cost: f64,
    /// Input tokens of models without a price.
    pub unpriced: i64,
}

/// Totals by tool and model.
pub type ByModel = BTreeMap<(&'static str, String), Totals>;

fn add(by: &mut ByModel, tool: &'static str, model: &str, session: &str, used: Use, cost: Option<f64>) {
    let total = by.entry((tool, model.to_string())).or_default();
    total.sessions.insert(session.into());
    total.used.calls += used.calls;
    total.used.input += used.input;
    total.used.cached += used.cached;
    total.used.written += used.written;
    total.used.output += used.output;
    match cost.or_else(|| Some(lookup(model)?.cost(used.input, used.cached, used.written, used.output))) {
        Some(cost) => total.cost += cost,
        None => total.unpriced += used.input,
    }
}

fn count(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

fn own(home: &Home, since: f64, by: &mut ByModel) {
    for s in home.all_sessions().into_iter().filter(|s| s.updated >= since) {
        let config = read_json(&s.path.join("config.json")).ok().flatten().unwrap_or_default();
        let cli = config["provider"].as_str().and_then(agentcli::by_id);
        if cli.is_some_and(|cli| cli.kind != Kind::Antigravity) {
            continue; // counted from the program's own logs
        }
        let used = Use {
            calls: count(&s.meta["model_calls"]),
            input: count(&s.meta["input_tokens"]),
            cached: count(&s.meta["cached_tokens"]),
            written: count(&s.meta["cache_write_tokens"]),
            output: count(&s.meta["output_tokens"]),
        };
        let cost = (s.meta["cost_known"] != false).then(|| s.meta["cost_usd"].as_f64().unwrap_or(0.0));
        add(by, "RustHand", config["model"].as_str().unwrap_or("unknown"), &s.id(), used, cost);
    }
}

/// The log files at most `depth` folders under `root` that were written to in the period. Links are not followed.
fn logs(root: &Path, depth: usize, since: SystemTime, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        let path = entry.path();
        if meta.is_dir() && depth > 0 {
            logs(&path, depth - 1, since, out);
        } else if meta.is_file()
            && path.extension() == Some("jsonl".as_ref())
            && meta.modified().is_ok_and(|at| at >= since)
        {
            out.push(path);
        }
    }
}

/// The records of a log, one at a time: a log can be large.
fn records(path: &Path) -> impl Iterator<Item = Value> {
    let mut reader = std::fs::File::open(path).ok().map(BufReader::new);
    std::iter::from_fn(move || {
        let mut line = Vec::new();
        let read = reader.as_mut()?.read_until(b'\n', &mut line).ok()?;
        (read > 0).then_some(line)
    })
    .filter_map(|line| serde_json::from_slice(&line).ok())
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn codex(root: &Path, since: SystemTime, by: &mut ByModel) {
    let mut files = Vec::new();
    logs(root, 8, since, &mut files);
    for path in files.iter().filter(|p| stem(p).starts_with("rollout-")) {
        let (mut model, mut total, mut calls) = (String::from("unknown"), Value::Null, 0);
        for event in records(path) {
            let payload = &event["payload"];
            if event["type"] == "turn_context" {
                model = payload["model"].as_str().filter(|m| !m.is_empty()).map_or(model, String::from);
            } else if event["type"] == "event_msg" && payload["type"] == "token_count" && truthy(&payload["info"]) {
                calls += 1;
                total = Some(&payload["info"]["total_token_usage"]).filter(|t| truthy(t)).cloned().unwrap_or(total);
            }
        }
        if truthy(&total) {
            let used = Use {
                calls,
                input: count(&total["input_tokens"]),
                cached: count(&total["cached_input_tokens"]),
                written: count(&total["cache_write_input_tokens"]),
                output: count(&total["output_tokens"]),
            };
            add(by, "Codex", &model, &stem(path), used, None);
        }
    }
}

pub fn claude_code(root: &Path, since: SystemTime, by: &mut ByModel) {
    let mut files = Vec::new();
    logs(root, 1, since, &mut files);
    for path in files {
        let mut seen = HashSet::new();
        for event in records(&path) {
            let message = &event["message"];
            let usage = &message["usage"];
            if event["type"] != "assistant" || !truthy(usage) {
                continue;
            }
            if !seen.insert((message["id"].to_string(), event["requestId"].to_string())) {
                continue;
            }
            let cached = count(&usage["cache_read_input_tokens"]);
            let written = count(&usage["cache_creation_input_tokens"]);
            let input = count(&usage["input_tokens"]) + cached + written;
            let used = Use { calls: 1, input, cached, written, output: count(&usage["output_tokens"]) };
            add(by, "Claude Code", message["model"].as_str().unwrap_or("unknown"), &stem(&path), used, None);
        }
    }
}

pub fn report(by: &ByModel, by_model: bool) -> Vec<String> {
    let mut groups: BTreeMap<String, Totals> = BTreeMap::new();
    for ((tool, model), t) in by {
        let group = groups.entry(if by_model { format!("{tool} · {model}") } else { tool.to_string() }).or_default();
        group.sessions.extend(t.sessions.iter().cloned());
        group.used.calls += t.used.calls;
        group.used.input += t.used.input;
        group.used.cached += t.used.cached;
        group.used.output += t.used.output;
        group.cost += t.cost;
        group.unpriced += t.unpriced;
    }
    let width = groups.keys().map(|name| name.chars().count()).max().unwrap_or(0).max(8);
    let mut rows =
        vec![format!("{:width$}  sessions   calls     input  cached    output  est. cost at API prices", "")];
    let mut sorted: Vec<_> = groups.into_iter().collect();
    sorted.sort_by_key(|(_, t)| -t.used.input);
    for (name, t) in sorted {
        let cached = match t.used.input {
            0 => "-".to_string(),
            input => format!("{:.0}%", 100.0 * t.used.cached as f64 / input as f64),
        };
        let (dollars, cents) = ((t.cost * 100.0).round() as i64 / 100, (t.cost * 100.0).round() as i64 % 100);
        let more = if t.unpriced > 0 { " + unpriced" } else { "" };
        rows.push(format!(
            "{name:width$}  {:>8}  {:>6}  {:>7.2}M  {cached:>6}  {:>7.3}M  ${}.{cents:02}{more}",
            t.sessions.len(),
            t.used.calls,
            t.used.input as f64 / 1e6,
            t.used.output as f64 / 1e6,
            commas(dollars)
        ));
    }
    rows
}

pub fn run(home: &Home, days: f64, by_model: bool) -> Outcome {
    let days = if days.is_finite() { days.clamp(0.0, 36_500.0) } else { 7.0 };
    let since = SystemTime::now().checked_sub(Duration::from_secs_f64(days * 86400.0));
    let since = since.unwrap_or(SystemTime::UNIX_EPOCH);
    let mut by = ByModel::new();
    own(home, since.duration_since(SystemTime::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()), &mut by);
    codex(&user_home().join(".codex").join("sessions"), since, &mut by);
    claude_code(&user_home().join(".claude").join("projects"), since, &mut by);
    let span = general(days);
    println!("Token use in the last {span} days (RustHand sessions; Codex and Claude Code from their local logs)");
    for line in report(&by, by_model) {
        println!("{line}");
    }
    if by.is_empty() {
        println!("Nothing recorded in this period.");
    }
    Ok(0)
}
