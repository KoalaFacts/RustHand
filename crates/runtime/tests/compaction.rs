//! Opt-in summaries use only scripted APIs, and never rewrite the retained native suffix. (Upstream:
//! test_compaction.py.)

mod common;

use common::providers::{FakeAnthropic, FakeChat, FakeResponses};
use common::scripted::{reply, Scripted};
use common::server::Server;
use common::session::{shown, watch, Session};
use common::{call, say, text};
use rusthand_runtime::agent::Agent;
use rusthand_runtime::compaction::{text as said, PREFIX, SUFFIX, SYSTEM};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::providers::{convert::convert, Reply, ANTHROPIC, CHAT, RESPONSES};
use rusthand_runtime::pyjson::dumps;
use rusthand_runtime::util::{read_json, text_part, user_message, write_json};
use serde_json::{json, Value};
use std::ops::Deref;
use std::path::PathBuf;

fn user(t: &str) -> Value {
    user_message(vec![text_part(t)])
}

fn history() -> Vec<Value> {
    let long = |start: &str, c: &str, n: usize| start.to_string() + &c.repeat(n);
    vec![
        user(&long("old user request\n", "x", 12000)),
        say(&long("old progress\n", "y", 6000)),
        user(&long("recent request\n", "z", 1200)),
    ]
}

fn session(url: &str, provider: &str, compaction: Value, more: Value) -> (Session, Agent) {
    let mut settings = json!({"enabled": true, "threshold_tokens": 2000, "keep_recent_tokens": 200});
    settings.as_object_mut().unwrap().extend(compaction.as_object().unwrap().clone());
    let mut config = json!({"provider": provider, "compaction": settings, "auth": "auto", "api_key_env": "K_NONE"});
    config.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    let s = Session::new(url, config);
    let mut agent = s.agent();
    agent.store.set_api_key("K_NONE", Some("test-key")).unwrap();
    agent.start().unwrap();
    agent.items = convert(&history(), RESPONSES, provider).unwrap();
    agent.save_transcript(true).unwrap();
    agent.save_meta().unwrap();
    (s, agent)
}

/// An agent on a script, with a threshold that only an overflow reaches unless `threshold` says otherwise.
fn scripted(threshold: i64) -> (Session, Agent, Scripted) {
    let (s, mut agent) = session("http://127.0.0.1:1", RESPONSES, json!({"threshold_tokens": threshold}), json!({}));
    let script = Scripted::default();
    agent.provider = Box::new(script.clone());
    (s, agent, script)
}

fn archives(s: &Session) -> Vec<PathBuf> {
    let files = std::fs::read_dir(s.h.join("log").join("outputs")).unwrap().map(|f| f.unwrap().path());
    files.filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("compaction-")).collect()
}

fn check_summary_and_continuation(server: &Server, provider: &str) {
    let (s, mut agent) = session(&server.url, provider, json!({}), json!({"reasoning_effort": "low"}));
    let original = agent.items.clone();
    let seen = watch(&mut agent);
    assert_eq!(agent.run_turn(true), Ok(("replied".into(), "finished".into())));
    let requests = server.bodies();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]["tools"].as_array().unwrap().is_empty() && !requests[1]["tools"].as_array().unwrap().is_empty()
    );
    assert_eq!(requests[0]["model"], requests[1]["model"]);
    assert_eq!(agent.items[1], original[2]);
    assert_eq!(said(&agent.items[0]["content"]), format!("{PREFIX}checkpoint{SUFFIX}"));
    let archived = read_json(&archives(&s)[0]).unwrap().unwrap();
    assert!(archives(&s).len() == 1 && archived["items"] == json!(original));
    assert_eq!(agent.count("model_calls"), 2);
    let kinds: Vec<String> = seen.lock().unwrap().iter().map(|(k, _)| k.clone()).collect();
    let at = |kind: &str| kinds.iter().position(|k| k == kind).unwrap();
    assert!(at("compaction_start") < at("compaction") && at("compaction") < at("model_call"));
    let streamed = dumps(&shown(&seen, "stream").into());
    assert!(!streamed.contains("checkpoint") && streamed.contains("finished"));
    assert!(agent.context_tokens() >= agent.count("last_context_tokens"));
    assert_eq!(s.journal("model_call").iter().filter(|r| r["purpose"] == "compaction").count(), 1);
}

#[test]
fn summary_and_continuation_use_the_current_provider_and_preserve_the_tail() {
    let responses = FakeResponses::new([vec![say("checkpoint")], vec![say("finished")]]);
    check_summary_and_continuation(responses.deref(), RESPONSES);
    let chat = FakeChat::new([json!({"content": "checkpoint"}), json!({"content": "finished"})]);
    check_summary_and_continuation(chat.deref(), CHAT);
    let claude = FakeAnthropic::new([vec![text("checkpoint")], vec![text("finished")]]);
    check_summary_and_continuation(claude.deref(), ANTHROPIC);
}

#[test]
fn switched_off_nothing_changes() {
    let server = FakeResponses::new([vec![say("normal reply")]]);
    let (s, mut agent) = session(&server.url, RESPONSES, json!({"enabled": false}), json!({}));
    let before = agent.items.clone();
    assert_eq!(agent.run_turn(true), Ok(("replied".into(), "normal reply".into())));
    assert_eq!((server.requests().len(), &agent.items[..3]), (1, &before[..]));
    assert!(archives(&s).is_empty() && agent.meta.get("compaction_usage").is_none());
}

#[test]
fn a_task_cut_in_two_gets_a_summary_of_each_part_and_an_earlier_summary_is_updated() {
    let (_s, mut agent, script) = scripted(2000);
    script.answer(vec![say("updated history")]).answer(vec![say("task checkpoint")]);
    let result = |k: u32, c: &str, n: usize| json!({"type": "function_call_output", "call_id": format!("call_bash_{k}"), "output": c.repeat(n)});
    agent.items = vec![
        user(&format!("{PREFIX}previous checkpoint{SUFFIX}")),
        user("old request"),
        say("old answer"),
        user("current request"),
        call("bash", 1, json!({"command": "cat log"})),
        result(1, "a", 14000),
        call("bash", 2, json!({"command": "tail log"})),
        result(2, "b", 1200),
    ];
    agent.save_transcript(true).unwrap();
    assert_eq!(agent.compact_context(false), Ok(true));
    let sent = script.sent();
    assert!(sent.len() == 2 && sent[0].prompt == SYSTEM && sent[0].tools == 0);
    assert!(dumps(&json!(sent[0].items)).contains("previous checkpoint"));
    assert!(dumps(&json!(sent[1].items)).contains("current request"));
    let summary = said(&agent.items[0]["content"]);
    assert!(summary.contains("updated history\n\n## Current Task (Early Messages)\ntask checkpoint"));
}

#[test]
fn a_failed_summary_keeps_the_original_context_and_settings() {
    let usable = |output: Vec<Value>| move |r: &mut Reply| r.output = output.clone().into();
    type Change = Box<dyn Fn(&mut Reply) + Send>;
    let cases: Vec<(&str, Change)> = vec![
        ("empty", Box::new(usable(vec![say("")]))),
        ("tool", Box::new(usable(vec![call("bash", 9, json!({"command": "false"}))]))),
        ("large", Box::new(usable(vec![say(&"z".repeat(30000))]))),
        ("incomplete", Box::new(|r| r.status = "incomplete".into())),
        ("refusal", Box::new(|r| r.refusal = json!({"type": "refusal"}))),
    ];
    for (name, change) in cases {
        let (s, mut agent, script) = scripted(2000);
        script.then(move |_, _| {
            let mut r = reply(vec![say("checkpoint")]);
            change(&mut r);
            Ok(r)
        });
        let (original, cfg) = (agent.items.clone(), agent.cfg.clone());
        agent.meta["last_context_tokens"] = 5000.into();
        agent.request_ends = vec![1, 2];
        assert_eq!(agent.compact_context(false), Ok(false), "{name}");
        assert!(agent.items == original && s.items() == original && agent.cfg == cfg);
        assert_eq!((agent.count("last_context_tokens"), &agent.request_ends), (5000, &vec![1, 2]));
        assert!(!agent.link.compacting && archives(&s).is_empty());
        assert_eq!(s.journal("compaction_failed").len(), 1);
    }
    let (s, mut agent, script) = scripted(2000);
    script.fail(1, CallError::status(400, "summary request failed"));
    assert_eq!(agent.compact_context(false), Ok(false));
    assert!(s.journal("compaction_failed")[0]["error"].as_str().unwrap().contains("summary request failed"));
    let (s, mut agent, script) = scripted(2000);
    script.fail(1, CallError::Cancelled);
    assert_eq!(agent.compact_context(false), Err(CallError::Cancelled));
    assert!(s.items() == history() && !agent.link.compacting);
}

#[test]
fn the_reported_size_counts_until_the_context_or_the_model_changes() {
    let server = FakeResponses::new([vec![say("one")]]);
    let (s, mut agent) = session(&server.url, RESPONSES, json!({"threshold_tokens": 500000}), json!({}));
    agent.run_turn(true).unwrap();
    // 1,000 tokens reported, and what was added since
    let known = agent.context_tokens();
    assert!((1000..1100).contains(&known), "{known}");
    let mut resumed = s.agent();
    assert_eq!(resumed.start(), Ok(true));
    resumed.user = agent.user.clone();
    assert_eq!(resumed.context_tokens(), known);
    agent.cfg["model"] = "other".into();
    assert!(agent.context_tokens() > 4000);
    agent.cfg["model"] = "fake".into();
    assert_eq!(agent.context_tokens(), known);
    agent.items[0]["content"][0]["text"] = "edited".into();
    assert_ne!(agent.context_tokens(), known);
}

#[test]
fn an_edit_made_while_the_summary_is_written_wins() {
    let (s, mut agent, script) = scripted(2000);
    let changed = vec![user("edit while the summary request runs")];
    let (path, items) = (s.h.join("transcript.json"), changed.clone());
    script.then(move |_, _| {
        write_json(&path, &json!({ "items": items })).unwrap();
        Ok(reply(vec![say("checkpoint")]))
    });
    assert_eq!(agent.compact_context(false), Ok(false));
    assert!(agent.items == changed && s.items() == changed && archives(&s).is_empty());
}

#[test]
fn an_overflow_is_summarized_once_and_recovery_is_bounded() {
    let too_long = || CallError::status(400, "prompt is too long");
    let (_s, mut agent, script) = scripted(500_000);
    script.fail(1, too_long()).answer(vec![say("checkpoint")]).answer(vec![say("finished")]);
    assert_eq!(agent.run_turn(true), Ok(("replied".into(), "finished".into())));
    assert_eq!(script.sent().iter().map(|s| s.prompt == SYSTEM).collect::<Vec<_>>(), [false, true, false]);

    let (_s, mut agent, script) = scripted(500_000);
    script.fail(1, too_long()).answer(vec![say("checkpoint")]).fail(1, too_long());
    assert_eq!(agent.run_turn(true).unwrap().0, "context_full");
    assert!(said(&agent.items[0]["content"]).starts_with(PREFIX));

    let (s, mut agent, script) = scripted(500_000);
    agent.cfg["compaction"]["enabled"] = false.into();
    script.fail(1, too_long());
    assert_eq!(agent.run_turn(true).unwrap().0, "context_full");
    assert!(archives(&s).is_empty());
}

#[test]
fn a_message_sent_meanwhile_waits_and_the_cost_can_end_the_turn() {
    let (_s, mut agent, script) = scripted(2000);
    let control = agent.control.clone();
    script.then(move |call, host| {
        assert!(call.cfg["mid_turn_steering"] == "off" && call.tools.is_empty() && !host.steerable());
        control.queue_message("a follow-up while summarizing", vec![]);
        Ok(reply(vec![say("checkpoint")]))
    });
    agent.link.steerable = true;
    assert_eq!(agent.compact_context(false), Ok(true));
    assert_eq!(agent.control.take_pending(None), [("a follow-up while summarizing".into(), vec![])]);

    let (_s, mut agent, script) = scripted(2000);
    agent.cfg["max_cost_usd"] = 0.00001.into();
    script.answer(vec![say("checkpoint")]);
    assert_eq!(agent.run_turn(true).unwrap().0, "stopped_max_cost");
    assert_eq!((script.sent().len(), agent.count("model_calls")), (1, 1));
}
