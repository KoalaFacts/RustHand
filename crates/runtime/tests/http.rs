//! The HTTP client, and the scripted services the other tests rely on.

mod common;

use common::auth::FakeAuth;
use common::providers::{Chat, FakeAnthropic, FakeChat, FakeResponses, Message, Output};
use common::server::Server;
use common::{call, say, text, tool_use};
use rusthand_runtime::errors::{NetError, NetKind};
use rusthand_runtime::http::{self, Request};
use rusthand_runtime::net::Abort;
use rusthand_runtime::sse::{iter_sse, read_stream};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(20);

fn post(url: &str, body: &Value) -> Result<http::Response, NetError> {
    let raw = body.to_string();
    let headers = vec![("Content-Type".into(), "application/json".into())];
    http::send(Request { url, headers, body: Some(raw.as_bytes()), timeout: LIMIT, abort: None })
}

#[test]
fn every_status_is_an_answer() {
    let server = Server::start(|k, request, conn| match k {
        0 => conn.respond(503, "text/html", b"<title>busy</title>", &[("Retry-After", "3")]),
        1 => conn.head(302, &[("Location", "/elsewhere"), ("Content-Length", "0")]),
        _ => conn.json(200, &json!({"path": request.path, "agent": request.header("user-agent")})),
    });
    let busy = post(&(server.url.clone() + "/a"), &json!({"x": 1})).unwrap();
    assert_eq!((busy.status, busy.ok(), busy.headers.get("Retry-After")), (503, false, Some("3")));
    assert_eq!(busy.text().unwrap(), "<title>busy</title>");
    assert_eq!(server.requests()[0].json(), json!({"x": 1}));
    assert_eq!(post(&server.url, &json!({})).unwrap().status, 302); // not turned into a GET
    let got = http::get(&(server.url.clone() + "/b?c=1"), vec![], LIMIT).unwrap().bytes().unwrap();
    let agent = format!("rusthand/{}", env!("CARGO_PKG_VERSION"));
    assert_eq!(http::json(&got).unwrap(), json!({"path": "/b?c=1", "agent": agent}));
}

#[test]
fn trouble_on_the_way_is_sorted() {
    let kind = |r: Result<Vec<u8>, NetError>| r.unwrap_err().kind;
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let url = format!("http://{closed}/");
    let refused = post(&url, &json!({})).err().unwrap();
    assert!(refused.refused_here(&url), "{refused:?}");

    let short = Server::start(|_, _, conn| {
        conn.head(200, &[("Content-Length", "100")]);
        conn.write(b"cut");
    });
    let error = post(&short.url, &json!({})).unwrap().bytes().unwrap_err();
    assert!(error.network_error(), "{error:?}");

    let hung_up = Server::start(|_, _, _| {});
    let error = post(&hung_up.url, &json!({})).and_then(http::Response::bytes).unwrap_err();
    assert!(error.network_error(), "{error:?}");

    let silent = Server::start(|_, _, conn| {
        conn.head(200, &[]);
        std::thread::sleep(Duration::from_secs(3));
    });
    let request = |abort| Request {
        url: &silent.url,
        headers: vec![],
        body: Some(b"{}"),
        timeout: Duration::from_millis(100),
        abort,
    };
    assert_eq!(kind(http::send(request(None)).and_then(http::Response::bytes)), NetKind::Timeout);
    let missing = http::get("http://no-such-host.invalid/", vec![], LIMIT).err();
    // behind a proxy the answer is the proxy's; directly it is a name that cannot be found
    assert!(missing.is_none_or(|e| e.network_error()));
}

#[test]
fn an_abort_cuts_a_call_before_and_after_the_answer_starts() {
    let server = Server::start(|k, _, conn| {
        if k == 1 {
            conn.head(200, &[]);
        }
        std::thread::sleep(Duration::from_secs(5));
    });
    for _ in 0..2 {
        let abort = Abort::default();
        let later = abort.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            later.abort();
        });
        let start = Instant::now();
        let request =
            Request { url: &server.url, headers: vec![], body: Some(b"{}"), timeout: LIMIT, abort: Some(&abort) };
        // a body that ends with its connection cannot be told from one that was cut: the caller checks the abort
        let _ = http::send(request).and_then(http::Response::bytes);
        assert!(abort.is_aborted() && start.elapsed() < Duration::from_secs(3));
    }
    let abort = Abort::default();
    abort.abort();
    let request = Request { url: &server.url, headers: vec![], body: Some(b"{}"), timeout: LIMIT, abort: Some(&abort) };
    assert!(http::send(request).is_err());
}

#[test]
fn the_scripted_services_speak_their_protocols() {
    let responses = FakeResponses::new([
        Output::Items(vec![say("hi"), call("bash", 1, json!({"command": "ls"}))]),
        Output::Error(500, json!({"error": "down"})),
    ]);
    let whole = read_stream(post(&responses.url, &json!({"stream": true})).unwrap().body, &mut |_, _| Ok(())).unwrap();
    assert_eq!(whole["output"][2]["arguments"], r#"{"command": "ls"}"#);
    assert_eq!(whole["usage"]["input_tokens"], 1000);
    assert_eq!(post(&responses.url, &json!({})).unwrap().status, 500);
    let last = http::json(&post(&responses.url, &json!({})).unwrap().bytes().unwrap()).unwrap();
    assert_eq!(last["output"][1]["content"][0]["text"], "script exhausted");

    let events = |body: http::Response| iter_sse(body.body).map(|e| e.unwrap().1).collect::<Vec<_>>();
    let claude = FakeAnthropic::new([
        Message::Blocks(vec![text("a"), tool_use("bash", 1, json!({"command": "ls"}))]),
        Message::Cut(vec![text("half")]),
    ]);
    let full = events(post(&claude.url, &json!({"model": "m"})).unwrap());
    assert!(
        full.iter().any(|e| e.contains("\"stop_reason\": \"tool_use\""))
            && full.last().unwrap().contains("message_stop")
    );
    assert!(!events(post(&claude.url, &json!({})).unwrap()).iter().any(|e| e.contains("message_delta")));

    let chat = FakeChat::new([
        Chat::Stream(json!({"content": "x", "tool_calls": [["bash", {"command": "ls"}]]})),
        Chat::Json(json!({"content": "y"})),
    ]);
    let stream = events(post(&chat.url, &json!({"model": "m"})).unwrap());
    assert_eq!(stream.last().unwrap(), "[DONE]");
    assert!(stream.iter().any(|e| e.contains("\"finish_reason\": \"tool_calls\"")));
    let reply = http::json(&post(&chat.url, &json!({"model": "m"})).unwrap().bytes().unwrap()).unwrap();
    assert_eq!(reply["choices"][0]["message"]["content"], "y");

    let auth = FakeAuth::new();
    let found = http::get(&(auth.server.url.clone() + "/.well-known/openid-configuration"), vec![], LIMIT).unwrap();
    assert!(found.text().unwrap().contains("/oauth/revoke"));
}

#[test]
fn a_closed_server_frees_its_port() {
    let server = Server::start(|_, _, conn| conn.json(200, &json!({})));
    let address = server.url.strip_prefix("http://").unwrap().to_string();
    drop(server);
    TcpListener::bind(address).unwrap();
}
