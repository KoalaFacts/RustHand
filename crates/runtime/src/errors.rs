//! What can go wrong with a model call, in types the agent loop decides on, and in words the person can act on.

use crate::pyjson;
use crate::util::{clip, random_between};
use serde_json::Value;
use std::fmt;
use std::io;

pub const RETRY_DELAY_S: f64 = 0.2;
pub const CONNECTION_RETRY_DELAY_S: f64 = 5.0;
/// Attempts at an address on this machine that refuses, before the turn says so.
pub const LOCAL_REFUSED_TRIES: u32 = 3;
pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

/// Error codes that retrying cannot fix (Sign in with ChatGPT errors-and-recovery, plus API quota exhaustion).
const NON_RETRYABLE_CODES: &[&str] = &[
    USAGE_LIMIT_CODE,
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
    "insufficient_quota",
    "quota_exceeded",
    "usage_limit_reached",
    "billing_hard_limit_reached",
    "invalid_api_key",
    "authentication_error",
    "permission_error",
    "invalid_request_error",
    "context_length_exceeded",
    "model_not_found",
    "content_policy_violation",
];

pub fn non_retryable(code: Option<&str>) -> bool {
    code.is_some_and(|c| NON_RETRYABLE_CODES.contains(&c))
}

macro_rules! pattern {
    ($name:ident, $re:expr) => {
        static $name: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new($re).expect("a valid pattern"));
    };
}
pub(crate) use pattern;

// The APIs' answers to a tool call without a result (Messages, Responses, Chat Completions).
pattern!(
    UNPAIRED,
    "(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|\
     must be followed by tool messages responding to each|number of function response parts|\
     not the same number of function calls and responses"
);

/// Whether an error says a tool call in the transcript has no result.
pub fn unpaired(body: &str) -> bool {
    UNPAIRED.is_match(body)
}

/// An API call that failed for good. `status` 0: no answer at all (the connection, not the service).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelError {
    pub status: u16,
    pub body: String,
    pub code: Option<String>,
    /// Seconds spent waiting between retries before giving up.
    pub retried_s: f64,
}

impl ModelError {
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        ModelError { status, code: error_code(&body), body, retried_s: 0.0 }
    }

    /// Whether this answer means the API did not accept the transcript as the model edited it.
    pub fn rejects_transcript_edit(&self) -> bool {
        pattern!(CONTENT, r"(?i)\b(?:messages|input)(?:\[\d+\]|\.\d+)\.content\b");
        pattern!(SCHEMA, r"(?i)\b(?:missing field|invalid type|unknown variant|unknown field)\b");
        match self.status {
            400 => true,
            422 => {
                // Only content-schema diagnostics identify the edited history, not tool definitions or settings.
                let message = error_detail(&self.body);
                CONTENT.is_match(&message) && SCHEMA.is_match(&message)
            }
            // A gateway can accept the HTTP request and reject its tool history inside the stream.
            200 if matches!(self.code.as_deref(), Some("validation_error" | "invalid_request_error")) => {
                let message = error_detail(&self.body);
                message.to_lowercase().contains("no tool call found for function call output") || unpaired(&message)
            }
            _ => false,
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.status != 0 {
            write!(f, "HTTP {}: ", self.status)?;
        }
        f.write_str(clip(&self.body, 2000))
    }
}

impl std::error::Error for ModelError {}

/// The kinds of connection trouble that are treated differently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetKind {
    Refused,
    Dns,
    Timeout,
    /// The connection was reset, aborted or closed.
    Lost,
    /// No route: the network or the host is down.
    Unreachable,
    /// The server's certificate was not accepted; trying again cannot help.
    Certificate,
    Tls,
    /// Something that is not HTTP (or not a WebSocket) answered.
    Protocol,
    /// A local input/output problem, not the network's.
    Local,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NetError {
    pub kind: NetKind,
    pub message: String,
}

impl NetError {
    pub fn new(kind: NetKind, message: impl Into<String>) -> Self {
        NetError { kind, message: message.into() }
    }

    /// A connection that may come back by itself: worth waiting for without a limit.
    pub fn connection_failure(&self) -> bool {
        matches!(self.kind, NetKind::Refused | NetKind::Dns | NetKind::Lost | NetKind::Unreachable)
    }

    /// The network's problem rather than this machine's.
    pub fn network_error(&self) -> bool {
        self.kind != NetKind::Local
    }

    /// What went wrong, in words.
    pub fn problem(&self) -> String {
        match self.kind {
            NetKind::Timeout => "the service did not answer in time".into(),
            NetKind::Refused => "the connection was refused (is the service running at that address?)".into(),
            NetKind::Dns => "the service's address could not be found (DNS); check the network or api_base".into(),
            NetKind::Unreachable | NetKind::Certificate | NetKind::Tls => {
                format!("could not reach the service: {}", self.message)
            }
            NetKind::Lost | NetKind::Protocol if self.message.is_empty() => "the connection failed".into(),
            NetKind::Lost | NetKind::Protocol => format!("the connection failed ({})", self.message),
            NetKind::Local => self.message.clone(),
        }
    }

    /// A connection refused by an address on this machine (localhost, 127.x, ::1): nothing listens there.
    pub fn refused_here(&self, api_base: &str) -> bool {
        let host = url_host(api_base);
        self.kind == NetKind::Refused
            && (matches!(host.as_str(), "localhost" | "::1" | "0.0.0.0") || host.starts_with("127."))
    }
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for NetError {}

impl From<io::Error> for NetError {
    fn from(e: io::Error) -> Self {
        use io::ErrorKind as K;
        let kind = match e.kind() {
            K::ConnectionRefused => NetKind::Refused,
            K::TimedOut | K::WouldBlock => NetKind::Timeout,
            K::ConnectionReset | K::ConnectionAborted | K::BrokenPipe | K::NotConnected | K::UnexpectedEof => {
                NetKind::Lost
            }
            K::NetworkDown | K::NetworkUnreachable | K::HostUnreachable | K::AddrNotAvailable => NetKind::Unreachable,
            // rustls reports a broken or refused handshake as invalid data
            K::InvalidData => match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
                Some(tls) => return NetError::from(tls.clone()),
                None => NetKind::Protocol,
            },
            // a body reader wraps what is not input/output (bad framing, a silent peer)
            _ if e.get_ref().is_some_and(|inner| inner.is::<ureq::Error>()) => {
                let inner = e.into_inner().and_then(|inner| inner.downcast::<ureq::Error>().ok());
                return inner.map_or(NetError::new(NetKind::Protocol, ""), |e| (*e).into());
            }
            _ if is_lookup_failure(&e) => NetKind::Dns,
            _ => NetKind::Local,
        };
        NetError::new(kind, e.to_string())
    }
}

/// Whether a host name could not be found. The standard library has no error kind for it: Unix systems are told by
/// its message, Windows by the codes of its name service (WSAHOST_NOT_FOUND to WSANO_DATA).
fn is_lookup_failure(e: &io::Error) -> bool {
    match e.raw_os_error() {
        Some(code) if cfg!(windows) => (11001..=11004).contains(&code),
        _ => e.to_string().starts_with("failed to lookup address information"),
    }
}

impl From<rustls::Error> for NetError {
    fn from(e: rustls::Error) -> Self {
        let kind = match e {
            rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented => NetKind::Certificate,
            _ => NetKind::Tls,
        };
        NetError::new(kind, e.to_string())
    }
}

/// An API answered with an error status. The agent turns it into a [`ModelError`] and decides on retries.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpStatusError {
    pub status: u16,
    pub body: String,
    pub retry_after: Option<f64>,
}

/// The stream reported a failure (`response.failed` or an `error` event) after the HTTP 200.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamFailure {
    pub code: Option<String>,
    pub body: String,
    pub retry_after: Option<f64>,
}

impl StreamFailure {
    pub fn new(code: Option<String>, body: impl Into<String>) -> Self {
        let body = body.into();
        let retry_after = pyjson::loads(&body).ok().and_then(|data| {
            let error = if crate::util::truthy(&data["error"]) { &data["error"] } else { &data };
            let ms = &error["retry_after_ms"];
            let ms = ms.as_f64().or_else(|| ms.as_str()?.trim().parse().ok())?;
            wait_seconds(ms / 1000.0)
        });
        StreamFailure { code, body, retry_after }
    }

    /// A failure reported as a JSON `error` object, whose code may be under `code` or `type`.
    pub fn from_error(error: &Value, with_type: bool) -> Self {
        let code = code_text(&error["code"]).or_else(|| if with_type { code_text(&error["type"]) } else { None });
        StreamFailure::new(code, pyjson::dumps(&serde_json::json!({ "error": error })))
    }
}

/// Everything that ends one attempt at a model call.
#[derive(Clone, Debug, PartialEq)]
pub enum CallError {
    /// The person stopped the turn (`Agent::cancel` from another thread).
    Cancelled,
    Status(HttpStatusError),
    Stream(StreamFailure),
    /// The stream ended before its final event; the request did not succeed.
    Interrupted(String),
    Network(NetError),
    /// An answer that is not the JSON it should be.
    Unreadable(String),
    /// No usable credentials: the person has to sign in.
    NeedLogin(String),
    /// A sign-in or refresh problem that may pass.
    Auth(String),
    /// Decided: this is what the turn ends with.
    Model(ModelError),
}

impl CallError {
    pub fn status(status: u16, body: impl Into<String>) -> Self {
        CallError::Status(HttpStatusError { status, body: body.into(), retry_after: None })
    }

    /// The exception's name in upstream, which the call trace records.
    pub fn type_name(&self) -> &'static str {
        match self {
            CallError::Cancelled => "Cancelled",
            CallError::Status(_) => "HTTPStatusError",
            CallError::Stream(_) => "StreamFailure",
            CallError::Interrupted(_) => "StreamInterrupted",
            CallError::Network(e) => match e.kind {
                NetKind::Timeout => "TimeoutError",
                NetKind::Lost => "ConnectionError",
                NetKind::Protocol => "HTTPException",
                NetKind::Local => "OSError",
                _ => "URLError",
            },
            CallError::Unreadable(_) => "JSONDecodeError",
            CallError::NeedLogin(_) => "NeedLogin",
            CallError::Auth(_) => "AuthError",
            CallError::Model(_) => "ModelError",
        }
    }

    /// What went wrong with a connection, in words.
    pub fn connection_problem(&self) -> String {
        match self {
            CallError::Interrupted(_) => "the connection was cut before the reply was finished".into(),
            CallError::Network(e) => e.problem(),
            other => other.to_string(),
        }
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Cancelled => f.write_str("cancelled"),
            CallError::Status(e) => write!(f, "HTTP {}", e.status),
            CallError::Stream(e) => {
                write!(f, "{}: {}", e.code.as_deref().unwrap_or("error"), clip(&e.body, 2000))
            }
            CallError::Network(e) => e.fmt(f),
            CallError::Model(e) => e.fmt(f),
            CallError::Interrupted(m) | CallError::Unreadable(m) | CallError::NeedLogin(m) | CallError::Auth(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for CallError {}

impl From<NetError> for CallError {
    fn from(e: NetError) -> Self {
        CallError::Network(e)
    }
}

impl From<ModelError> for CallError {
    fn from(e: ModelError) -> Self {
        CallError::Model(e)
    }
}

impl From<StreamFailure> for CallError {
    fn from(e: StreamFailure) -> Self {
        CallError::Stream(e)
    }
}

/// Another process is currently running a turn in this session directory.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionBusy(pub String);

impl fmt::Display for SessionBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session {} is already running in another RustHand process", self.0)
    }
}

impl std::error::Error for SessionBusy {}

/// The lowercase host name in a URL, without brackets around an IPv6 address; empty when there is none.
pub fn url_host(url: &str) -> String {
    let Some((_, rest)) = url.split_once("//") else { return String::new() };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host.split(':').next().unwrap_or_default(),
    };
    host.to_lowercase()
}

/// An error code as text; services send strings, and some send numbers.
fn code_text(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
        _ => None,
    }
}

/// The code in a service's error body: `error.code`, `error.type`, a plain `error` string, or `code`.
pub fn error_code(body: &str) -> Option<String> {
    let data = pyjson::loads(body).ok()?;
    let map = data.as_object()?;
    match map.get("error") {
        Some(err @ Value::Object(_)) => code_text(&err["code"]).or_else(|| code_text(&err["type"])),
        Some(Value::String(s)) => Some(s.clone()),
        _ => map.get("code").and_then(code_text),
    }
}

/// Some gateways report image validation as an HTTP 200 stream with an unknown error code.
pub fn image_input_error(body: &str) -> bool {
    pattern!(
        IMAGE,
        r"(?i)input_image image_url normalization error|\binvalid_image(?:_[a-z]+)?\b|\binvalid image\b|\bimage data\b.*\b(?:invalid|valid image|decode)\b"
    );
    IMAGE.is_match(body)
}

fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The message inside a service's error body: {"error": {"message"}} (OpenAI, Anthropic, most gateways), a list of
/// those (Google), {"message"} or {"detail"}; an HTML page by its title; anything else as it came, cut short.
pub fn error_detail(body: &str) -> String {
    pattern!(TITLE, "(?is)<title>(.*?)</title>");
    pattern!(TAG, "<[^>]+>");
    let text = body.trim();
    if let Some(message) = pyjson::loads(text).ok().and_then(|data| message_in(&data)) {
        return message;
    }
    if let Some(title) = TITLE.captures(text) {
        return clip(title[1].trim(), 200).to_string();
    }
    let plain = squeeze(&TAG.replace_all(text, " "));
    if plain.is_empty() {
        return "no details".into();
    }
    clip(&plain, 400).to_string()
}

fn message_in(data: &Value) -> Option<String> {
    let data = match data {
        Value::Array(items) if !items.is_empty() => &items[0],
        other => other,
    };
    let map = data.as_object()?;
    let inner = map.get("error").unwrap_or(data);
    if let Value::String(s) = inner {
        return Some(innermost(s));
    }
    if inner.is_object() {
        for key in ["message", "detail", "error_description"] {
            if let Some(s) = inner[key].as_str().filter(|s| !s.trim().is_empty()) {
                return Some(innermost(s));
            }
        }
    }
    map.get("detail")?.as_str().map(innermost)
}

/// A gateway (LiteLLM, say) puts the service's whole error body inside its own message: "litellm.APIError: …
/// {"error": {"message": "You have exceeded your monthly quota"}} … model group failed". The service's message is
/// the one that says what is wrong.
fn innermost(message: &str) -> String {
    if let Some(start) = message.find('{') {
        let mut values = serde_json::Deserializer::from_str(&message[start..]).into_iter::<Value>();
        if let Some(Ok(inner @ (Value::Object(_) | Value::Array(_)))) = values.next() {
            let deeper = error_detail(&pyjson::dumps(&inner));
            if deeper != "no details" && !deeper.starts_with('{') {
                return deeper;
            }
        }
    }
    clip(&squeeze(message), 400).to_string()
}

/// Seconds before retry number `attempt` (from 0): doubling, with a little jitter.
pub fn retry_delay(attempt: u32, base: f64) -> f64 {
    base * 2f64.powi(attempt.min(32) as i32) * random_between(0.9, 1.1)
}

/// A `Retry-After` header, in seconds from now: a number or an HTTP date.
pub fn retry_after(value: Option<&str>) -> Option<f64> {
    let raw = value?.trim();
    match raw.parse::<f64>() {
        Ok(seconds) => wait_seconds(seconds),
        Err(_) => {
            let at = httpdate::parse_http_date(raw).ok()?;
            Some(at.duration_since(std::time::SystemTime::now()).map_or(0.0, |d| d.as_secs_f64()))
        }
    }
}

fn wait_seconds(seconds: f64) -> Option<f64> {
    seconds.is_finite().then(|| seconds.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_services_own_message_is_found() {
        let wrapped = json!({"error": {"message": "litellm.APIError: APIError: OpenAIException - {\"error\":{\"message\":\
            \"You have exceeded your monthly quota\",\"code\":\"quota_exceeded\"}}\n\n\nLiteLLM: model group \
            'gw/gpt@x' failed with the error above. No fallback was attempted."}});
        for (body, want) in [
            (json!({"error": {"message": "Incorrect API key"}}).to_string(), "Incorrect API key"),
            (
                json!([{"error": {"message": "User location is not supported."}}]).to_string(),
                "User location is not supported.",
            ),
            (wrapped.to_string(), "You have exceeded your monthly quota"),
            (json!({"error": "plain  words"}).to_string(), "plain words"),
            (json!({"detail": "gone"}).to_string(), "gone"),
            ("<html><head><title>502 Bad Gateway</title></head><body>nginx</body></html>".into(), "502 Bad Gateway"),
            ("<p>try\n<b>later</b></p>".into(), "try later"),
            ("  ".into(), "no details"),
        ] {
            assert_eq!(error_detail(&body), want);
        }
    }

    #[test]
    fn codes_are_read_from_every_shape() {
        for (body, want) in [
            (r#"{"error": {"code": "a", "type": "b"}}"#, Some("a")),
            (r#"{"error": {"code": null, "type": "b"}}"#, Some("b")),
            (r#"{"error": {"code": 402}}"#, Some("402")),
            (r#"{"error": "invalid_grant"}"#, Some("invalid_grant")),
            (r#"{"code": "c"}"#, Some("c")),
            ("[1]", None),
            ("not json", None),
        ] {
            assert_eq!(error_code(body).as_deref(), want);
        }
        assert!(non_retryable(Some("insufficient_quota")) && !non_retryable(Some("402")) && !non_retryable(None));
    }

    #[test]
    fn retry_after_accepts_dates_and_rejects_nonfinite_values() {
        let http = |offset: i64| {
            let at =
                std::time::UNIX_EPOCH + std::time::Duration::from_secs((crate::util::now() as i64 + offset) as u64);
            retry_after(Some(&httpdate::fmt_http_date(at)))
        };
        assert!((http(600).unwrap() - 600.0).abs() < 2.0);
        assert_eq!(http(-100), Some(0.0));
        assert_eq!(retry_after(Some("0")), Some(0.0));
        assert_eq!(retry_after(Some("2.5")), Some(2.5));
        for bad in [Some("nan"), Some("inf"), Some("invalid"), None] {
            assert_eq!(retry_after(bad), None);
        }
        let failure = |body: &str| StreamFailure::new(Some("busy".into()), body).retry_after;
        assert_eq!(failure(r#"{"error":{"retry_after_ms":0}}"#), Some(0.0));
        assert_eq!(failure(r#"{"error":{"retry_after_ms":650000}}"#), Some(650.0));
        assert_eq!(failure(r#"{"error":{}}"#), None);
    }

    #[test]
    fn delays_double_with_jitter() {
        for attempt in 0..5 {
            let mid = 0.2 * 2f64.powi(attempt as i32);
            let d = retry_delay(attempt, RETRY_DELAY_S);
            assert!(d >= mid * 0.9 && d <= mid * 1.1);
        }
    }

    #[test]
    fn a_rejected_edit_is_told_from_other_errors() {
        let rejects = |status, body: &str| ModelError::new(status, body).rejects_transcript_edit();
        assert!(rejects(400, "anything"));
        assert!(rejects(422, r#"{"error": {"message": "messages[3].content: invalid type: map"}}"#));
        assert!(!rejects(422, r#"{"error": {"message": "tools[0].parameters: invalid type: map"}}"#));
        let stream = |code: &str, msg: &str| json!({"error": {"code": code, "message": msg}}).to_string();
        assert!(rejects(
            200,
            &stream("validation_error", "No tool call found for function call output with call_id x")
        ));
        assert!(rejects(200, &stream("invalid_request_error", "No tool output found for function call c1")));
        assert!(!rejects(200, &stream("server_error", "No tool output found for function call c1")));
        assert!(!rejects(500, "x"));
    }

    #[test]
    fn image_errors_are_recognised() {
        for body in [
            "input_image image_url normalization error: must be a base64 data URL",
            "The image data you provided does not represent a valid image.",
            "invalid_image_url",
        ] {
            assert!(image_input_error(body));
        }
        assert!(!image_input_error("image service temporarily unavailable"));
    }

    #[test]
    fn network_problems_are_sorted() {
        let from = |k: io::ErrorKind| NetError::from(io::Error::from(k));
        assert!(from(io::ErrorKind::ConnectionRefused).refused_here("http://127.0.0.1:4000/v1"));
        assert!(from(io::ErrorKind::ConnectionRefused).refused_here("http://[::1]:4000"));
        assert!(!from(io::ErrorKind::ConnectionRefused).refused_here("https://example.com"));
        assert!(from(io::ErrorKind::ConnectionReset).connection_failure());
        let timeout = from(io::ErrorKind::TimedOut);
        assert!(!timeout.connection_failure() && timeout.network_error());
        assert!(!from(io::ErrorKind::PermissionDenied).network_error());
        let lookup = std::net::ToSocketAddrs::to_socket_addrs(&("no-such-host.invalid", 80)).unwrap_err();
        assert_eq!(NetError::from(lookup).kind, NetKind::Dns);
        assert_eq!(url_host("https://user:pw@API.example.com:8443/v1?x"), "api.example.com");
        assert_eq!(url_host("nothing"), "");
        let long = ModelError::new(500, "x".repeat(3000)).to_string();
        assert_eq!(long.len(), 2000 + "HTTP 500: ".len());
    }
}
