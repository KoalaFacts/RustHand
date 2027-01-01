//! Whole runs of the agent against scripted services: the loop, the editable context, the tool, and what happens
//! when something fails. (Upstream: test_runtime.py, test_calltrace.py, test_failures.py, test_empty_replies.py.)
//!
//! The scripted model's commands really run, so each must be harmless even if what is tested does not work.

mod common;

use common::providers::{message_events, Chat, FakeAnthropic, FakeChat, FakeResponses, Output};
use common::server::{Conn, Server};
use common::session::{edit_command, notes, shown, watch, Session, PROMPT};
use common::{call, say, text, thinking, tool_use};
use rusthand_runtime::agent::RunError;
use rusthand_runtime::calltrace::{trace_dir, Reader};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::pyjson::dumps;
use rusthand_runtime::turn::run_session;
use rusthand_runtime::util::{shell_path, text_part, user_message};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn bash(k: u32, command: &str) -> Value {
    call("bash", k, json!({ "command": command }))
}

fn list(v: &Value) -> &Vec<Value> {
    v.as_array().unwrap()
}

#[test]
fn the_loop_runs_bash_then_finishes_and_carries_reasoning() {
    let command = "echo hello > hello.txt && cat hello.txt && ls";
    let srv =
        FakeResponses::new([vec![say("Let me create the file."), bash(1, command)], vec![say("hello.txt written")]]);
    let s = Session::new(&(srv.url.clone() + "/v1"), json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    assert_eq!(std::fs::read_to_string(s.work.join("hello.txt")).unwrap(), "hello\n");
    let items = s.items();
    assert_eq!((&items[0]["type"], &items[0]["role"]), (&json!("message"), &json!("user")));
    assert!(s.outputs()[0].starts_with("hello\nhello.txt\n[exit 0, "), "{}", s.outputs()[0]);
    let status = &notes(&items)[0];
    assert!(status.starts_with("[harness] turn 1 | context 1,000 tokens | total in 1,000 (cached 900) out 50 | $0.00"));
    let requests = srv.bodies();
    let second = list(&requests[1]["input"]);
    assert!(second.iter().any(|i| i["type"] == "reasoning" && i["encrypted_content"] == "enc0"));
    assert!(second.iter().all(|i| i.get("id").is_none())); // output items go back without their IDs
    assert!(items.iter().any(|i| i["type"] == "reasoning" && i["id"] == "rs0")); // the transcript keeps them
    let path = shell_path(&s.h.join("transcript.json"));
    let prompt = PROMPT.replace("{transcript_path}", &path).replace("{image_part}", "an input_image part");
    assert_eq!(requests[1]["instructions"], prompt.as_str());
    assert_eq!((&requests[1]["reasoning"], &requests[1]["store"]), (&json!({"effort": "high"}), &json!(false)));
    let m = s.meta();
    assert_eq!((&m["status"], &m["finish_summary"]), (&json!("done"), &json!("hello.txt written")));
    assert_eq!((&m["turn"], &m["model_calls"], &m["bash_calls"]), (&json!(2), &json!(2), &json!(1)));
    let cost = 2.0 * (900.0 * 1e-6 + 100.0 * 1e-5 + 50.0 * 5e-5) + 1e-5;
    assert!((m["cost_usd"].as_f64().unwrap() - cost).abs() < 1e-6, "{}", m["cost_usd"]);
    assert_eq!(std::fs::read_to_string(s.h.join("log").join("result.md")).unwrap(), "# done\n\nhello.txt written\n");
    let printed = std::fs::read_to_string(s.h.join("log").join("outputs").join("t001_c1.txt")).unwrap();
    assert!(printed.starts_with(&format!("$ {command}\nhello\n")));
    assert_eq!(std::fs::read_dir(s.h.join(".state")).unwrap().count(), 3); // no script is left behind
}

#[test]
fn max_turns_limits_each_run_and_each_submission() {
    let script = || (1..5).map(|k| vec![bash(k, "true")]).chain([vec![say("done")]]);
    let srv = FakeResponses::new(script());
    let s = Session::new(&srv.url, json!({"max_turns": 2}));
    for total in [2, 4] {
        assert_eq!(s.agent().run(), Ok(0));
        let m = s.meta();
        assert_eq!((&m["status"], &m["finish_summary"]), (&json!("stopped_max_turns"), &json!("max_turns=2 reached")));
        assert_eq!((&m["turn"], &m["model_calls"], &m["bash_calls"]), (&json!(total), &json!(total), &json!(total)));
    }
    assert_eq!(s.agent().run(), Ok(0));
    assert_eq!((&s.meta()["status"], &s.meta()["turn"]), (&json!("done"), &json!(5)));
    assert!(s.h.join("log").join("outputs").join("t004_c1.txt").exists());

    let srv = FakeResponses::new(script());
    let s = Session::new(&srv.url, json!({"max_turns": 2}));
    let mut agent = s.agent();
    agent.start().unwrap();
    for total in [2, 4] {
        let stopped = ("stopped_max_turns".to_string(), "max_turns=2 reached".to_string());
        assert_eq!(agent.submit("keep going", &[], true), Ok(stopped));
        assert_eq!(srv.requests().len(), total);
    }
    assert_eq!(agent.submit("finish", &[], true), Ok(("replied".into(), "done".into())));
    assert_eq!(s.meta()["status"], "idle");
}

#[test]
fn prices_come_from_the_model_name_and_an_unknown_model_shows_none() {
    let run = |config: Value| {
        let srv = FakeResponses::new([vec![bash(1, "true")], vec![say("ok")]]);
        let s = Session::new(&srv.url, config);
        assert_eq!(s.agent().run(), Ok(0));
        let status = notes(&s.items())[0].clone();
        (s.meta(), status, srv.bodies()[0]["model"].clone())
    };
    let (m, status, _) = run(json!({"pricing_per_token": null}));
    assert!(m["cost_known"] == false && m["cost_usd"] == 0.0 && !status.contains('$'));
    let gateway = json!({"pricing_per_token": null, "model": "gw-gpt-6-astra", "accounts": {"gw-": "team-a"}});
    let (m, status, sent) = run(gateway);
    assert!(m["cost_known"] == true && m["cost_usd"].as_f64().unwrap() > 0.0 && status.contains('$'));
    assert_eq!(sent, "gw/gpt-6-astra@team-a");
}

#[test]
fn a_key_comes_from_the_configured_name_and_is_written_nowhere() {
    let srv = FakeResponses::new([vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({"auth": "auto", "api_key_env": "RUSTHAND_TEST_KEY_NAME"}));
    let mut agent = s.agent();
    agent.store.set_api_key("RUSTHAND_TEST_KEY_NAME", Some("test-key-123")).unwrap();
    assert_eq!(agent.run(), Ok(0));
    assert_eq!(srv.requests()[0].header("authorization"), Some("Bearer test-key-123"));
    assert_eq!(s.meta()["auth"], "api_key");
    for file in ["config.json", "transcript.json", ".state/meta.json", "log/journal.jsonl", "log/harness.log"] {
        assert!(!std::fs::read_to_string(s.h.join(file)).unwrap().contains("test-key-123"), "{file}");
    }
}

// ---- editable context --------------------------------------------------------------------------------------------- //
#[test]
fn an_edit_of_the_end_keeps_the_prefix_and_the_running_settings() {
    let dir = Arc::new(tempfile::tempdir().unwrap());
    let (seen, edits) = (Arc::new(Mutex::new(0)), dir.clone());
    let kept = seen.clone();
    // the complete first stage stays; the second is replaced by a summary, along with the prompt and settings
    let compact = move |body: &Value| {
        let n = *kept.lock().unwrap();
        let mut items = list(&body["input"])[..n].to_vec();
        items.push(say("Stage two complete; hello.txt verified."));
        let edit = edit_command(edits.path(), &items.into());
        let more = "echo REPLACED > \"$RUSTHAND_SESSION/prompt.md\"; echo '{\"model\": \"x\"}' > \
                    \"$FREEHAND_SESSION/config.json\"";
        vec![bash(3, &format!("{edit}; {more}"))]
    };
    let second = move |body: &Value| {
        *seen.lock().unwrap() = list(&body["input"]).len();
        vec![bash(2, "echo dispensable-stage-two-detail && test -s hello.txt")]
    };
    let srv = FakeResponses::new([
        Output::Items(vec![bash(1, "echo hello > hello.txt && cat hello.txt")]),
        Output::Make(Box::new(second)),
        Output::Make(Box::new(compact)),
        Output::Items(vec![say("hello.txt verified")]),
    ]);
    let s = Session::new(&srv.url, json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    let requests = srv.bodies();
    let (prefix, sent) = (list(&requests[1]["input"]), list(&requests[3]["input"]));
    assert_eq!(&sent[..prefix.len()], &prefix[..]);
    assert_eq!(sent[prefix.len()]["content"][0]["text"], "Stage two complete; hello.txt verified.");
    assert!(!dumps(&requests[3]).contains("dispensable-stage-two-detail"));
    assert!(sent.iter().any(|i| i["type"] == "function_call_output" && i["call_id"] == "call_bash_3"));
    assert!(requests.iter().all(|r| r["instructions"] == requests[0]["instructions"] && r["model"] == "fake"));
    assert_eq!((&s.meta()["transcript_edits"], &s.meta()["status"]), (&json!(1), &json!("done")));
    let kept = "loaded your edited transcript.json";
    assert!(notes(sent).iter().any(|n| n.contains(kept) && n.contains("items of the current turn were appended")));

    // the trace: every request as sent, and what the edit cut
    let trace = Reader::open(&trace_dir(&s.h)).unwrap();
    assert_eq!(trace.requests.len(), 4);
    for (n, sent) in srv.requests().iter().enumerate() {
        let n = n as u64 + 1;
        assert!(trace.check(n) && dumps(&trace.body(n).unwrap()).as_bytes() == sent.body);
    }
    let cut = list(&trace.edits[0]["removed"]);
    assert!(cut.iter().any(|h| dumps(&trace.blobs[h.as_str().unwrap()]).contains("dispensable-stage-two-detail")));
    assert_eq!(s.journal("model_call")[1]["request"], 2);
    assert!(!s.h.join("log").join("blobs.jsonl").exists()); // not where the model looks
}

#[test]
fn an_edit_that_is_no_json_keeps_the_previous_context() {
    let srv =
        FakeResponses::new([vec![bash(1, "echo 'not json' > \"$RUSTHAND_SESSION/transcript.json\"")], vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    let sent = &srv.bodies()[1]["input"];
    assert_eq!(sent[0], srv.bodies()[0]["input"][0]);
    assert!(notes(list(sent)).iter().any(|n| n.contains("could not be loaded")));
}

#[test]
fn an_edit_the_api_rejects_is_undone_now_or_after_a_restart() {
    for rejection in ["http-400", "response.failed", "error"] {
        for resume in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let edits = dir.path().to_path_buf();
            let srv = Server::start(move |k, request, conn| {
                let body = request.json();
                let input = list(&body["input"]);
                let error = json!({"code": "validation_error",
                    "message": "No tool call found for function call output with call_id orphan."});
                if input.iter().any(|i| i["call_id"] == "orphan") {
                    return match rejection {
                        "http-400" => conn.json(400, &json!({ "error": error })),
                        "response.failed" => conn.sse(&[json!({"type": rejection, "response": {"error": error}})]),
                        _ => {
                            conn.sse(&[json!({"type": rejection, "code": error["code"], "message": error["message"]})])
                        }
                    };
                }
                let orphan = json!({"type": "function_call_output", "call_id": "orphan", "output": "x"});
                let output = match k {
                    0 => bash(1, &edit_command(&edits, &json!([input[0], orphan]))),
                    _ => say("recovered"),
                };
                conn.json(200, &json!({"status": "completed", "output": [output], "usage": {"input_tokens": 10}}));
            });
            let s = Session::new(&srv.url, json!({"max_turns": if resume { 1 } else { 4 }}));
            assert_eq!(s.agent().run(), Ok(0));
            if resume {
                assert_eq!(s.meta()["transcript_edit_pending"], true);
                s.configure("max_turns", json!(4));
                assert_eq!(s.agent().run(), Ok(0));
            }
            let requests = srv.bodies();
            assert_eq!(requests.len(), 3, "{rejection} {resume}");
            assert_eq!(requests[2]["input"][0], requests[0]["input"][0]);
            assert!(!s.items().iter().any(|i| i["call_id"] == "orphan"));
            let told = notes(list(&requests[2]["input"]));
            assert!(told.iter().any(|n| n.contains("last accepted transcript was restored")));
            let m = s.meta();
            assert_eq!((&m["status"], &m["model_calls"]), (&json!("done"), &json!(2)));
            assert_eq!((&m["transcript_edit_pending"], s.journal("transcript_revert").len()), (&json!(false), 1));
        }
    }
}

fn png_message() -> Value {
    let url = "data:image/png;base64,iVBORw0KGgoAAAAAAAAAAAAAAAAAAAAA";
    user_message(vec![json!({"type": "input_image", "image_url": url})])
}

#[test]
fn the_model_views_an_image_by_adding_it_to_the_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let edits = dir.path().to_path_buf();
    let add = move |body: &Value| {
        let items = [list(&body["input"]).clone(), vec![png_message()]].concat();
        vec![bash(1, &edit_command(&edits, &items.into()))]
    };
    let srv = FakeResponses::new([Output::Make(Box::new(add)), Output::Items(vec![say("seen")])]);
    let s = Session::new(&srv.url, json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    assert!(list(&srv.bodies()[1]["input"]).contains(&png_message()));
    // an image viewed, not a context edit
    assert_eq!(s.journal("transcript_edit")[0]["viewed"], json!([{"kb": 0, "w": 0, "h": 0}]));
}

#[test]
fn an_image_the_api_rejects_later_is_taken_out_of_the_transcript() {
    let srv = Server::start(|_, request, conn| {
        if dumps(&request.json()["input"]).contains("\"input_image\"") {
            return conn.json(400, &json!({"error": {"message": "The image data you provided is not valid."}}));
        }
        conn.json(200, &json!({"status": "completed", "output": [say("recovered")], "usage": {}}));
    });
    let s = Session::new(&srv.url, json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    let image = png_message()["content"][0].clone();
    assert_eq!(agent.submit("look", &[image], true), Ok(("replied".into(), "recovered".into())));
    assert!(!dumps(&s.items().into()).contains("\"input_image\""));
    assert!(notes(&s.items())[0].contains("the API rejected an attached image (HTTP 400)"));
    assert_eq!(s.journal("image_strip").len(), 1);
}

#[test]
fn a_second_edit_before_the_next_request_starts_from_the_first_edits_estimate() {
    let s = Session::new("http://unused.invalid", json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    let words = user_message(vec![text_part(&"x".repeat(4000))]);
    agent.items = vec![words.clone()];
    agent.save_transcript(true).unwrap();
    agent.meta["last_context_tokens"] = 10_000.into();
    let seen = watch(&mut agent);
    for items in [json!([words, png_message(), png_message()]), json!([words])] {
        std::fs::write(s.h.join("transcript.json"), json!({ "items": items }).to_string()).unwrap();
        agent.load_transcript_if_edited("before the call").unwrap();
        agent.save_transcript(true).unwrap();
    }
    let edits = shown(&seen, "transcript_edit");
    assert_eq!((&edits[0]["images_before"], &edits[0]["images_after"]), (&json!(0), &json!(2)));
    let near = |v: &Value, want: f64| (v.as_f64().unwrap() / want - 1.0).abs() < 0.08;
    assert!(near(&edits[0]["tokens_after_est"], 13_000.0) && near(&edits[1]["tokens_after_est"], 10_000.0));
    assert_eq!(edits[1]["tokens_before"], edits[0]["tokens_after_est"]);
}

#[test]
fn a_session_taken_further_by_another_process_is_picked_up() {
    let srv = FakeResponses::new([vec![say("one")], vec![say("two")], vec![say("three")]]);
    let s = Session::new(&srv.url, json!({}));
    let (mut terminal, mut browser) = (s.agent(), s.agent());
    terminal.start().unwrap();
    terminal.submit("first", &[], true).unwrap();
    browser.start().unwrap();
    browser.submit("second", &[], true).unwrap();
    terminal.submit("third", &[], true).unwrap();
    let last = dumps(&srv.bodies()[2]);
    assert!(last.contains("first") && last.contains("second") && last.contains("third"));
    assert_eq!((terminal.count("turn"), terminal.count("transcript_edits")), (3, 0));
}

// ---- the tool ------------------------------------------------------------------------------------------------------ //
#[test]
fn a_command_past_its_time_is_killed_with_everything_it_started() {
    let slow = call("bash", 1, json!({"command": "(sleep 30; echo late) & sleep 30; echo later", "timeout_s": 1}));
    let srv = FakeResponses::new([vec![slow], vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({}));
    let output = s.h.join("log").join("outputs").join("t001_c1.txt"); // made when the command is about to start
    let start = Instant::now();
    let begun = std::thread::spawn(move || {
        while !output.exists() && start.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Instant::now()
    });
    assert_eq!(s.agent().run(), Ok(0));
    assert_eq!(s.outputs(), ["[killed after 1s timeout]"]);
    assert!(begun.join().unwrap().elapsed() < Duration::from_secs(15));
    assert_eq!(s.journal("tool_result")[0]["killed"], true);
}

#[test]
fn calls_that_cannot_run_answer_the_model_instead_of_ending_the_run() {
    let long = "x".repeat(50_000);
    let srv = FakeResponses::new([
        vec![
            call("bash", 1, json!({"command": "true", "timeout_s": "soon"})),
            call("bash", 2, json!({"command": "true", "timeout_s": 0})),
            call("bash", 3, json!({"cmd": "true"})),
            call("view_image", 4, json!({"path": "img.png"})),
            json!({"type": "function_call", "call_id": "c5", "name": "bash", "arguments": "{\"command\": "}),
            bash(6, &format!("printf %s '{long}'")),
            bash(7, "echo to stderr >&2; exit 3"),
            bash(8, "read line; echo \"stdin: $?\""),
        ],
        vec![say("ok")],
    ]);
    let s = Session::new(&srv.url, json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    let out = s.outputs();
    assert!(
        out[0].contains("timeout_s must be a number") && out[1].contains("must be between 1 and 86400 seconds, got 0")
    );
    assert!(out[2].contains("missing or invalid argument(s) command") && out[3] == "unknown tool view_image");
    assert!(out[4].starts_with("bash: arguments are not valid JSON ("));
    let saved = shell_path(&s.h.join("log").join("outputs").join("t001_c6.txt"));
    assert!(out[5].contains(&format!("\n…[10000 chars truncated; full output: {saved}]…\n")));
    assert!(out[6].starts_with("to stderr\n[exit 3, "), "{}", out[6]);
    assert!(out[7].starts_with("stdin: 1\n[exit 0, "), "{}", out[7]);
    assert_eq!((&s.meta()["tool_calls"], &s.meta()["bash_calls"]), (&json!(8), &json!(3)));

    let srv = FakeResponses::new([vec![bash(1, "true")], vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({}));
    std::fs::write(s.dir.path().join("file"), "x").unwrap();
    s.configure("workdir", json!(s.dir.path().join("file").join("sub").to_str())); // cannot be made
    assert_eq!(s.agent().run(), Ok(0));
    assert!(s.outputs()[0].starts_with("bash: the tool call failed ("));
    assert_eq!((&s.meta()["status"], s.journal("tool_error").len()), (&json!("done"), 1));
}

#[test]
fn hooks_see_commands_and_can_refuse_them() {
    let srv = FakeResponses::new([vec![bash(1, "echo one"), bash(2, "touch refused.txt")], vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({}));
    let ran = Arc::new(Mutex::new(Vec::new()));
    let after = ran.clone();
    let mut agent = s.agent();
    agent.pre_bash_hook = Some(Box::new(|line| line.starts_with("touch").then(|| "not here".to_string())));
    agent.post_bash_hook = Some(Box::new(move |line, code, _| after.lock().unwrap().push((line.to_string(), code))));
    assert_eq!(agent.run(), Ok(0));
    assert_eq!(s.outputs()[1], "bash: blocked by hook: not here");
    assert_eq!(*ran.lock().unwrap(), [("echo one".to_string(), 0)]);
    assert!(!s.work.join("refused.txt").exists());
}

#[test]
fn a_cancelled_turn_stops_its_command_and_leaves_a_valid_transcript() {
    let srv = FakeResponses::new([vec![bash(1, "echo started; sleep 30"), bash(2, "echo never")], vec![say("back")]]);
    let s = Session::new(&srv.url, json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    let control = agent.control.clone();
    let output = s.h.join("log").join("outputs").join("t001_c1.txt");
    let cancelled = std::thread::spawn(move || {
        while !std::fs::read_to_string(&output).unwrap_or_default().contains("\nstarted\n") {
            std::thread::sleep(Duration::from_millis(10));
        }
        let now = Instant::now();
        control.cancel();
        now
    });
    assert_eq!(agent.submit("go", &[], true), Err(RunError::Stopped(CallError::Cancelled)));
    assert!(cancelled.join().unwrap().elapsed() < Duration::from_secs(15));
    agent.interrupted().unwrap();
    assert!(s.outputs().iter().all(|o| o.contains("interrupted by the user")) && s.outputs().len() == 2);
    assert_eq!(agent.submit("go on", &[], true), Ok(("replied".into(), "back".into())));
    assert!(dumps(&srv.bodies()[1]).contains("the user interrupted your previous turn"));
}

// ---- endings and failures ------------------------------------------------------------------------------------------ //
#[test]
fn a_call_left_without_a_result_is_repaired_on_resume() {
    let srv = FakeResponses::new([vec![say("ok")]]);
    let s = Session::new(&srv.url, json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    agent.items = vec![user_message(vec![text_part("task")]), bash(1, "sleep 30")];
    agent.save_transcript(false).unwrap(); // what a crash leaves
    agent.save_meta().unwrap();
    assert_eq!(s.agent().run(), Ok(0));
    let sent = &srv.bodies()[0]["input"];
    assert!(sent[2]["output"].as_str().unwrap().starts_with("[harness] this tool call has no result"));
    assert!(notes(list(sent))[0].contains("1 tool call(s) had no result"));
}

#[test]
fn a_reply_cut_off_by_the_output_limit_does_not_end_the_run() {
    let srv = Server::start(|k, _, conn| {
        let (status, said, why) = match k {
            0 => ("incomplete", "half a", json!({"reason": "max_output_tokens"})),
            _ => ("completed", "whole answer", Value::Null),
        };
        conn.json(200, &json!({"status": status, "output": [say(said)], "incomplete_details": why, "usage": {}}));
    });
    let s = Session::new(&srv.url, json!({}));
    assert_eq!(s.agent().run(), Ok(0));
    assert_eq!((srv.requests().len(), &s.meta()["finish_summary"]), (2, &json!("whole answer")));
    let cut = "[harness] the model response was cut off: {\"reason\": \"max_output_tokens\"}";
    assert!(notes(&s.items())[0].starts_with(cut));
}

#[test]
fn a_setting_that_makes_no_sense_stops_the_run_and_is_recorded() {
    let s = Session::new("http://127.0.0.1:1", json!({"max_turns": {"invalid": "type"}}));
    assert_eq!(run_session(&s.h), 1);
    assert_eq!((&s.meta()["status"], &s.meta()["crashes"]), (&json!("error"), &json!(1)));
    let error = std::fs::read_to_string(s.h.join(".state").join("last_error.txt")).unwrap();
    assert!(error.contains("max_turns must be a number"), "{error}");
}

#[test]
fn a_session_in_use_is_left_alone() {
    let s = Session::new("http://127.0.0.1:1", json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    let _lock = agent.lock().unwrap();
    assert!(matches!(s.agent().submit("x", &[], true), Err(RunError::Busy(_))));
    assert_eq!(run_session(&s.h), 2);
    assert!(!s.h.join(".state").join("meta.json").exists());
}

fn failing(status: u16, body: &'static str) -> impl Fn(usize, &common::server::Recorded, &mut Conn) + Send + Sync {
    move |_, _, conn| conn.respond(status, "application/json", body.as_bytes(), &[])
}

#[test]
fn a_rejected_call_is_told_in_words_with_the_services_own_message() {
    for (status, body, expected) in [
        (
            401,
            r#"{"error": {"message": "Incorrect API key provided: sk-te****1234.", "code": "invalid_api_key"}}"#,
            vec![
                "did not accept the API key (HTTP 401): Incorrect API key provided",
                "$OPENAI_API_KEY",
                "rusthand login",
            ],
        ),
        (
            402,
            r#"{"error": {"message": "Add credits at https://example.com/credits", "code": 402}}"#,
            vec!["no credit or quota left (HTTP 402): Add credits at https://example.com/credits"],
        ),
        (403, r#"[{"error": {"message": "Not supported."}}]"#, vec!["refused the request (HTTP 403): Not supported."]),
        (
            404,
            r#"{"error": {"message": "The model `x` does not exist.", "code": "model_not_found"}}"#,
            vec!["does not know the model", "/model"],
        ),
    ] {
        let srv = Server::start(failing(status, body));
        let s = Session::new(&srv.url, json!({}));
        assert_eq!(s.agent().run(), Ok(1));
        let summary = s.meta()["finish_summary"].as_str().unwrap().to_string();
        assert_eq!(srv.requests().len(), 1);
        assert!(summary.starts_with("127.0.0.1 ") && !summary.contains('{'), "{summary}");
        assert!(expected.iter().all(|words| summary.contains(words)), "{summary}");
        assert!(status != 402 || summary.ends_with("/credits")); // no full stop after a link
    }
}

#[test]
fn a_failing_service_is_reported_once_the_retry_budget_is_spent() {
    let page = "<html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>";
    let srv = Server::start(failing(502, page));
    let s = Session::new(&srv.url, json!({"retry_budget_s": 0.05}));
    let mut agent = s.agent();
    agent.sleeper = Box::new(|_, _| Ok(()));
    assert_eq!(agent.run(), Ok(1));
    let summary = s.meta()["finish_summary"].as_str().unwrap().to_string();
    assert_eq!(srv.requests().len(), 3);
    assert!(summary.starts_with("127.0.0.1 is failing (HTTP 502), still after retrying for"), "{summary}");
    assert!(summary.ends_with(": 502 Bad Gateway."));
    // The system never hands out port 1, so the server of a test that runs beside this one cannot be there.
    let closed = "127.0.0.1:1";
    let s = Session::new(&format!("http://{closed}/v1"), json!({}));
    assert_eq!(s.agent().run(), Ok(1));
    let summary = s.meta()["finish_summary"].as_str().unwrap().to_string();
    assert!(summary.starts_with("No answer from 127.0.0.1") && summary.contains(&format!("listening at {closed}")));
}

#[test]
fn an_empty_reply_is_asked_for_again_and_three_are_a_failure() {
    let entries = || {
        [
            Chat::Stream(json!({"tool_calls": [["bash", {"command": "echo checked"}]]})),
            Chat::Stream(json!({})),
            Chat::Stream(json!({"content": " \n\t"})),
            Chat::Stream(json!({"reasoning": "Still thinking."})),
        ]
    };
    let config = json!({"provider": "openai-chat", "model": "m"});
    let srv = FakeChat::new(entries().into_iter().take(3).chain([Chat::Stream(json!({"content": "Finished."}))]));
    let s = Session::new(&srv.url, config.clone());
    assert_eq!(s.agent().run(), Ok(0));
    let sent: Vec<Value> = srv.bodies().iter().map(|b| b["messages"].clone()).collect();
    assert!(sent.len() == 4 && sent[1] == sent[2] && sent[2] == sent[3]);
    let m = s.meta();
    assert_eq!((&m["finish_summary"], &m["model_calls"]), (&json!("Finished."), &json!(4)));
    assert_eq!(s.journal("assistant").len(), 1);

    let srv = FakeChat::new(entries());
    let s = Session::new(&srv.url, config);
    assert_eq!(s.agent().run(), Ok(1));
    assert!(s.meta()["finish_summary"].as_str().unwrap().contains("3 consecutive responses"));
    assert_eq!(srv.requests().len(), 4);
}

#[test]
fn a_refusal_stops_the_run_and_nothing_from_it_is_kept_or_run() {
    let cyber = json!({"type": "refusal", "category": "cyber"});
    let srv = Server::start(move |_, request, conn| {
        let blocks = [text("partial"), tool_use("bash", 1, json!({"command": "touch ran"}))];
        conn.sse(&message_events(&blocks, "refusal", &cyber, &request.json()["model"]));
    });
    let config = json!({"provider": "anthropic", "model": "claude-opus-5-5", "auth": "auto", "api_key_env": "K_NONE"});
    let s = Session::new(&srv.url, config);
    let mut agent = s.agent();
    agent.store.set_api_key("K_NONE", Some("k")).unwrap();
    assert_eq!(agent.run(), Ok(0));
    let m = s.meta();
    assert_eq!(m["status"], "stopped_refusal");
    assert!(m["finish_summary"].as_str().unwrap().contains("declined this turn (cyber)"));
    assert!(srv.requests().len() == 1 && s.items().len() == 1 && !s.work.join("ran").exists());
}

#[test]
fn claude_keeps_its_thinking_and_gets_notes_and_cache_points() {
    let srv = FakeAnthropic::new([
        vec![thinking("Check the file first.", "sig-abc"), tool_use("bash", 1, json!({"command": "echo hi"}))],
        vec![text("printed hi")],
    ]);
    let config = json!({"provider": "anthropic", "model": "claude-opus-5-5", "auth": "auto", "api_key_env": "K_NONE",
        "pricing_per_token": null});
    let s = Session::new(&srv.url, config);
    let mut agent = s.agent();
    agent.store.set_api_key("K_NONE", Some("sk-ant-test")).unwrap();
    assert_eq!(agent.run(), Ok(0));
    let requests = srv.bodies();
    assert!(requests[0]["system"].as_str().unwrap().contains("add it as an image block to "));
    let second = &requests[1]["messages"];
    assert_eq!(second[1]["content"][0], thinking("Check the file first.", "sig-abc"));
    assert!(second[2]["content"][0]["content"].as_str().unwrap().starts_with("hi\n[exit 0"));
    assert!(second[3]["role"] == "system" && second[3]["content"].as_str().unwrap().starts_with("[harness] turn 1"));
    assert_eq!(second[0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(!dumps(&s.items().into()).contains("cache_control"));
    let cost = 2.0 * (100.0 * 4.0 + 850.0 * 0.2 + 50.0 * 5.0 + 40.0 * 20.0) / 1e6;
    assert!((s.meta()["cost_usd"].as_f64().unwrap() - cost).abs() < 1e-9);
}

#[test]
fn a_session_moves_from_one_api_to_another() {
    let gpt = FakeResponses::new([vec![bash(1, "echo hi")], vec![say("from gpt")]]);
    let claude = FakeAnthropic::new([vec![text("from claude")]]);
    let s = Session::new(&gpt.url, json!({}));
    let mut agent = s.agent();
    agent.start().unwrap();
    agent.submit("hello", &[], true).unwrap();
    agent.store.set_api_key("K_NONE", Some("k")).unwrap();
    let settings = json!({"api_base": claude.url, "auth": "auto", "api_key_env": "K_NONE"});
    agent.switch_api("claude-opus-5-5", "anthropic", &settings).unwrap();
    assert_eq!(agent.submit("and you?", &[], true), Ok(("replied".into(), "from claude".into())));
    let sent = dumps(&claude.bodies()[0]["messages"]);
    assert!(sent.contains("tool_result") && sent.contains("from gpt") && !sent.contains("encrypted_content"));
    assert!(sent.contains("was converted to the Anthropic Messages API format"));
    assert!(agent.switch_api("x", "unknown", &json!({})).unwrap_err().contains("cannot move"));
}

#[test]
fn progress_reminders_follow_silence_when_switched_on() {
    let quiet = (1..7).map(|k| vec![bash(k, "true")]).chain([vec![say("done")]]);
    let srv = FakeResponses::new(quiet);
    let s = Session::new(&srv.url, json!({"progress_updates": true}));
    assert_eq!(s.agent().run(), Ok(0));
    let bodies = srv.bodies();
    assert!(bodies[0]["instructions"].as_str().unwrap().contains("## Progress updates"));
    let reminded = |b: &Value| dumps(b).contains("hasn't heard from you in a while");
    assert_eq!(bodies.iter().map(reminded).collect::<Vec<_>>(), [false, false, false, false, false, true, true]);
    assert_eq!(s.journal("progress_reminder").len(), 1);
}
