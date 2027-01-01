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
use std::io::{Read, Write};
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
    // The system never hands out port 1, so the server of a test that runs beside this one cannot be there.
    let closed = "127.0.0.1:1";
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
        assert!(http::send(request).and_then(http::Response::bytes).is_err()); // never a body that only looks whole
        assert!(start.elapsed() < Duration::from_secs(3));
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
fn a_proxy_is_asked_for_a_tunnel_and_an_abort_reaches_through_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let head = |stream: &mut std::net::TcpStream| {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        String::from_utf8(head).unwrap()
    };
    let (sender, asked) = std::sync::mpsc::channel();
    let proxy = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for k in 0..2 {
            let mut stream = listener.accept().unwrap().0;
            seen.push(head(&mut stream));
            stream.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
            seen.push(head(&mut stream));
            if k == 0 {
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            } else {
                sender.send(()).unwrap();
                let _ = stream.read(&mut [0]); // no answer, until the client hangs up
            }
        }
        seen
    });
    let via = || Some(ureq::Proxy::new(&format!("http://user:pw@127.0.0.1:{port}")).unwrap());
    // the name is for the proxy to find, but `ureq` looks it up as well
    let request = |abort| Request { url: "http://localhost:7/x", headers: vec![], body: None, timeout: LIMIT, abort };
    assert_eq!(http::send_via(via(), request(None)).unwrap().text().unwrap(), "ok");
    let abort = Abort::default();
    let cut = abort.clone();
    let aborted = std::thread::spawn(move || {
        asked.recv().unwrap();
        cut.abort();
        Instant::now()
    });
    assert!(http::send_via(via(), request(Some(&abort))).is_err());
    assert!(aborted.join().unwrap().elapsed() < Duration::from_secs(3));
    let seen = proxy.join().unwrap();
    assert!(seen[0].starts_with("CONNECT localhost:7 HTTP/1.1\r\n"), "{}", seen[0]);
    assert!(seen[0].to_lowercase().contains("proxy-authorization: basic dxnlcjpwdw=="), "{}", seen[0]);
    assert!(seen[1].starts_with("GET /x HTTP/1.1\r\n"));
}

#[test]
fn a_closed_server_frees_its_port() {
    let server = Server::start(|_, _, conn| conn.json(200, &json!({})));
    let address = server.url.strip_prefix("http://").unwrap().to_string();
    drop(server);
    TcpListener::bind(address).unwrap();
}
