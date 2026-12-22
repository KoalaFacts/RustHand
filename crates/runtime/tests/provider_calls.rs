//! Whole model calls over real connections to the scripted services: what goes out, what comes back, and how a call
//! ends early.

mod common;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use common::host::FakeHost;
use common::providers::{stream_events, Chat as Turn, FakeAnthropic, FakeChat, FakeResponses, Message, Output};
use common::server::Server;
use common::ws::{FakeResponsesWS, Reply as WsReply};
use common::{call, say, text, thinking, tool_use};
use rusthand_runtime::errors::CallError;
use rusthand_runtime::providers::{self, Call, Reply, ANTHROPIC, CHAT, RESPONSES};
use rusthand_runtime::util::{text_part, uuid_text};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SESSION: &str = "0123456789ab4def8123456789abcdef";

/// One call with a key, and a user message as the transcript.
fn send(provider: &str, cfg: Value, host: &mut FakeHost) -> Result<Reply, CallError> {
    let api = providers::get(Some(provider)).unwrap();
    let items = [api.user(&[text_part("hi")])];
    send_items(provider, cfg, &items, host)
}

fn send_items(provider: &str, cfg: Value, items: &[Value], host: &mut FakeHost) -> Result<Reply, CallError> {
    let call = Call {
        cfg: &cfg,
        prompt: "p",
        items,
        tools: &[],
        session_id: SESSION,
        request_ends: &[1],
        token: Some("key"),
        credential: "api_key",
    };
    providers::get(Some(provider)).unwrap().send(&call, host)
}

fn kinds(host: &FakeHost) -> Vec<&str> {
    host.events.iter().map(|(k, _)| k.as_str()).collect()
}

fn status_error(result: Result<Reply, CallError>) -> (u16, String, Option<f64>) {
    match result {
        Err(CallError::Status(e)) => (e.status, e.body, e.retry_after),
        other => panic!("{other:?}"),
    }
}

// ---- Responses ---------------------------------------------------------------------------------------------------- //
#[test]
fn responses_stream_or_answer_whole_and_share_one_cache() {
    let srv = FakeResponses::new([vec![say("hello")], vec![say("plain")]]);
    let mut host = FakeHost::default();
    let base = srv.url.clone() + "/v1/";
    let reply = send(RESPONSES, json!({"api_base": base, "model": "fake"}), &mut host).unwrap();
    assert_eq!((&reply.output[1], &reply.status), (&say("hello"), &json!("completed")));
    assert_eq!(reply.usage["input_tokens_details"]["cached_tokens"], 900);
    assert!(kinds(&host).contains(&"response.output_text.delta"));
    let sent = &srv.requests()[0];
    assert_eq!(sent.path, "/v1/responses");
    assert_eq!(sent.header("authorization"), Some("Bearer key"));
    assert_eq!(sent.header("session_id"), uuid_text(SESSION).as_deref());
    assert!(sent.header("user-agent").unwrap().starts_with("rusthand/"));
    assert_eq!((&sent.json(), "input"), (&host.sent[0].0, host.sent[0].1.as_str())); // the trace gets what is sent

    let cfg = json!({"api_base": base, "model": "fake", "stream": false, "prompt_cache_key": false});
    let reply = send(RESPONSES, cfg, &mut host).unwrap();
    assert_eq!(reply.output[1], say("plain"));
    assert_eq!(srv.requests()[1].header("session_id"), None);
    assert_eq!(host.transports, ["http", "http"]);
}

#[test]
fn a_stream_without_content_type_is_read_as_a_stream() {
    let srv = Server::start(|_, _, conn| {
        let resp = json!({"id": "r", "status": "completed", "output": [say("no header")], "usage": {}});
        conn.head(200, &[]);
        stream_events(&resp).iter().for_each(|e| conn.event(None, &e.to_string()));
    });
    let reply = send(RESPONSES, json!({"api_base": srv.url, "model": "m"}), &mut FakeHost::default()).unwrap();
    assert_eq!(reply.output[0], say("no header"));
}

#[test]
fn errors_keep_their_body_and_the_servers_advice() {
    let srv = Server::start(|k, _, conn| match k {
        0 => conn.respond(429, "application/json", b"{\"error\": 1}", &[("Retry-After", "7")]),
        1 => {
            conn.head(200, &[("Content-Type", "text/event-stream"), ("Retry-After", "3")]);
            conn.event(None, r#"{"type": "error", "code": "busy"}"#);
        }
        2 => conn.json(200, &json!({"status": "in_progress"})),
        3 => conn.respond(200, "application/json", b"{\"status\": ", &[]),
        _ => conn.sse(&[json!({"type": "response.created"})]),
    });
    let call = || send(RESPONSES, json!({"api_base": srv.url, "model": "m"}), &mut FakeHost::default());
    assert_eq!(status_error(call()), (429, "{\"error\": 1}".into(), Some(7.0)));
    let Err(CallError::Stream(f)) = call() else { panic!() };
    assert_eq!((f.code.as_deref(), f.retry_after), (Some("busy"), Some(3.0)));
    assert!(matches!(call(), Err(CallError::Interrupted(_))));
    assert!(matches!(call(), Err(CallError::Unreadable(_))));
    assert!(matches!(call(), Err(CallError::Interrupted(_))));
}

fn ws_cfg(fake: &FakeResponsesWS) -> Value {
    json!({"api_base": fake.server.url, "model": "m", "mid_turn_steering": true})
}

#[test]
fn a_message_sent_while_the_model_writes_steers_the_running_response() {
    let held = WsReply { output: vec![say("Half a poem.")], hold: true, then: Some(vec![say("Steered.")]) };
    let fake = FakeResponsesWS::new(vec![held], None);
    let mut host = FakeHost { steerable: true, ..FakeHost::default() };
    let live = host.live.clone();
    fake.when_holding(move || assert!(live.steer("stop, say steered")));
    let reply = send(RESPONSES, ws_cfg(&fake), &mut host).unwrap();
    let steered = json!({"type": "message", "role": "user", "content": [text_part("stop, say steered")]});
    assert_eq!(reply.output, json!([say("Half a poem."), steered, say("Steered.")]));
    assert_eq!(reply.steered, ["stop, say steered"]);
    assert_eq!((&reply.usage["input_tokens"], &host.accounted[0].usage["input_tokens"]), (&json!(120), &json!(100)));
    let seen = fake.seen();
    assert_eq!((seen.creates.len(), &seen.steers[0]["previous_response_id"]), (1, &json!("resp1")));
    assert!(seen.creates[0].get("stream").is_none() && seen.creates[0]["type"] == "response.create");
    assert_eq!(host.transports, ["websocket"]);
    assert!(!host.live.steer("too late"));
}

#[test]
fn a_message_steered_at_a_tool_call_is_left_for_the_next_call() {
    let held = WsReply { output: vec![call("bash", 1, json!({"command": "ls"}))], hold: true, then: None };
    let fake = FakeResponsesWS::new(vec![held], None);
    let mut host = FakeHost { steerable: true, ..FakeHost::default() };
    let live = host.live.clone();
    fake.when_holding(move || assert!(live.steer("also note this")));
    let reply = send(RESPONSES, ws_cfg(&fake), &mut host).unwrap();
    assert_eq!((reply.steered.len(), reply.output.as_array().unwrap().len()), (0, 1));
}

#[test]
fn a_service_without_websocket_mode_is_used_over_http() {
    let fake = FakeResponsesWS::new(vec![vec![say("Over HTTP.")].into()], Some(404));
    let mut host = FakeHost { steerable: true, ..FakeHost::default() };
    let reply = send(RESPONSES, ws_cfg(&fake), &mut host).unwrap();
    assert_eq!(reply.output[0], say("Over HTTP."));
    assert_eq!((host.fallbacks.len(), fake.seen().http.len()), (1, 1));
    assert_eq!(host.fallbacks[0], "WebSocket mode refused (HTTP 404).");
    let busy = FakeResponsesWS::new(vec![], Some(503));
    let mut host = FakeHost { steerable: true, ..FakeHost::default() };
    assert_eq!(status_error(send(RESPONSES, ws_cfg(&busy), &mut host)).0, 503); // retried, not a reason for HTTP
}

// ---- Chat Completions --------------------------------------------------------------------------------------------- //
#[test]
fn chat_streams_tool_calls_and_takes_a_whole_answer() {
    let entry = json!({"content": "On it.", "tool_calls": [["bash", {"command": "echo hi"}, {"extra": 1}]]});
    let srv = FakeChat::new([Turn::Stream(entry), Turn::Json(json!({"content": "whole"}))]);
    let cfg = json!({"api_base": srv.url.clone() + "/v1", "model": "some/model"});
    let mut host = FakeHost::default();
    let reply = send(CHAT, cfg.clone(), &mut host).unwrap();
    let made = json!({"id": "call_0_0", "type": "function",
        "function": {"name": "bash", "arguments": "{\"command\": \"echo hi\"}"}, "extra": 1});
    assert_eq!(reply.output, json!({"role": "assistant", "content": "On it.", "tool_calls": [made]}));
    assert_eq!((srv.requests()[0].path.as_str(), &srv.bodies()[0]), ("/v1/chat/completions", &host.sent[0].0));
    let reply = send(CHAT, cfg, &mut host).unwrap();
    assert_eq!((&reply.output["content"], &reply.model), (&json!("whole"), &json!("some/model")));
}

#[test]
fn a_service_that_refuses_stream_options_is_asked_again_without() {
    let picky = |body: &Value| match body.get("stream_options") {
        Some(_) => Turn::Error(400, json!({"error": {"message": "Unknown parameter: stream_options"}})),
        None => Turn::Stream(json!({"content": "ok"})),
    };
    let srv = FakeChat::new([Turn::Make(Box::new(picky)), Turn::Make(Box::new(picky)), Turn::Make(Box::new(picky))]);
    let cfg = json!({"api_base": srv.url, "model": "m"});
    let mut host = FakeHost::default();
    assert_eq!(send(CHAT, cfg.clone(), &mut host).unwrap().output["content"], "ok");
    assert_eq!((srv.requests().len(), host.sent.len()), (2, 2)); // both are in the trace
    send(CHAT, cfg, &mut host).unwrap();
    assert_eq!(srv.requests().len(), 3); // remembered for the session
}

#[test]
fn chat_needs_an_address() {
    let (status, body, _) = status_error(send(CHAT, json!({"model": "m"}), &mut FakeHost::default()));
    assert!(status == 400 && body.contains("openai-chat needs api_base"));
}

// ---- Messages ----------------------------------------------------------------------------------------------------- //
/// The headers and the body are those Anthropic's own SDK sends for the same call.
#[test]
fn claude_gets_the_documented_request_and_its_blocks_come_back_verbatim() {
    let blocks = vec![thinking("t", "s"), text("a"), tool_use("bash", 1, json!({"command": "ls"}))];
    let srv = FakeAnthropic::new([blocks.clone()]);
    let mut host = FakeHost::default();
    let cfg = json!({"api_base": srv.url, "model": "claude-opus-5-5"});
    let items = [json!({"role": "user", "content": [text("one")]}), json!({"role": "user", "content": [text("two")]})];
    let reply = send_items(ANTHROPIC, cfg, &items, &mut host).unwrap();
    assert_eq!(reply.output, json!(blocks));
    assert_eq!((&reply.stop_reason, &reply.incomplete_details), (&json!("tool_use"), &Value::Null));
    assert_eq!(
        reply.usage,
        json!({"input_tokens": 1000, "input_tokens_details": {"cached_tokens": 850, "cache_write_tokens": 50},
            "output_tokens": 40, "output_tokens_details": {"reasoning_tokens": 0}})
    );
    assert_eq!(reply.request_len, Some(2));
    let wanted = [
        "response.reasoning_summary_part.added",
        "response.reasoning_summary_text.delta",
        "response.reasoning_summary_part.done",
        "response.output_text.delta",
        "response.output_item.done",
        "response.output_item.done",
        "response.completed",
    ];
    assert_eq!(kinds(&host), wanted);
    let sent = &srv.requests()[0];
    assert_eq!(sent.path, "/v1/messages?beta=true");
    assert_eq!((sent.header("x-api-key"), sent.header("anthropic-version")), (Some("key"), Some("2023-06-01")));
    assert_eq!((sent.header("authorization"), sent.header("anthropic-beta")), (None, None));
    let body = sent.json();
    assert_eq!((&body["stream"], &body["max_tokens"]), (&json!(true), &json!(128_000)));
    // a cache point where the last request ended: on the wire, and beside the request in the trace
    assert_eq!(body["messages"][0]["content"][0]["cache_control"], json!({"type": "ephemeral"}));
    assert!(body["messages"][1]["content"][0].get("cache_control").is_none());
    assert_eq!((&host.sent[0].0["messages"], &host.sent[0].2), (&json!(items), &vec![0]));
}

#[test]
fn claude_replies_that_end_in_other_ways() {
    let cyber = json!({"type": "refusal", "category": "cyber"});
    let srv = FakeAnthropic::new([
        Message::Stop(vec![text("no")], "refusal", cyber.clone()),
        Message::Stop(vec![tool_use("bash", 1, json!({"command": "ls"}))], "max_tokens", Value::Null),
        Message::Cut(vec![thinking("t", "s")]),
        Message::Error(529, json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}})),
    ]);
    let call = || send(ANTHROPIC, json!({"api_base": srv.url, "model": "claude-opus-5-5"}), &mut FakeHost::default());
    let refused = call().unwrap();
    assert_eq!(refused.refusal, cyber);
    assert_eq!(refused.incomplete_details, json!({"reason": "refusal", "stop_details": cyber}));
    let cut = call().unwrap();
    assert_eq!((&cut.status, cut.refusal), (&json!("incomplete"), Value::Null));
    assert!(matches!(call(), Err(CallError::Interrupted(why)) if why.contains("message_stop")));
    let (status, body, _) = status_error(call());
    assert!(status == 529 && body.contains("overloaded_error"));
}

#[test]
fn an_error_in_a_claude_stream_and_a_call_cut_off_in_its_input() {
    let srv = Server::start(|k, _, conn| {
        conn.head(200, &[("Content-Type", "text/event-stream")]);
        if k == 0 {
            return conn.event(Some("error"), r#"{"type": "error", "error": {"type": "overloaded_error"}}"#);
        }
        for e in [
            json!({"type": "message_start", "message": {"content": [], "usage": {"input_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "input_json_delta", "partial_json": "{\"timeout_s\": 5, \"command\": \"rm -"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "max_tokens"}, "usage": {"output_tokens": 9}}),
            json!({"type": "message_stop"}),
        ] {
            conn.event(e["type"].as_str(), &e.to_string());
        }
    });
    let call = || send(ANTHROPIC, json!({"api_base": srv.url, "model": "claude-opus-5-5"}), &mut FakeHost::default());
    let (status, body, _) = status_error(call());
    assert!(status == 200 && body.contains("overloaded_error"));
    let reply = call().unwrap();
    assert_eq!(reply.output[0]["input"], json!({"timeout_s": 5})); // the unfinished command is not kept
    assert_eq!(reply.usage["output_tokens"], 9);
}

#[test]
fn claude_on_vertex_gets_the_google_token_and_the_model_in_its_path() {
    let srv = FakeAnthropic::new([vec![text("vertex")]]);
    let root = "/v1/projects/my-project/locations/global";
    let cfg = json!({"api_base": srv.url.clone() + root, "model": "claude-opus-5-5", "auth": "google"});
    assert_eq!(send(ANTHROPIC, cfg, &mut FakeHost::default()).unwrap().output, json!([text("vertex")]));
    let sent = &srv.requests()[0];
    assert_eq!(sent.path, format!("{root}/publishers/anthropic/models/claude-opus-5-5:streamRawPredict"));
    assert_eq!((sent.header("authorization"), sent.header("x-api-key")), (Some("Bearer key"), None));
    let body = sent.json();
    assert_eq!((&body["anthropic_version"], body.get("model")), (&json!("vertex-2023-10-16"), None));
    let cfg = json!({"api_base": srv.url, "model": "m", "auth": "google"});
    assert!(status_error(send(ANTHROPIC, cfg, &mut FakeHost::default())).1.contains("not a Vertex AI address"));
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest of it";

/// The last block Claude would get for an image block, alone or inside a tool result.
fn image_on_the_wire(block: Value, workdir: &Path, nested: bool) -> Value {
    let srv = FakeAnthropic::new([vec![text("ok")]]);
    let cfg = json!({"api_base": srv.url, "model": "claude-opus-5-5", "workdir": workdir.to_str()});
    let content = match nested {
        true => json!([{"type": "tool_result", "tool_use_id": "t", "content": [text("Keep."), block]}]),
        false => json!([text("Keep."), block]),
    };
    let items = [json!({"role": "user", "content": content})];
    send_items(ANTHROPIC, cfg, &items, &mut FakeHost::default()).unwrap();
    let sent = srv.bodies()[0]["messages"][0]["content"].clone();
    if nested {
        sent[0]["content"][1].clone()
    } else {
        sent[1].clone()
    }
}

#[test]
fn local_images_are_read_on_the_wire_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("wrong-extension.txt");
    std::fs::write(&file, PNG).unwrap();
    std::fs::write(dir.path().join("page.png"), "<html>").unwrap();
    std::fs::write(dir.path().join("empty.png"), "").unwrap();
    let mark = json!({"type": "ephemeral"});
    let want = json!({"type": "image", "cache_control": mark,
        "source": {"type": "base64", "media_type": "image/png", "data": STANDARD.encode(PNG)}});
    for path in ["wrong-extension.txt", file.to_str().unwrap()] {
        for (nested, source) in [(false, json!(null)), (true, json!({"type": "base64", "data": ""}))] {
            let block = json!({"type": "image", "source": source, "path": path, "cache_control": mark});
            assert_eq!(image_on_the_wire(block, dir.path(), nested), want);
        }
    }
    for (path, why) in [
        (json!("missing.png"), "does not exist"),
        (json!(dir.path().to_str()), "not a regular file"),
        (json!("page.png"), "not a supported"),
        (json!("empty.png"), "not a supported"),
        (json!([]), "no local image path"),
        (json!("\0"), "NUL"),
    ] {
        let got = image_on_the_wire(json!({"type": "image", "path": path, "cache_control": mark}), dir.path(), true);
        let said = got["text"].as_str().unwrap();
        assert!(said.starts_with("[harness] image not sent: ") && said.contains(why), "{said}");
        assert_eq!(got["cache_control"], mark);
    }
    let native = json!({"type": "image", "source": {"type": "url", "url": "https://example.invalid/a.png"}});
    assert_eq!(image_on_the_wire(native.clone(), dir.path(), true), native);
}

// ---- cancelling --------------------------------------------------------------------------------------------------- //
#[test]
fn a_cancel_cuts_every_provider_before_and_after_the_answer_starts() {
    let srv = Arc::new(Server::start(|_, request, conn| {
        if request.path.starts_with("/late") {
            conn.head(200, &[("Content-Type", "text/event-stream")]);
            conn.write(b": still here\n\n");
        }
        std::thread::sleep(Duration::from_secs(8)); // no answer, or no end; no upgrade either
    }));
    for provider in [RESPONSES, CHAT, ANTHROPIC] {
        for (path, steerable) in [("/silent", false), ("/late", false), ("/silent", true)] {
            let mut host = FakeHost { steerable, ..FakeHost::default() };
            let live = host.live.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                live.cancel();
            });
            let start = Instant::now();
            let cfg = json!({"api_base": srv.url.clone() + path, "model": "claude-opus-5-5",
                "mid_turn_steering": steerable});
            assert!(send(provider, cfg, &mut host).is_err());
            assert!(start.elapsed() < Duration::from_secs(4), "{provider} {path}");
        }
    }
}

#[test]
fn unknown_providers_are_named_and_errors_scripted() {
    assert!(providers::get(Some("nope")).err().unwrap().contains("choose one of openai-responses, openai-chat"));
    assert_eq!(providers::get(None).unwrap().name(), RESPONSES);
    let srv = FakeResponses::new([Output::Error(401, json!({"error": {"code": "invalid_api_key"}}))]);
    let cfg = json!({"api_base": srv.url, "model": "m"});
    assert_eq!(status_error(send(RESPONSES, cfg, &mut FakeHost::default())).0, 401);
}
