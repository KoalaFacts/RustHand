//! One HTTP request at a time, over `ureq`: every status is an answer, and a call can be cut from another thread.

use crate::brand;
use crate::errors::{NetError, NetKind};
use crate::net::{self, Abort, Socket};
use crate::pyjson;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, RustlsConnector,
    Transport,
};
use ureq::Agent;

/// Response headers; names are compared without regard to case.
#[derive(Clone, Debug, Default)]
pub struct Headers(pub Vec<(String, String)>);

impl Headers {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

pub struct Request<'a> {
    pub url: &'a str,
    pub headers: Vec<(String, String)>,
    /// `Some` makes it a POST.
    pub body: Option<&'a [u8]>,
    /// The longest silence: for connecting, sending, and between two pieces of the answer.
    pub timeout: Duration,
    pub abort: Option<&'a Abort>,
}

pub struct Response {
    pub status: u16,
    pub headers: Headers,
    pub body: Box<dyn BufRead + Send>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn bytes(mut self) -> Result<Vec<u8>, NetError> {
        let mut out = Vec::new();
        self.body.read_to_end(&mut out)?;
        Ok(out)
    }

    /// The whole answer as text, with anything that is not UTF-8 replaced.
    pub fn text(self) -> Result<String, NetError> {
        Ok(String::from_utf8_lossy(&self.bytes()?).into_owned())
    }
}

/// Send a request. Any status is a response; only a failure to get one is an error.
pub fn send(request: Request) -> Result<Response, NetError> {
    let proxy = net::proxy_for(request.url);
    send_via(proxy, request)
}

/// [`send`] through a given proxy, or none.
pub fn send_via(proxy: Option<ureq::Proxy>, request: Request) -> Result<Response, NetError> {
    let limit = Some(request.timeout);
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(net::crypto_provider())
        .build();
    let config = Agent::config_builder()
        .http_status_as_error(false)
        .proxy(proxy)
        .tls_config(tls)
        // a POST that is redirected would be repeated as a GET: its answer is the redirect
        .max_redirects(if request.body.is_some() { 0 } else { 10 })
        .max_redirects_will_error(false)
        .timeout_connect(limit)
        .timeout_per_read(limit)
        .timeout_per_write(limit)
        .build();
    // a proxy's tunnel comes first: it opens its own connection through this same chain
    let connector = ().chain(ConnectProxyConnector::default()).chain(Connect(request.abort.cloned()));
    let connector = connector.chain(RustlsConnector::default());
    let agent = Agent::with_parts(config, connector, DefaultResolver::default());
    let mut builder = ureq::http::Request::builder().uri(request.url);
    if !request.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent")) {
        builder = builder.header("User-Agent", brand::user_agent());
    }
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let bad_request = |e: ureq::http::Error| NetError::new(NetKind::Local, format!("the request is not valid: {e}"));
    let response = match request.body {
        Some(body) => agent.run(builder.method("POST").body(body).map_err(bad_request)?),
        None => agent.run(builder.method("GET").body(()).map_err(bad_request)?),
    }?;
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
        .collect();
    let status = response.status().as_u16();
    let body = BufReader::with_capacity(16 * 1024, response.into_body().into_reader());
    Ok(Response { status, headers: Headers(headers), body: Box::new(body) })
}

/// Opens connections for `ureq` on sockets that the call's [`Abort`] cuts.
#[derive(Clone)]
struct Connect(Option<Abort>);

impl std::fmt::Debug for Connect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Connect")
    }
}

impl<In: Transport> Connector<In> for Connect {
    type Out = Either<In, Connection>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, ureq::Error> {
        if let Some(tunnel) = chained {
            return Ok(Some(Either::A(tunnel)));
        }
        let socket = Socket::connect(&details.addrs, limit_of(&details.timeout), self.0.as_ref())
            .map_err(|e| ureq::Error::Other(Box::new(e)))?;
        let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
        Ok(Some(Either::B(Connection { socket, buffers })))
    }
}

struct Connection {
    socket: Socket,
    buffers: LazyBuffers,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Connection")
    }
}

fn limit_of(timeout: &NextTimeout) -> Duration {
    (*timeout.after).min(Duration::from_secs(24 * 3600))
}

/// `ureq` takes a reset or cut connection for the end of a body that has no stated length; a reply must not look whole
/// because of that, so these reach the caller as our own error.
fn failed(timeout: &NextTimeout, e: io::Error) -> ureq::Error {
    match e.kind() {
        io::ErrorKind::TimedOut => ureq::Error::Timeout(timeout.reason),
        _ => ureq::Error::Other(Box::new(NetError::from(e))),
    }
}

impl Transport for Connection {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        let timeout = timeout.for_write();
        let output = &self.buffers.output()[..amount];
        self.socket.write_all(output, limit_of(&timeout)).map_err(|e| failed(&timeout, e))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let timeout = timeout.for_read();
        let n = self.socket.read(self.buffers.input_append_buf(), limit_of(&timeout));
        let n = n.map_err(|e| failed(&timeout, e))?;
        self.buffers.input_appended(n);
        Ok(n > 0)
    }

    /// Whether the connection could be used again: each request has its own, so never.
    fn is_open(&mut self) -> bool {
        false
    }
}

/// GET a URL.
pub fn get(url: &str, headers: Vec<(String, String)>, timeout: Duration) -> Result<Response, NetError> {
    send(Request { url, headers, body: None, timeout, abort: None })
}

/// The JSON of a response body.
pub fn json(raw: &[u8]) -> Result<Value, String> {
    pyjson::loads_bytes(raw)
}

impl From<ureq::Error> for NetError {
    fn from(e: ureq::Error) -> Self {
        use ureq::Error as E;
        let kind = match e {
            E::Io(io) => return io.into(),
            E::Rustls(tls) => return tls.into(),
            E::Other(inner) => match inner.downcast::<NetError>() {
                Ok(own) => return *own,
                Err(other) => return NetError::new(NetKind::Protocol, other.to_string()),
            },
            E::Timeout(_) => NetKind::Timeout,
            E::HostNotFound => NetKind::Dns,
            E::ConnectionFailed => NetKind::Lost,
            E::Tls(_) => NetKind::Tls,
            E::BadUri(_) | E::Http(_) | E::InvalidProxyUrl | E::RequireHttpsOnly(_) | E::TlsRequired => NetKind::Local,
            _ => NetKind::Protocol,
        };
        NetError::new(kind, e.to_string())
    }
}
