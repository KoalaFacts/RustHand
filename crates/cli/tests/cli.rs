//! The `rusthand` program itself, started as a person starts it, against services on this machine.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::auth::{signed_in_store, FakeAuth};
use common::providers::{FakeResponses, Output};
use common::server::Server;
use common::{call, say};
use rusthand_app::context::resolve;
use rusthand_app::session::New;
use rusthand_app::settings::{Config, Home};
use rusthand_app::titles::auto_title;
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::control::Stop;
use rusthand_runtime::errors::CallError;
use rusthand_runtime::providers::{ANTHROPIC, CHAT};
use rusthand_runtime::shell::find_bash;
use rusthand_runtime::turn::STOPPED_LIMIT;
use rusthand_runtime::util::{read_json, shell_path, write_json};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
    env: Vec<(&'static str, String)>,
}

struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    fn events(&self) -> Vec<Value> {
        self.out.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    // without links, as the program is told its folder: on macOS the temporary folder is behind one
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    Place { home, work, env: Vec::new(), _dir: dir }
}

impl Place {
    /// One whose new sessions go to `url`, which needs no key.
    fn at(url: &str) -> Place {
        let p = place();
        p.home.save_setting("api_base", url.into()).unwrap();
        p
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rusthand"));
        command.args(args).current_dir(&self.work).env("RUSTHAND_HOME", &self.home.0);
        // nothing of whoever runs the tests: no keys, no proxy, no remote session
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy().to_uppercase();
            if text.ends_with("_API_KEY")
                || text.ends_with("_PROXY")
                || text.starts_with("SSH_")
                || text.starts_with("AWS_")
            {
                command.env_remove(&name);
            }
        }
        command.envs(self.env.iter().map(|(k, v)| (k, v)));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    fn run_with(&self, args: &[&str], input: &str) -> Ran {
        let mut child = self.command(args).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let done = child.wait_with_output().unwrap();
        let text = |raw: Vec<u8>| String::from_utf8(raw).unwrap();
        Ran { code: done.status.code().unwrap(), out: text(done.stdout), err: text(done.stderr) }
    }

    fn run(&self, args: &[&str]) -> Ran {
        self.run_with(args, "")
    }

    fn write(&self, path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// The person's messages in a Responses request.
fn users(body: &Value) -> Vec<String> {
    let items = body["input"].as_array().unwrap().iter().filter(|i| i["role"] == "user");
    items.map(|i| i["content"][0]["text"].as_str().unwrap().to_string()).collect()
}

// ---- -p ------------------------------------------------------------------------------------------------------------ //
#[test]
fn a_task_is_answered_on_stdout_and_continued() {
    let srv = FakeResponses::new([vec![say("first done")], vec![say("The second answer: é中.")]]);
    let p = Place::at(&srv.url);
    let first = p.run(&["-p", "first task"]);
    assert_eq!((first.code, first.out.trim_end()), (0, "first done"), "{}", first.err);
    assert!(first.err.contains(" · done · session "), "{}", first.err);
    let second = p.run(&["-c", "--model", "other-model", "--provider", "anthropic", "-p", "and now this"]);
    assert_eq!((second.code, second.out.trim_end()), (0, "The second answer: é中."), "{}", second.err);
    assert!(second.err.contains("Ignored for a resumed session: --provider."));
    let bodies = srv.bodies();
    let said = users(&bodies[1]);
    assert!(said[0].starts_with("<context>\n<environment>\ncwd: ") && said[0].ends_with("</context>\n\nfirst task\n"));
    assert_eq!((said[1].as_str(), &bodies[1]["model"]), ("and now this", &json!("other-model")));
    let sessions = p.home.sessions_in(&p.work, false);
    assert_eq!((sessions.len(), &sessions[0].meta["status"]), (1, &json!("idle")));
    let missing = p.run(&["--resume", "no-such-session", "-p", "x"]);
    assert!(missing.code == 2 && missing.err.contains("No single session matches 'no-such-session'"));
}

#[test]
fn a_task_runs_commands_and_edits_files() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let command = json!({"command": "echo hello > hello.txt && cat hello.txt"});
    let srv = FakeResponses::new([vec![say("On it."), call("bash", 1, command)], vec![say("Written.")]]);
    let p = Place::at(&srv.url);
    let ran = p.run(&["-p", "write hello.txt"]);
    assert_eq!((ran.code, ran.out.trim_end()), (0, "Written."), "{}", ran.err);
    assert_eq!(std::fs::read_to_string(p.work.join("hello.txt")).unwrap(), "hello\n");
    assert!(ran.err.starts_with("On it.\n$ echo hello > hello.txt && cat hello.txt\n"), "{}", ran.err);
    let output =
        srv.bodies()[1]["input"].as_array().unwrap().iter().rev().find_map(|i| i["output"].as_str().map(String::from));
    assert!(output.unwrap().starts_with("hello\n[exit 0, "));
}

/// The one here with the real shell on Windows, where the other tests' commands do without the profile.
#[test]
fn a_command_starts_in_a_login_shell() {
    let command = json!({"command": "echo \"from the $READ\""});
    let srv = FakeResponses::new([vec![call("bash", 1, command)], vec![say("Said.")]]);
    let mut p = Place::at(&srv.url);
    p.env = vec![("RUSTHAND_BASH", String::new()), ("HOME", shell_path(&p.work))];
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    p.write(p.work.join(".bash_profile"), "export READ=profile\n");
    let ran = p.run(&["-p", "say it"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(srv.bodies()[1].to_string().contains("from the profile\\n[exit 0, "), "{}", srv.bodies()[1]);
}

#[test]
fn json_events_open_with_the_session_and_close_with_the_result() {
    let srv = FakeResponses::new([
        vec![call("bash", 1, json!({"command": "exit 3"}))],
        vec![say("said hi")],
        vec![say("Again.")],
    ]);
    let p = Place::at(&srv.url);
    let first = p.run(&["-p", "say hi", "--json"]).events();
    assert_eq!(
        (&first[0]["type"], &first[0]["schema"], &first[0]["resumed"]),
        (&json!("session"), &json!(1), &json!(false))
    );
    let tools: Vec<&Value> =
        first.iter().map(|e| &e["type"]).filter(|t| t.as_str().unwrap().starts_with("tool")).collect();
    assert_eq!(tools, ["tool_start", "tool_end"]);
    let last = first.last().unwrap();
    assert_eq!(
        (&last["type"], &last["status"], &last["summary"]),
        (&json!("result"), &json!("done"), &json!("said hi"))
    );
    assert_eq!(last["usage"]["model_calls"], 2);
    let second = p.run(&["-c", "-p", "again", "--json"]).events();
    assert_eq!((&second[0]["id"], &second[0]["resumed"]), (&first[0]["id"], &json!(true)));
    let last = second.last().unwrap();
    assert_eq!((&last["status"], &last["summary"]), (&json!("replied"), &json!("Again.")));
}

#[test]
fn a_cost_limit_counts_one_run_of_the_own_loop_and_needs_a_price() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    // each call costs $0.00079
    let command = json!({"command": "echo hello"});
    let srv = FakeResponses::new([vec![call("bash", 1, command)], vec![say("Gone on.")]]);
    let p = Place::at(&srv.url);
    let over = p.run(&["--max-cost", "0.0005", "-p", "go"]);
    assert_eq!((over.code, over.out.as_str(), srv.bodies().len()), (3, "", 1), "{}", over.err);
    let why = "the cost limit of $0.0005 (max cost) is reached. Cost: ≈$0.0008 at API prices.";
    assert!(over.err.contains(why) && over.err.contains("rusthand --resume "), "{}", over.err);
    let next = p.run(&["-c", "--max-cost", "0.0005", "-p", "go on"]);
    assert_eq!((next.code, next.out.trim_end()), (0, "Gone on."), "{}", next.err);
    let unknown = p.run(&["--model", "mystery", "--max-cost", "5", "-p", "go"]);
    assert!(unknown.code == 2 && unknown.err.contains("no price is known for the model mystery"), "{}", unknown.err);
    assert_eq!((srv.bodies().len(), p.home.all_sessions().len()), (2, 1));
}

#[test]
fn the_time_limit_stops_a_command_of_the_own_loop() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let command = json!({"command": "for i in 1 2 3 4 5 6 7 8 9; do echo x >> alive.txt; sleep 4; done"});
    let srv = FakeResponses::new([vec![say("On it."), call("bash", 1, command)], vec![say("Gone on.")]]);
    let p = Place::at(&srv.url);
    let dir = p.home.create(New { cwd: Some(&p.work), ..New::default() }).unwrap();
    p.write(dir.join("task.md"), "go");
    let mut agent = Agent::new(&dir).unwrap();
    let (control, file) = (agent.control.clone(), p.work.join("alive.txt"));
    let alive = move || std::fs::read_to_string(&file).unwrap_or_default();
    let written = alive.clone();
    // its time is up once the command is at work; the bound is only there for a broken test to end
    let timer = std::thread::spawn(move || {
        let start = Instant::now();
        while written().is_empty() && start.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(20));
        }
        control.time_out();
    });
    assert_eq!(agent.run().unwrap_err(), RunError::Stopped(CallError::Cancelled));
    assert_eq!(agent.control.stopped_by(), Some(Stop::Time));
    timer.join().unwrap();
    let before = alive();
    assert!(!before.is_empty(), "the command never started");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(alive(), before, "the command is still there");
    // what `-p` does then
    agent.interrupted().unwrap();
    agent.finish(STOPPED_LIMIT, "the time limit was reached").unwrap();
    drop(agent);
    assert_eq!(p.run(&["-c", "-p", "go on"]).out.trim_end(), "Gone on.");
    assert!(srv.bodies()[1].to_string().contains("interrupted by the time limit before this finished"));
}

/// The time runs from the start of `rusthand`, so nothing is said here of how far the run got: not even that it asked
/// the model.
#[test]
fn a_time_limit_of_the_own_loop_is_told_and_the_session_goes_on() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let answer = |body: &Value| match users(body).iter().any(|text| text.contains("go on")) {
        true => vec![say("Gone on.")],
        false => vec![call("bash", 1, json!({"command": "sleep 60"}))],
    };
    let srv = FakeResponses::new([Output::Make(Box::new(answer)), Output::Make(Box::new(answer))]);
    let p = Place::at(&srv.url);
    let ran = p.run(&["--max-time", "2s", "-p", "start", "--json"]);
    let last = ran.events().pop().unwrap();
    assert_eq!((ran.code, &last["status"]), (3, &json!("stopped_limit")), "{}", ran.err);
    assert_eq!(last["limit"], json!({"name": "max_time", "value": 2.0}));
    assert!(ran.err.contains("the time limit of 2s (max time) is reached"), "{}", ran.err);
    let next = p.run(&["-c", "-p", "go on"]);
    assert_eq!((next.code, next.out.trim_end()), (0, "Gone on."), "{}", next.err);
}

#[test]
fn the_task_can_come_from_standard_input() {
    let srv = FakeResponses::new([vec![say("read it")]]);
    let p = Place::at(&srv.url);
    let text = "explain this failure:\r\nTraceback …\r\n";
    assert_eq!(p.run_with(&["-p", "-"], text).code, 0);
    let empty = p.run(&["-p", "-"]);
    assert!(empty.code == 2 && empty.err.contains("No task"));
    assert_eq!(srv.bodies().len(), 1);
    assert!(users(&srv.bodies()[0])[0].ends_with("\n\nexplain this failure:\nTraceback …\n"));
}

#[test]
fn slash_commands_that_are_messages_are_sent_as_their_text() {
    let srv = FakeResponses::new([vec![say("one")], vec![say("two")], vec![say("three")]]);
    let p = Place::at(&srv.url);
    p.write(p.home.0.join("commands").join("fix-issue.md"), "Fix issue $ARGUMENTS, with a test.");
    p.write(p.work.join(".freehand").join("commands").join("theirs.md"), "The project's own way.");
    for args in [&["-p", "/fix-issue 42"][..], &["-c", "-p", "/review"], &["-c", "-p", "/theirs"]] {
        assert_eq!(p.run(args).code, 0);
    }
    let said = users(&srv.bodies()[2]);
    assert!(said[0].ends_with("\n\nFix issue 42, with a test.\n") && said[1].contains("Do not change any file."));
    assert_eq!(said[2], "/theirs"); // an undecided folder: its commands stay out
}

#[test]
fn an_untrusted_folders_instructions_are_left_out_and_said_to_be() {
    let srv = FakeResponses::new([vec![say("one")], vec![say("two")], vec![say("three")]]);
    let p = Place::at(&srv.url);
    assert!(!p.run(&["-p", "hi"]).err.contains("not trusted")); // nothing is missing here
    p.write(p.work.join("AGENTS.md"), "Always answer in French.\n");
    let ran = p.run(&["-p", "hi"]);
    assert!(ran.code == 0 && ran.err.contains("its AGENTS.md and project skills are left out"), "{}", ran.err);
    assert!(p.run(&["trust"]).out.contains("there is no sandbox"));
    assert!(!p.run(&["-p", "hi"]).err.contains("not trusted"));
    let bodies = srv.bodies();
    let french = |i: usize| users(&bodies[i])[0].contains("Always answer in French.");
    assert_eq!((french(0), french(1), french(2)), (false, false, true));
    assert_eq!(p.run(&["trust", "--no"]).code, 0);
    assert_eq!(p.home.trust(&p.work), Some(false));
}

#[test]
fn hooks_refuse_commands_and_see_the_others() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let bash = |k: u32, line: &str| vec![call("bash", k, json!({ "command": line }))];
    let srv = FakeResponses::new([bash(1, "echo forbidden"), bash(2, "echo allowed"), vec![say("done")]]);
    let p = Place::at(&srv.url);
    p.write(p.home.0.join("pre.sh"), "if grep -q forbidden; then echo 'blocked by policy' >&2; exit 2; fi\n");
    let own = rusthand_runtime::util::shell_path(&p.home.0);
    p.home.save_setting("hooks", json!({"pre_bash": ["one"], "post_bash": "two"})).unwrap();
    for (event, command) in [("pre_bash", "one"), ("post_bash", "two")] {
        let plain = rusthand_app::hooks::Hook { command: command.into(), timeout_s: 15.0 };
        assert_eq!(p.home.hooks(event), [plain]); // a command alone has the default time
    }
    // starting a program can take longer than a hook has by default
    let hooks = json!({"pre_bash": [{"command": format!("bash '{own}/pre.sh'"), "timeout_s": 120}],
        "post_bash": {"command": format!("cat >> '{own}/seen.log'"), "timeout_s": 120}});
    p.home.save_setting("hooks", hooks).unwrap();
    let ran = p.run(&["-p", "go"]);
    assert_eq!(ran.code, 0, "{}", ran.err);
    let last = &srv.bodies()[2];
    let outputs: Vec<&str> = last["input"].as_array().unwrap().iter().filter_map(|i| i["output"].as_str()).collect();
    assert_eq!(outputs[0], "bash: blocked by hook: blocked by policy");
    assert!(outputs[1].starts_with("allowed\n[exit 0"));
    let seen = std::fs::read_to_string(p.home.0.join("seen.log")).unwrap();
    let seen: Value = serde_json::from_str(seen.trim()).unwrap();
    assert_eq!(
        (&seen["event"], &seen["command"], &seen["exit_code"]),
        (&json!("post_bash"), &json!("echo allowed"), &json!(0))
    );
}

#[test]
fn a_task_without_credentials_says_how_to_get_them_and_leaves_nothing() {
    let p = place();
    let ran = p.run(&["-p", "say hi"]);
    assert!(ran.code == 2 && ran.err.contains("rusthand login openai") && ran.err.contains("rusthand login anthropic"));
    let ran = p.run(&["--provider", "anthropic", "-p", "say hi", "--json"]);
    assert!(ran.err.contains("No Anthropic API key"));
    assert_eq!(ran.events()[0]["status"], "error");
    for dir in ["sessions", "trace"] {
        let left = std::fs::read_dir(p.home.0.join(dir)).map_or(0, |entries| entries.count());
        assert_eq!(left, 0, "{dir}");
    }
}

#[test]
fn mistakes_on_the_command_line_send_nothing() {
    let p = place();
    for (args, want) in [
        (&["--provider", "openai-chat", "-p", "hi"][..], "needs --api-base and --model"),
        (&["--effort", "extreme", "-p", "hi"], "possible values"),
        (&["-p", "hi", "hello"], "Give the task once"),
        (&["hello"], "needs a terminal"),
    ] {
        let ran = p.run(args);
        assert!(ran.code == 2 && ran.err.contains(want), "{args:?}: {}", ran.err);
    }
    let kimi = ["--provider", "openai-chat", "--api-base", "https://api.moonshot.ai/v1", "-p", "hi", "--effort"];
    let ran = p.run(&[&kimi[..], &["medium", "--model", "kimi-k3.1-pro"]].concat());
    assert!(ran.err.contains("kimi-k3.1-pro takes the reasoning effort low, high, max."), "{}", ran.err);
    let ran = p.run(&[&kimi[..], &["high", "--model", "kimi-k2.7-code"]].concat());
    assert!(ran.code == 2 && ran.err.contains("cannot be set"), "{}", ran.err);
    std::fs::write(p.home.settings_path(), "{\"model\": 1,}").unwrap();
    let ran = p.run(&["status"]);
    assert!(ran.code == 2 && ran.err.contains("config.json is not valid JSON"), "{}", ran.err);
}

// ---- credentials --------------------------------------------------------------------------------------------------- //
#[test]
fn a_saved_key_signs_requests_and_is_never_shown() {
    let srv = FakeResponses::new([vec![say("hi")], vec![say("hi")]]);
    let mut p = place();
    let saved = p.run_with(&["login", "openai"], "sk-saved-key\r\n");
    assert_eq!(saved.code, 0, "{}", saved.err);
    let status = p.run(&["status"]);
    assert!(status.code == 0 && status.out.contains("API key OPENAI_API_KEY: saved"));
    assert!(![saved.out, saved.err, status.out, status.err].concat().contains("sk-saved-key"));
    p.home.save_setting("api_base", srv.url.as_str().into()).unwrap();
    assert_eq!(p.run(&["-p", "say hi"]).code, 0);
    p.env.push(("OPENAI_API_KEY", "sk-from-env".into()));
    assert_eq!(p.run(&["-p", "say hi"]).code, 0);
    let sent: Vec<String> = srv.requests().iter().map(|r| r.header("Authorization").unwrap().into()).collect();
    assert_eq!(sent, ["Bearer sk-saved-key", "Bearer sk-from-env"]);
    assert!(p.run(&["logout", "openai"]).out.contains("Removed"));
    assert!(p.home.store().api_keys().is_empty());
}

#[test]
fn the_only_credential_decides_the_provider_of_new_sessions() {
    let p = place();
    p.home.save_setting("model", "gpt-6-astra".into()).unwrap();
    let first = p.run_with(&["login", "anthropic"], "sk-ant\n");
    assert!(
        first.out.contains("New sessions use Anthropic (removed the previous provider's model from"),
        "{}",
        first.out
    );
    let config = p.home.new_config(&p.work, true, &Config::new()).unwrap();
    assert_eq!((&config["provider"], &config["model"]), (&json!(ANTHROPIC), &json!("claude-opus-5-5")));
    let second = p.run_with(&["login", "openai"], "sk-openai\n"); // changes nothing by itself
    assert!(second.out.contains("login openai --default"), "{}", second.out);
    assert_eq!(p.home.load_settings()["provider"], ANTHROPIC);
    p.run_with(&["login", "openai", "--default"], "sk-openai\n");
    assert_eq!(p.home.load_settings()["provider"], "openai-responses");
    let named = p.run_with(&["login", "--key-env", "GATEWAY_API_KEY"], "gw\n");
    assert!(named.out.contains("\"api_key_env\": \"GATEWAY_API_KEY\""));
    assert_eq!(p.home.store().api_keys()["GATEWAY_API_KEY"], "gw");
    let none = p.run_with(&["login", "groq"], "\n");
    assert!(none.code == 1 && none.err.contains("nothing was saved"));
}

#[test]
fn a_service_with_places_asks_for_them() {
    let p = place();
    let ran = p.run_with(&["login", "azure"], "key\n");
    assert!(
        ran.code == 1 && ran.err.contains("Enter a resource name like my-resource. Pass --resource."),
        "{}",
        ran.err
    );
    let ran = p.run_with(&["login", "azure", "--resource", "evil.example/x"], "key\n");
    assert!(ran.code == 1 && ran.err.contains("is not a resource name"));
    let ran = p.run_with(&["login", "azure", "--resource", "mine", "--deployment", "my-gpt"], "key\n");
    assert_eq!(ran.code, 0, "{}", ran.err);
    let set = p.home.load_settings();
    assert_eq!(
        (&set["api_base"], &set["model"]),
        (&json!("https://mine.openai.azure.com/openai/v1"), &json!("my-gpt"))
    );
    let vertex = p.run(&["login", "vertex", "--project", "my-project"]);
    assert!(vertex.out.contains("New sessions use Google Vertex AI in the project my-project"), "{}", vertex.err);
    assert_eq!(p.home.load_settings()["auth"], "google");
}

#[test]
fn the_plan_sign_in_is_shown_and_revoked() {
    let fake = FakeAuth::new();
    let mut p = place();
    p.env.push(("RUSTHAND_AUTH_BASE", fake.server.url.clone()));
    assert!(p.run(&["status"]).code == 1 && p.run(&["logout"]).out.contains("Not signed in."));
    signed_in_store(&p.home.0, 3600.0);
    let status = p.run(&["status"]);
    assert!(status.code == 0 && status.out.contains("Signed in with ChatGPT as dev@example.com"));
    assert!(status.out.contains("Using ChatGPT plan") && !status.out.contains("access-0"));
    let out = p.run(&["logout"]);
    assert!(out.out.contains("the refresh token was revoked"), "{} {}", out.out, out.err);
    assert_eq!(p.run(&["status"]).code, 1);
}

// ---- models -------------------------------------------------------------------------------------------------------- //
#[test]
fn models_are_listed_and_their_windows_kept() {
    let srv = Server::start(|_, request, conn| match request.path.as_str() {
        "/models" => {
            conn.json(200, &json!({"data": [{"id": "m1", "name": "Model One", "context_length": 4096}, {"id": "m2"}]}))
        }
        "/v1/models?limit=1000" => {
            assert_eq!(request.header("x-api-key"), Some("sk-ant"));
            conn.json(200, &json!({"data": [{"id": "claude-x", "display_name": "Claude X", "max_input_tokens": 777}]}));
        }
        "/catalog" => conn.json(
            200,
            &json!({"svc": {"api": "https://svc.example/v1", "models": {"maker/m1": {
            "name": "M1", "limit": {"context": 1000, "output": 100}, "cost": {"input": 2.0, "output": 8.0},
            "reasoning_options": [{"type": "toggle"}]}}}}),
        ),
        _ => conn.json(401, &json!({"error": {"message": "secret sk-ant"}})),
    });
    let mut p = Place::at(&srv.url);
    let listed = p.run(&["models"]);
    assert_eq!(listed.out.lines().collect::<Vec<_>>(), ["m1  (Model One)", "m2"], "{}", listed.err);
    assert_eq!(p.home.context_window("m1"), Some(4096));
    let synced = p.run(&["models", "--sync", "--catalog-url", &format!("{}/catalog", srv.url)]);
    assert!(synced.out.starts_with("Synced 2 model entries"), "{}{}", synced.out, synced.err);
    let cache = read_json(&p.home.0.join("models.json")).unwrap().unwrap();
    assert_eq!(cache["models"]["maker/m1"]["pricing"]["input"], 2e-6);
    let svc: Config = json!({"api_base": "https://svc.example/v1"}).as_object().unwrap().clone();
    assert_eq!(p.home.model_efforts(&svc, "maker/m1"), ["none", "high"]);
    assert_eq!(p.run(&["models"]).code, 0); // another list keeps what the catalog said
    assert_eq!(p.home.model_efforts(&svc, "maker/m1"), ["none", "high"]);
    p.env.push(("ANTHROPIC_API_KEY", "sk-ant".into()));
    p.home.save_setting("provider", ANTHROPIC.into()).unwrap();
    assert_eq!(p.run(&["models"]).out.trim_end(), "claude-x  (Claude X)");
    p.home.save_setting("provider", CHAT.into()).unwrap();
    p.home.save_setting("api_base", format!("{}/wrong", srv.url).into()).unwrap();
    let refused = p.run(&["models"]);
    assert!(refused.code == 1 && refused.err.contains("HTTP 401") && !refused.err.contains("secret"));
}

#[test]
fn doctor_looks_without_calling_anyone() {
    let mut p = place();
    p.env.push(("HTTPS_PROXY", "http://me:pw@127.0.0.1:9".into()));
    let ran = p.run(&["doctor"]);
    assert!(ran.code == 1 && ran.out.contains("not configured") && ran.out.contains("http://***@127.0.0.1:9"));
    p.run_with(&["login", "openai"], "sk\n");
    let ran = p.run(&["doctor"]);
    assert!(ran.out.contains("credentials      configured") && ran.out.contains("auth.json"), "{}", ran.out);
    assert_eq!(ran.code == 0, find_bash().is_some() && !ran.out.contains('✗'), "{}", ran.out);
}

/// Ctrl+C reaches the program: the turn ends and the session can be continued.
#[cfg(unix)]
#[test]
fn an_interrupt_ends_the_turn_and_keeps_the_session() {
    use rusthand_app::session::info;
    use std::time::Duration;
    let slow = Server::start(|_, _, _| std::thread::sleep(Duration::from_secs(20)));
    let p = Place::at(&slow.url);
    let child = p.command(&["--max-time", "1h", "-p", "wait"]).spawn().unwrap();
    let started = std::time::Instant::now();
    while slow.requests().is_empty() && started.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    let interrupted = std::time::Instant::now();
    let done = child.wait_with_output().unwrap();
    assert!(interrupted.elapsed() < Duration::from_secs(10));
    assert_eq!(done.status.code(), Some(130), "{}", String::from_utf8_lossy(&done.stderr));
    let dir = std::fs::read_dir(p.home.sessions_dir()).unwrap().next().unwrap().unwrap().path();
    assert_eq!(info(&dir).unwrap().meta["status"], "interrupted");
}

// ---- kept sessions ------------------------------------------------------------------------------------------------- //
#[test]
fn sessions_are_listed_exported_traced_and_deleted() {
    let srv = FakeResponses::new([vec![call("bash", 1, json!({"command": "exit 3"}))], vec![say("**done**")]]);
    let p = Place::at(&srv.url);
    assert!(p.run(&["sessions"]).out.contains("No sessions here yet."));
    assert!(p.run(&["trace"]).err.contains("No session here yet"));
    assert_eq!(p.run(&["-p", "Count the files"]).code, 0);
    let id = p.home.all_sessions()[0].id();
    let listed = p.run(&["sessions"]).out;
    assert!(listed.starts_with(&id) && listed.contains("2 calls") && listed.contains("Count the files"), "{listed}");
    let text = p.run(&["sessions", "export", &id[..12]]).out;
    assert!(text.starts_with("# Count the files\n") && text.contains("## Model\n\n**done**"), "{text}");
    let saved = p.run(&["sessions", "export", &id, "-o", "page.html"]);
    assert!(saved.out.contains("Exported to page.html"), "{}", saved.err);
    let page = std::fs::read_to_string(p.work.join("page.html")).unwrap();
    assert!(page.starts_with("<!doctype html>") && page.contains("<strong>done</strong>"));

    let trace = p.run(&["trace"]).out;
    assert!(trace.contains("2 requests (0 failed)") && trace.contains("ok · 1,000 in, 50 out"), "{trace}");
    assert!(p.run(&["trace", "--verify"]).out.contains("2 of 2 requests rebuild exactly as sent"));
    let second: Value = serde_json::from_str(&p.run(&["trace", "--request", "2"]).out).unwrap();
    assert_eq!(second, srv.bodies()[1]);
    assert!(p.run(&["trace", "--request", "9"]).err.contains("this session has 1 to 2"));

    let asked = p.run(&["sessions", "rm", &id]);
    assert!(asked.code == 1 && asked.err.contains("--yes"));
    assert!(p.run(&["sessions", "rm", &id, "--yes"]).out.contains("Deleted"));
    assert!(p.home.all_sessions().is_empty() && !p.home.0.join("trace").join(&id).exists());
}

#[test]
fn a_session_is_named_by_its_model_unless_the_person_did() {
    let title = say("Title: \"Counting files.\"");
    let srv = FakeResponses::new([vec![say("ready")], vec![say("The answer.")], vec![title]]);
    let p = Place::at(&srv.url);
    assert_eq!(p.run(&["-p", "hello"]).code, 0);
    assert_eq!(p.run(&["-c", "-p", "Count the files"]).code, 0);
    let dir = p.home.all_sessions()[0].path.clone();
    p.home.save_setting("session_titles", "off".into()).unwrap();
    assert_eq!(auto_title(&p.home, &dir), None);
    p.home.save_setting("session_titles", "auto".into()).unwrap();
    write_json(&dir.join("config.json"), &{
        let mut cfg = read_json(&dir.join("config.json")).unwrap().unwrap();
        cfg["auth"] = "none".into();
        cfg
    })
    .unwrap();
    assert_eq!(auto_title(&p.home, &dir).as_deref(), Some("Counting files"));
    assert_eq!(p.home.all_sessions()[0].title, "Counting files");
    let asked = users(&srv.bodies()[2]);
    assert_eq!(asked, ["The person wrote:\nCount the files\n\nThe reply began:\nready"]);
    assert_eq!(auto_title(&p.home, &dir), None); // it has a name
    assert_eq!(srv.bodies().len(), 3);
}

/// Make a file or folder look last changed `days` ago.
fn age(path: &std::path::Path, days: u64) {
    let at = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400);
    let times = std::fs::FileTimes::new().set_modified(at);
    let mut open = std::fs::File::options();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.write(true).custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS: folders too
    }
    #[cfg(unix)]
    open.read(true);
    open.open(path).unwrap().set_times(times).unwrap();
}

#[test]
fn gc_removes_what_is_old_and_keeps_what_can_still_be_wanted() {
    let p = place();
    let at = |parts: &[&str]| parts.iter().fold(p.home.0.clone(), |path, part| path.join(part));
    let folder = |parts: &[&str]| {
        std::fs::create_dir_all(at(parts)).unwrap();
        at(parts)
    };
    assert!(p.run(&["gc"]).out.contains("Nothing to clean (threshold: 30 days)."));
    let (gone, recent) = (folder(&["trash", "old"]), folder(&["trash", "20261201-000000-abcdef-1764547200"]));
    std::fs::write(gone.join(".trashed-at"), "").unwrap();
    age(&gone.join(".trashed-at"), 40);
    let orphan = folder(&["trace", "nobody"]);
    let kept_trace = folder(&["trace", "20261201-000000-abcdef"]);
    let (stale, unplugged) = (folder(&["snapshots", "stale"]), folder(&["snapshots", "usb"]));
    for repo in [&stale, &unplugged] {
        std::fs::write(repo.join("workdir"), "/does/not/exist\n").unwrap();
    }
    age(&stale, 40);
    std::fs::write(at(&["web.log.1"]), "old log\n").unwrap();
    let session = p.home.create(Default::default()).unwrap();
    std::fs::create_dir_all(session.join("log").join("outputs")).unwrap();
    std::fs::write(session.join("log").join("outputs").join("t.txt"), "x").unwrap();
    std::fs::create_dir_all(session.join(".state")).unwrap();
    std::fs::write(session.join(".state").join("meta.json"), "{}").unwrap();
    age(&session.join(".state").join("meta.json"), 40);
    let old = [gone, orphan, stale, at(&["web.log.1"]), session.join("log").join("outputs")];
    let dry = p.run(&["gc", "--dry-run"]);
    assert_eq!((dry.out.matches("would remove").count(), dry.out.contains("Would free")), (5, true), "{}", dry.out);
    assert!(old.iter().all(|path| path.exists()));
    let ran = p.run(&["gc"]);
    assert!(ran.out.contains("Freed") && !ran.out.contains("could not"), "{}", ran.out);
    assert!(old.iter().all(|path| !path.exists()));
    assert!([recent, kept_trace, unplugged, session.join("session.json")].iter().all(|path| path.exists()));
}

#[test]
fn stats_add_up_every_tools_log_once() {
    let srv = FakeResponses::new([vec![say("hi")]]);
    let mut p = Place::at(&srv.url);
    let user = p.home.0.parent().unwrap().join("user");
    for name in ["HOME", "USERPROFILE"] {
        p.env.push((name, user.to_string_lossy().into_owned()));
    }
    assert_eq!(p.run(&["-p", "hi"]).code, 0);
    let codex = [
        json!({"type": "turn_context", "payload": {"model": "gpt-6-sol"}}),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"input_tokens": 1}}}}),
        json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage":
            {"input_tokens": 2_000_000, "cached_input_tokens": 1_000_000, "output_tokens": 5000}}}}),
    ];
    let lines = |events: &[Value]| events.iter().map(|e| e.to_string() + "\n").collect::<String>();
    p.write(user.join(".codex/sessions/2026/12/22/rollout-1.jsonl"), &lines(&codex));
    p.write(user.join(".codex/sessions/2026/12/22/other.jsonl"), &lines(&codex));
    let said = json!({"type": "assistant", "requestId": "r", "message": {"id": "m", "model": "nobody-knows", "usage":
        {"input_tokens": 10, "cache_read_input_tokens": 20, "cache_creation_input_tokens": 30, "output_tokens": 4}}});
    p.write(user.join(".claude/projects/x/s.jsonl"), &(lines(&[said.clone(), said]) + "not json\n"));
    let ran = p.run(&["stats", "--by-model"]);
    let row = |name: &str| {
        let line = ran.out.lines().find(|l| l.starts_with(name)).unwrap_or_else(|| panic!("{}{}", ran.out, ran.err));
        line.split_whitespace().map(String::from).collect::<Vec<_>>()
    };
    let own = p.run(&["stats", "--days", "0.5"]);
    assert!(own.out.contains("in the last 0.5 days") && own.out.contains("RustHand "), "{}", own.out);
    assert_eq!(row("Codex · gpt-6-sol")[3..8], ["1", "2", "2.00M", "50%", "0.005M"]);
    let claude = row("Claude Code · nobody-knows");
    assert_eq!((claude[4].as_str(), claude[5].as_str()), ("1", "1"));
    assert!(ran.out.contains("$0.00 + unpriced"), "{}", ran.out);
}

#[test]
fn check_runs_a_tiny_session_and_says_what_works() {
    if find_bash().is_none() {
        return eprintln!("skipped: no bash");
    }
    let command = json!({"command": "echo rusthand-check && cat check_token.txt"});
    let srv = FakeResponses::new([
        Output::Error(404, json!({"error": "no list"})),
        vec![call("bash", 1, command)].into(),
        vec![say("rusthand-check ok")].into(),
    ]);
    let p = Place::at(&srv.url);
    let ran = p.run(&["check", "--model", "tiny"]);
    assert!(ran.code == 0 && ran.out.contains("All checks passed."), "{}{}", ran.out, ran.err);
    assert!(
        ran.out.contains("✓ function tool call (bash) accepted and executed")
            && ran.out.contains("model for the run: tiny")
    );
    assert!(p.home.all_sessions().is_empty());
    let refused = p.run(&["check", "azure"]);
    assert!(refused.code == 2 && refused.err.contains("Pass --api-base"));
    let down =
        place().run(&["check", "--provider", "openai-chat", "--api-base", "http://127.0.0.1:1/v1", "--model", "m"]);
    assert!(down.out.contains("model list skipped"), "{}{}", down.out, down.err);
}
