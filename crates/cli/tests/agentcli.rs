//! Agent programs as connections, with scripts in their place: no test starts a real one. What the scripts print has
//! the form of what Claude Code 2.1, Codex 0.179 and Antigravity 1.6 printed.

use rusthand_app::agentcli::{self, by_id};
use rusthand_app::control::Controller;
use rusthand_app::export::markdown;
use rusthand_app::session::{info, New};
use rusthand_app::settings::{Config, Home};
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::errors::CallError;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Prints out-N.jsonl and err-N.txt at its Nth start, after writing down its arguments and its input.
#[cfg(windows)]
const SCRIPT: &str = "@echo off\r\nset n=1\r\nif exist \"%~dp0args-1.txt\" set n=2\r\n\
>\"%~dp0args-%n%.txt\" echo %*\r\n>\"%~dp0stdin-%n%.txt\" findstr \"^\"\r\n\
if exist \"%~dp0err-%n%.txt\" type \"%~dp0err-%n%.txt\" 1>&2\r\ntype \"%~dp0out-%n%.jsonl\"\r\n\
if exist \"%~dp0leave\" start /b ping -n 20 127.0.0.1\r\n\
if exist \"%~dp0hang\" ping -n 30 127.0.0.1 >nul\r\nif exist \"%~dp0fail\" exit /b 3\r\nexit /b 0\r\n";
#[cfg(not(windows))]
const SCRIPT: &str = "#!/bin/sh\nd=$(dirname \"$0\"); n=1; [ -e \"$d/args-1.txt\" ] && n=2\n\
echo \"$*\" > \"$d/args-$n.txt\"; cat > \"$d/stdin-$n.txt\"\n\
[ -e \"$d/err-$n.txt\" ] && cat \"$d/err-$n.txt\" >&2\ncat \"$d/out-$n.jsonl\"\n\
[ -e \"$d/leave\" ] && sleep 20 &\n[ -e \"$d/hang\" ] && sleep 30\n[ -e \"$d/fail\" ] && exit 3\nexit 0\n";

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
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        self.write(&format!("out-{n}.jsonl"), &text);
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
    let command = |status: &str, code: Value| {
        json!({"id": "i2", "type": "command_execution", "command": "touch x", "aggregated_output": "\nno access\n",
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
    // the script gets a quoted argument as it was quoted for cmd.exe
    assert_eq!(p.read("args-1.txt").replace('"', ""), "exec --json --config=model_reasoning_effort=low -");
    let events = p.run(&["-c", "-p", "more", "--json"]).1;
    let events: Vec<Value> = events.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let last = events.last().unwrap();
    assert_eq!((&last["status"], &last["usage"]["input_tokens"]), (&json!("replied"), &json!(150)));
    assert!(p.read("args-2.txt").starts_with("exec resume --json ") && p.read("args-2.txt").ends_with(" 01a2-b -"));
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
    let start = Instant::now();
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go").unwrap();
    assert!(ended.ok && ended.summary == "Started it." && start.elapsed() < Duration::from_secs(12));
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
    std::thread::spawn(move || {
        while !std::fs::read_to_string(&meta).is_ok_and(|m| m.contains("c-9")) && start.elapsed().as_secs() < 15 {
            std::thread::sleep(Duration::from_millis(20));
        }
        control.cancel();
    });
    let ended = agentcli::run(by_id("claude-code").unwrap(), &p.script("claude"), &mut agent, "go");
    assert_eq!(ended.unwrap_err(), RunError::Stopped(CallError::Cancelled));
    assert!(start.elapsed() < Duration::from_secs(20)); // the script itself takes 30
    assert_eq!(info(&dir).unwrap().meta["cli_session"], "c-9");
}

#[test]
fn an_editor_is_told_that_it_cannot_have_a_session_with_these_programs() {
    let p = Place::new("claude");
    let set = Config::from_iter([("provider".to_string(), json!("claude-code"))]);
    let dir = p.home.create(New { cwd: Some(&p.work), overrides: set, ..New::default() }).unwrap();
    let why = Controller::open(&p.home, &dir, &p.work, None).err().unwrap().to_string();
    assert!(why.starts_with("Claude Code works in a terminal only so far: `rusthand`"), "{why}");
}
