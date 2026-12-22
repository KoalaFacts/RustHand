//! One HTTP request at a time, over `ureq`: every status is an answer, and a call can be cut from another thread.

use crate::brand;
use crate::errors::{NetError, NetKind};
use crate::net::{self, Abort};
use crate::pyjson;
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig};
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
    let limit = Some(request.timeout);
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(net::crypto_provider())
        .build();
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .proxy(net::proxy_for(request.url))
        .tls_config(tls)
        // a POST that is redirected would be repeated as a GET: its answer is the redirect
        .max_redirects(if request.body.is_some() { 0 } else { 10 })
        .max_redirects_will_error(false)
        .timeout_connect(limit)
        .timeout_per_read(limit)
        .timeout_per_write(limit)
        .build()
        .into();
    if let Some(abort) = request.abort {
        let agent = agent.clone();
        abort.on_abort(move || agent.clone().shutdown());
    }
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
    // the reader keeps the connection; the agent goes with it so that an abort still finds it
    let body = Body { reader: response.into_body().into_reader(), _agent: agent };
    Ok(Response { status, headers: Headers(headers), body: Box::new(BufReader::with_capacity(16 * 1024, body)) })
}

struct Body {
    reader: ureq::BodyReader<'static>,
    _agent: Agent,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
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
