//! `rusthand -p TASK`: one task without the interface. What the agent does goes to stderr (or, with `--json`, to
//! stdout as one event per line), its final reply to stdout.

use crate::agentcli::{self, AgentCli};
use crate::budget::{self, Limit, Limits, Max};
use crate::context::project_files;
use crate::hooks;
use crate::session::New;
use crate::settings::{Config, Home};
use crate::ui::text::duration;
use crate::ui::turn::interrupted;
use crate::usercommands::{expand, OWN};
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::brand::{COMMAND, VERSION};
use rusthand_runtime::calltrace::trace_dir;
use rusthand_runtime::control::{Control, Stop};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::link::Observer;
use rusthand_runtime::pyjson::dumps_unicode;
use rusthand_runtime::turn::STOPPED_LIMIT;
use rusthand_runtime::util::{local_time, now, py_str, read_json, truthy, utc_time};
use serde_json::{json, Value};
use std::error::Error;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Of the events `-p --json` prints; raised when an event changes its meaning or loses a field.
const JSON_SCHEMA: u32 = 1;

pub struct Print<'a> {
    /// `-`: read it from standard input.
    pub task: &'a str,
    pub overrides: Config,
    pub json: bool,
    /// The task is the next message of the last session here.
    pub cont: bool,
    /// ... or of the one this names.
    pub resume: Option<&'a str>,
    /// The cost and the time given for this run.
    pub limits: (Option<Max<f64>>, Option<Max<Duration>>),
}

/// An event as it is printed now.
fn json_line(mut event: Value) -> String {
    event["time"] = utc_time(now(), "%Y-%m-%dT%H:%M:%SZ").into();
    dumps_unicode(&event)
}

/// A reader that went away is not the agent's problem.
fn print_json(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

fn emit(event: Value) {
    print_json(&json_line(event));
}

/// How long nothing was printed, and whether that is long enough to say what an agent program is doing.
pub struct Silence {
    first: Duration,
    again: Duration,
    since: Instant,
    /// What was printed last was said about this silence.
    told: bool,
}

impl Default for Silence {
    fn default() -> Silence {
        Silence::new(Duration::from_secs(30), Duration::from_secs(60))
    }
}

impl Silence {
    /// It is spoken of after `first`, and then every `again`.
    pub fn new(first: Duration, again: Duration) -> Silence {
        Silence { first, again, since: Instant::now(), told: false }
    }

    fn is_long(&self) -> bool {
        self.since.elapsed() >= if self.told { self.again } else { self.first }
    }
}

pub fn run(home: &Home, cwd: &Path, print: Print) -> Result<i32, Box<dyn Error + Send + Sync>> {
    let mut task = print.task.to_string();
    if task.trim() == "-" {
        let mut raw = Vec::new();
        std::io::stdin().read_to_end(&mut raw)?;
        task = crate::context::unix_lines(&raw);
    }
    let task = task.trim();
    if task.is_empty() {
        eprintln!("No task: give it after -p, or use `-p -` and write it to standard input.");
        return Ok(2);
    }
    let mut earlier = None;
    if let Some(id) = print.resume.filter(|id| !id.is_empty()) {
        earlier = home.find(id);
        if earlier.is_none() {
            eprintln!("No single session matches '{id}' (see `{COMMAND} sessions --all`).");
            return Ok(2);
        }
    } else if print.cont || print.resume.is_some() {
        earlier = home.sessions_in(cwd, false).into_iter().next().map(|s| s.path);
        if earlier.is_none() {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
    }
    // before anything starts: a limit that cannot hold is refused
    let limited = |config: &Config| {
        let limits = Limits::new(print.limits, &home.load_settings(), config);
        let refused = |why: String| {
            eprintln!("{why}");
            if print.json {
                emit(json!({"type": "result", "status": "error", "summary": why}));
            }
        };
        limits.map_err(refused).ok()
    };
    let ended = match earlier {
        Some(dir) => {
            let mut overrides = print.overrides;
            // a session keeps the API it was started with
            let bound = ["provider", "api_base", "api_key_env"].into_iter().filter(|k| overrides.contains_key(*k));
            let bound: Vec<&str> = bound.collect();
            if !bound.is_empty() {
                let flags: Vec<String> = bound.iter().map(|k| format!("--{}", k.replace('_', "-"))).collect();
                eprintln!("Ignored for a resumed session: {}.", flags.join(", "));
            }
            overrides.retain(|k, _| !["provider", "api_base", "api_key_env"].contains(&k.as_str()));
            let config = read_json(&dir.join("config.json"))?;
            let mut config = config.as_ref().and_then(Value::as_object).cloned().unwrap_or_default();
            config.extend(overrides.clone());
            let Some(limits) = limited(&config) else { return Ok(2) };
            match agentcli::of(&config) {
                Some(cli) => delegate(home, cli, &dir, (task, overrides), &limits, print.json, true)?,
                None => work(home, &dir, Some((task, overrides)), &limits, print.json)?,
            }
        }
        None => {
            let config = home.new_config(cwd, false, &print.overrides)?;
            let Some(limits) = limited(&config) else { return Ok(2) };
            let Some(dir) = start(home, cwd, task, print.overrides, print.json)? else { return Ok(2) };
            match agentcli::of(&config) {
                Some(cli) => delegate(home, cli, &dir, (task, Config::new()), &limits, print.json, false)?,
                None => work(home, &dir, None, &limits, print.json)?,
            }
        }
    };
    match ended {
        // the answer is what stdout is for: `x=$(rusthand -p ...)` must not take an error for one
        (0, summary) if !summary.is_empty() => println!("{summary}"),
        (_, summary) if !summary.is_empty() => eprintln!("{summary}"),
        _ => {}
    }
    Ok(ended.0)
}

/// A new session with its task.md; `None` (said why) when there is nothing to sign its requests with.
fn start(
    home: &Home,
    cwd: &Path,
    task: &str,
    overrides: Config,
    json: bool,
) -> Result<Option<PathBuf>, Box<dyn Error + Send + Sync>> {
    let trusted = home.trust(cwd) == Some(true);
    // an agent program finds a project's instructions by itself, and decides by its own rules
    let program = agentcli::of(&home.new_config(cwd, false, &overrides)?).is_some();
    if !program && !trusted && (!project_files(cwd).is_empty() || home.skills(cwd, true) != home.skills(cwd, false)) {
        // Nobody is asked here, so without this line the project's instructions would just quietly be missing.
        eprintln!(
            "This folder is not trusted, so its AGENTS.md and project skills are left out. To load them, run \
             `{COMMAND} trust` here."
        );
    }
    let dir = home.create(New { cwd: Some(cwd), overrides, ..New::default() })?;
    let mut agent = Agent::new(&dir)?;
    agent.load_config()?;
    if let Some(problem) = home.credentials_problem(&config_of(&agent)) {
        // before any request: the service would only answer 401
        drop(agent);
        let _ = std::fs::remove_dir_all(trace_dir(&dir));
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("{problem}");
        if json {
            emit(json!({"type": "result", "status": "error", "summary": problem}));
            // a script still gets its result
        }
        return Ok(None);
    }
    if program {
        return Ok(Some(dir));
    }
    let task = expand(home, cwd, task, trusted, OWN).unwrap_or_else(|| task.to_string());
    std::fs::write(dir.join("task.md"), format!("{}{task}\n", home.context_block(cwd, trusted)))?;
    Ok(Some(dir))
}

fn config_of(agent: &Agent) -> Config {
    agent.cfg.as_object().cloned().unwrap_or_default()
}

/// Ctrl+C (and a request to end) stops the turn; a second one ends the process at once.
fn stop_on_interrupt(control: Control) {
    let again = Mutex::new(false);
    let _ = ctrlc::set_handler(move || {
        if std::mem::replace(&mut *again.lock().unwrap_or_else(|e| e.into_inner()), true) {
            rusthand_runtime::proc::exit(130);
        }
        control.cancel();
    });
}

/// Show what the agent does while it works: as events on stdout, or as lines on stderr. Returns what the model has said
/// since it last used a tool, which the lines do not show.
fn show_activity(agent: &mut Agent, dir: &Path, json: bool, resumed: bool) -> Arc<Mutex<String>> {
    let mut show = if json {
        emit(json!({"type": "session", "schema": JSON_SCHEMA, "id": session_id(dir),
            "path": dir.to_string_lossy(), "version": VERSION, "resumed": resumed}));
        observer(true, Silence::default(), print_json)
    } else {
        observer(false, Silence::default(), |line| eprintln!("{line}"))
    };
    let said = Arc::new(Mutex::new(String::new()));
    let into = said.clone();
    agent.link.observer = Some(Box::new(move |kind, data| {
        let mut said = into.lock().unwrap_or_else(|e| e.into_inner());
        match kind {
            "stream" if data["event"] == "response.output_text.delta" => {
                *said += data["data"]["delta"].as_str().unwrap_or_default();
            }
            "model_call" | "tool_start" | "retry" | "transport_fallback" => said.clear(),
            _ => {}
        }
        show(kind, data);
    }));
    said
}

/// Tell the person that a limit ended the run, after what the model said last, which is no answer and so not for stdout.
fn tell_limit(said: &str, message: &str, json: bool) {
    if !json && !said.is_empty() {
        eprintln!("{said}");
    }
    eprintln!("{message}");
}

fn session_id(dir: &Path) -> String {
    dir.file_name().unwrap_or_default().to_string_lossy().into()
}

/// Gives `print` a line for each thing to show of what the agent does.
pub fn observer(json: bool, mut silence: Silence, mut print: impl FnMut(&str) + Send + 'static) -> Observer {
    let mut activity = Activity::default();
    Box::new(move |kind, data| {
        let progress = kind == "cli_progress"; // told of all the time
        if progress && !silence.is_long() {
            return;
        }
        let lines: Vec<String> = match json {
            true => json_event(kind, data).map(json_line).into_iter().collect(),
            false => activity.lines(kind, data),
        };
        if !lines.is_empty() {
            lines.iter().for_each(|line| print(line));
            (silence.since, silence.told) = (Instant::now(), progress);
        }
    })
}

/// Have an agent program answer a message, in a new session or an earlier one. Returns what [`work`] does.
fn delegate(
    home: &Home,
    cli: &AgentCli,
    dir: &Path,
    (message, overrides): (&str, Config),
    limits: &Limits,
    json: bool,
    resumed: bool,
) -> Result<(i32, String), Box<dyn Error + Send + Sync>> {
    let session = dir.to_string_lossy();
    let Some(program) = cli.find() else {
        eprintln!("{}", cli.missing());
        if json {
            emit(json!({"type": "result", "status": "error", "summary": cli.missing(), "session": session}));
        }
        return Ok((2, String::new()));
    };
    let mut agent = Agent::new(dir)?;
    agent.link.log_to_stderr = false;
    agent.load_config()?;
    if let Some(cfg) = agent.cfg.as_object_mut() {
        cfg.extend(overrides);
    }
    let workdir = PathBuf::from(agent.cfg["workdir"].as_str().unwrap_or("."));
    agent.max_run_cost = limits.cost;
    stop_on_interrupt(agent.control.clone());
    limits.watch(&agent.control);
    let said = show_activity(&mut agent, dir, json, resumed);
    let trusted = home.trust(&workdir) == Some(true);
    let message = expand(home, &workdir, message, trusted, OWN).unwrap_or_else(|| message.to_string());
    let ended = match agentcli::run(cli, &program, &mut agent, &message) {
        Ok(ended) => ended,
        Err(RunError::Stopped(CallError::Cancelled)) => {
            agent.interrupted()?;
            agent.finish("interrupted", "interrupted by the user")?;
            eprintln!("Interrupted.");
            return Ok((130, String::new()));
        }
        Err(e) => return Err(e.into()),
    };
    // it can have answered all the same, and ended without an error: that must not hide what was not done
    if !ended.denied.is_empty() {
        eprintln!("{} did not allow:", cli.label);
        for line in &ended.denied {
            eprintln!("  ✗ {line}");
        }
        eprintln!("{}", cli.allow);
    }
    let status = match (ended.ok, resumed) {
        _ if ended.limit.is_some() => STOPPED_LIMIT,
        (false, _) => "error",
        (true, true) => "replied",
        (true, false) => "done",
    };
    let model = [&agent.meta["cli_model"], &agent.cfg["model"]].into_iter().find(|m| truthy(m)).cloned();
    let used = &ended.usage;
    let stopped = ended.limit.map(|limit| (limit, limits.reached(limit, used.cost, &session_id(dir))));
    let code = if stopped.is_some() { budget::EXIT_CODE } else { i32::from(!ended.ok) };
    if json {
        let usage = json!({"input_tokens": used.input, "cached_tokens": used.cached,
            "cache_write_tokens": used.written, "output_tokens": used.output, "cost_usd": used.cost});
        let mut event = json!({"type": "result", "status": status, "summary": ended.summary, "session": session,
            "provider": cli.id, "model": model, "usage": usage, "denied": ended.denied});
        if let Some((limit, message)) = stopped {
            event["limit"] = limits.event(limit);
            event["summary"] = message.as_str().into();
            tell_limit("", &message, json);
        }
        emit(event);
        return Ok((code, String::new()));
    }
    let mut parts = vec![cli.label.to_string()];
    parts.extend(model.map(|m| py_str(&m)));
    if let (Some(input), Some(output)) = (used.input, used.output) {
        parts.push(format!("in {} out {}", short_count(input as f64), short_count(output as f64)));
    }
    parts.extend(used.cost.map(|c| format!("≈${c:.2} at API prices")));
    let line = format!("{} · {status} · session {session}", parts.join(" · "));
    if let Some((_, message)) = stopped {
        let said = said.lock().unwrap_or_else(|e| e.into_inner());
        tell_limit(said.trim(), &format!("{line}\n{message}"), json);
        return Ok((code, String::new()));
    }
    eprintln!("{line}");
    Ok((code, ended.summary))
}

/// Run a session. A new one works on its task.md; an earlier one gets `message` as its next message, with the settings
/// for this run, and ends when the model replies. Returns the exit code and what to print of the result.
fn work(
    home: &Home,
    dir: &Path,
    message: Option<(&str, Config)>,
    limits: &Limits,
    json: bool,
) -> Result<(i32, String), Box<dyn Error + Send + Sync>> {
    let mut agent = Agent::new(dir)?;
    agent.link.log_to_stderr = false;
    agent.load_config()?;
    let workdir = match agent.cfg["workdir"].as_str().filter(|d| !d.is_empty()) {
        Some(set) => PathBuf::from(set),
        None => std::env::current_dir()?,
    };
    agent.max_run_cost = limits.cost;
    stop_on_interrupt(agent.control.clone());
    limits.watch(&agent.control);
    hooks::attach(home, &mut agent, &workdir);
    let said = show_activity(&mut agent, dir, json, message.is_some());
    let mut cost_before = 0.0;
    let outcome = match message {
        None => agent.run().map(|code| {
            let status = py_str(&agent.meta["status"]);
            (code, status, agent.meta["finish_summary"].as_str().unwrap_or_default().to_string())
        }),
        Some((message, overrides)) => {
            agent.start()?;
            cost_before = agent.meta["cost_usd"].as_f64().unwrap_or(0.0);
            if let Some(cfg) = agent.cfg.as_object_mut() {
                cfg.extend(overrides);
            }
            if let Some(problem) = home.credentials_problem(&config_of(&agent)) {
                eprintln!("{problem}");
                if json {
                    let session = dir.to_string_lossy();
                    emit(json!({"type": "result", "status": "error", "summary": problem, "session": session}));
                }
                return Ok((2, String::new()));
            }
            let trusted = agent.cfg["project_instructions"] != false;
            let message = expand(home, &workdir, message, trusted, OWN).unwrap_or_else(|| message.to_string());
            // leaves the session idle, for the next message
            agent.submit(&message, &[], false).map(|(status, summary)| {
                let failed = status == "error" || status == "stopped_usage_limit";
                (i32::from(failed), status, summary)
            })
        }
    };
    let said = said.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
    let mut limit = None;
    let (code, status, mut summary) = match outcome {
        Ok((_, status, summary)) if status == STOPPED_LIMIT => {
            limit = Some(Limit::Cost);
            (budget::EXIT_CODE, status, summary)
        }
        Ok(ended) => ended,
        Err(RunError::Stopped(CallError::Cancelled)) if agent.control.stopped_by() == Some(Stop::Time) => {
            interrupted(&mut agent, &said)?;
            agent.finish(STOPPED_LIMIT, "the time limit was reached")?;
            limit = Some(Limit::Time);
            (budget::EXIT_CODE, STOPPED_LIMIT.into(), String::new())
        }
        Err(RunError::Stopped(CallError::Cancelled)) => {
            agent.interrupted()?;
            agent.finish("interrupted", "interrupted by the user")?;
            eprintln!("Interrupted.");
            return Ok((130, String::new()));
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(limit) = limit {
        let known = agent.meta["cost_known"] != false;
        let cost = agent.meta["cost_usd"].as_f64().map(|c| c - cost_before).filter(|c| known && *c > 0.0);
        summary = limits.reached(limit, cost, &session_id(dir));
    }
    if json {
        let kept =
            ["model_calls", "tool_calls", "input_tokens", "cached_tokens", "cache_write_tokens", "output_tokens"];
        let usage: Config = kept.into_iter().chain(["cost_usd"]).map(|k| (k.into(), agent.meta[k].clone())).collect();
        let mut event = json!({"type": "result", "status": status, "summary": summary,
            "session": dir.to_string_lossy(), "model": agent.cfg["model"], "usage": usage});
        if let Some(limit) = limit {
            event["limit"] = limits.event(limit);
            tell_limit("", &summary, json);
        }
        emit(event);
        return Ok((code, String::new()));
    }
    let line = format!("{} · {status} · session {}", status_text(&agent), dir.display());
    if limit.is_some() {
        tell_limit(&said, &format!("{line}\n{summary}"), json);
        return Ok((code, String::new()));
    }
    eprintln!("{line}");
    Ok((code, summary))
}

fn json_event(kind: &str, data: &Value) -> Option<Value> {
    let with = |kind: &str| {
        let mut event = json!({ "type": kind });
        if let (Some(event), Some(data)) = (event.as_object_mut(), data.as_object()) {
            event.extend(data.clone());
        }
        event
    };
    Some(match kind {
        "stream" => {
            let name = match data["event"].as_str()? {
                "response.output_text.delta" => "text",
                "response.reasoning_summary_text.delta" => "reasoning",
                _ => return None,
            };
            json!({"type": name, "delta": data["data"]["delta"].as_str().unwrap_or_default()})
        }
        "model_call" => json!({"type": kind, "turn": data["turn"]}),
        "tool_start" => json!({"type": kind, "name": data["name"], "args": data["args"]}),
        "tool_end" => json!({"type": kind, "name": data["name"], "result": py_str(&data["result"])}),
        "denied" => json!({"type": kind, "name": data["name"], "args": data["args"], "message": data["message"]}),
        "cli_notice" => json!({"type": "notice", "message": data["message"]}),
        "cli_progress" => json!({"type": "progress", "turn_seconds": data["turn_seconds"], "doing": data["doing"],
            "tasks": data["tasks"], "silent_seconds": data["silent_seconds"], "heartbeat": data["heartbeat"],
            "message": progress_text(data)}),
        "transcript_edit" => with("context_edit"),
        "retry" | "transport_fallback" | "compaction_start" | "compaction" | "compaction_failed" => with(kind),
        _ => return None,
    })
}

fn progress_text(data: &Value) -> String {
    format!("{} · {}", py_str(&data["what"]), py_str(&data["heard"]))
}

/// Plain lines on stderr for what the agent does. What the model says between commands is shown; its last words are
/// not, because they are the answer and go to stdout.
#[derive(Default)]
struct Activity {
    said: String,
}

impl Activity {
    fn lines(&mut self, kind: &str, data: &Value) -> Vec<String> {
        match kind {
            "stream" if data["event"] == "response.output_text.delta" => {
                self.said += data["data"]["delta"].as_str().unwrap_or_default();
            }
            "model_call" => self.said.clear(),
            "tool_start" => {
                let said = std::mem::take(&mut self.said);
                let command = match (data["shown"].as_str(), data["args"]["command"].as_str()) {
                    (Some(shown), _) => shown.to_string(),
                    (None, Some(command)) => format!("$ {command}"),
                    (None, None) => py_str(&data["name"]),
                };
                return [said.trim(), &command].into_iter().filter(|s| !s.is_empty()).map(String::from).collect();
            }
            "tool_end" => {
                // an agent program says whether a tool failed; what it denied has a line of its own
                if let Some(failed) = data.get("failed") {
                    let why = failed.as_str().filter(|why| !why.is_empty() && data["denied"] != true);
                    return why.map(|why| format!("  {why}")).into_iter().collect();
                }
                let result = py_str(&data["result"]);
                let last = result.trim_end().lines().last().unwrap_or_default();
                if !last.starts_with("[exit 0,") {
                    return vec![format!("  {last}")];
                }
            }
            "denied" => return vec![format!("  ✗ not allowed: {}", py_str(&data["shown"]))],
            "cli_notice" => return vec![format!("  ! {}", py_str(&data["message"]))],
            "cli_progress" => {
                let turn = duration(data["turn_seconds"].as_f64().unwrap_or_default());
                return vec![format!("  … {turn}: {} · {}", progress_text(data), local_time("%H:%M:%S"))];
            }
            "retry" | "transport_fallback" | "compaction_failed" => {
                self.said.clear(); // the attempt's text is taken back
                return data["message"].as_str().map(String::from).into_iter().collect();
            }
            _ => {}
        }
        Vec::new()
    }
}

/// 1234 as "1.2K".
pub fn short_count(n: f64) -> String {
    match n {
        n if n >= 1e6 => format!("{:.1}M", n / 1e6),
        n if n >= 1e3 => format!("{:.1}K", n / 1e3),
        n => format!("{}", n as i64),
    }
}

pub fn cost_text(agent: &Agent) -> Option<String> {
    let meta = &agent.meta;
    if meta["cost_known"] == false || !truthy(&meta["input_tokens"]) {
        return None;
    }
    let cost = meta["cost_usd"].as_f64().unwrap_or(0.0);
    Some(match meta["auth"] == "chatgpt" {
        true => format!("≈${cost:.2} at API prices"),
        false => format!("${cost:.2}"),
    })
}

/// Model, effort, context use, tokens and cost of a session, in one line.
pub fn status_text(agent: &Agent) -> String {
    let count = |key: &str| agent.meta[key].as_f64().unwrap_or(0.0);
    let used = count("last_context_tokens");
    let context = match agent.cfg["context_window"].as_f64().filter(|w| *w > 0.0) {
        Some(w) => format!("{}/{} ({:.0}%)", short_count(used), short_count(w), 100.0 * used / w),
        None => short_count(used),
    };
    let input = count("input_tokens");
    let cached = match input > 0.0 {
        true => format!(" ({:.0}% cached)", 100.0 * count("cached_tokens") / input),
        false => String::new(),
    };
    let cost = cost_text(agent).map(|c| format!(" · {c}")).unwrap_or_default();
    let (model, effort) = (py_str(&agent.cfg["model"]), py_str(&agent.cfg["reasoning_effort"]));
    let (sent, got) = (short_count(input), short_count(count("output_tokens")));
    format!("{model} · {effort} · context {context} · session in {sent}{cached} out {got}{cost}")
}
