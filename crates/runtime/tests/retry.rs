//! Recovery budgets and cancellation, using scripted sends rather than a model API. (Upstream: test_retry.py.)

mod common;

use common::scripted::{reply, Scripted};
use common::session::{shown, watch, Seen, Session};
use rusthand_runtime::agent::{Agent, RunError};
use rusthand_runtime::control::Control;
use rusthand_runtime::errors::{CallError, HttpStatusError, NetError, NetKind, StreamFailure};
use rusthand_runtime::providers::Host;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct Runner {
    session: Session,
    agent: Agent,
    script: Scripted,
    waits: Arc<Mutex<Vec<f64>>>,
    seen: Seen,
}

/// An agent whose waits are recorded, not waited for.
fn runner(config: Value) -> Runner {
    let session = Session::new("https://example.invalid/v1", config);
    let mut agent = session.agent();
    agent.start().unwrap();
    agent.retry_delay_s = 0.2;
    let (script, waits) = (Scripted::default(), Arc::new(Mutex::new(Vec::new())));
    agent.provider = Box::new(script.clone());
    let into = waits.clone();
    agent.sleeper = Box::new(move |control: &Control, seconds| {
        into.lock().unwrap().push(seconds);
        control.check()
    });
    let seen = watch(&mut agent);
    Runner { session, agent, script, waits, seen }
}

impl Runner {
    /// Submit a message; the scripted answer is the reply "ok".
    fn go(&mut self) -> Result<(String, String), RunError> {
        self.agent.submit("hi", &[], true)
    }

    /// The waits so far, each as the nearest of the delays that jitter moves by a tenth at most.
    fn waited(&self, want: &[f64]) {
        let waits = self.waits.lock().unwrap();
        let near = waits.iter().zip(want).all(|(got, want)| (got / want - 1.0).abs() <= 0.1001);
        assert!(waits.len() == want.len() && near, "{waits:?} for {want:?}");
    }

    fn retries(&self) -> Vec<(String, i64, Value)> {
        let row = |r: &Value| {
            (r["layer"].as_str().unwrap().to_string(), r["attempt"].as_i64().unwrap(), r["max_retries"].clone())
        };
        shown(&self.seen, "retry").iter().map(row).collect()
    }
}

fn http(status: u16, body: &str, retry_after: Option<f64>) -> CallError {
    CallError::Status(HttpStatusError { status, body: body.into(), retry_after })
}

fn offline() -> CallError {
    NetError::new(NetKind::Lost, "offline").into()
}

fn ok() -> Vec<Value> {
    vec![common::say("ok")]
}

const REPLIED: &str = "replied";

#[test]
fn http_retries_end_without_spending_the_stream_budget() {
    let mut r = runner(json!({}));
    r.script.fail(5, http(503, r#"{"error":{"message":"busy"}}"#, None));
    assert_eq!(r.go().unwrap().0, "error");
    r.waited(&[0.2, 0.4, 0.8, 1.6]);
    let rows: Vec<_> = (1..5).map(|n| ("request".to_string(), n, json!(4))).collect();
    assert_eq!((r.script.sent().len(), r.retries()), (5, rows));
    assert_eq!(r.agent.count("throttle_waits"), 4);
}

#[test]
fn an_interrupted_stream_has_five_reconnections_and_preserves_input() {
    let mut r = runner(json!({}));
    r.script.fail(6, CallError::Interrupted("cut".into()));
    let (status, summary) = r.go().unwrap();
    assert!(status == "error" && summary.contains("the connection was cut before the reply was finished"));
    r.waited(&[0.2, 0.4, 0.8, 1.6, 3.2]);
    let sent = r.script.sent();
    assert!(sent.len() == 6 && sent.iter().all(|s| s == &sent[0]));
    assert!(r.retries().iter().all(|(layer, _, max)| layer == "stream" && max == 5));
}

#[test]
fn terminal_errors_do_not_retry_even_with_server_advice() {
    for (code, status) in
        [("insufficient_quota", 429), ("quota_exceeded", 503), ("invalid_request_error", 400), ("invalid_api_key", 401)]
    {
        let mut r = runner(json!({}));
        r.script.fail(1, http(status, &json!({"error": {"code": code}}).to_string(), Some(10.0)));
        assert_eq!(r.go().unwrap().0, "error");
        r.waited(&[]);
    }
    let mut r = runner(json!({}));
    r.script.fail(1, NetError::new(NetKind::Certificate, "untrusted certificate").into());
    assert!(r.go().unwrap().1.contains("untrusted certificate"));
    r.waited(&[]);
}

#[test]
fn a_lost_network_is_waited_for_past_the_stream_limit() {
    for lost in [offline(), NetError::new(NetKind::Dns, "DNS").into()] {
        let mut r = runner(json!({"request_max_retries": 0, "stream_max_retries": 1}));
        r.script.fail(6, lost).answer(ok());
        assert_eq!(r.go().unwrap().0, REPLIED);
        r.waited(&[5.0, 10.0, 20.0, 40.0, 60.0, 60.0]);
        let told = shown(&r.seen, "retry");
        assert!(told.iter().all(|e| e["waiting_for_network"] == true && e["max_retries"].is_null()));
    }
}

#[test]
fn unbounded_recovery_can_be_disabled_and_timeouts_are_bounded() {
    let settings = json!({"request_max_retries": 0, "stream_max_retries": 1, "unbounded_connection_retries": false});
    let mut r = runner(settings);
    r.script.fail(2, offline());
    assert_eq!(r.go().unwrap().0, "error");
    r.waited(&[0.2]);
    let mut r = runner(json!({"request_max_retries": 0, "stream_max_retries": 1}));
    r.script.fail(2, NetError::new(NetKind::Timeout, "silent server").into());
    assert_eq!(r.go().unwrap().0, "error");
    r.waited(&[0.2]);
}

#[test]
fn a_cancel_ends_a_wait_and_wins_over_a_failure_at_the_same_time() {
    let mut r = runner(json!({"request_max_retries": 0}));
    r.script.fail(1, offline());
    r.agent.sleeper = Box::new(|control, seconds| {
        control.cancel();
        control.sleep(seconds)
    });
    assert_eq!(r.go(), Err(RunError::Stopped(CallError::Cancelled)));
    assert_eq!(r.script.sent().len(), 1);

    let mut r = runner(json!({}));
    let control = r.agent.control.clone();
    r.script.then(move |_, _| {
        control.cancel();
        Err(StreamFailure::new(Some("insufficient_quota".into()), r#"{"error":{"code":"insufficient_quota"}}"#).into())
    });
    assert_eq!(r.go(), Err(RunError::Stopped(CallError::Cancelled)));
    r.waited(&[]);
}

#[test]
fn local_io_errors_are_not_retried_as_network_failures() {
    let mut r = runner(json!({}));
    let local: CallError = NetError::new(NetKind::Local, "cannot write the call trace").into();
    r.script.fail(1, local.clone());
    assert_eq!(r.go(), Err(RunError::Stopped(local)));
    r.waited(&[]);
}

#[test]
fn server_advice_is_followed_and_a_wait_budget_ends_recovery() {
    let mut r = runner(json!({"request_max_retries": 0, "stream_max_retries": 2}));
    r.script.fail(3, http(429, r#"{"error":{"message":"busy"}}"#, Some(600.0)));
    assert_eq!(r.go().unwrap().0, "error");
    assert_eq!(*r.waits.lock().unwrap(), [600.0, 600.0]);
    let mut r = runner(json!({"request_max_retries": 0, "retry_budget_s": 6}));
    r.script.fail(2, offline());
    let (_, summary) = r.go().unwrap();
    assert!(*r.waits.lock().unwrap() == [5.0] && summary.contains("still after retrying for 5s"), "{summary}");
}

#[test]
fn websocket_exhaustion_switches_transport_once() {
    let mut r = runner(json!({"stream_max_retries": 1}));
    r.agent.link.steerable = true;
    for _ in 0..4 {
        r.script.then(|_, host| {
            host.transport(if host.steerable() { "websocket" } else { "http" });
            Err(CallError::Interrupted("dropped".into()))
        });
    }
    assert_eq!(r.go().unwrap().0, "error");
    assert!(r.agent.link.ws_off);
    assert_eq!((r.script.sent().len(), shown(&r.seen, "transport_fallback").len()), (4, 1));
    r.waited(&[0.2, 0.2]);
}

#[test]
fn a_failure_after_the_headers_uses_stream_retries() {
    let mut r = runner(json!({"stream_max_retries": 1}));
    for _ in 0..2 {
        r.script.then(|_, host: &mut dyn Host| {
            host.response_started(true);
            Err(NetError::new(NetKind::Lost, "stream reset").into())
        });
    }
    assert_eq!(r.go().unwrap().0, "error");
    r.waited(&[0.2]);
    assert_eq!(r.retries()[0].0, "stream");
}

#[test]
fn failed_reasoning_does_not_return_after_reloading_history() {
    let mut r = runner(json!({}));
    let think = |host: &mut dyn Host, text: &str| {
        host.on_stream("response.reasoning_summary_text.delta", &json!({ "delta": text })).unwrap();
        host.on_stream("response.reasoning_summary_part.done", &json!({})).unwrap();
    };
    r.script.then(move |_, host| {
        think(host, "failed thought");
        Err(CallError::Interrupted("cut".into()))
    });
    r.script.then(move |_, host| {
        think(host, "accepted thought");
        Ok(reply(ok()))
    });
    assert_eq!(r.go().unwrap().0, REPLIED);
    let texts: Vec<Value> = r.session.journal("reasoning").iter().map(|rec| rec["text"].clone()).collect();
    assert_eq!(texts, ["accepted thought"]);
}

#[test]
fn image_validation_in_a_successful_stream_is_not_blindly_retried() {
    let failure = |message: &str| {
        let body = json!({"error": {"message": message}}).to_string();
        CallError::Stream(StreamFailure::new(Some("unknown_error".into()), body))
    };
    for message in [
        "input_image image_url normalization error: must be a base64 data URL",
        "The image data you provided does not represent a valid image.",
        "invalid_image_url",
    ] {
        let mut r = runner(json!({}));
        r.script.fail(1, failure(message));
        assert_eq!(r.go().unwrap().0, "error");
        r.waited(&[]);
    }
    let mut r = runner(json!({}));
    r.script.fail(1, failure("image service temporarily unavailable")).answer(ok());
    assert_eq!(r.go().unwrap().0, REPLIED);
    r.waited(&[0.2]);
}

#[test]
fn an_unreadable_answer_is_asked_for_again_once() {
    let mut r = runner(json!({}));
    r.script.fail(2, CallError::Unreadable("expected value".into()));
    assert!(r.go().unwrap().1.contains("could not be parsed (expected value)"));
    r.waited(&[0.2]);
}

#[test]
fn a_refused_sign_in_is_refreshed_once() {
    let fake = common::auth::FakeAuth::new();
    let mut r = runner(json!({"auth": "chatgpt"}));
    let home = r.session.dir.path().join("home");
    common::auth::signed_in_store(&home, 3600.0);
    r.agent.store.auth_base = fake.server.url.clone();
    for _ in 0..2 {
        r.script.then(|call, _| Err(http(401, call.token.unwrap(), None)));
    }
    let (status, summary) = r.go().unwrap();
    assert!(status == "error" && summary.contains("did not accept the ChatGPT sign-in (HTTP 401)"), "{summary}");
    assert_eq!((r.script.sent().len(), fake.state().forms.len()), (2, 1));
    // signed out: the person is told how to sign in
    std::fs::remove_file(home.join("auth.json")).unwrap();
    assert!(r.go().unwrap().1.contains("run `rusthand login`"));
}
