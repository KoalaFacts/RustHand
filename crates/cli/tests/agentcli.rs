//! Agent programs as connections, with scripts in their place: no test starts a real one. What the scripts print has
//! the form of what Claude Code 2.1, Codex 0.179 and Antigravity 1.6 printed.

use rusthand_app::agentcli::{self, by_id, Ended};
use rusthand_app::budget::{Limit, Limits, Max};
use rusthand_app::control::Controller;
use rusthand_app::export::{journal, markdown};
use rusthand_app::headless::{observer, Silence};
use rusthand_app::session::{info, New};
use rusthand_app::settings::{Config, Home};
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::control::Stop;
use rusthand_runtime::errors::CallError;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Prints out-N.jsonl and err-N.txt at its Nth start, after writing down its arguments and its input. Then it works for
/// four seconds, with beat.jsonl after each or (`quiet`) without a word, and prints end.jsonl. alive.cmd is started in
/// the background.
#[cfg(windows)]
const SCRIPT: &str = "@echo off\r\nset n=1\r\nif exist \"%~dp0args-1.txt\" set n=2\r\n\
>\"%~dp0args-%n%.txt\" echo %*\r\n>\"%~dp0stdin-%n%.txt\" findstr \"^\"\r\n\
if exist \"%~dp0err-%n%.txt\" type \"%~dp0err-%n%.txt\" 1>&2\r\ntype \"%~dp0out-%n%.jsonl\"\r\n\
if exist \"%~dp0beat.jsonl\" for /l %%i in (1,1,4) do (ping -n 2 127.0.0.1 >nul& type \"%~dp0beat.jsonl\")\r\n\
if exist \"%~dp0quiet\" ping -n 5 127.0.0.1 >nul\r\nif exist \"%~dp0end.jsonl\" type \"%~dp0end.jsonl\"\r\n\
if exist \"%~dp0alive.cmd\" start /b cmd /c \"%~dp0alive.cmd\" >nul\r\n\
if exist \"%~dp0leave\" start /b ping -n 20 127.0.0.1\r\n\
if exist \"%~dp0hang\" ping -n 180 127.0.0.1 >nul\r\nif exist \"%~dp0fail\" exit /b 3\r\nexit /b 0\r\n";
#[cfg(not(windows))]
const SCRIPT: &str = "#!/bin/sh\nd=$(dirname \"$0\"); n=1; [ -e \"$d/args-1.txt\" ] && n=2\n\
echo \"$*\" > \"$d/args-$n.txt\"; cat > \"$d/stdin-$n.txt\"\n\
[ -e \"$d/err-$n.txt\" ] && cat \"$d/err-$n.txt\" >&2\ncat \"$d/out-$n.jsonl\"\n\
[ -e \"$d/beat.jsonl\" ] && for i in 1 2 3 4; do sleep 1; cat \"$d/beat.jsonl\"; done\n\
[ -e \"$d/quiet\" ] && sleep 4\n[ -e \"$d/end.jsonl\" ] && cat \"$d/end.jsonl\"\n\
[ -e \"$d/alive.cmd\" ] && sh \"$d/alive.cmd\" >/dev/null &\n[ -e \"$d/leave\" ] && sleep 20 &\n[ -e \"$d/hang\" ] && sleep 180\n[ -e \"$d/fail\" ] && exit 3\nexit 0\n";

/// Writes to alive.txt every second for half a minute.
#[cfg(windows)]
const ALIVE: &str = "@for /l %%i in (1,1,30) do @(echo x>>\"%~dp0alive.txt\"& ping -n 2 127.0.0.1 >nul)\r\n";
#[cfg(not(windows))]
const ALIVE: &str =
    "i=0; while [ $i -lt 30 ]; do echo x >> \"$(dirname \"$0\")/alive.txt\"; sleep 1; i=$((i+1)); done\n";

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
    bin: PathBuf,
}

impl Place {
    fn new(program: &str) -> Place {
        let dir = tempfile::tempdir().unwrap();
        let root = rusthand_app::context::resolve(dir.path());
        let place = Place { home: Home(root.join("home")), work: root.join("work"), bin: root.join("bin"), _dir: dir };
        for dir in [&place.home.0, &place.work, &place.bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let script = place.script(program);
        std::fs::write(&script, SCRIPT).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        place
    }

    fn script(&self, program: &str) -> PathBuf {
        self.bin.join(if cfg!(windows) { format!("{program}.cmd") } else { program.into() })
    }

    fn prints(&self, n: usize, lines: &[Value]) {
        self.write_lines(&format!("out-{n}.jsonl"), lines);
    }

    fn write_lines(&self, name: &str, lines: &[Value]) {
        self.write(name, &lines.iter().map(|line| format!("{line}\n")).collect::<String>());
    }

    /// What `-p` prints of a turn while it lasts, and the answer. A silence is spoken of as `silence` says.
    fn watched(&self, provider: &str, json: bool, silence: Silence) -> (Vec<String>, String) {
        let set = Config::from_iter([("provider".to_string(), json!(provider))]);
        let dir = self.home.create(New { cwd: Some(&self.work), overrides: set, ..New::default() }).unwrap();
        let mut agent = Agent::new(&dir).unwrap();
        agent.load_config().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let into = lines.clone();
        agent.link.observer = Some(observer(json, silence, move |line| into.lock().unwrap().push(line.to_string())));
        let cli = by_id(provider).unwrap();
        let ended = agentcli::run(cli, &self.script(cli.program), &mut agent, "go").unwrap();
        assert!(ended.ok, "{}", ended.summary);
        let lines = lines.lock().unwrap().clone();
        (lines, ended.summary)
    }

    /// An agent on a new session with Claude Code.
    fn agent(&self) -> (PathBuf, Agent) {
        let set = Config::from_iter([("provider".to_string(), json!("claude-code"))]);
        let dir = self.home.create(New { cwd: Some(&self.work), overrides: set, ..New::default() }).unwrap();
        let mut agent = Agent::new(&dir).unwrap();
        agent.load_config().unwrap();
        (dir, agent)
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.bin.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.bin.join(name)).unwrap().trim_end().replace("\r\n", "\n")
    }

    /// Only the scripts and the system's own commands are on PATH.
    fn run(&self, args: &[&str]) -> (i32, String, String) {
        let system = std::env::var_os("SystemRoot").map(|root| Path::new(&root).join("System32"));
        let dirs = [self.bin.clone()].into_iter().chain(system).chain(["/usr/bin".into(), "/bin".into()]);
        let done: Output = Command::new(env!("CARGO_BIN_EXE_rusthand"))
            .args(args)
            .current_dir(&self.work)
            .env("RUSTHAND_HOME", &self.home.0)
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let text = |raw: Vec<u8>| String::from_utf8(raw).unwrap().replace("\r\n", "\n");
        (done.status.code().unwrap(), text(done.stdout), text(done.stderr))
    }

    fn session(&self) -> PathBuf {
        let sessions = self.home.sessions_in(&self.work, false);
        assert_eq!(sessions.len(), 1);
        sessions[0].path.clone()
    }
}

fn claude_result(more: Value) -> Value {
    let mut line = json!({"type": "result", "subtype": "success", "is_error": false, "session_id": "c-1",
        "total_cost_usd": 0.25, "permission_denials": [],
        "usage": {"input_tokens": 2, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 1000,
            "output_tokens": 7}});
    line.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    line
}

fn claude_says(part: Value) -> Value {
    json!({"type": "assistant", "message": {"content": [part]}, "parent_tool_use_id": null})
}

#[test]
fn claude_code_does_a_task_and_goes_on_in_its_own_session() {
    let p = Place::new("claude");
    p.prints(
        1,
        &[
            json!({"type": "system", "subtype": "init", "session_id": "c-1", "model": "some-model"}),
            claude_says(json!({"type": "text", "text": "On it."})),
            claude_says(json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "echo é"}})),
            claude_says(json!({"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "a.txt"}})),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t2", "is_error": true, "content": "File does not exist."}]}}),
            json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "é"}]}]}}),
            json!({"type": "something_new"}),
            claude_says(json!({"type": "text", "text": "Done: é中."})),
            claude_result(json!({"result": "Done: é中."})),
        ],
    );
    p.prints(2, &[claude_result(json!({"result": "Again.", "total_cost_usd": 0.75}))]);
    let task = "say \"hi\" & echo %PATH% > x.txt | é中 $(id)";
    let (code, out, err) = p.run(&["--provider", "claude-code", "--model", "m", "-p", task]);
    assert_eq!((code, out.as_str()), (0, "Done: é中.\n"), "{err}");
    assert!(err.starts_with("On it.\n$ echo é\nRead a.txt\n  File does not exist.\n"), "{err}");
    assert!(err.contains("Claude Code · some-model · in 1.1K out 7 · ≈$0.25 at API prices · done"), "{err}");
    assert_eq!(p.read("stdin-1.txt"), task);
    assert!(!p.read("args-1.txt").contains("hi") && !p.read("args-1.txt").contains("--resume"));
    assert!(!p.work.join("x.txt").exists());

    let (code, out, err) = p.run(&["-c", "-p", "and now?"]);
    assert_eq!((code, out.as_str()), (0, "Again.\n"), "{err}");
    assert!(err.contains("≈$0.50 at API prices · replied"), "the cost it gives is the session's: {err}");
    let args = p.read("args-2.txt");
    assert!(args.contains("--resume=c-1") && args.contains("--model=m"), "{args}");
    let session = info(&p.session()).unwrap();
    assert_eq!((session.title.as_str(), session.turns, &session.meta["status"]), (task, 2, &json!("idle")));
    assert_eq!((&session.meta["input_tokens"], &session.meta["cost_usd"]), (&json!(2204), &json!(0.75)));
    let page = markdown(&session.path);
    for part in [task, "On it.", "$ echo é\né\n[exit 0", "`Read` {\"file_path\": \"a.txt\"}", "and now?", "Again."] {
        assert!(page.contains(part), "{part} is not in {page}");
    }
}

#[test]
fn codex_is_told_its_thread_and_counts_from_its_start() {
    let p = Place::new("codex");
    let used = |input: i64, output: i64| {
        json!({"type": "turn.completed", "usage": {"input_tokens": input, "cached_input_tokens": 10,
            "cache_write_input_tokens": 0, "output_tokens": output, "reasoning_output_tokens": 0}})
    };
    let item = |kind: &str, item: Value| json!({"type": format!("item.{kind}"), "item": item});
    let warning = item("completed", json!({"id": "i0", "type": "error", "message": "odd", "severity": "warning"}));
    let reported = r#""C:\\Program Files\\PowerShell\\7\\pwsh.exe" -Command 'touch x'"#;
    let command = |status: &str, code: Value| {
        json!({"id": "i2", "type": "command_execution", "command": reported, "aggregated_output": "\nno access\n",
            "exit_code": code, "status": status})
    };
    p.prints(
        1,
        &[
            json!({"type": "thread.started", "thread_id": "01a2-b"}),
            warning.clone(),
            warning,
            json!({"type": "turn.started"}),
            item("completed", json!({"id": "i1", "type": "agent_message", "text": "I will try."})),
            item("started", command("in_progress", Value::Null)),
            item("completed", command("failed", json!(1))),
            item(
                "completed",
                json!({"id": "i3", "type": "file_change", "status": "completed",
                "changes": [{"path": "a.txt", "kind": "add"}]}),
            ),
            item("completed", json!({"id": "i4", "type": "agent_message", "text": "Not all of it."})),
            used(100, 5),
        ],
    );
    p.prints(2, &[json!({"type": "thread.started", "thread_id": "01a2-b"}), used(250, 9)]);
    assert_eq!(p.run(&["use", "codex"]).0, 0);
    assert!(p.run(&["use"]).1.contains("* codex"));
    let (code, out, err) = p.run(&["--effort", "low", "-p", "go"]);
    assert_eq!((code, out.as_str()), (0, "Not all of it.\n"), "{err}");
    assert!(err.starts_with("I will try.\n$ touch x\n  [exit 1] no access\nfile_change add a.txt\n"), "{err}");
    assert!(err.contains("gave 2 warnings about its own set-up") && !err.contains("odd"), "{err}");
    let text = markdown(&p.session());
    assert!(text.contains(&format!("$ touch x\n(reported as: {reported})\n")), "{text}");
    // the script gets a quoted argument as it was quoted for cmd.exe
    assert_eq!(p.read("args-1.txt").replace('"', ""), "exec --json --config=model_reasoning_effort=low -");
    let events = p.run(&["-c", "-p", "more", "--json"]).1;
    let events: Vec<Value> = events.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let timed = |e: &Value| e["time"].as_str().is_some_and(|t| t.len() == 20 && &t[10..11] == "T" && t.ends_with('Z'));
    assert!(events.len() == 2 && events.iter().all(timed), "{events:?}");
    let last = events.last().unwrap();
    assert_eq!((&last["status"], &last["usage"]["input_tokens"]), (&json!("replied"), &json!(150)));
    assert!(p.read("args-2.txt").starts_with("exec resume --json ") && p.read("args-2.txt").ends_with(" 01a2-b -"));
}

#[test]
fn warnings_of_codex_about_its_set_up_are_said_once_until_they_are_others() {
    let p = Place::new("codex");
    let turn = |n: usize, thread: &str, warnings: &[&str]| {
        let mut lines = vec![json!({"type": "thread.started", "thread_id": thread})];
        lines.extend(warnings.iter().map(|text| {
            json!({"type": "item.completed",
                "item": {"id": "i0", "type": "error", "message": text, "severity": "warning"}})
        }));
        lines.push(json!({"type": "item.completed", "item": {"id": "i1", "type": "agent_message", "text": "Yes."}}));
        lines.push(json!({"type": "turn.completed", "usage": {"input_tokens": 1, "output_tokens": 1}}));
        p.prints(n, &lines);
    };
    let said = |args: &[&str]| {
        let (code, _, err) = p.run(args);
        assert_eq!(code, 0, "{err}");
        err.lines().find(|line| line.contains("about its own set-up")).map(String::from)
    };
    turn(1, "a-1", &["odd", "old"]);
    assert!(said(&["--provider", "codex", "-p", "go"]).is_some_and(|line| line.contains("gave 2 warnings")));
    for (thread, warnings, again) in [
        ("a-1", &["old", "odd"][..], false),
        ("a-1", &[], false),
        ("a-1", &["odd"], false),
        ("a-1", &["odd", "old"], false), // a turn with fewer or none forgets nothing
        ("a-1", &["odd", "new"], true),  // as many, but one is new
        ("a-1", &["old", "new"], false), // never together before, but both were said
        ("b-2", &["odd", "new"], true),  // it started anew
    ] {
        turn(2, thread, warnings);
        let line = said(&["-c", "-p", "more"]);
        assert_eq!(line.is_some(), again, "{thread} {warnings:?}");
        assert!(line.is_none_or(|line| line.contains(&format!("gave {} warnings", warnings.len()))));
    }
    let log = std::fs::read_to_string(p.session().join("log").join("journal.jsonl")).unwrap();
    assert_eq!(log.matches("cli_notice").count(), 13, "all of them are in the log: {log}");
}

/// The last line of a run with `--json`.
fn told(p: &Place, args: &[&str]) -> Value {
    let (_, out, err) = p.run(&[args, &["--json"]].concat());
    serde_json::from_str(out.lines().last().unwrap_or_else(|| panic!("{err}"))).unwrap()
}

/// Input, cached, written and output tokens, and the cost as it is shown.
fn counts(from: &Value) -> ([i64; 4], String) {
    let keys = ["input_tokens", "cached_tokens", "cache_write_tokens", "output_tokens"];
    (keys.map(|key| from[key].as_i64().unwrap_or(0)), format!("{:.2}", from["cost_usd"].as_f64().unwrap_or(0.0)))
}

#[test]
fn several_results_of_claude_code_are_one_turn_and_nothing_is_counted_twice() {
    // what a real run and the next one in its session printed: `usage` is a segment's, the rest the session's so far
    let segments = [
        ([54, 5545767, 273706, 92350], 5.1460174),
        ([6, 547826, 3297, 528], 5.2925426),
        ([8, 836980, 8324, 3224], 5.5910426),
        ([6, 571180, 1636, 586], 5.7301106),
        ([6, 574363, 2944, 1723], 5.9030192),
        ([16, 2117479, 23937, 16104], 6.8401550),
        ([6, 628091, 3475, 1452], 7.0226372),
    ];
    let mut all = [0; 4];
    let mut lines = segments.map(|(n, cost): ([i64; 4], f64)| {
        all = std::array::from_fn(|i| all[i] + n[i]);
        claude_result(json!({"result": format!("At {cost}."), "total_cost_usd": cost,
            "usage": {"input_tokens": n[0], "cache_read_input_tokens": n[1], "cache_creation_input_tokens": n[2],
                "output_tokens": n[3]},
            "modelUsage": {"some-model": {"inputTokens": all[0], "cacheReadInputTokens": all[1],
                "cacheCreationInputTokens": all[2], "outputTokens": all[3]}}}))
    });
    lines[0]["permission_denials"] = json!([{"tool_name": "Write", "tool_use_id": "t1", "tool_input": {}}]);
    let p = Place::new("claude");
    p.prints(1, &lines[..5]);
    p.prints(2, &lines[5..]);
    let first = told(&p, &["--provider", "claude-code", "-p", "go"]);
    assert_eq!(counts(&first["usage"]), ([8366103, 8076116, 289907, 98411], "5.90".into()));
    assert_eq!(
        (&first["status"], &first["summary"], &first["denied"]),
        (&json!("done"), &json!("At 5.9030192."), &json!(["Write"]))
    );
    let second = told(&p, &["-c", "-p", "more"]);
    assert_eq!(counts(&second["usage"]), ([2773004, 2745570, 27412, 17556], "1.12".into()));
    let meta = info(&p.session()).unwrap().meta;
    assert_eq!(counts(&meta), ([11139107, 10821686, 317319, 115967], "7.02".into()));
}

#[test]
fn a_result_of_claude_code_without_totals_loses_nothing() {
    let model = |output: i64| json!({"inputTokens": 1, "cacheReadInputTokens": 10, "cacheCreationInputTokens": 100, "outputTokens": output});
    let crashed = json!({"subtype": "error_during_execution", "is_error": true, "total_cost_usd": 0, "modelUsage": {},
        "usage": {"input_tokens": 0, "output_tokens": 0}});
    let p = Place::new("claude");
    // the second model is a sub-agent's, which `usage` leaves out
    p.prints(1, &[claude_result(json!({"modelUsage": {"a": model(7), "b": model(20)}})), claude_result(crashed)]);
    p.prints(2, &[claude_result(json!({"modelUsage": {"a": model(9), "b": model(20)}, "total_cost_usd": 0.75}))]);
    let first = told(&p, &["--provider", "claude-code", "-p", "go"]);
    assert_eq!((counts(&first["usage"]), &first["status"]), (([222, 20, 200, 27], "0.25".into()), &json!("error")));
    assert_eq!(counts(&told(&p, &["-c", "-p", "more"])["usage"]), ([0, 0, 0, 2], "0.50".into()));

    // an older version gives no `modelUsage`: its segments are added up, its cost is not
    let p = Place::new("claude");
    p.prints(1, &[claude_result(json!({})), claude_result(json!({"total_cost_usd": 0.75}))]);
    let only = told(&p, &["--provider", "claude-code", "-p", "go"]);
    assert_eq!(counts(&only["usage"]), ([2204, 2000, 200, 14], "0.75".into()));
}

#[test]
fn several_turns_of_codex_in_one_run_are_added_up() {
    let used = |input: i64, output: i64| {
        json!({"type": "turn.completed", "usage": {"input_tokens": input, "cached_input_tokens": 10,
            "cache_write_input_tokens": 0, "output_tokens": output}})
    };
    let p = Place::new("codex");
    let thread = json!({"type": "thread.started", "thread_id": "01a2-b"});
    // the first is the thread's total so far, a later one of the same run only what came on top
    p.prints(1, &[thread.clone(), used(100, 5), used(40, 3)]);
    p.prints(2, &[thread, used(250, 9), used(30, 2)]);
    let first = told(&p, &["--provider", "codex", "-p", "go"]);
    assert_eq!(counts(&first["usage"]).0, [140, 20, 0, 8]);
    let second = told(&p, &["-c", "-p", "more"]);
    assert_eq!((&second["usage"]["input_tokens"], &second["usage"]["output_tokens"]), (&json!(140), &json!(3)));
    let meta = info(&p.session()).unwrap().meta;
    assert_eq!(
        (&meta["input_tokens"], &meta["output_tokens"], &meta["cost_known"]),
        (&json!(280), &json!(11), &json!(false))
    );
}

#[test]
fn what_a_program_denied_is_told_though_it_ends_without_an_error() {
    let p = Place::new("agy");
    let step = |state: &str, error: Value| {
        let mut info = json!({"name": "write_file", "parameters": {"Path": "x.txt"}});
        if !error.is_null() {
            info["error"] = json!({"type": "TOOL_ERROR", "message": error});
        }
        json!({"event": "step_update", "step_update": {"step_index": 2, "state": state, "step_type": "tool",
            "tool_name": "write_file", "tool_info": info}})
    };
    let result = |response: &str, denied: Value| {
        json!({"event": "result", "result": {"conversation_id": "g-1", "status": "SUCCESS", "response": response,
            "usage": {"input_tokens": 10, "output_tokens": 3, "cache_read_tokens": 20}, "denied_actions": denied}})
    };
    let denied = json!([{"action": "write_file", "display_name": "Edit"}]);
    p.prints(
        1,
        &[
            json!({"event": "init", "conversation_id": "g-1", "init": {"cwd": "."}}),
            step("ACTIVE", Value::Null),
            step("ERROR", json!("user denied permission for write_file(x.txt)\nDo not circumvent this.")),
            result("", denied.clone()),
        ],
    );
    p.prints(2, &[result("No.", denied)]);
    let (code, out, err) = p.run(&["--provider", "antigravity", "-p", "write\nx.txt"]);
    assert_eq!((code, out.as_str()), (0, ""), "{err}");
    let said =
        "write_file x.txt\n  ✗ not allowed: write_file x.txt\nAntigravity did not allow:\n  ✗ write_file x.txt\n";
    assert!(err.starts_with(said) && err.contains("settings.json") && err.contains("in 30 out 3"), "{err}");
    let sent: Value = serde_json::from_str(&p.read("stdin-1.txt")).unwrap();
    assert_eq!(sent, json!({"event": "user", "message": {"content": "write\nx.txt"}}));
    let events = p.run(&["-c", "-p", "again", "--json"]).1;
    let last: Value = serde_json::from_str(events.lines().last().unwrap()).unwrap();
    assert_eq!((&last["denied"], &last["summary"]), (&json!(["write_file"]), &json!("No.")));
    assert!(p.read("args-2.txt").contains("--conversation=g-1"));

    let p = Place::new("claude");
    let input = json!({"file_path": "x.txt"});
    p.prints(
        1,
        &[
            claude_says(json!({"type": "tool_use", "id": "t1", "name": "Write", "input": input})),
            json!({"type": "system", "subtype": "permission_denied", "tool_name": "Write", "tool_use_id": "t1",
                "message": "Claude requested permissions to write to x.txt, but you haven't granted it yet."}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1",
                "is_error": true, "content": "not granted"}]}}),
            claude_result(json!({"result": "I could not.",
                "permission_denials": [{"tool_name": "Write", "tool_use_id": "t1", "tool_input": input}]})),
        ],
    );
    let (code, out, err) = p.run(&["--provider", "claude-code", "-p", "write x.txt"]);
    assert_eq!((code, out.as_str(), err.matches("✗").count()), (0, "I could not.\n", 2), "{err}");
}

#[test]
fn failures_are_told_and_are_no_answer() {
    let failed = claude_result(json!({"is_error": true, "result": "Not signed in. Please run /login"}));
    let p = Place::new("claude");
    p.prints(1, &[failed]);
    let (code, out, err) = p.run(&["--provider", "claude-code", "-p", "hi"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(err.contains("Claude Code: Not signed in. Please run /login"), "{err}");

    let p = Place::new("codex");
    p.prints(1, &[]);
    p.write("err-1.txt", "Not inside a trusted directory.\n");
    p.write("fail", "");
    let (code, _, err) = p.run(&["--provider", "codex", "-p", "hi"]);
    assert!(code == 1 && err.contains("Codex: Not inside a trusted directory."), "{err}");
    assert_eq!(info(&p.session()).unwrap().meta["status"], "error");

    let (code, _, err) = p.run(&["--provider", "antigravity", "-p", "hi"]);
    assert!(code == 2 && err.contains("Antigravity was not found: there is no `agy` on PATH"), "{err}");
    let (code, _, err) = p.run(&["--provider", "codex", "--api-base", "http://localhost", "-p", "hi"]);
    assert!(code == 2 && err.contains("leave out --api-base"), "{err}");
    let doctor = p.run(&["doctor"]).1;
    assert!(doctor.contains("✓ codex") && doctor.contains("! claude-code      not found"), "{doctor}");
}

#[test]
fn a_program_that_leaves_something_running_does_not_hold_up_the_answer() {
    let p = Place::new("claude");
    p.prints(1, &[claude_result(json!({"result": "Started it."}))]);
    p.write("leave", "");
    let home = &p.home;
    let set = Config::from_iter([("provider".to_string(), json!("claude-code"))]);
    let dir = home.create(New { cwd: Some(&p.work), overrides: set, ..New::default() }).unwrap();
    let mut agent = Agent::new(&dir).unwrap();
    agent.load_config().unwrap();
    let mark = p.bin.join("stdin-1.txt"); // the script runs once this is there
    let start = Instant::now();
    let running = std::thread::spawn(move || {
        while !mark.exists() && start.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(20));
        }
        Instant::now()
    });
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go").unwrap();
    let took = running.join().unwrap().elapsed();
    assert!(ended.ok && ended.summary == "Started it." && took < Duration::from_secs(12), "{took:?}");
}

/// In the place of 30 and 60 seconds.
fn soon() -> Silence {
    Silence::new(Duration::from_secs(1), Duration::from_secs(1))
}

fn claude_begins() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": "c-1", "model": "some-model"})
}

/// A program that runs a command for four seconds.
fn at_work() -> Place {
    let p = Place::new("claude");
    let tool = json!({"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "run suites"}});
    p.prints(1, &[claude_begins(), claude_says(tool)]);
    let given = json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}});
    let says = claude_says(json!({"type": "text", "text": "Done."}));
    p.write_lines("end.jsonl", &[given, says, claude_result(json!({"result": "Done."}))]);
    p
}

/// The events about a silence while the tool ran: on a busy computer one can also come while the script ends. And the last one's seconds of the turn and since the program's last line.
fn silences(lines: &[String]) -> (Vec<Value>, f64, f64) {
    let events = lines.iter().map(|line| serde_json::from_str::<Value>(line).unwrap());
    let told: Vec<Value> = events.filter(|event| event["type"] == "progress" && event["doing"] == "tool").collect();
    let last = told.last().unwrap_or_else(|| panic!("{lines:?}"));
    let seconds = |key: &str| last[key].as_f64().unwrap();
    let (turn, silent) = (seconds("turn_seconds"), seconds("silent_seconds"));
    (told, turn, silent)
}

#[test]
fn a_long_command_with_heartbeats_is_told_as_work() {
    let p = at_work();
    p.write_lines(
        "beat.jsonl",
        &[json!({"type": "tool_progress", "tool_use_id": "t1-heartbeat-0", "tool_name": "Bash",
            "parent_tool_use_id": "t1", "elapsed_time_seconds": 30, "heartbeat": true})],
    );
    let (lines, answer) = p.watched("claude-code", true, soon());
    let (told, turn, silent) = silences(&lines);
    assert!(told.len() >= 2 && silent < turn / 2.0, "{told:?}");
    let last = told.last().unwrap();
    assert_eq!((&last["doing"], &last["tasks"][0]["what"]), (&json!("tool"), &json!("$ run suites")));
    assert!(last["heartbeat"] == true && last["tasks"][0]["seconds"].as_f64().unwrap() > 1.0, "{last}");
    assert_eq!(answer, "Done.");
    let kinds: Vec<Value> = journal(&p.session()).iter().map(|entry| entry["kind"].clone()).collect();
    assert_eq!(kinds, ["user", "tool_call", "tool_result", "assistant", "turn_end"]);
}

#[test]
fn a_program_that_says_nothing_is_told_as_silent() {
    let p = at_work();
    p.write("quiet", "");
    let (told, turn, silent) = silences(&p.watched("claude-code", true, soon()).0);
    assert!(told.len() >= 2 && silent > turn / 2.0, "{told:?}");
}

#[test]
fn silence_of_a_program_without_heartbeats_is_not_called_a_hang() {
    let p = Place::new("codex");
    let item = json!({"id": "i1", "type": "command_execution", "command": "run suites", "status": "in_progress"});
    p.prints(1, &[json!({"type": "item.started", "item": item})]);
    p.write("quiet", "");
    p.write_lines("end.jsonl", &[json!({"type": "turn.completed", "usage": {}})]);
    let lines = p.watched("codex", false, soon()).0;
    let last = lines.iter().rfind(|line| line.contains("last heard") && line.contains("running")).unwrap();
    assert!(last.starts_with("  … ") && last.contains("s: running $ run suites ("), "{lines:?}");
    assert!(last.contains("last heard from Codex ") && last.contains("s ago (no heartbeat known for this) · "));
    let clock = last.rsplit(' ').next().unwrap();
    assert!(clock.len() == 8 && clock.matches(':').count() == 2, "{last}");
}

#[test]
fn background_tasks_it_waits_for_after_a_result_are_named() {
    let p = Place::new("claude");
    let tasks = |tasks: Value| json!({"type": "system", "subtype": "background_tasks_changed", "tasks": tasks});
    let since = (rusthand_runtime::util::now() * 1000.0) as i64 - 60_000;
    let task =
        json!({"task_id": "b1", "task_type": "local_bash", "description": "Run the suites", "start_time": since});
    p.prints(1, &[claude_begins(), tasks(json!([task])), claude_result(json!({"result": "Started."}))]);
    p.write("quiet", "");
    let says = claude_says(json!({"type": "text", "text": "All pass."}));
    p.write_lines("end.jsonl", &[tasks(json!([])), says, claude_result(json!({"result": "All pass."}))]);
    let (lines, answer) = p.watched("claude-code", false, soon());
    let last = lines.iter().rfind(|line| line.contains("waiting for")).unwrap_or_else(|| panic!("{lines:?}"));
    assert!(last.contains("s: waiting for background tasks: Run the suites (1m "), "{lines:?}");
    assert!(last.contains("last heard from Claude Code ") && answer == "All pass.", "{lines:?}");
}

#[test]
fn a_quick_turn_says_nothing_of_silence() {
    let p = at_work(); // without the four seconds
    assert_eq!(p.watched("claude-code", false, Silence::default()).0, ["$ run suites"]);
    std::fs::remove_file(p.bin.join("args-1.txt")).unwrap();
    let lines = p.watched("claude-code", true, Silence::default()).0;
    let kinds = lines.iter().map(|line| serde_json::from_str::<Value>(line).unwrap()["type"].clone());
    assert_eq!(kinds.collect::<Vec<_>>(), ["tool_start", "tool_end", "text"]);
}

#[test]
fn a_cancel_ends_the_program_and_keeps_its_session() {
    let p = Place::new("claude");
    p.prints(1, &[json!({"type": "system", "subtype": "init", "session_id": "c-9", "model": "m"})]);
    p.write("hang", "");
    let set = Config::from_iter([("provider".to_string(), json!("claude-code"))]);
    let dir = p.home.create(New { cwd: Some(&p.work), overrides: set, ..New::default() }).unwrap();
    let mut agent = Agent::new(&dir).unwrap();
    agent.load_config().unwrap();
    let (control, meta) = (agent.control.clone(), dir.join(".state").join("meta.json"));
    let start = Instant::now();
    let cancelled = std::thread::spawn(move || {
        while !std::fs::read_to_string(&meta).is_ok_and(|m| m.contains("c-9")) && start.elapsed().as_secs() < 120 {
            std::thread::sleep(Duration::from_millis(20));
        }
        let now = Instant::now();
        control.cancel();
        control.time_out(); // too late to be the reason
        now
    });
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go");
    assert_eq!(ended.unwrap_err(), RunError::Stopped(CallError::Cancelled));
    assert!(cancelled.join().unwrap().elapsed() < Duration::from_secs(20)); // the script itself takes 180
    assert_eq!(info(&dir).unwrap().meta["cli_session"], "c-9");
}

/// `-p` with Claude Code and `more`.
fn limited(p: &Place, more: &[&str]) -> (i32, String, String) {
    p.run(&[&["--provider", "claude-code"], more, &["-p", "go"]].concat())
}

const PLAIN: &str = "-p --output-format stream-json --verbose";

fn arguments(p: &Place, n: usize) -> String {
    p.read(&format!("args-{n}.txt")).replace('"', "")
}

/// Nothing writes to alive.txt any more, though something did.
fn nothing_is_left_of(p: &Place) {
    let before = p.read("alive.txt");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(!before.is_empty() && p.read("alive.txt") == before, "what the program started is still there");
}

/// Have the script answer in a new session whose time is up once `line` is in the session and alive.txt was written.
fn time_out_after(p: &Place, line: &'static str) -> (PathBuf, Ended) {
    let (dir, mut agent) = p.agent();
    let control = agent.control.clone();
    let (log, alive) = (dir.join("log").join("cli-001.jsonl"), p.bin.join("alive.txt"));
    let timer = std::thread::spawn(move || {
        let has = |path: &Path, text: &str| std::fs::read_to_string(path).is_ok_and(|all| all.contains(text));
        let start = Instant::now();
        let mut happened = false;
        // the bound is only there for a broken test to end
        while !happened && start.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(20));
            happened = has(&log, line) && has(&alive, "x");
        }
        control.time_out();
        happened
    });
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go").unwrap();
    assert!(timer.join().unwrap(), "the script did not get as far as it should: {ended:?}");
    (dir, ended)
}

#[test]
fn the_time_limit_stops_a_silent_program_with_all_it_started_and_the_session_goes_on() {
    let p = Place::new("claude");
    p.prints(1, &[claude_begins(), claude_says(json!({"type": "text", "text": "Halfway."}))]);
    p.prints(2, &[claude_result(json!({"result": "Finished."}))]);
    p.write("alive.cmd", ALIVE);
    p.write("hang", "");
    let (dir, ended) = time_out_after(&p, "Halfway.");
    // it was killed: a script that comes to its own end exits with 0, which is not told as a limit
    assert_eq!((ended.ok, ended.limit, ended.usage.cost), (false, Some(Limit::Time), None));
    assert!(ended.shown, "what it said last was not shown");
    nothing_is_left_of(&p);
    assert_eq!(info(&dir).unwrap().meta["status"], "stopped_limit");
    assert!(markdown(&dir).contains("Halfway."));

    std::fs::remove_file(p.bin.join("hang")).unwrap();
    std::fs::remove_file(p.bin.join("alive.cmd")).unwrap();
    let id = dir.file_name().unwrap().to_string_lossy();
    let (code, out, err) = p.run(&["--resume", &id, "-p", "go on"]);
    assert_eq!((code, out.as_str()), (0, "Finished.\n"), "{err}");
    assert!(arguments(&p, 2).contains("--resume=c-1"));
}

#[test]
fn the_time_limit_holds_while_a_program_waits_for_its_background_tasks() {
    let p = Place::new("claude");
    let tasks = json!({"type": "system", "subtype": "background_tasks_changed", "tasks": [{"description": "Suites"}]});
    p.prints(1, &[claude_begins(), tasks, claude_result(json!({"result": "Started."}))]);
    p.write("alive.cmd", ALIVE);
    p.write("hang", "");
    let (_, ended) = time_out_after(&p, "Started.");
    assert_eq!((ended.ok, ended.limit, ended.usage.cost), (false, Some(Limit::Time), Some(0.25)));
    let limits = Limits::new((None, Some(Max::At(Duration::from_secs(12)))), &Config::new(), &Config::new()).unwrap();
    let why = limits.reached(Limit::Time, ended.usage.cost, "some-session");
    assert!(why.contains("Cost: ≈$0.25 at API prices, and what the unfinished part cost, which is not known"), "{why}");
    nothing_is_left_of(&p);
}

/// The time runs from the start of `rusthand`, so nothing is said here of how far the script got.
#[test]
fn a_time_limit_of_the_command_line_or_the_settings_ends_the_run_with_its_own_exit_code() {
    let p = Place::new("claude");
    for n in [1, 2] {
        p.prints(n, &[claude_begins()]);
    }
    p.write("hang", "");
    let (code, out, err) = limited(&p, &["--max-time", "1s"]);
    assert_eq!((code, out.as_str()), (3, ""), "{err}");
    let id = p.session().file_name().unwrap().to_string_lossy().into_owned();
    let go_on = format!("rusthand --resume {id} -p");
    for part in ["the time limit of 1s (max time) is reached. Cost: not known.", &go_on] {
        assert!(err.contains(part), "{part} is not in {err}");
    }
    assert_eq!(info(&p.session()).unwrap().meta["status"], "stopped_limit");

    p.home.save_setting("max_time", "2s".into()).unwrap();
    let last = told(&p, &["--provider", "claude-code", "-p", "go"]);
    let limit = json!({"name": "max_time", "value": 2.0});
    assert_eq!((&last["type"], &last["status"], &last["limit"]), (&json!("result"), &json!("stopped_limit"), &limit));
    let why = last["summary"].as_str().unwrap();
    assert!(why.contains("the time limit of 2s (max time) is reached. Cost: not known."), "{why}");
}

#[test]
fn a_program_is_not_told_of_its_time_limit() {
    let p = Place::new("claude");
    p.prints(1, &[claude_result(json!({"result": "Done."}))]);
    let (code, out, err) = limited(&p, &["--max-time", "1h"]);
    assert_eq!((code, out.as_str(), arguments(&p, 1).as_str()), (0, "Done.\n", PLAIN), "{err}");
}

#[test]
fn a_program_that_ended_before_its_time_was_up_has_ended_normally() {
    let p = Place::new("claude");
    p.prints(1, &[claude_begins(), claude_result(json!({"result": "Just in time."}))]);
    p.write("leave", ""); // holds the output, so that the run goes on for two seconds more
    let (_, mut agent) = p.agent();
    let control = agent.control.clone();
    agent.link.observer = Some(Box::new(move |kind, data| {
        if kind == "cli_progress" && data["exited"] == true {
            control.time_out();
        }
    }));
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go").unwrap();
    assert_eq!(agent.control.stopped_by(), Some(Stop::Time), "its time was not up while the run went on");
    assert_eq!((ended.ok, ended.limit, ended.summary.as_str()), (true, None, "Just in time."));
}

#[test]
fn the_cost_limit_is_claude_codes_own_and_its_end_is_told() {
    let over = json!({"subtype": "error_max_budget_usd", "is_error": true, "total_cost_usd": 0.0159887,
        "terminal_reason": "budget_exhausted", "errors": ["Reached maximum budget ($0.001)"]});
    let p = Place::new("claude");
    p.prints(
        1,
        &[claude_begins(), claude_says(json!({"type": "text", "text": "So far."})), claude_result(over.clone())],
    );
    p.prints(2, &[claude_result(over)]);
    p.write("fail", "");
    let (code, out, err) = limited(&p, &["--max-cost", "0.001"]);
    assert_eq!((code, out.as_str()), (3, ""), "{err}");
    assert_eq!(arguments(&p, 1), format!("--max-budget-usd=0.001 {PLAIN}"));
    for part in [
        "So far.\n",
        "the cost limit of $0.001 (max cost) is reached. Cost: ≈$0.0160 at API prices.",
        "checked after each model call, so the last one can pass it",
        "rusthand --resume ",
    ] {
        assert!(err.contains(part), "{part} is not in {err}");
    }
    // the session goes on, now with the limit of the settings
    p.home.save_setting("max_cost", 2.into()).unwrap();
    let last = told(&p, &["-c", "-p", "more"]);
    assert!(arguments(&p, 2).contains("--resume=c-1 --max-budget-usd=2 -p"));
    let limit = json!({"name": "max_cost", "value": 2.0});
    assert_eq!((&last["status"], &last["limit"]), (&json!("stopped_limit"), &limit));
}

#[test]
fn without_a_limit_a_program_gets_the_arguments_it_always_got() {
    let p = Place::new("claude");
    p.prints(1, &[claude_result(json!({"result": "Done."}))]);
    p.prints(2, &[claude_result(json!({"result": "Done."}))]);
    assert_eq!(limited(&p, &[]).0, 0);
    assert_eq!(arguments(&p, 1), PLAIN);
    // a default is switched off for one run
    p.home.save_setting("max_cost", 5.into()).unwrap();
    p.home.save_setting("max_time", "1s".into()).unwrap();
    p.write("quiet", "");
    let (code, _, err) = limited(&p, &["--max-cost", "off", "--max-time", "off"]);
    assert_eq!((code, arguments(&p, 2).as_str()), (0, PLAIN), "{err}");
}

#[test]
fn a_limit_that_cannot_hold_or_makes_no_sense_is_refused() {
    let p = Place::new("codex");
    p.prints(1, &[json!({"type": "turn.completed", "usage": {}})]);
    let refused = |args: &[&str], why: &str| {
        let (code, _, err) = p.run(&[args, &["--provider", "codex", "-p", "go"]].concat());
        assert!(code == 2 && err.contains(why), "{args:?}: {err}");
        assert!(!p.bin.join("args-1.txt").exists() && p.home.all_sessions().is_empty());
    };
    refused(&["--max-cost", "5"], "Codex does not report what a run costs");
    for wrong in ["0", "-1", "nan", "inf", "much"] {
        refused(&["--max-cost", wrong], &format!("'{wrong}' is not an amount above zero"));
        refused(&["--max-time", wrong], &format!("'{wrong}' is not a time"));
    }
    let (code, _, err) = p.run(&["--max-time", "5m"]);
    assert!(code == 2 && err.contains("are for one run with -p"), "{err}");
    for (key, wrong) in [("max_cost", "-1"), ("max_time", "\"0s\"")] {
        std::fs::write(p.home.settings_path(), format!("{{\"{key}\": {wrong}}}")).unwrap();
        refused(&[], &format!("config.json: {key}: "));
    }
    std::fs::write(p.home.settings_path(), "{\"max_cost\": 5}").unwrap();
    let (code, _, err) = p.run(&["--provider", "codex", "-p", "go"]);
    assert_eq!((code, arguments(&p, 1).as_str()), (0, "exec --json -"), "{err}");
    let told = "The default cost limit of $5 (max_cost) is not applied: Codex does not report what a run costs.\n";
    assert_eq!(err.matches(told).count(), 1, "{err}");
}

#[test]
fn an_editor_is_told_that_it_cannot_have_a_session_with_these_programs() {
    let p = Place::new("claude");
    let set = Config::from_iter([("provider".to_string(), json!("claude-code"))]);
    let dir = p.home.create(New { cwd: Some(&p.work), overrides: set, ..New::default() }).unwrap();
    let why = Controller::open(&p.home, &dir, &p.work, None).err().unwrap().to_string();
    assert!(why.starts_with("Claude Code works in a terminal only so far: `rusthand`"), "{why}");
}
