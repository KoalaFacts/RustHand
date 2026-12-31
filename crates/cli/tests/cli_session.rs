//! The interactive session with an agent program in the place of a model: scripts stand in for the real ones.

mod driver;

use driver::{place, Held, Place};
use rusthand_app::export::journal;
use rusthand_app::ui::repl::Start;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tempfile::TempDir;

/// At its Nth start in a folder: writes down its arguments and its input, prints out-N.jsonl, works for some seconds
/// when there is a file work-N, and prints end-N.jsonl.
#[cfg(windows)]
const SCRIPT: &str = "@echo off\r\nset n=1\r\n:next\r\nif not exist \"args-%n%.txt\" goto here\r\nset /a n+=1\r\n\
goto next\r\n:here\r\n>\"args-%n%.txt\" echo %*\r\n>\"stdin-%n%.txt\" findstr \"^\"\r\ntype \"out-%n%.jsonl\"\r\n\
if not exist \"work-%n%\" exit /b 0\r\nping -n 6 127.0.0.1 >nul\r\necho x >\"late-%n%\"\r\n\
type \"end-%n%.jsonl\"\r\nexit /b 0\r\n";
#[cfg(not(windows))]
const SCRIPT: &str = "#!/bin/sh\nn=1; while [ -e args-$n.txt ]; do n=$((n+1)); done\n\
echo \"$*\" > args-$n.txt; cat > stdin-$n.txt; cat out-$n.jsonl\n\
[ -e work-$n ] || exit 0\nsleep 5; echo x > late-$n; cat end-$n.jsonl\n";

/// A trusted folder whose sessions are with `provider`; the scripts are the first on this process's PATH.
fn with(provider: &str) -> Place {
    static BIN: OnceLock<TempDir> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        for program in ["claude", "codex", "agy"] {
            let path = dir.path().join(if cfg!(windows) { format!("{program}.cmd") } else { program.into() });
            std::fs::write(&path, SCRIPT).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let known = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(dir.path().to_path_buf()).chain(std::env::split_paths(&known));
        // SAFETY: every test waits here before it starts anything that reads the environment
        #[allow(unused_unsafe)]
        unsafe {
            std::env::set_var("PATH", std::env::join_paths(dirs).unwrap())
        };
        dir
    });
    let p = place("http://127.0.0.1:1");
    p.home.save_setting("provider", provider.into()).unwrap();
    p
}

fn prints(p: &Place, name: &str, lines: &[Value]) {
    std::fs::write(p.work.join(name), lines.iter().map(|line| format!("{line}\n")).collect::<String>()).unwrap();
}

fn read(p: &Place, name: &str) -> String {
    std::fs::read_to_string(p.work.join(name)).unwrap_or_default().trim_end().replace("\r\n", "\n")
}

fn says(part: Value) -> Value {
    json!({"type": "assistant", "message": {"content": [part]}, "parent_tool_use_id": null})
}

fn text(text: &str) -> Value {
    says(json!({"type": "text", "text": text}))
}

fn begins() -> Value {
    json!({"type": "system", "subtype": "init", "session_id": "c-1", "model": "some-model"})
}

fn result(reply: &str) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "session_id": "c-1", "total_cost_usd": 0.25,
        "permission_denials": [], "result": reply, "usage": {"input_tokens": 1100, "output_tokens": 7}})
}

#[test]
fn a_conversation_with_claude_code() {
    let p = with("claude-code");
    let tool =
        |id: &str, name: &str, input: Value| says(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    let gives = |id: &str, failed: bool, content: &str| {
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "is_error": failed, "content": content}]}})
    };
    let whole = p.work.join("a.txt").to_string_lossy().into_owned();
    prints(
        &p,
        "out-1.jsonl",
        &[
            begins(),
            text("On **it**.\u{1b}[2J"),
            tool("t1", "Bash", json!({"command": "echo hi"})),
            tool("t2", "Read", json!({ "file_path": whole })),
            gives("t2", true, "File does not exist."),
            gives("t1", false, "hi there"),
            tool("t3", "Write", json!({"file_path": "x.txt"})),
            json!({"type": "system", "subtype": "permission_denied", "tool_name": "Write", "tool_use_id": "t3",
                "message": "You have not granted it yet."}),
            gives("t3", true, "not granted"),
            text("Most of it."),
            result("Most of it."),
        ],
    );
    prints(&p, "out-2.jsonl", &[begins(), text("Again."), result("Again.")]);
    let mut d = p.start();
    let frame = d.sees("? for shortcuts");
    assert!(frame.contains("Claude Code") && frame.contains("own sign-in") && !frame.contains("Set up"), "{frame}");
    let frame = d.turn("do it");
    d.sees("did not allow everything");
    for part in [" ├─ On it.␛[2J", "$ echo hi", "Read a.txt", "failed", "File does not exist.", "Write x.txt"] {
        assert!(frame.contains(part), "{part}: {frame}");
    }
    for part in ["not allowed", "You have not granted it yet.", "Most of it.", "1.1K in · 7 out", "≈$0.25 at API"] {
        assert!(frame.contains(part), "{part}: {frame}");
    }
    assert!(!frame.contains("hi there") && !frame.contains("running"), "{frame}");
    assert!(d.frame().contains("\"permissions\" in .claude/settings.json"), "{}", d.frame());
    d.send("\x0f");
    d.sees(" │    hi there");
    d.send("\x0f");
    // the first message carries nothing: the program finds the folder's instructions by itself
    assert_eq!(read(&p, "stdin-1.txt"), "do it");
    assert!(!read(&p, "args-1.txt").contains("--resume"));

    for (command, said) in [
        ("/context", "keeps its own context"),
        ("/fork", "/new starts a fresh one"),
        ("/login", "has its own sign-in: run `claude`"),
        ("/mcp", "set up in Claude Code itself"),
        ("/effort", "Claude Code's own default"),
        ("/model other", "Model: other"),
        ("/status", "messages 1 · tool calls 3"),
        ("/usage", "This session: 1 message · in 1,100"),
    ] {
        d.send(&format!("{command}\r"));
        d.sees(said);
    }
    d.send("\x15");
    d.turn("and now?");
    let args = read(&p, "args-2.txt");
    assert!(args.contains("--resume=c-1") && args.contains("--model=other"), "{args}");
    let left = d.quit();
    assert!(left.contains("Again.") && left.contains("Session saved"), "{left}");

    let dir = p.session();
    let mut d = p.start_with(move || Start { resume: Some(dir), ..Start::default() });
    let frame = d.sees("Resumed · 2 messages so far · Claude Code · other");
    assert!(frame.contains("Read a.txt") && frame.contains("Again.") && frame.contains("Most of it."), "{frame}");
    prints(&p, "out-3.jsonl", &[text("Third."), result("Third.")]);
    d.turn("more");
    assert!(read(&p, "args-3.txt").contains("--resume=c-1"));
    d.quit();
}

#[test]
fn a_turn_is_stopped_with_all_it_started_and_the_next_message_waits_for_it() {
    let p = with("claude-code");
    for n in [1, 2] {
        prints(&p, &format!("out-{n}.jsonl"), &[begins(), text("Working on it.")]);
        prints(&p, &format!("end-{n}.jsonl"), &[text("Finished."), result("Finished.")]);
        std::fs::write(p.work.join(format!("work-{n}")), "").unwrap();
    }
    prints(&p, "out-3.jsonl", &[text("Third."), result("Third.")]);
    let mut d = p.start();
    d.sees("? for shortcuts");
    d.send("first\r");
    d.sees("Working on it."); // while it works, not once it is done
    assert!(!p.work.join("late-1").exists());
    d.sees("it reads this once it is done");
    std::thread::sleep(Duration::from_millis(500)); // it is told several times what the program is doing
    d.send("\x1b");
    d.sees("Interrupted");
    // what was read of the reply is kept all the same
    let kept = journal(&p.session());
    assert!(kept.iter().any(|e| e["kind"] == "assistant" && e["text"] == "Working on it."), "{kept:?}");
    std::thread::sleep(Duration::from_secs(6));
    assert!(!p.work.join("late-1").exists(), "it went on");

    d.send("second\r");
    d.until("the second reply", |frame| frame.matches("Working on it.").count() == 2);
    d.send("third\r");
    d.sees("↳ third · after this turn");
    let frame = d.until("both turns", |frame| frame.matches("Worked for").count() == 2);
    assert!(frame.contains("Finished.") && frame.contains(" › third") && frame.contains("Third."), "{frame}");
    let second = read(&p, "stdin-2.txt");
    assert!(second.contains("interrupted your previous turn") && second.ends_with("\n\nsecond"), "{second}");
    assert!(read(&p, "args-2.txt").contains("--resume=c-1"));
    assert_eq!(read(&p, "stdin-3.txt"), "third");
    d.quit();
}

#[test]
fn a_program_that_waits_for_the_files_is_not_said_to_be_waited_for() {
    let p = with("claude-code");
    prints(&p, "out-1.jsonl", &[begins(), text("One."), result("One.")]);
    prints(&p, "out-2.jsonl", &[begins(), text("Two."), result("Two.")]);
    let mut d = p.start();
    d.turn("first");
    let Held { closed, .. } = p.hold_git();
    d.send("second\r");
    let frame = d.sees("Recording the files…");
    assert!(!frame.contains("to answer") && !p.work.join("args-2.txt").exists(), "{frame}");
    std::fs::remove_file(&closed).unwrap();
    let frame = d.until("the turn to end", |frame| frame.matches("Worked for").count() == 2);
    assert!(frame.contains("Two.") && !frame.contains("Recording"), "{frame}");
    d.quit();
}

#[test]
fn a_reply_told_only_at_the_end_and_a_denial_of_no_known_tool_are_shown() {
    let p = with("antigravity");
    let denied = json!([{"action": "write_file", "display_name": "Edit"}]);
    let done = json!({"event": "result", "result": {"conversation_id": "g-1", "status": "SUCCESS",
        "response": "I could not.", "usage": {"input_tokens": 10, "output_tokens": 3}, "denied_actions": denied}});
    prints(&p, "out-1.jsonl", &[done]);
    let mut d = p.start();
    d.sees("? for shortcuts");
    d.turn("write");
    let frame = d.sees("Antigravity did not allow everything");
    assert!(frame.contains("I could not.") && frame.contains("✗ not allowed: write_file"), "{frame}");
    d.quit();
}

#[test]
fn a_failure_is_told_and_what_waited_comes_back() {
    let p = with("codex");
    let failed = json!({"type": "turn.failed", "error": {"message": "Not signed in."}});
    prints(&p, "out-1.jsonl", &[failed]);
    let mut d = p.start();
    d.sees("? for shortcuts");
    d.turn("go");
    d.sees("Codex: Not signed in.");
    d.quit();
}

#[test]
fn nothing_is_started_in_a_folder_the_person_does_not_trust() {
    let p = with("claude-code");
    let other = p.work.join("other");
    std::fs::create_dir(&other).unwrap();
    let p = Place { work: other, ..p };
    let first = || Start { first: Some("go".into()), ..Start::default() };
    p.home.set_trust(&p.work, false).unwrap();
    let mut d = p.start_with(first);
    let frame = d.sees("Do you trust the files in this folder?");
    assert!(frame.contains("Claude Code reads this folder's own instructions and settings"), "{frame}");
    d.send("\x1b[B\r");
    assert_eq!(d.ended(), "");
    assert!(p.home.all_sessions().is_empty() && !Path::new(&p.work).join("args-1.txt").exists());
    prints(&p, "out-1.jsonl", &[text("Here."), result("Here.")]);
    let mut d = p.start_with(first);
    d.sees("Do you trust");
    d.send("\r");
    d.sees("Worked for");
    assert_eq!(p.home.trust(&p.work), Some(true));
    d.quit();
}
