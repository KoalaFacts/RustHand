//! As much of HTTP/1.1 as a page of our own needs from a server on the same computer.

use base64::Engine;
use rusthand_runtime::pyjson::dumps_unicode;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// A request line with its headers.
const HEAD_MAX: u64 = 64 * 1024;
/// A message may carry a few images.
pub const BODY_MAX: u64 = 64_000_000;
/// How long a connection may be silent between requests, or within one.
const SILENCE: Duration = Duration::from_secs(60);

pub const JSON: &str = "application/json; charset=utf-8";
pub const PLAIN: &str = "text/plain; charset=utf-8";

/// What a request says before its body.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    /// By lower-case name.
    headers: HashMap<String, String>,
    /// The body's length; `None` when it cannot be told.
    length: Option<u64>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// A value of the query that is there and not empty.
    pub fn asked(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str).filter(|value| !value.is_empty())
    }
}

pub struct Connection {
    stream: BufReader<TcpStream>,
}

impl Connection {
    pub fn new(stream: TcpStream) -> io::Result<Connection> {
        stream.set_read_timeout(Some(SILENCE))?;
        stream.set_write_timeout(Some(SILENCE))?;
        stream.set_nodelay(true)?;
        Ok(Connection { stream: BufReader::new(stream) })
    }

    /// The next request; `None` at the end, or when it is not HTTP (which is answered here).
    pub fn read(&mut self) -> Option<Request> {
        let mut head = (&mut self.stream).take(HEAD_MAX);
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            let read = head.read_until(b'\n', &mut line).ok()?;
            if read == 0 && lines.is_empty() {
                return None;
            }
            if !line.ends_with(b"\n") {
                self.refuse("431 Request Header Fields Too Large");
                return None;
            }
            let line = String::from_utf8_lossy(&line).trim_end_matches(['\r', '\n']).to_string();
            match (line.is_empty(), lines.is_empty()) {
                (true, true) => {} // empty lines before a request are passed over
                (true, false) => break,
                _ => lines.push(line),
            }
        }
        let request = parse(&lines);
        if request.is_none() {
            self.refuse("400 Bad Request");
        }
        request
    }

    fn refuse(&mut self, status: &str) {
        let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = self.stream.get_mut().write_all(head.as_bytes());
    }
}

fn parse(lines: &[String]) -> Option<Request> {
    let mut words = lines.first()?.split(' ');
    let (method, target, version) = (words.next()?, words.next()?, words.next()?);
    if words.next().is_some() || !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    for line in &lines[1..] {
        let (name, value) = line.split_once(':')?;
        if name.is_empty() || name.contains([' ', '\t']) {
            return None;
        }
        // a header twice can mean two things to two readers: which host, how long a body
        if headers.insert(name.to_lowercase(), value.trim().to_string()).is_some()
            && ["host", "content-length", "origin", "authorization"].contains(&name.to_lowercase().as_str())
        {
            return None;
        }
    }
    let length = match headers.get("content-length") {
        _ if headers.contains_key("transfer-encoding") => None,
        None => Some(0),
        Some(digits) => digits.bytes().all(|b| b.is_ascii_digit()).then(|| digits.parse().ok()).flatten(),
    };
    Some(Request { method: method.into(), path: path.into(), query: parse_query(query), headers, length })
}

/// The first value of each name.
fn parse_query(query: &str) -> HashMap<String, String> {
    let mut found = HashMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let plain = |text: &str| unquote(&text.replace('+', " "));
        found.entry(plain(name)).or_insert_with(|| plain(value));
    }
    found
}

/// Percent-encoding undone.
pub fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let digit = |i: usize| bytes.get(at + i).and_then(|b| char::from(*b).to_digit(16));
        match (bytes[at], digit(1), digit(2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (byte, ..) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `text` percent-encoded, `/` too.
pub fn quote(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(byte.into()),
            _ => out += &format!("%{byte:02X}"),
        }
    }
    out
}

/// Whether two secrets are the same, without telling by the time it takes how much of one is right.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && std::hint::black_box(a.bytes().zip(b.bytes()).fold(0, |d, (a, b)| d | (a ^ b))) == 0
}

/// A secret for an address or a header.
pub fn secret() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rusthand_runtime::util::random_bytes::<24>())
}

/// Why a body could not be had.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NoBody {
    /// It has no length that can be read.
    Length,
    TooLarge,
    Broken,
}

/// A request and its answer.
pub struct Exchange<'a> {
    connection: &'a mut Connection,
    pub request: Request,
    /// Another request can follow on this connection.
    keep: bool,
}

impl<'a> Exchange<'a> {
    pub fn new(connection: &'a mut Connection, request: Request) -> Exchange<'a> {
        let keep = request.header("connection").is_none_or(|value| !value.eq_ignore_ascii_case("close"));
        Exchange { connection, request, keep }
    }

    pub fn body(&mut self) -> Result<Vec<u8>, NoBody> {
        let length = self.request.length.ok_or(NoBody::Length)?;
        if length > BODY_MAX {
            return Err(NoBody::TooLarge);
        }
        let mut body = Vec::new();
        let read = (&mut self.connection.stream).take(length).read_to_end(&mut body);
        if read.is_err() || (body.len() as u64) < length {
            self.keep = false;
            return Err(NoBody::Broken);
        }
        self.request.length = Some(0);
        Ok(body)
    }

    /// Whether another request can be read: not where a body was left unread, it would begin inside it.
    pub fn reusable(&self) -> bool {
        self.keep && self.request.length == Some(0)
    }

    pub fn reply(&mut self, status: u16, body: &[u8], kind: &str, headers: &[(&str, &str)]) -> io::Result<()> {
        let mut head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\n\
             Referrer-Policy: no-referrer\r\n",
            reason(status),
            body.len()
        );
        if !headers.iter().any(|(name, _)| *name == "Cache-Control") {
            head += "Cache-Control: no-store\r\n";
        }
        if !self.reusable() {
            head += "Connection: close\r\n"; // so the browser opens another for what it sends next
        }
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        let stream = self.connection.stream.get_mut();
        stream.write_all((head + "\r\n").as_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    }

    pub fn json(&mut self, status: u16, value: &Value) -> io::Result<()> {
        self.reply(status, dumps_unicode(value).as_bytes(), JSON, &[])
    }

    /// Begin a stream of server-sent events; it lasts until writing fails, and the connection with it.
    pub fn events(&mut self) -> io::Result<&mut TcpStream> {
        self.keep = false;
        let stream = self.connection.stream.get_mut();
        stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-store\r\n\
              X-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        )?;
        Ok(stream)
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Option<Request> {
        parse(&text.lines().map(String::from).collect::<Vec<_>>())
    }

    #[test]
    fn a_request_is_read() {
        let get = lines("GET /a/b?q=x+y%2Fz&q=again&empty HTTP/1.1\nHost: here\nX-Thing:  a: b ").unwrap();
        assert_eq!((get.method.as_str(), get.path.as_str(), get.length), ("GET", "/a/b", Some(0)));
        assert_eq!((get.asked("q"), get.asked("empty"), get.query.len()), (Some("x y/z"), None, 2));
        assert_eq!((get.header("host"), get.header("x-thing")), (Some("here"), Some("a: b")));
        assert_eq!(lines("POST / HTTP/1.1\nContent-Length: 12").unwrap().length, Some(12));
    }

    #[test]
    fn what_could_be_read_in_two_ways_is_not() {
        for bad in
            ["", "GET /", "GET  / HTTP/1.1", "GET http://x/ HTTP/1.1", "GET / HTTP/2", "GET / HTTP/1.1\nno colon"]
        {
            assert!(lines(bad).is_none(), "{bad}");
        }
        assert!(lines("GET / HTTP/1.1\nHost: a\nhost: b").is_none());
        assert!(lines("POST / HTTP/1.1\nContent-Length : 1").is_none());
        for unclear in ["Content-Length: +5", "Content-Length: -1", "Content-Length: x", "Content-Length:"] {
            let request = lines(&format!("POST / HTTP/1.1\n{unclear}"));
            assert!(request.is_none_or(|r| r.length.is_none()), "{unclear}");
        }
        assert_eq!(lines("POST / HTTP/1.1\nContent-Length: 5\nTransfer-Encoding: chunked").unwrap().length, None);
    }

    #[test]
    fn text_goes_through_an_address_and_back() {
        let text = "a b/ü%&+=?.md";
        assert_eq!(quote("a b/ü"), "a%20b%2F%C3%BC");
        assert_eq!(unquote(&quote(text)), text);
        assert_eq!(unquote("100%, %4 %zz %41"), "100%, %4 %zz A");
        assert_eq!(parse_query(&format!("p={}", quote(text)))["p"], text);
    }

    #[test]
    fn secrets_are_compared_whole() {
        let (one, two) = (secret(), secret());
        assert!(one.len() == 32 && same_secret(&one, &one.clone()));
        assert!(!same_secret(&one, &two) && !same_secret(&one, &one[1..]) && !same_secret(&one, ""));
    }
}
