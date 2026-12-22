//! A scripted Responses API in WebSocket mode, for mid-turn steering. It answers an ordinary POST over HTTP.

use super::providers::stream_events;
use super::say;
use super::server::{Conn, Server};
use rusthand_runtime::pyjson;
use rusthand_runtime::wsclient::accept_key;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// One answer to a `response.create`.
#[derive(Clone, Default)]
pub struct Reply {
    pub output: Vec<Value>,
    /// Wait (a few seconds at most) for a `response.steer`, accept it, and end.
    pub hold: bool,
    /// What a new response continues with after that; `None` as the service does after a tool call.
    pub then: Option<Vec<Value>>,
}

impl From<Vec<Value>> for Reply {
    fn from(output: Vec<Value>) -> Self {
        Reply { output, ..Reply::default() }
    }
}

#[derive(Default)]
pub struct Seen {
    /// Every response.create body.
    pub creates: Vec<Value>,
    pub steers: Vec<Value>,
    /// Bodies POSTed over HTTP (the fallback).
    pub http: Vec<Value>,
}

#[derive(Default)]
struct Shared {
    script: Mutex<VecDeque<Reply>>,
    seen: Mutex<Seen>,
    holding: (Mutex<bool>, Condvar),
}

impl Shared {
    fn next(&self) -> Reply {
        self.script.lock().unwrap().pop_front().unwrap_or_else(|| vec![say("script exhausted")].into())
    }
}

pub struct FakeResponsesWS {
    pub server: Server,
    shared: Arc<Shared>,
}

impl FakeResponsesWS {
    /// With `refuse`, upgrades are answered with that status.
    pub fn new(script: Vec<Reply>, refuse: Option<u16>) -> Self {
        let shared = Arc::new(Shared { script: Mutex::new(script.into()), ..Shared::default() });
        let state = shared.clone();
        let server = Server::start(move |_, request, conn| {
            if request.method == "POST" {
                state.seen.lock().unwrap().http.push(request.json());
                let resp = json!({"id": "http", "status": "completed", "model": "fake", "output": state.next().output,
                    "usage": {"input_tokens": 10, "output_tokens": 1}});
                return conn.sse(&stream_events(&resp));
            }
            if let Some(status) = refuse {
                return conn.respond(status, "text/plain", b"no", &[]);
            }
            upgrade(conn, request.header("Sec-WebSocket-Key").unwrap());
            serve(&state, conn);
        });
        FakeResponsesWS { server, shared }
    }

    pub fn seen(&self) -> std::sync::MutexGuard<'_, Seen> {
        self.shared.seen.lock().unwrap()
    }

    /// Wait until a held response is waiting for a steer, then run `then`, on another thread.
    pub fn when_holding(&self, then: impl FnOnce() + Send + 'static) {
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let (flag, changed) = &shared.holding;
            let held = changed.wait_timeout_while(flag.lock().unwrap(), Duration::from_secs(10), |held| !*held);
            drop(held);
            then();
        });
    }
}

pub fn upgrade(conn: &mut Conn, key: &str) {
    let accept = accept_key(key);
    conn.write(
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .as_bytes(),
    );
}

/// An unmasked frame, as servers send them.
pub fn frame(head: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![head];
    match data.len() {
        n if n < 126 => out.push(n as u8),
        n if n < 65536 => {
            out.push(126);
            out.extend((n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend((n as u64).to_be_bytes());
        }
    }
    out.extend(data);
    out
}

pub fn text_frame(value: &Value) -> Vec<u8> {
    frame(0x81, pyjson::dumps(value).as_bytes())
}

/// (opcode, unmasked payload) of the next frame; clients must mask theirs.
pub fn read_frame(from: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 2];
    from.read_exact(&mut head)?;
    assert!(head[1] & 0x80 != 0, "a client's frame must be masked");
    let len = match head[1] & 0x7f {
        126 => {
            let mut n = [0; 2];
            from.read_exact(&mut n)?;
            u16::from_be_bytes(n) as usize
        }
        127 => {
            let mut n = [0; 8];
            from.read_exact(&mut n)?;
            u64::from_be_bytes(n) as usize
        }
        n => n as usize,
    };
    let mut mask = [0; 4];
    from.read_exact(&mut mask)?;
    let mut data = vec![0; len];
    from.read_exact(&mut data)?;
    data.iter_mut().enumerate().for_each(|(i, b)| *b ^= mask[i % 4]);
    Ok((head[0] & 0x0f, data))
}

fn serve(state: &Shared, conn: &mut Conn) {
    let (tx, inbox) = channel();
    let mut reader = BufReader::new(conn.stream.try_clone().unwrap());
    std::thread::spawn(move || {
        while let Ok((op, data)) = read_frame(&mut reader) {
            if op == 8 || (op == 1 && tx.send(pyjson::loads_bytes(&data).unwrap()).is_err()) {
                break;
            }
        }
    });
    let mut send = |e: &Value| conn.stream.write_all(&text_frame(e)).is_ok();
    let mut k = 0;
    while let Ok(msg) = inbox.recv() {
        if msg["type"] != "response.create" {
            return;
        }
        state.seen.lock().unwrap().creates.push(msg);
        let reply = state.next();
        let mut events = |output: &[Value], tokens: [u32; 2]| {
            k += 1;
            stream_events(&json!({"id": format!("resp{k}"), "status": "completed", "model": "fake", "output": output,
                "usage": {"input_tokens": tokens[0], "output_tokens": tokens[1]}}))
        };
        let mut first = events(&reply.output, [100, 5]);
        let last = first.pop().unwrap();
        first.iter().for_each(|e| {
            send(e);
        });
        if !reply.hold {
            send(&last);
            continue;
        }
        *state.holding.0.lock().unwrap() = true;
        state.holding.1.notify_all();
        let steer = match inbox.recv_timeout(Duration::from_secs(10)) {
            Ok(m) if m["type"] == "response.steer" => Some(m),
            Ok(_) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
        };
        if let Some(m) = &steer {
            send(&json!({"type": "response.steer.accepted",
                "steer": {"id": "steer1", "previous_response_id": m["previous_response_id"]}}));
            state.seen.lock().unwrap().steers.push(m.clone());
        }
        send(&last);
        if let (Some(_), Some(output)) = (steer, &reply.then) {
            events(output, [120, 3]).iter().for_each(|e| {
                send(e);
            });
        }
    }
}
