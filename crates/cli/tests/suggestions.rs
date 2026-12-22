//! The prediction of the next message, against scripted services on this machine.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::{FakeAnthropic, FakeChat, FakeResponses, Output};
use common::{call, say, text, tool_use};
use rusthand_app::suggestions::{clean, context, Suggestions};
use rusthand_runtime::util::write_json;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Published = Arc<Mutex<Vec<Value>>>;

fn manager(dir: &Path) -> (Suggestions, Published) {
    let published = Published::default();
    let into = published.clone();
    (Suggestions::new(&dir.join("suggestion.json"), move |v| into.lock().unwrap().push(v.clone())), published)
}

fn until(what: &str, holds: impl Fn() -> bool) {
    let start = Instant::now();
    while !holds() {
        assert!(start.elapsed() < Duration::from_secs(10), "waited for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn conversation() -> Vec<Value> {
    vec![
        json!({"type": "user", "text": "Fix this failure", "pictures": ["private image"]}),
        json!({"type": "tool", "output": "private tool output"}),
        json!({"type": "thought", "text": "private reasoning"}),
        json!({"type": "assistant", "text": "Fixed it. I can add a regression test if you like."}),
    ]
}

/// The bodies a service got after one request for a suggestion, and what came of it.
fn suggested(provider: &str, model: &str, url: &str, bodies: impl Fn() -> Vec<Value>, want: Value) {
    let dir = tempfile::tempdir().unwrap();
    let (m, published) = manager(dir.path());
    let cfg = json!({"provider": provider, "api_base": url, "model": model, "progress_updates": true,
        // a "key" for the providers that insist on one: a variable cargo sets for every test
        "auth": "api_key", "api_key_env": "CARGO_PKG_NAME", "request_extra": {"tools": [{"name": "unwanted"}], "model": "wrong"}});
    assert_eq!(m.request("turn-1", &cfg, &conversation()).unwrap()["status"], "pending");
    until("the suggestion", || !published.lock().unwrap().is_empty());
    assert_eq!((m.saved(), published.lock().unwrap().clone()), (want.clone(), vec![want.clone()]));
    // the same turn, and even a restart, use the attempt again
    assert_eq!(m.request("turn-1", &cfg, &[]).unwrap(), want);
    assert_eq!(manager(dir.path()).0.request("turn-1", &cfg, &[]).unwrap(), want);
    let sent = bodies();
    assert_eq!((sent.len(), &sent[0]["model"]), (1, &json!(model)));
    assert!(sent[0]["tools"].as_array().is_none_or(Vec::is_empty), "{}", sent[0]["tools"]);
    let wire = sent[0].to_string();
    assert!(wire.contains("Fix this failure") && wire.contains("Fixed it."));
    assert!(!wire.contains("private") && !wire.contains("## Progress updates"));
}

#[test]
fn one_request_without_tools_uses_only_what_was_said() {
    let question = "Can you add a regression test?";
    let ready = json!({"turn": "turn-1", "status": "ready", "text": question});
    let empty = json!({"turn": "turn-1", "status": "empty", "text": ""});
    let command = json!({"command": "touch must-not-exist"});
    for (reply, want) in [(say(question), &ready), (call("bash", 1, command.clone()), &empty)] {
        let srv = FakeResponses::new([vec![reply]]);
        suggested("openai-responses", "fake", &srv.url, || srv.bodies(), want.clone());
    }
    for (reply, want) in
        [(json!({ "content": question }), &ready), (json!({"tool_calls": [["bash", command.clone()]]}), &empty)]
    {
        let srv = FakeChat::new([reply]);
        suggested("openai-chat", "fake", &srv.url, || srv.bodies(), want.clone());
    }
    for (reply, want) in [(text(question), &ready), (tool_use("bash", 1, command), &empty)] {
        let srv = FakeAnthropic::new([vec![reply]]);
        suggested("anthropic", "claude-opus-5-5", &srv.url, || srv.bodies(), want.clone());
    }
}

#[test]
fn only_a_bounded_recent_part_is_sent() {
    let mut entries = vec![json!({"type": "user", "text": "old message"})];
    for i in 0..20 {
        let kind = if i % 2 == 1 { "assistant" } else { "user" };
        entries.push(json!({"type": kind, "text": format!("{i}{}", "é".repeat(10_000))}));
    }
    entries.push(json!({"type": "tool", "text": "private output"}));
    let packed = context(&entries);
    let kept: Vec<Value> = serde_json::from_str(&packed).unwrap();
    assert!(packed.chars().count() <= 10_000 && (1..=8).contains(&kept.len()));
    assert!(!packed.contains("old message") && !packed.contains("private"));
    assert_eq!(context(&[]), "[]");
}

#[test]
fn what_is_no_message_is_not_offered() {
    for reply in ["", "  ", &"x".repeat(161), "one\ntwo", "```bad```", "# Heading", "- Option", "<b>"] {
        assert_eq!(clean(reply), "", "{reply}");
    }
    assert_eq!(clean(" “Add a test” \n"), "Add a test");
}

#[test]
fn a_restart_or_a_cancel_before_the_request_does_not_ask() {
    let dir = tempfile::tempdir().unwrap();
    let pending = json!({"turn": "one", "status": "pending", "text": ""});
    write_json(&dir.path().join("suggestion.json"), &pending).unwrap();
    let (m, published) = manager(dir.path());
    let cancelled = |turn: &str| json!({"turn": turn, "status": "cancelled", "text": ""});
    assert_eq!(m.request("one", &json!({}), &[]).unwrap(), cancelled("one"));
    m.cancel(Some("two"));
    assert_eq!(m.request("two", &json!({}), &[]).unwrap(), cancelled("two"));
    assert!(published.lock().unwrap().is_empty());
}

#[test]
fn a_running_request_is_cut_by_a_cancel_and_by_its_time_limit() {
    let slow = common::server::Server::start(|_, _, _| std::thread::sleep(Duration::from_secs(5)));
    let cfg = json!({"api_base": slow.url, "auth": "none", "model": "fake"});
    let dir = tempfile::tempdir().unwrap();
    let (m, published) = manager(dir.path());
    m.request("one", &cfg, &[]).unwrap();
    until("the request", || !slow.requests().is_empty());
    m.cancel(Some("one"));
    assert_eq!(m.saved()["status"], "cancelled");
    let start = Instant::now();
    let path = dir.path().join("other.json");
    let quick = Suggestions::with_timeout(&path, |_| {}, Duration::from_millis(200));
    quick.request("two", &cfg, &[]).unwrap();
    until("the time limit", || quick.saved()["status"] != "pending");
    assert_eq!(quick.saved(), json!({"turn": "two", "status": "cancelled", "text": ""}));
    assert!(start.elapsed() < Duration::from_secs(4) && published.lock().unwrap().is_empty());
}

#[test]
fn a_failure_is_silent_and_is_not_tried_again() {
    let srv = FakeResponses::new([Output::Error(503, json!({"error": {"message": "secret detail"}}))]);
    let dir = tempfile::tempdir().unwrap();
    let (m, _) = manager(dir.path());
    let cfg = json!({"api_base": srv.url, "auth": "none", "model": "fake", "request_max_retries": 100,
        "stream_max_retries": 100, "unbounded_connection_retries": true});
    m.request("one", &cfg, &[]).unwrap();
    until("the failure", || m.saved()["status"] != "pending");
    let failed = json!({"turn": "one", "status": "failed", "text": ""});
    assert_eq!((m.request("one", &cfg, &[]).unwrap(), srv.bodies().len()), (failed, 1));
}
