//! The WebSocket client against servers on this machine: frames, steering, refusals, proxies and TLS.

mod common;

use common::server::{Conn, Server};
use common::ws::{frame, read_frame, text_frame, upgrade, FakeResponsesWS, Reply};
use common::{call, say};
use rusthand_runtime::errors::{NetError, NetKind};
use rusthand_runtime::net::Abort;
use rusthand_runtime::wsclient::{accept_key, Options, WebSocket, WsError};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ClientConfig, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ureq::Proxy;

fn ws_url(server: &Server) -> String {
    server.url.replacen("http", "ws", 1) + "/v1/responses?x=1"
}

/// A server that upgrades every connection and hands it to `then`.
fn upgraded(then: impl Fn(&mut Conn) + Send + Sync + 'static) -> Server {
    Server::start(move |_, request, conn| {
        upgrade(conn, request.header("sec-websocket-key").unwrap());
        then(conn);
    })
}

#[test]
fn json_goes_both_ways_in_frames_of_every_size() {
    let server = upgraded(|conn| {
        conn.write(&frame(0x89, b"are you there")); // a ping before anything else
        for _ in 0..3 {
            let (op, data) = read_frame(&mut conn.reader).unwrap();
            if op == 0xa {
                assert_eq!(data, b"are you there");
                continue;
            }
            // back in fragments, with a pong in between
            let (a, b) = data.split_at(data.len() / 2);
            conn.write(&frame(0x01, a));
            conn.write(&frame(0x8a, b""));
            conn.write(&frame(0x80, b));
        }
        let (op, _) = read_frame(&mut conn.reader).unwrap();
        assert_eq!(op, 1);
        conn.write(&frame(0x82, b"binary"));
        conn.write(&frame(0x88, &[&1001u16.to_be_bytes()[..], b"going away"].concat()));
    });
    let options = Options { headers: vec![("Authorization".into(), "Bearer t".into())], ..Options::default() };
    let ws = WebSocket::connect(&ws_url(&server), options).unwrap();
    for size in [10, 1000] {
        let msg = json!({"text": "很".repeat(size)});
        ws.send_json(&msg).unwrap();
        assert_eq!(ws.recv_json().unwrap(), Some(msg));
    }
    ws.send_json(&json!({"text": "x".repeat(70_000)})).unwrap();
    assert_eq!(ws.recv_json().unwrap(), None);
    let end = ws.recv_json().unwrap_err();
    assert_eq!(end.to_string(), "closed by the server (1001) going away");
    ws.close();
    assert!(matches!(ws.send_json(&json!({})), Err(WsError::Closed(_))));
    let seen = &server.requests()[0];
    assert_eq!((seen.path.as_str(), seen.header("authorization")), ("/v1/responses?x=1", Some("Bearer t")));
    assert_eq!(seen.header("host"), server.url.strip_prefix("http://"));
}

#[test]
fn the_fake_service_answers_and_accepts_a_steer() {
    let held = Reply { output: vec![say("Half.")], hold: true, then: Some(vec![say("Steered.")]) };
    let fake = FakeResponsesWS::new(vec![held, vec![call("bash", 1, json!({"command": "ls"}))].into()], None);
    let ws = Arc::new(WebSocket::connect(&ws_url(&fake.server), Options::default()).unwrap());
    ws.send_json(&json!({"type": "response.create", "input": []})).unwrap();
    let sender = ws.clone();
    fake.when_holding(move || {
        let steer = json!({"type": "response.steer", "previous_response_id": "resp1", "input": "stop"});
        sender.send_json(&steer).unwrap(); // while the other thread is reading
    });
    let mut kinds = Vec::new();
    while kinds.iter().filter(|k| *k == "response.completed").count() < 2 {
        kinds.push(ws.recv_json().unwrap().unwrap()["type"].as_str().unwrap().to_string());
    }
    assert!(kinds.contains(&"response.steer.accepted".to_string()));
    let seen = fake.seen();
    assert_eq!((seen.creates.len(), &seen.steers[0]["input"]), (1, &json!("stop")));
}

#[test]
fn a_refused_upgrade_is_the_servers_answer() {
    let server =
        Server::start(|_, _, conn| conn.respond(429, "application/json", b"{\"error\": 1}", &[("Retry-After", "7")]));
    match WebSocket::connect(&ws_url(&server), Options::default()) {
        Err(WsError::Handshake { status, body, headers }) => {
            assert_eq!((status, body.as_str(), headers.get("retry-after")), (429, "{\"error\": 1}", Some("7")));
        }
        other => panic!("{:?}", other.err()),
    }
    let wrong = Server::start(|_, _, conn| {
        let accept = accept_key("another key");
        conn.write(format!("HTTP/1.1 101 X\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes());
    });
    let error = WebSocket::connect(&ws_url(&wrong), Options::default()).err().unwrap();
    assert_eq!(error.to_string(), "the server's handshake did not match");
}

#[test]
fn silence_times_out_and_an_abort_or_close_ends_a_read() {
    let server = upgraded(|conn| {
        let _ = conn.reader.read(&mut [0; 1]); // say nothing until the client leaves
    });
    let limit = Options { timeout: Duration::from_millis(100), ..Options::default() };
    let ws = WebSocket::connect(&ws_url(&server), limit).unwrap();
    assert!(matches!(ws.recv_json(), Err(WsError::Net(NetError { kind: NetKind::Timeout, .. }))));

    let abort = Abort::default();
    let ws = WebSocket::connect(&ws_url(&server), Options { abort: Some(&abort), ..Options::default() }).unwrap();
    let start = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        abort.abort();
    });
    assert!(ws.recv_json().is_err());

    let ws = Arc::new(WebSocket::connect(&ws_url(&server), Options::default()).unwrap());
    let closer = ws.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        closer.close();
    });
    assert!(ws.recv_json().is_err());
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn nothing_listening_is_a_refusal() {
    // The system never hands out port 1, so the server of a test that runs beside this one cannot be there.
    let address = "127.0.0.1:1";
    let error = WebSocket::connect(&format!("ws://{address}/"), Options::default()).err().unwrap();
    let WsError::Net(e) = error else { panic!("{error}") };
    assert!(e.refused_here(&format!("http://{address}")), "{e:?}");
}

/// A proxy that opens the tunnel and then plays the WebSocket server itself. Returns its port and the CONNECT head.
fn tunnel(status: u16) -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        tx.send(read_head(&mut stream)).unwrap();
        write!(stream, "HTTP/1.1 {status} Whatever\r\n\r\n").unwrap();
        if status == 200 {
            serve_one(&mut stream);
        }
    });
    (port, rx)
}

fn read_head(from: &mut impl Read) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        from.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

/// Upgrade, then send one message back.
fn serve_one(stream: &mut (impl Read + Write)) {
    let head = read_head(stream);
    let key = head.lines().find_map(|l| l.strip_prefix("Sec-WebSocket-Key: ")).unwrap().to_string();
    write!(stream, "HTTP/1.1 101 X\r\nSec-WebSocket-Accept: {}\r\n\r\n", accept_key(&key)).unwrap();
    let (_, data) = read_frame(stream).unwrap();
    stream.write_all(&text_frame(&serde_json::from_slice::<Value>(&data).unwrap())).unwrap();
    stream.flush().unwrap();
    let _ = stream.read(&mut [0; 1]);
}

fn echo(ws: &WebSocket) {
    let msg = json!({"text": "x".repeat(100_000)});
    ws.send_json(&msg).unwrap();
    assert_eq!(ws.recv_json().unwrap(), Some(msg));
}

#[test]
fn a_proxy_is_asked_for_an_unambiguous_authority() {
    for (host, authority) in [("[2001:db8::1]:8443", "[2001:db8::1]:8443"), ("api.example.test", "api.example.test:80")]
    {
        let (port, head) = tunnel(200);
        let proxy = Proxy::new(&format!("http://user:p%40ss@127.0.0.1:{port}")).unwrap();
        let ws =
            WebSocket::connect(&format!("ws://{host}/"), Options { proxy: Some(proxy), ..Options::default() }).unwrap();
        echo(&ws);
        let head = head.recv().unwrap();
        let lines: Vec<&str> = head.lines().collect();
        assert_eq!(lines[..2], [format!("CONNECT {authority} HTTP/1.1"), format!("Host: {authority}")]);
        assert_eq!(lines[2], "Proxy-Authorization: Basic dXNlcjpwQHNz"); // user:p@ss
    }
    let (port, _head) = tunnel(407);
    let proxy = Proxy::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let options = Options { proxy: Some(proxy), ..Options::default() };
    let error = WebSocket::connect("ws://api.example.test/", options).err().unwrap();
    assert!(matches!(error, WsError::Handshake { status: 407, .. }), "{error}");
}

/// TLS for `localhost` with a certificate made for the test.
fn tls() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
    let provider = rusthand_runtime::net::crypto_provider();
    let made = rcgen::generate_simple_self_signed(["localhost".to_string()]).unwrap();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(made.signing_key.serialize_der()));
    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(made.cert.der().clone()).unwrap();
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server), Arc::new(client))
}

fn accept_tls<S: Read + Write>(stream: S, config: &Arc<ServerConfig>) -> StreamOwned<ServerConnection, S> {
    StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), stream)
}

#[test]
fn tls_works_directly_and_inside_an_https_proxys_own() {
    let (server, client) = tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let thread = std::thread::spawn(move || {
        let direct: TcpStream = listener.accept().unwrap().0;
        serve_one(&mut accept_tls(direct, &server));
        let mut outer = accept_tls(listener.accept().unwrap().0, &server);
        assert!(read_head(&mut outer).starts_with("CONNECT localhost:443 "));
        outer.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        serve_one(&mut accept_tls(outer, &server));
    });
    let options = |proxy| Options { tls: Some(client.clone()), proxy, ..Options::default() };
    let ws = WebSocket::connect(&format!("wss://localhost:{port}/"), options(None)).unwrap();
    echo(&ws);
    ws.close();
    let proxy = Proxy::new(&format!("https://localhost:{port}")).unwrap();
    let ws = WebSocket::connect("wss://localhost/", options(Some(proxy))).unwrap();
    echo(&ws);
    ws.close();
    thread.join().unwrap();
}

#[test]
fn an_unknown_certificate_is_a_certificate_error() {
    let (server, _) = tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let _ = accept_tls(listener.accept().unwrap().0, &server).read(&mut [0; 1]);
    });
    let error = WebSocket::connect(&format!("wss://localhost:{port}/"), Options::default()).err().unwrap();
    assert!(matches!(&error, WsError::Net(e) if e.kind == NetKind::Certificate), "{error:?}");
}
