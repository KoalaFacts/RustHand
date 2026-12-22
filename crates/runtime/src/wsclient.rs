//! A WebSocket client for the Responses API's WebSocket mode: text frames of JSON in both directions, and enough of
//! RFC 6455 for that (the handshake, masked client frames, fragmented server messages, ping and close).
//!
//! One thread reads while others may send (a message typed while the model works) or close.

use crate::errors::{NetError, NetKind};
use crate::http::Headers;
use crate::net::{self, Abort};
use crate::pyjson;
use crate::util::random_bytes;
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::fmt;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use ureq::http::Uri;
use ureq::{Proxy, ProxyProtocol};

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Clone, Debug)]
pub enum WsError {
    /// The server did not switch protocols: this is its HTTP answer.
    Handshake {
        status: u16,
        body: String,
        headers: Headers,
    },
    /// The connection ended (a close frame, or the socket went away).
    Closed(String),
    Net(NetError),
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WsError::Handshake { status, .. } => write!(f, "HTTP {status}"),
            WsError::Closed(why) => f.write_str(why),
            WsError::Net(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for WsError {}

impl From<std::io::Error> for WsError {
    fn from(e: std::io::Error) -> Self {
        WsError::Net(e.into())
    }
}

impl From<rustls::Error> for WsError {
    fn from(e: rustls::Error) -> Self {
        WsError::Net(e.into())
    }
}

fn protocol(why: impl Into<String>) -> WsError {
    WsError::Net(NetError::new(NetKind::Protocol, why))
}

pub struct Options<'a> {
    pub headers: Vec<(String, String)>,
    /// The longest silence while connected.
    pub timeout: Duration,
    /// The longest silence until then.
    pub handshake_timeout: Duration,
    pub abort: Option<&'a Abort>,
    pub proxy: Option<Proxy>,
    /// `None`: the system's certificates.
    pub tls: Option<Arc<ClientConfig>>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options {
            headers: Vec::new(),
            timeout: Duration::from_secs(1800),
            handshake_timeout: Duration::from_secs(15),
            abort: None,
            proxy: None,
            tls: None,
        }
    }
}

/// A TCP connection with any number of TLS sessions on it (none, one, or two behind an HTTPS proxy), outermost first.
/// Bytes are read from the socket without the lock, so a sender never waits for the peer to speak.
struct Channel {
    tcp: TcpStream,
    tls: Mutex<Vec<ClientConnection>>,
}

impl Channel {
    fn lock(&self) -> MutexGuard<'_, Vec<ClientConnection>> {
        self.tls.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Send what the sessions have ready, from the innermost out.
    fn flush(&self, sessions: &mut [ClientConnection]) -> Result<(), WsError> {
        for i in (0..sessions.len()).rev() {
            let mut out = Vec::new();
            while sessions[i].wants_write() {
                sessions[i].write_tls(&mut out)?;
            }
            match i.checked_sub(1) {
                Some(outer) => sessions[outer].writer().write_all(&out)?,
                None => (&self.tcp).write_all(&out)?,
            }
        }
        Ok(())
    }

    fn write(&self, sessions: &mut [ClientConnection], data: &[u8]) -> Result<(), WsError> {
        match sessions.last_mut() {
            Some(inner) => inner.writer().write_all(data)?,
            None => (&self.tcp).write_all(data)?,
        }
        self.flush(sessions)
    }

    /// Wait for bytes and add their plain text (which may be none yet) to `out`.
    fn read(&self, out: &mut Vec<u8>) -> Result<(), WsError> {
        let mut raw = vec![0; 65536];
        let n = loop {
            match (&self.tcp).read(&mut raw) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                done => break done?,
            }
        };
        if n == 0 {
            return Err(WsError::Closed("the connection closed".into()));
        }
        raw.truncate(n);
        let mut sessions = self.lock();
        for i in 0..sessions.len() {
            match decrypt(&mut sessions[i], &raw) {
                Ok(plain) => raw = plain,
                Err(e) => {
                    let _ = self.flush(&mut sessions); // tell the peer why
                    return Err(e);
                }
            }
        }
        self.flush(&mut sessions)?;
        out.extend(raw);
        Ok(())
    }

    /// Start a TLS session inside the ones there are.
    fn start_tls(&self, config: Arc<ClientConfig>, host: &str, early: &mut Vec<u8>) -> Result<(), WsError> {
        let name = ServerName::try_from(host.to_string()).map_err(|e| protocol(format!("{host}: {e}")))?;
        let mut session = ClientConnection::new(config, name)?;
        session.set_buffer_limit(None);
        self.lock().push(session);
        loop {
            let mut sessions = self.lock();
            self.flush(&mut sessions)?;
            if !sessions.last().is_some_and(|s| s.is_handshaking()) {
                return Ok(());
            }
            drop(sessions);
            self.read(early)?;
        }
    }

    fn set_timeout(&self, limit: Duration) -> Result<(), WsError> {
        let limit = Some(limit.max(Duration::from_millis(1)));
        self.tcp.set_read_timeout(limit)?;
        Ok(self.tcp.set_write_timeout(limit)?)
    }
}

fn decrypt(session: &mut ClientConnection, mut raw: &[u8]) -> Result<Vec<u8>, WsError> {
    let mut plain = Vec::new();
    while !raw.is_empty() {
        session.read_tls(&mut raw)?;
        let ready = session.process_new_packets()?.plaintext_bytes_to_read();
        let at = plain.len();
        plain.resize(at + ready, 0);
        session.reader().read_exact(&mut plain[at..])?;
    }
    Ok(plain)
}

fn tcp_connect(host: &str, port: u16, limit: Duration, abort: Option<&Abort>) -> Result<TcpStream, WsError> {
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|e| WsError::Net(NetError::new(NetKind::Dns, format!("{host}: {e}"))))?;
    let mut last = NetError::new(NetKind::Dns, format!("{host}: no address"));
    for address in addresses {
        match TcpStream::connect_timeout(&address, limit) {
            Ok(tcp) => {
                let _ = tcp.set_nodelay(true);
                if let Some(abort) = abort {
                    let socket = tcp.try_clone()?;
                    abort.on_abort(move || {
                        let _ = socket.shutdown(Shutdown::Both);
                    });
                }
                return Ok(tcp);
            }
            Err(e) => last = e.into(),
        }
    }
    Err(WsError::Net(last))
}

/// Ask an HTTP proxy for a tunnel to `authority` (`host:port`, an IPv6 address in brackets).
fn open_tunnel(channel: &Channel, proxy: &Proxy, authority: &str, buf: &mut Vec<u8>) -> Result<(), WsError> {
    let mut request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(user) = proxy.username() {
        let login = STANDARD.encode(format!("{user}:{}", proxy.password().unwrap_or_default()));
        request += &format!("Proxy-Authorization: Basic {login}\r\n");
    }
    channel.write(&mut channel.lock(), (request + "\r\n").as_bytes())?;
    let head = read_head(channel, buf, "the proxy closed during CONNECT")?;
    let status = status_of(&head);
    if status != 200 {
        let body = head.lines().next().unwrap_or_default().to_string();
        let status = if status == 0 { 502 } else { status };
        return Err(WsError::Handshake { status, body, headers: Headers::default() });
    }
    Ok(())
}

/// Read up to the empty line that ends an HTTP head; what follows it stays in `buf`.
fn read_head(channel: &Channel, buf: &mut Vec<u8>, closed: &str) -> Result<String, WsError> {
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head: Vec<u8> = buf.drain(..end + 4).collect();
            return Ok(String::from_utf8_lossy(&head[..end]).into_owned());
        }
        if buf.len() > 65536 {
            return Err(WsError::Closed("the answer to the handshake is too large".into()));
        }
        channel.read(buf).map_err(|e| match e {
            WsError::Closed(_) => WsError::Closed(closed.into()),
            e => e,
        })?;
    }
}

fn status_of(head: &str) -> u16 {
    head.lines().next().and_then(|first| first.split_whitespace().nth(1)?.parse().ok()).unwrap_or(0)
}

pub struct WebSocket {
    channel: Channel,
    /// Received and not yet used. Only the reading thread takes this lock for long.
    buf: Mutex<Vec<u8>>,
    /// Held while a frame is sent.
    closed: Mutex<bool>,
}

impl WebSocket {
    /// Connect to a `ws://` or `wss://` address (or its `http` form).
    pub fn connect(url: &str, options: Options) -> Result<WebSocket, WsError> {
        let uri: Uri = url.parse().map_err(|e| protocol(format!("{url}: {e}")))?;
        let secure = matches!(uri.scheme_str(), Some("wss" | "https"));
        let host = uri.host().unwrap_or_default().trim_matches(['[', ']']).to_string();
        let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
        let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let limit = options.timeout.min(options.handshake_timeout);
        let tls = || match &options.tls {
            Some(config) => Ok(config.clone()),
            None => net::tls_config(),
        };

        let (to, to_port) = match &options.proxy {
            Some(p) => (p.host().trim_matches(['[', ']']).to_string(), p.port()),
            None => (host.clone(), port),
        };
        let channel = Channel { tcp: tcp_connect(&to, to_port, limit, options.abort)?, tls: Mutex::new(Vec::new()) };
        channel.set_timeout(limit)?;
        let mut buf = Vec::new();
        if let Some(proxy) = &options.proxy {
            if proxy.protocol() == ProxyProtocol::Https {
                channel.start_tls(tls()?, &to, &mut buf)?;
            }
            open_tunnel(&channel, proxy, &authority, &mut buf)?;
        }
        if secure {
            channel.start_tls(tls()?, &host, &mut buf)?;
        }

        let key = STANDARD.encode(random_bytes::<16>());
        let target = uri.path_and_query().map_or("/", |p| p.as_str());
        let host_header = uri.authority().map_or(authority.as_str(), |a| a.as_str().rsplit('@').next().unwrap_or(""));
        let mut request = format!(
            "GET {target} HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
        );
        for (name, value) in &options.headers {
            if [name, value].iter().any(|s| s.contains(['\r', '\n'])) {
                return Err(protocol("a header has a line break in it"));
            }
            request += &format!("{name}: {value}\r\n");
        }
        channel.write(&mut channel.lock(), (request + "\r\n").as_bytes())?;
        let head = read_head(&channel, &mut buf, "the connection closed during the handshake")?;
        let split = |line: &str| line.split_once(':').map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()));
        let headers = Headers(head.lines().skip(1).filter_map(split).collect());
        let status = status_of(&head);
        if status != 101 {
            let want = headers.get("content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
            while buf.len() < want && channel.read(&mut buf).is_ok() {}
            let body = String::from_utf8_lossy(&buf).into_owned();
            return Err(WsError::Handshake { status, body, headers });
        }
        if headers.get("sec-websocket-accept") != Some(accept_key(&key).as_str()) {
            return Err(WsError::Closed("the server's handshake did not match".into()));
        }
        channel.set_timeout(options.timeout)?;
        Ok(WebSocket { channel, buf: Mutex::new(buf), closed: Mutex::new(false) })
    }

    pub fn send_json(&self, value: &Value) -> Result<(), WsError> {
        self.send(0x1, pyjson::dumps(value).as_bytes())
    }

    fn send(&self, opcode: u8, data: &[u8]) -> Result<(), WsError> {
        let mask: [u8; 4] = random_bytes();
        let mut frame = vec![0x80 | opcode];
        match data.len() {
            n @ 0..126 => frame.push(0x80 | n as u8),
            n @ 126..65536 => {
                frame.push(0x80 | 126);
                frame.extend((n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend((n as u64).to_be_bytes());
            }
        }
        frame.extend(mask);
        let at = frame.len();
        frame.extend(data);
        apply_mask(&mut frame[at..], mask);
        let closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(WsError::Closed("the connection is closed".into()));
        }
        self.channel.write(&mut self.channel.lock(), &frame)
    }

    /// The next message: its JSON, or `None` for a message that is not text.
    pub fn recv_json(&self) -> Result<Option<Value>, WsError> {
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        let mut take = |n: usize| -> Result<Vec<u8>, WsError> {
            while buf.len() < n {
                self.channel.read(&mut buf)?;
            }
            Ok(buf.drain(..n).collect())
        };
        let (mut message, mut text) = (Vec::new(), false);
        loop {
            let head = take(2)?;
            let len = match head[1] & 0x7f {
                126 => u16::from_be_bytes(take(2)?.try_into().expect("2 bytes")) as usize,
                127 => usize::try_from(u64::from_be_bytes(take(8)?.try_into().expect("8 bytes")))
                    .ok()
                    .filter(|n| *n <= isize::MAX as usize)
                    .ok_or_else(|| protocol("a frame is impossibly long"))?,
                n => n as usize,
            };
            let mask: Option<[u8; 4]> = match head[1] & 0x80 {
                0 => None,
                _ => Some(take(4)?.try_into().expect("4 bytes")),
            };
            let mut payload = take(len)?;
            if let Some(mask) = mask {
                apply_mask(&mut payload, mask);
            }
            match head[0] & 0x0f {
                0x9 => {
                    self.send(0xa, &payload)?; // a ping: answer, keep reading
                    continue;
                }
                0xa => continue,
                0x8 => {
                    let code = payload.get(..2).map_or(0, |c| u16::from_be_bytes([c[0], c[1]]));
                    let why = String::from_utf8_lossy(payload.get(2..).unwrap_or_default()).into_owned();
                    let said = format!("closed by the server ({code}) {why}");
                    return Err(WsError::Closed(said.trim().to_string()));
                }
                op @ (0x1 | 0x2) => text = op == 0x1,
                _ => {}
            }
            message.append(&mut payload);
            if head[0] & 0x80 != 0 {
                if !text {
                    return Ok(None);
                }
                return pyjson::loads_bytes(&message).map(Some).map_err(protocol);
            }
        }
    }

    /// End the connection; a read waiting in another thread returns.
    pub fn close(&self) {
        *self.closed.lock().unwrap_or_else(|e| e.into_inner()) = true;
        let _ = self.channel.tcp.shutdown(Shutdown::Both);
    }
}

impl Drop for WebSocket {
    fn drop(&mut self) {
        self.close();
    }
}

/// What a server answers to a client's key.
pub fn accept_key(key: &str) -> String {
    STANDARD.encode(Sha1::digest(format!("{key}{GUID}")))
}

fn apply_mask(data: &mut [u8], mask: [u8; 4]) {
    for chunk in data.chunks_mut(4) {
        chunk.iter_mut().zip(mask).for_each(|(b, m)| *b ^= m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_accept_key_is_the_standards_example() {
        assert_eq!(accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn masking_twice_is_nothing() {
        let mut data = b"hello world".to_vec();
        apply_mask(&mut data, [1, 2, 3, 4]);
        assert_ne!(data, b"hello world");
        apply_mask(&mut data, [1, 2, 3, 4]);
        assert_eq!(data, b"hello world");
    }
}
