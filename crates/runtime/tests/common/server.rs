//! A small HTTP server: one request per connection, each answered by a closure on a thread of its own.

use rusthand_runtime::pyjson;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[derive(Clone, Debug)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        pyjson::loads_bytes(&self.body).unwrap_or(Value::Null)
    }

    /// The fields of a form body.
    pub fn form(&self) -> Vec<(String, String)> {
        String::from_utf8_lossy(&self.body)
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| (unquote(k), unquote(v)))
            .collect()
    }
}

/// Undo percent-encoding, with `+` for a space.
pub fn unquote(s: &str) -> String {
    let (bytes, mut out, mut i) = (s.as_bytes(), Vec::new(), 0);
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

pub struct Conn {
    pub reader: BufReader<TcpStream>,
    pub stream: TcpStream,
}

impl Conn {
    fn new(stream: TcpStream) -> Conn {
        Conn { reader: BufReader::new(stream.try_clone().unwrap()), stream }
    }

    /// Read one request; `None` when the client went away.
    pub fn read_request(&mut self) -> Option<Recorded> {
        let mut line = String::new();
        self.reader.read_line(&mut line).ok().filter(|n| *n > 0)?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            self.reader.read_line(&mut line).ok()?;
            let Some((k, v)) = line.trim_end().split_once(':') else { break };
            headers.push((k.to_string(), v.trim().to_string()));
        }
        let mut request = Recorded { method, path, headers, body: Vec::new() };
        let length = request.header("content-length").map_or(0, |n| n.parse().unwrap());
        if request.header("transfer-encoding").is_some() {
            loop {
                let mut size = String::new();
                self.reader.read_line(&mut size).ok()?;
                let mut chunk = vec![0; usize::from_str_radix(size.trim(), 16).ok()? + 2];
                self.reader.read_exact(&mut chunk).ok()?;
                chunk.truncate(chunk.len() - 2);
                if chunk.is_empty() {
                    break;
                }
                request.body.extend(chunk);
            }
        } else {
            request.body.resize(length, 0);
            self.reader.read_exact(&mut request.body).ok()?;
        }
        Some(request)
    }

    pub fn write(&mut self, data: &[u8]) {
        let _ = self.stream.write_all(data); // the client may have hung up on purpose
        let _ = self.stream.flush();
    }

    /// Start an answer whose body ends with the connection.
    pub fn head(&mut self, status: u16, headers: &[(&str, &str)]) {
        let mut text = format!("HTTP/1.1 {status} X\r\nConnection: close\r\n");
        headers.iter().for_each(|(k, v)| text += &format!("{k}: {v}\r\n"));
        self.write((text + "\r\n").as_bytes());
    }

    pub fn respond(&mut self, status: u16, content_type: &str, body: &[u8], headers: &[(&str, &str)]) {
        let length = body.len().to_string();
        let own = [("Content-Type", content_type), ("Content-Length", length.as_str())];
        self.head(status, &[&own, headers].concat());
        self.write(body);
    }

    pub fn json(&mut self, status: u16, payload: &Value) {
        self.respond(status, "application/json", pyjson::dumps(payload).as_bytes(), &[]);
    }

    pub fn event(&mut self, name: Option<&str>, data: &str) {
        let name = name.map(|n| format!("event: {n}\n")).unwrap_or_default();
        self.write(format!("{name}data: {data}\n\n").as_bytes());
    }

    /// Stream events, each named by its type.
    pub fn sse(&mut self, events: &[Value]) {
        self.head(200, &[("Content-Type", "text/event-stream")]);
        for e in events {
            self.event(e["type"].as_str(), &pyjson::dumps(e));
        }
    }
}

type Requests = Arc<Mutex<Vec<Recorded>>>;

pub struct Server {
    pub url: String,
    address: SocketAddr,
    requests: Requests,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// `respond` gets the request's number (from 0), the request and the connection.
    pub fn start(respond: impl Fn(usize, &Recorded, &mut Conn) + Send + Sync + 'static) -> Server {
        super::programs::start_fewer();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, stop, respond) = (Requests::default(), Arc::new(AtomicBool::new(false)), Arc::new(respond));
        let (seen, stopping) = (requests.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (seen, respond) = (seen.clone(), respond.clone());
                std::thread::spawn(move || {
                    let mut conn = Conn::new(stream);
                    let Some(request) = conn.read_request() else { return };
                    let k = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(request.clone());
                        seen.len() - 1
                    };
                    respond(k, &request, &mut conn);
                });
            }
        });
        Server { url: format!("http://{address}"), address, requests, stop, thread: Some(thread) }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub fn bodies(&self) -> Vec<Value> {
        self.requests().iter().map(Recorded::json).collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address); // wake the listener
        let _ = self.thread.take().map(JoinHandle::join);
    }
}
