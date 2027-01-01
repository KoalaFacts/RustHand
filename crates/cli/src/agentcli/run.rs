//! One message to a program, and what it does until it answers.

use super::events::{self, Event, Task, Usage};
use super::progress::{progress, Doing};
use super::{AgentCli, Kind, Turn};
use crate::budget::Limit;
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::control::Stop;
use rusthand_runtime::errors::CallError;
use rusthand_runtime::link::local_error;
use rusthand_runtime::proc::{return_code, Tree};
use rusthand_runtime::pyjson::{dumps, round_to};
use rusthand_runtime::turn::STOPPED_LIMIT;
use rusthand_runtime::util::{clip, now, sha, shell_path, text_part, truncate_middle, user_message};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// How long output may still come after the program has ended. Something it left running can hold its output open for
/// good.
const AFTER_EXIT: Duration = Duration::from_secs(2);
/// A tool's output as an observer gets it; all of it is in the session.
const SHOWN_OUTPUT: usize = 40_000;
/// How often the program is looked after, and a display told what it is doing.
const TICK: Duration = Duration::from_millis(100);

/// How a message was answered.
#[derive(Clone, Debug)]
pub struct Ended {
    pub ok: bool,
    /// The answer, or why there is none.
    pub summary: String,
    pub usage: Usage,
    /// What the program did not let its model do, each in a line.
    pub denied: Vec<String>,
    /// The answer was among what an observer was shown.
    pub shown: bool,
    /// The limit that ended it: then `ok` is false.
    pub limit: Option<Limit>,
}

/// Send `message` to the program, in its own session when this one has been used before. The agent's notes go before it:
/// the program sees nothing else of what happened here since. It is started once the agent's `tools_gate` is open, which
/// is then taken away: a gate that is still there after a cancel says that the program was never started.
pub fn run(cli: &AgentCli, program: &Path, agent: &mut Agent, message: &str) -> Result<Ended, RunError> {
    let _lock = agent.lock()?;
    let cfg = agent.cfg.clone();
    agent.load_state()?;
    let turn = agent.count("turn") + 1;
    agent.meta["turn"] = turn.into();
    agent.link.turn = turn;
    agent.meta["status"] = "running".into();
    agent.meta["auth"] = cli.id.into();
    let notes = agent.notes.join("\n");
    let whole = if notes.is_empty() { message.to_string() } else { format!("{notes}\n\n{message}") };
    agent.items.push(user_message(vec![text_part(&whole)]));
    agent.link.journal("user", json!({"text": message, "images": 0}))?;
    agent.save_transcript(true)?;
    agent.save_meta()?;
    // when its time is up already, the program is killed as it starts
    if agent.control.stopped_by() == Some(Stop::Person) {
        return Err(CallError::Cancelled.into());
    }
    // its tools run without asking here first: the files are recorded before it starts
    while agent.tools_gate.as_ref().is_some_and(|taken| !taken()) {
        agent.control.sleep(0.05)?;
    }
    agent.tools_gate = None;

    let set = |key: &str| cfg[key].as_str().filter(|v| !v.is_empty());
    let resume = agent.meta["cli_session"].as_str().map(String::from);
    let (model, effort) = (set("model"), set("reasoning_effort"));
    let options = Turn { model, effort, resume: resume.as_deref(), max_cost: agent.max_run_cost };
    let mut command = cli.command(program, options);
    let failed = |e| local_error(&format!("{} could not be started", cli.label), e);
    command.current_dir(set("workdir").unwrap_or("."));
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree = Tree::spawn(command).map_err(failed)?;
    agent.control.set_command(Some(tree.killer()));
    agent.notes.clear();
    let input = cli.input(&whole);
    let mut stdin = tree.child.stdin.take().expect("piped");
    // not waited for: a program that ends early leaves it unread
    std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let errors = lines(tree.child.stderr.take().expect("piped"));
    let output = lines(tree.child.stdout.take().expect("piped"));

    let raw = File::create(agent.link.log_dir.join(format!("cli-{turn:03}.jsonl"))).map_err(failed)?;
    let mut show = Show {
        cli,
        agent,
        folder: set("workdir").unwrap_or(".").into(),
        raw,
        open: Vec::new(),
        calls: 0,
        said: String::new(),
        last: String::new(),
        end: None,
        used: Usage::default(),
        denied: Vec::new(),
        warning: None,
        minor: Vec::new(),
        start: Instant::now(),
        heard: None,
        answered: false,
        background: Vec::new(),
        exited: false,
        limit: None,
    };
    let read = show.read(&mut tree, &output);
    let status = match read {
        Ok(()) => tree.wait(None),
        Err(_) => tree.kill().map(Some),
    };
    show.agent.control.set_command(None);
    read?;
    let code = return_code(status.map_err(failed)?.expect("no limit"));
    match show.agent.control.stopped_by() {
        Some(Stop::Person) => return Err(CallError::Cancelled.into()),
        // a program that was killed never ends with 0: this one had ended by itself
        Some(Stop::Time) if !show.exited && code != 0 => show.limit = Some(Limit::Time),
        _ => {}
    }
    let errors = drain(&errors);
    Ok(show.finish(code, &errors)?)
}

/// The lines of a stream, read on a thread of its own so that neither stream can fill up and block the program.
fn lines(stream: impl Read + Send + 'static) -> Receiver<String> {
    let (send, receive) = channel();
    std::thread::spawn(move || {
        let mut stream = BufReader::new(stream);
        let mut line = Vec::new();
        while stream.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            if send.send(String::from_utf8_lossy(&line).trim_end().to_string()).is_err() {
                break;
            }
            line.clear();
        }
    });
    receive
}

/// The rest of a stream whose program has ended.
fn drain(lines: &Receiver<String>) -> Vec<String> {
    let end = Instant::now() + AFTER_EXIT;
    let next = || lines.recv_timeout(end.saturating_duration_since(Instant::now())).ok();
    std::iter::from_fn(next).filter(|line| !line.trim().is_empty()).collect()
}

struct Denial {
    id: String,
    name: String,
    line: String,
}

struct Open {
    id: String,
    name: String,
    args: Value,
    since: f64,
}

/// Turns what the program reports into the session's journal and what an observer is shown.
struct Show<'a> {
    cli: &'a AgentCli,
    agent: &'a mut Agent,
    /// Where the program works: the paths in it are shown from there.
    folder: PathBuf,
    raw: File,
    /// The tools at work: several can be, at once.
    open: Vec<Open>,
    calls: usize,
    /// What the model has said since it last used a tool.
    said: String,
    /// Its last whole message.
    last: String,
    /// How the last of its results ended: there can be several, as it goes on when something in the background is done.
    end: Option<(bool, Option<String>, Option<String>)>,
    /// What all of them say was used for this message.
    used: Usage,
    denied: Vec<Denial>,
    warning: Option<String>,
    /// The warnings about its own set-up.
    minor: Vec<String>,
    start: Instant,
    /// When the program last printed a line, of whatever kind.
    heard: Option<Instant>,
    /// Its last result has come, and nothing of its model since.
    answered: bool,
    /// What it runs in the background, as it told last.
    background: Vec<Task>,
    /// It ended before anyone stopped it, though something it left running may still hold its output.
    exited: bool,
    limit: Option<Limit>,
}

impl Show<'_> {
    fn read(&mut self, tree: &mut Tree, output: &Receiver<String>) -> Result<(), CallError> {
        let mut ended: Option<Instant> = None;
        let mut told = Instant::now();
        loop {
            if told.elapsed() >= TICK {
                told = Instant::now();
                self.tell_progress();
            }
            match output.recv_timeout(TICK) {
                Ok(line) => self.line(&line)?,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
                Err(RecvTimeoutError::Timeout) => {
                    let over = tree.try_wait().map_err(|e| local_error(self.cli.label, e))?.is_some();
                    if over && ended.is_none() {
                        self.exited = !self.agent.control.is_cancelled();
                    }
                    if over && ended.get_or_insert_with(Instant::now).elapsed() >= AFTER_EXIT {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// For the displays only, which decide when to show it: the journal gets nothing of it.
    fn tell_progress(&mut self) {
        let doing = match () {
            () if self.heard.is_none() => Doing::Starting,
            () if !self.open.is_empty() => {
                let task = |t: &Open| Task { what: shown(&t.name, &t.args, Some(&self.folder)), since: Some(t.since) };
                Doing::Tools(self.open.iter().map(task).collect())
            }
            () if !self.answered => Doing::Thinking,
            () if self.background.is_empty() => Doing::Answered,
            () => Doing::Background(self.background.clone()),
        };
        let silent = self.heard.unwrap_or(self.start).elapsed().as_secs_f64();
        let mut data = progress(self.cli, &doing, self.start.elapsed().as_secs_f64(), silent);
        data["exited"] = self.exited.into();
        self.agent.link.observe("cli_progress", data);
    }

    fn line(&mut self, line: &str) -> Result<(), CallError> {
        self.heard = Some(Instant::now());
        let kept = writeln!(self.raw, "{line}");
        kept.map_err(|e| local_error("the program's output could not be kept", e))?;
        let Ok(data) = serde_json::from_str::<Value>(line) else { return Ok(()) };
        for event in events::read(self.cli.kind, &data) {
            self.event(event)?;
        }
        Ok(())
    }

    fn stream(&mut self, kind: &str, delta: &str) {
        self.agent.link.observe("stream", json!({"event": kind, "data": {"delta": delta}}));
    }

    fn event(&mut self, event: Event) -> Result<(), CallError> {
        match event {
            Event::End { .. } => self.answered = true,
            Event::Text { .. } | Event::Reasoning(_) | Event::Thinking | Event::ToolStart { .. } => {
                self.answered = false; // it goes on after a result
            }
            _ => {}
        }
        match event {
            Event::Thinking => {}
            Event::Background(tasks) => self.background = tasks,
            Event::Session(id) => {
                // it goes on the next command line, so nothing else than an ID is taken
                let plain = id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
                if plain && !id.starts_with('-') && self.agent.meta["cli_session"] != id.as_str() {
                    self.agent.meta["cli_session"] = id.into();
                    self.agent.meta["cli_warnings"] = Value::Null; // said again in a new one
                    self.agent.save_meta()?; // now: a cancelled turn can be gone on from
                }
            }
            Event::Model(model) => self.agent.meta["cli_model"] = model.into(),
            Event::Text { text, whole } => {
                let gap = if whole && !self.said.is_empty() { "\n\n" } else { "" };
                let delta = format!("{gap}{text}");
                self.stream("response.output_text.delta", &delta);
                self.said += &delta;
                if whole {
                    self.last = text;
                    // nothing more of it comes: it need not wait for what happens next to be shown
                    self.agent.link.observe("stream", json!({"event": "response.output_item.done", "data": {}}));
                }
            }
            Event::Reasoning(text) => {
                self.stream("response.reasoning_summary_text.delta", &text);
                self.agent.link.journal("reasoning", json!({ "text": text }))?;
            }
            Event::ToolStart { id, name, args } => self.start(id, name, args)?,
            Event::ToolEnd { id, name, args, output, exit_code, failed } => {
                if !self.open.iter().any(|t| t.id == id) {
                    self.start(id.clone(), name, args)?; // told of only once it was over
                }
                let at = self.open.iter().position(|t| t.id == id).expect("just started");
                let tool = self.open.remove(at);
                self.stop(tool, &output, exit_code, failed)?;
            }
            Event::Denied { id, name, args, why } => self.deny(id, name, args, &why)?,
            Event::Warning(text) => {
                self.agent.link.observe("cli_notice", json!({ "message": text }));
                self.agent.link.journal("cli_notice", json!({ "text": text }))?;
                self.warning = Some(text);
            }
            Event::Minor(text) => {
                self.agent.link.journal("cli_notice", json!({ "text": text }))?;
                self.minor.push(text);
            }
            Event::CostLimit => self.limit = self.agent.max_run_cost.map(|_| Limit::Cost),
            Event::End { ok, reply, error, usage, total } => {
                self.account(&usage, total);
                self.end = Some((ok, reply, error));
            }
        }
        Ok(())
    }

    /// Add what a result tells to the session's counters and to what this message used. Of a total only what the
    /// counters do not have yet is new, so nothing is counted twice, and a total of zero after a crash takes nothing away.
    fn account(&mut self, told: &Usage, total: bool) {
        let agent = &mut *self.agent;
        let cost = agent.meta["cost_usd"].as_f64();
        // Codex gives its thread's total once in a run, then only what came on top
        let more = self.cli.kind == Kind::Codex && self.used.input.is_some();
        let before = match total && !more {
            true => Usage {
                input: agent.meta["input_tokens"].as_i64(),
                cached: agent.meta["cached_tokens"].as_i64(),
                written: agent.meta["cache_write_tokens"].as_i64(),
                output: agent.meta["output_tokens"].as_i64(),
                cost,
            },
            false => Usage { cost, ..Usage::default() },
        };
        let usage = told.since(&before);
        for (key, n) in [
            ("input_tokens", usage.input),
            ("cached_tokens", usage.cached),
            ("cache_write_tokens", usage.written),
            ("output_tokens", usage.output),
        ] {
            agent.meta[key] = (agent.count(key) + n.unwrap_or(0)).into();
        }
        if let Some(more) = usage.cost {
            agent.meta["cost_usd"] = (cost.unwrap_or(0.0) + more).into();
        }
        self.used.add(&usage);
        agent.meta["cost_known"] = self.used.cost.is_some().into();
    }

    /// Write down what the model said before something else happens.
    fn close_text(&mut self) -> Result<(), CallError> {
        let said = std::mem::take(&mut self.said);
        match said.trim() {
            "" => Ok(()),
            text => self.agent.link.journal("assistant", json!({ "text": text })),
        }
    }

    fn start(&mut self, id: String, name: String, args: Value) -> Result<(), CallError> {
        if self.open.iter().any(|t| t.id == id) {
            return Ok(()); // told of again while it works
        }
        self.close_text()?;
        let shown = shown(&name, &args, Some(&self.folder));
        self.agent.link.observe("tool_start", json!({"id": id, "name": name, "args": args, "shown": shown}));
        self.agent.meta["tool_calls"] = (self.agent.count("tool_calls") + 1).into();
        self.open.push(Open { id, name, args, since: now() });
        Ok(())
    }

    /// The journal gets a call together with its result: calls that ran at once would otherwise be mixed up there.
    fn stop(&mut self, tool: Open, output: &str, code: Option<i64>, failed: bool) -> Result<(), CallError> {
        let path = self.kept_output(&tool, output)?;
        let text = truncate_middle(output, SHOWN_OUTPUT, Some(&shell_path(&path)));
        let denied = self.denied.iter().any(|d| d.id == tool.id);
        let why = failed.then(|| {
            let line = first_line(output);
            code.map_or_else(|| line.to_string(), |code| format!("[exit {code}] {line}"))
        });
        let end = json!({"id": tool.id, "name": tool.name, "result": text, "failed": why, "denied": denied});
        self.agent.link.observe("tool_end", end);
        let name = self.journal_call(&tool)?;
        self.agent.link.journal(
            "tool_result",
            json!({"tool": name, "exit_code": code.unwrap_or(failed.into()), "killed": false,
                "duration_s": round_to(now() - tool.since, 1), "chars": output.chars().count(),
                "output": path.to_string_lossy()}),
        )
    }

    /// A command is journalled as one of RustHand's own, so that the timeline and the exports show it as one.
    fn journal_call(&mut self, tool: &Open) -> Result<String, CallError> {
        let (name, args) = match command_of(&tool.args) {
            Some(command) => {
                let mut args = json!({ "command": command });
                if let Some(reported) = tool.args["reported"].as_str() {
                    args["reported"] = reported.into();
                }
                ("bash".to_string(), args)
            }
            None => (tool.name.clone(), if tool.args.is_object() { tool.args.clone() } else { json!({}) }),
        };
        self.agent.link.journal("tool_call", json!({"tool": name, "args": dumps(&args)}))?;
        Ok(name)
    }

    fn kept_output(&mut self, tool: &Open, output: &str) -> Result<PathBuf, CallError> {
        let path = self.agent.out_path(self.calls);
        self.calls += 1;
        let text = format!("{}\n{output}\n", shown(&tool.name, &tool.args, None));
        std::fs::write(&path, text).map_err(|e| local_error("a tool's output could not be kept", e))?;
        Ok(path)
    }

    fn deny(&mut self, id: String, name: String, args: Value, why: &str) -> Result<(), CallError> {
        let known = |d: &Denial| if id.is_empty() { d.name == name } else { d.id == id };
        if self.denied.iter().any(known) {
            return Ok(());
        }
        let args = match self.open.iter().find(|t| t.id == id) {
            Some(tool) if args.is_null() => tool.args.clone(),
            _ => args,
        };
        let what = shown(&name, &args, None);
        // a reason that only repeats what was denied is left to the journal
        let told = what.split_once(' ').is_some_and(|(_, about)| why.contains(about));
        let with_why =
            |what: String| if why.is_empty() || told { what } else { format!("{what} ({})", first_line(why)) };
        let short = with_why(shown(&name, &args, Some(&self.folder)));
        let line = with_why(what);
        let data = json!({"id": id, "name": name, "args": args, "message": why, "shown": short});
        self.agent.link.observe("denied", data);
        self.agent.link.journal("denied", json!({"tool": name, "args": dumps(&args), "message": why}))?;
        self.denied.push(Denial { id, name, line });
        Ok(())
    }

    fn finish(mut self, code: i32, errors: &[String]) -> Result<Ended, CallError> {
        for tool in std::mem::take(&mut self.open) {
            self.journal_call(&tool)?; // it never got a result
        }
        let last = if self.last.is_empty() { self.said.trim().to_string() } else { self.last.clone() };
        self.close_text()?;
        let shown = !last.is_empty();
        if let (false, Some((true, Some(reply), ..))) = (shown, &self.end) {
            self.agent.link.journal("assistant", json!({ "text": reply }))?; // told of nowhere else
        }
        if self.end.is_none() || self.limit == Some(Limit::Time) {
            self.agent.meta["cost_known"] = false.into();
        }
        let (ended, reply, error) = self.end.take().unwrap_or_default();
        if !self.minor.is_empty() {
            // most of them come in every turn: it is said again only when one is new in this session
            let known = self.agent.meta["cli_warnings"].as_array().cloned().unwrap_or_default();
            let mut all: BTreeSet<String> = known.iter().filter_map(|h| h.as_str().map(String::from)).collect();
            let before = all.len();
            all.extend(self.minor.iter().map(|text| sha(text.as_bytes())[..12].to_string()));
            if all.len() > before {
                let (label, n) = (self.cli.label, self.minor.len());
                let text = format!("{label} gave {n} warnings about its own set-up (`log` in the session)");
                self.agent.link.observe("cli_notice", json!({ "message": text }));
                self.agent.meta["cli_warnings"] = json!(all);
            }
        }
        let ok = ended && code == 0 && self.limit.is_none();
        let summary = match self.limit {
            Some(Limit::Time) => "the time limit was reached".into(),
            Some(Limit::Cost) => "the cost limit was reached".into(),
            None if ok => reply.unwrap_or(last),
            None => {
                let tail = || Some(errors[errors.len().saturating_sub(8)..].join("\n")).filter(|t| !t.is_empty());
                let why = error.or(self.warning.take()).or_else(tail);
                let why = why.unwrap_or_else(|| format!("it ended with exit code {code} and no answer"));
                format!("{}: {why}", self.cli.label)
            }
        };
        let agent = self.agent;
        if ok && !summary.is_empty() {
            let part = json!({"type": "output_text", "text": summary});
            agent.items.push(json!({"type": "message", "role": "assistant", "content": [part]}));
        }
        let failed = if self.limit.is_some() { STOPPED_LIMIT } else { "error" };
        let status = if ok { "replied" } else { failed };
        agent.link.journal("turn_end", json!({"status": status, "summary": if ok { "" } else { &summary }}))?;
        agent.meta["status"] = if ok { "idle" } else { failed }.into();
        agent.meta["finish_summary"] = if ok { Value::Null } else { summary.as_str().into() };
        agent.save_transcript(true)?;
        agent.save_meta()?;
        let denied = self.denied.into_iter().map(|d| d.line).collect();
        Ok(Ended { ok, summary, usage: self.used, denied, shown, limit: self.limit })
    }
}

fn first_line(text: &str) -> &str {
    clip(text.trim().lines().next().unwrap_or_default(), 300)
}

fn command_of(args: &Value) -> Option<&str> {
    ["command", "CommandLine"].iter().find_map(|key| args[*key].as_str())
}

/// A path in `folder` as it is from there, with its own separators; any other path as it is. Only the text counts:
/// nothing is looked up on the disk.
fn short<'a>(path: &'a str, folder: Option<&Path>) -> &'a str {
    let Some(folder) = folder else { return path };
    let same = |a: Component, b: Component| match cfg!(windows) {
        true => a.as_os_str().to_string_lossy().to_lowercase() == b.as_os_str().to_string_lossy().to_lowercase(),
        false => a == b,
    };
    let mut rest = Path::new(path).components();
    let inside = folder.components().all(|part| rest.next().is_some_and(|own| same(own, part)));
    let up = Path::new(path).components().any(|part| part == Component::ParentDir);
    let rest = rest.as_path().to_str().unwrap_or_default();
    if inside && !up && !rest.is_empty() {
        rest
    } else {
        path
    }
}

/// A tool call in one line: `$ command`, or the tool and what it works on. With a `folder` the paths in it are shown
/// from there; a command stays as it was run.
pub(crate) fn shown(name: &str, args: &Value, folder: Option<&Path>) -> String {
    if let Some(command) = command_of(args) {
        return format!("$ {command}");
    }
    let changes = args["changes"].as_array().map(|all| {
        let one = |c: &Value| {
            format!("{} {}", c["kind"].as_str().unwrap_or("change"), short(c["path"].as_str().unwrap_or("?"), folder))
        };
        all.iter().map(one).collect::<Vec<_>>().join(", ")
    });
    let paths = ["file_path", "path", "Path", "TargetFile", "AbsolutePath"];
    let others = ["pattern", "query", "url", "description", "skill"];
    let first = |keys: &[&str]| keys.iter().find_map(|key| args[*key].as_str());
    let about =
        changes.or_else(|| first(&paths).map(|path| short(path, folder)).or_else(|| first(&others)).map(String::from));
    match about.as_deref().map(first_line).filter(|a| !a.is_empty()) {
        Some(about) => format!("{name} {about}"),
        None => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_names_a_file_from_the_folder_and_a_skill_by_its_name() {
        let read = |path: &str, folder: &str| shown("Read", &json!({ "file_path": path }), Some(Path::new(folder)));
        assert_eq!(read("/a/work/src/calc.py", "/a/work"), "Read src/calc.py");
        for whole in ["/a/other/calc.py", "/a/work2/calc.py", "/a/work/../calc.py", "/a/work", "calc.py"] {
            assert_eq!(read(whole, "/a/work"), format!("Read {whole}"));
        }
        let in_work = |name: &str, args: Value| shown(name, &args, Some(Path::new("/a/work")));
        let changes =
            json!({"changes": [{"path": "/a/work/x.py", "kind": "add"}, {"path": "/a/y.py", "kind": "update"}]});
        assert_eq!(in_work("edit", changes), "edit add x.py, update /a/y.py");
        assert_eq!(in_work("Bash", json!({"command": "cat /a/work/x.py"})), "$ cat /a/work/x.py");
        assert_eq!(in_work("Glob", json!({"pattern": "/a/work/*.py"})), "Glob /a/work/*.py");
        assert_eq!(in_work("Skill", json!({"skill": "commit", "args": "-m x"})), "Skill commit");
        assert_eq!(shown("Read", &json!({"file_path": "/a/work/x.py"}), None), "Read /a/work/x.py");

        #[cfg(windows)]
        {
            assert_eq!(read(r"c:\A\Work\src\Calc.py", r"C:\a\work"), r"Read src\Calc.py");
            assert_eq!(read("C:/a/work/src/calc.py", r"C:\a\work"), "Read src/calc.py");
            assert_eq!(read(r"D:\a\work\calc.py", r"C:\a\work"), r"Read D:\a\work\calc.py");
        }
    }
}
