//! Sign in with ChatGPT: OpenAI's documented self-serve flow for open-source, locally run apps; and saved API keys.
//!
//! Docs: developers.openai.com/siwc/token-sharing-open-source (sign-in, token-reference, errors-and-recovery). The
//! first sign-in registers this app with `client_id=dynamic_agent_client`; OpenAI returns an issued client ID bound to
//! the user and workspace, which every later sign-in and refresh uses. The access token is a Bearer token for the
//! normal `api.openai.com/v1/responses` endpoint and draws on the user's ChatGPT plan usage.
//!
//! Credentials live in `auth.json` in the data directory, written atomically and readable only by their owner. Tokens
//! are never logged or printed.

use crate::brand;
use crate::errors::{error_code, CallError, NetError};
use crate::http::{self, Request};
use crate::pyjson::{self, dumps_with, Style};
use crate::util::{self, now, py_str, random_bytes, truthy};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

const AGENT_NAME: &str = "RustHand";
const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const RESOURCE: &str = "https://api.openai.com/v1";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const USAGE_URL: &str = "https://chatgpt.com/settings/usage";
/// Points the sign-in at another server, for tests.
const AUTH_BASE_ENV: &str = "RUSTHAND_AUTH_BASE";
/// Refresh this close to expiry so no request starts with a token about to lapse.
const REFRESH_MARGIN_S: f64 = 300.0;
const TIMEOUT: Duration = Duration::from_secs(60);
/// Refresh errors after which the token set is unusable: clear it and sign in again with the issued client ID.
const TERMINAL_REFRESH_ERRORS: &[&str] = &[
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// A sign-in or refresh problem.
#[derive(Clone, Debug, PartialEq)]
pub enum AuthError {
    /// No usable credentials: the person has to sign in.
    NeedLogin(String),
    /// Anything else; it may pass.
    Failed(String),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (AuthError::NeedLogin(m) | AuthError::Failed(m)) = self;
        f.write_str(m)
    }
}

impl std::error::Error for AuthError {}

impl From<AuthError> for CallError {
    fn from(e: AuthError) -> Self {
        match e {
            AuthError::NeedLogin(m) => CallError::NeedLogin(m),
            AuthError::Failed(m) => CallError::Auth(m),
        }
    }
}

fn failed<T>(why: impl Into<String>) -> Result<T, AuthError> {
    Err(AuthError::Failed(why.into()))
}

fn not_signed_in() -> AuthError {
    AuthError::NeedLogin(format!("not signed in with ChatGPT; run `{} login`", brand::COMMAND))
}

/// Why a small JSON request to a sign-in service failed.
#[derive(Debug)]
pub(crate) enum FormError {
    Status(u16, String),
    Net(NetError),
    Unreadable(String),
}

impl FormError {
    /// In a few words, for a message in brackets.
    pub(crate) fn reason(&self) -> String {
        match self {
            FormError::Status(status, body) => {
                format!("HTTP {status}, {}", error_code(body).as_deref().unwrap_or("no error code"))
            }
            FormError::Net(e) => e.problem(),
            FormError::Unreadable(why) => format!("the answer was not JSON: {why}"),
        }
    }
}

fn answer(sent: Result<http::Response, NetError>) -> Result<Value, FormError> {
    let response = sent.map_err(FormError::Net)?;
    let (status, ok) = (response.status, response.ok());
    let text = response.text().map_err(FormError::Net)?;
    match text.trim() {
        _ if !ok => Err(FormError::Status(status, text)),
        "" => Ok(json!({})),
        text => pyjson::loads(text).map_err(|e| FormError::Unreadable(e.to_string())),
    }
}

pub(crate) fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Value, FormError> {
    let body = urlencode(fields);
    let headers = vec![
        ("Content-Type".into(), "application/x-www-form-urlencoded".into()),
        ("Accept".into(), "application/json".into()),
    ];
    answer(http::send(Request { url, headers, body: Some(body.as_bytes()), timeout: TIMEOUT, abort: None }))
}

pub(crate) fn get_json(url: &str, headers: Vec<(String, String)>, timeout: Duration) -> Result<Value, FormError> {
    let accept = ("Accept".to_string(), "application/json".to_string());
    answer(http::get(url, [vec![accept], headers].concat(), timeout))
}

/// `application/x-www-form-urlencoded` text.
pub fn urlencode(fields: &[(&str, &str)]) -> String {
    let quote = |s: &str| {
        s.bytes().fold(String::new(), |mut out, b| {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(b as char),
                b' ' => out.push('+'),
                b => out += &format!("%{b:02X}"),
            }
            out
        })
    };
    fields.iter().map(|(k, v)| format!("{}={}", quote(k), quote(v))).collect::<Vec<_>>().join("&")
}

fn urldecode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 2;
            }
            (b'+', _) => out.push(b' '),
            (b, _) => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn b64url(data: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(data)
}

fn jwt_claims(token: &str) -> Result<Value, AuthError> {
    let read = || -> Result<Value, String> {
        let payload = token.split('.').nth(1).ok_or("no payload")?.trim_end_matches('=');
        http::json(&URL_SAFE_NO_PAD.decode(payload).map_err(|e| e.to_string())?)
    };
    read().or_else(|e| failed(format!("malformed ID token ({e})")))
}

/// Holds a lock file; other processes (and other holders in this one) wait until it is dropped.
struct Locked(File);

impl Drop for Locked {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// `auth.json`: `{"active": <subject>, "accounts": {<subject>: record}, "api_keys": {<variable>: key}}`, plus a
/// stable per-install host ID.
#[derive(Clone, Debug)]
pub struct Store {
    pub root: PathBuf,
    pub path: PathBuf,
    /// The sign-in service.
    pub auth_base: String,
}

impl Default for Store {
    fn default() -> Self {
        Store::new(&brand::home())
    }
}

impl Store {
    pub fn new(root: &Path) -> Store {
        let base = std::env::var(AUTH_BASE_ENV).ok().filter(|v| !v.is_empty());
        let base = base.unwrap_or_else(|| "https://auth.openai.com".into());
        Store { root: root.into(), path: root.join("auth.json"), auth_base: base.trim_end_matches('/').into() }
    }

    pub fn load(&self) -> Result<Map<String, Value>, AuthError> {
        let data = match util::read_json(&self.path) {
            Ok(None) => Map::new(),
            Ok(Some(Value::Object(data))) => data,
            Ok(Some(_)) => return failed(format!("{} is not a JSON object", self.path.display())),
            Err(e) => return failed(format!("{} could not be read ({e})", self.path.display())),
        };
        let mut data = data;
        data.entry("active").or_insert(Value::Null);
        data.entry("accounts").or_insert(json!({}));
        Ok(data)
    }

    fn write_private(&self, path: &Path, text: &str) -> Result<(), AuthError> {
        let write = || -> io::Result<()> {
            self.make_root()?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            util::replace(&tmp, path)
        };
        write().or_else(|e| failed(format!("{} could not be written ({e})", path.display())))
    }

    fn make_root(&self) -> io::Result<()> {
        if !self.root.is_dir() {
            std::fs::create_dir_all(&self.root)?;
            brand::make_private(&self.root);
        }
        Ok(())
    }

    pub fn save(&self, data: &Map<String, Value>) -> Result<(), AuthError> {
        let style = Style { indent: Some(1), ..Style::default() };
        self.write_private(&self.path, &(dumps_with(&Value::Object(data.clone()), style) + "\n"))
    }

    /// Opaque, stable, per-install ID (urn:uuid form), created once before the first sign-in.
    pub fn host_id(&self) -> Result<String, AuthError> {
        let path = self.root.join("host_id");
        if let Ok(value) = std::fs::read_to_string(&path) {
            if value.trim().starts_with("urn:uuid:") {
                return Ok(value.trim().to_string());
            }
        }
        let value = format!("urn:uuid:{}", util::uuid_text(&util::uuid4_hex()).unwrap_or_default());
        self.write_private(&path, &(value.clone() + "\n"))?;
        Ok(value)
    }

    /// The signed-in account's record.
    pub fn active(&self) -> Result<Option<Value>, AuthError> {
        Ok(active_in(&self.load()?).cloned())
    }

    pub fn has_login(&self) -> bool {
        let account = self.active().ok().flatten().unwrap_or_default();
        truthy(&account["refresh_token"]) && truthy(&account["plan_usage"])
    }

    /// API keys saved with `rusthand login <provider>`, each under the name of the environment variable it stands in
    /// for (OPENAI_API_KEY, ANTHROPIC_API_KEY, ...).
    pub fn api_keys(&self) -> BTreeMap<String, String> {
        let data = self.load().unwrap_or_default();
        let keys = data.get("api_keys").and_then(Value::as_object).cloned().unwrap_or_default();
        let text = |v: Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
        keys.into_iter().filter_map(|(k, v)| Some((k, text(v)?))).collect()
    }

    /// Save a key under `name`, or remove it with `None`. Returns whether anything changed.
    pub fn set_api_key(&self, name: &str, value: Option<&str>) -> Result<bool, AuthError> {
        let _lock = self.lock()?;
        let mut data = self.load()?;
        let mut keys = data.get("api_keys").and_then(Value::as_object).cloned().unwrap_or_default();
        match value {
            Some(value) => {
                keys.insert(name.into(), value.into());
            }
            None if keys.shift_remove(name).is_none() => return Ok(false),
            None => {}
        }
        data.insert("api_keys".into(), keys.into());
        self.save(&data)?;
        Ok(true)
    }

    /// Serialize refreshes across processes: refresh tokens rotate, and a race invalidates one of them.
    fn lock(&self) -> Result<Locked, AuthError> {
        let open = || {
            self.make_root()?;
            let file = OpenOptions::new().create(true).append(true).open(self.root.join("auth.lock"))?;
            file.lock()?;
            Ok(Locked(file))
        };
        open().or_else(|e: io::Error| failed(format!("the sign-in could not be locked ({e})")))
    }

    /// A valid access token for the active account, refreshing it when it is near expiry (or when forced).
    pub fn access_token(&self, force_refresh: bool) -> Result<String, AuthError> {
        let token = |account: &Value| account["access_token"].as_str().map(String::from);
        let fresh = |account: &Value| account["expires_at"].as_f64().unwrap_or(0.0) - REFRESH_MARGIN_S > now();
        let usable = |account: &Value| truthy(&account["refresh_token"]);
        let account = self.active()?.filter(usable).ok_or_else(not_signed_in)?;
        let seen = token(&account);
        if let (false, true, Some(token)) = (force_refresh, fresh(&account), &seen) {
            return Ok(token.clone());
        }
        let _lock = self.lock()?;
        let mut data = self.load()?; // another process may have refreshed while we waited
        let account = active_in(&data).filter(|a| usable(a)).cloned().ok_or_else(not_signed_in)?;
        if let Some(current) = token(&account) {
            if fresh(&account) && (!force_refresh || Some(&current) != seen.as_ref()) {
                return Ok(current);
            }
        }
        let text = |key: &str| account[key].as_str().unwrap_or_default();
        let sent = post_form(
            &format!("{}/api/accounts/oauth/token", self.auth_base),
            &[
                ("grant_type", "refresh_token"),
                ("client_id", text("client_id")),
                ("refresh_token", text("refresh_token")),
                ("resource", RESOURCE),
            ], // no scope: keep the grant
        );
        let answer = match sent {
            Ok(answer) => answer,
            Err(e) => {
                if let FormError::Status(_, body) = &e {
                    if let Some(code) = error_code(body).filter(|c| TERMINAL_REFRESH_ERRORS.contains(&c.as_str())) {
                        clear_tokens(&mut data);
                        self.save(&data)?;
                        return Err(AuthError::NeedLogin(format!(
                            "the ChatGPT sign-in is no longer valid ({code}); run `{} login`",
                            brand::COMMAND
                        )));
                    }
                }
                return failed(format!("token refresh failed ({})", e.reason()));
            }
        };
        let mut account = account;
        apply_token_response(&mut account, &answer)?;
        let token = token(&account).unwrap_or_default();
        set_active(&mut data, account);
        self.save(&data)?;
        Ok(token)
    }
}

fn active_in(data: &Map<String, Value>) -> Option<&Value> {
    data.get("accounts")?.get(data.get("active")?.as_str()?)
}

fn set_active(data: &mut Map<String, Value>, account: Value) {
    if let Some(subject) = data.get("active").and_then(Value::as_str).map(String::from) {
        data["accounts"][subject] = account;
    }
}

fn clear_tokens(data: &mut Map<String, Value>) {
    let Some(mut account) = active_in(data).cloned() else { return };
    if let Some(account) = account.as_object_mut() {
        for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
            account.shift_remove(key);
        }
    }
    set_active(data, account);
}

/// Replace access token, expiry, scopes and (rotated) refresh token together.
fn apply_token_response(account: &mut Value, token: &Value) -> Result<(), AuthError> {
    for field in ["access_token", "refresh_token", "expires_in"] {
        if !truthy(&token[field]) {
            return failed(format!("token response is missing {field}"));
        }
    }
    let lasts = &token["expires_in"];
    let Some(lasts) = lasts.as_f64().or_else(|| lasts.as_str()?.parse().ok()) else {
        return failed("token response has no valid expires_in");
    };
    let granted: Vec<Value> = token["scope"].as_str().unwrap_or("").split_whitespace().map(Value::from).collect();
    let scopes = if granted.is_empty() { account["scopes"].as_array().cloned().unwrap_or_default() } else { granted };
    account["access_token"] = token["access_token"].clone();
    account["refresh_token"] = token["refresh_token"].clone();
    account["token_type"] = token["token_type"].as_str().filter(|t| !t.is_empty()).unwrap_or("Bearer").into();
    account["expires_at"] = (now() + lasts).into();
    account["plan_usage"] = scopes.iter().any(|s| s == PLAN_SCOPE).into();
    account["scopes"] = scopes.into();
    account["saved_at"] = util::utc_time(now(), "%Y-%m-%dT%H:%M:%SZ").into();
    if truthy(&token["id_token"]) {
        account["id_token"] = token["id_token"].clone();
    }
    Ok(())
}

type Query = BTreeMap<String, String>;

/// Loopback listener for the browser redirect. It is started before the browser opens.
struct Callback {
    address: SocketAddr,
    done: Receiver<Query>,
    stop: Arc<AtomicBool>,
}

impl Callback {
    fn start(state: String, port: u16) -> io::Result<Callback> {
        // only the port may vary: the address is always 127.0.0.1, never localhost
        let listener = TcpListener::bind(("127.0.0.1", port)).or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
        let address = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, done) = channel();
        let stopping = stop.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = stream {
                    // browsers open connections they may never use: none may hold up the next
                    let (state, tx) = (state.clone(), tx.clone());
                    std::thread::spawn(move || answer_browser(stream, &state, &tx));
                }
            }
        });
        Ok(Callback { address, done, stop })
    }

    fn redirect_uri(&self) -> String {
        format!("http://{}{CALLBACK_PATH}", self.address)
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address); // wakes the listener
    }
}

fn answer_browser(stream: TcpStream, state: &str, done: &Sender<Query>) -> Option<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(&stream);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 || line.trim().is_empty() {
            break;
        }
    }
    let target = first.split_whitespace().nth(1)?;
    let page = |status: &str, text: &str| {
        let body = format!(
            "<!doctype html><meta charset=utf-8><title>{AGENT_NAME}</title>\
             <body style='font-family:system-ui;padding:3em'><p>{text}</p></body>"
        );
        let _ = write!(
            &stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{body}",
            body.len()
        );
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        page("404 Not Found", "Not found.");
        return None;
    }
    let mut q = Query::new();
    for (k, v) in query.split('&').filter_map(|pair| pair.split_once('=')).filter(|(_, v)| !v.is_empty()) {
        q.entry(urldecode(k)).or_insert(urldecode(v));
    }
    if q.get("state").map(String::as_str) != Some(state) {
        // validate state before anything else
        page("400 Bad Request", "This sign-in link does not match the pending RustHand sign-in.");
        return None;
    }
    if q.contains_key("error") {
        page("400 Bad Request", "ChatGPT was not connected. You can close this window.");
    } else if !q.contains_key("code") {
        page("400 Bad Request", "The callback did not contain an authorization code.");
        q = Query::from([("error".into(), "missing_code".into())]);
    } else {
        page("200 OK", "Signed in. You can close this window and return to the terminal.");
    }
    done.send(q).ok()
}

/// Validate the ID token's claims. It comes straight from the token endpoint over TLS, which OpenID Connect Core
/// (3.1.3.7) accepts in place of checking the signature.
fn check_id_token(id_token: &str, issuer: &str, client_id: &str, nonce: &str) -> Result<Value, AuthError> {
    let claims = jwt_claims(id_token)?;
    let audience = match &claims["aud"] {
        Value::Array(several) => several.iter().any(|a| a == client_id),
        one => one == client_id,
    };
    if claims["iss"] != issuer {
        return failed("ID token issuer does not match");
    }
    if !audience {
        return failed("ID token audience does not match the issued client ID");
    }
    if claims["exp"].as_f64().unwrap_or(0.0) < now() - 60.0 {
        return failed("ID token has expired");
    }
    if claims["nonce"] != nonce {
        return failed("ID token nonce does not match this sign-in");
    }
    if !claims["sub"].as_str().is_some_and(|s| !s.is_empty()) {
        return failed("ID token has no subject");
    }
    Ok(claims)
}

/// How a sign-in reaches the person.
pub struct LoginOptions<'a> {
    pub new_account: bool,
    pub port: u16,
    pub open_browser: &'a dyn Fn(&str),
    pub notify: &'a dyn Fn(&str),
    pub timeout: Duration,
}

impl Default for LoginOptions<'_> {
    fn default() -> Self {
        LoginOptions {
            new_account: false,
            port: DEFAULT_PORT,
            open_browser: &open_browser,
            notify: &|text| println!("{text}"),
            timeout: Duration::from_secs(600),
        }
    }
}

/// Open an address in the person's browser. Nothing happens when there is none: the address is printed as well.
pub fn open_browser(url: &str) {
    use std::process::{Command, Stdio};
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        ("rundll32.exe", &["url.dll,FileProtocolHandler"]) // no shell, so `&` in the address is safe
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    let quiet = Command::new(program)
        .args(args)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = quiet {
        std::thread::spawn(move || child.wait()); // collects the process when it ends
    }
}

/// Run the browser sign-in. Returns (account record, whether it is this account's first sign-in here).
pub fn login(store: &Store, options: &LoginOptions) -> Result<(Value, bool), AuthError> {
    let host_id = store.host_id()?;
    let existing = if options.new_account { None } else { store.active()? }.unwrap_or_default();
    let registered = existing["client_id"].as_str().filter(|id| !id.is_empty());
    let client_id = registered.unwrap_or(DYNAMIC_CLIENT_ID);
    let verifier = b64url(&random_bytes::<32>());
    let (state, nonce) = (b64url(&random_bytes::<32>()), b64url(&random_bytes::<32>()));
    let callback = match Callback::start(state.clone(), options.port) {
        Ok(callback) => callback,
        Err(e) => return failed(format!("the sign-in could not listen for the browser ({e})")),
    };
    let redirect_uri = callback.redirect_uri();
    let scope = format!("openid profile email offline_access resource.invoke {PLAN_SCOPE}");
    let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
    let mut params = vec![
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", &redirect_uri),
        ("scope", &scope),
        ("resource", RESOURCE),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("ext_agent_host_id", &host_id),
    ];
    match (registered, existing["email"].as_str()) {
        (Some(_), Some(email)) if !email.is_empty() => params.push(("login_hint", email)),
        (Some(_), _) => {}
        (None, _) => params.push(("agent_name_hint", AGENT_NAME)), // first registration only
    }
    let url = format!("{}/api/accounts/authorize?{}", store.auth_base, urlencode(&params));
    (options.notify)(&format!("Continue with ChatGPT in your browser. If it does not open, visit:\n{url}"));
    (options.open_browser)(&url);
    let Ok(result) = callback.done.recv_timeout(options.timeout) else {
        return failed("timed out waiting for the browser sign-in");
    };
    drop(callback);
    let given = |key: &str| result.get(key).map(String::as_str);
    if let Some(error) = given("error") {
        return failed(format!("ChatGPT sign-in was not completed ({error})"));
    }
    let issued = match (registered, given("client_id")) {
        (Some(own), Some(other)) if own != other => {
            return failed("the callback returned a different client ID than this registration; not saved");
        }
        (Some(own), _) => own,
        (None, Some(issued)) if issued != DYNAMIC_CLIENT_ID => issued,
        _ => return failed("registration incomplete: the callback did not contain an issued client ID"),
    };
    let token = post_form(
        &format!("{}/api/accounts/oauth/token", store.auth_base),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", issued),
            ("code", given("code").unwrap_or_default()),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
    )
    .or_else(|e| failed(format!("code exchange failed ({}); run `{} login` again", e.reason(), brand::COMMAND)))?;
    let Some(id_token) = token["id_token"].as_str().filter(|t| !t.is_empty()) else {
        return failed("token response did not contain an ID token");
    };
    let claims = check_id_token(id_token, &store.auth_base, issued, &nonce)?;
    let subject = py_str(&claims["sub"]);
    if registered.is_some() && truthy(&existing["subject"]) && existing["subject"] != subject.as_str() {
        return failed(format!(
            "signed in as a different account; use `{} login --new-account` to add it",
            brand::COMMAND
        ));
    }
    let _lock = store.lock()?;
    let mut data = store.load()?;
    let mut account = data["accounts"].get(&subject).cloned().unwrap_or_else(|| json!({}));
    let first = !truthy(&account["client_id"]);
    account["subject"] = subject.as_str().into();
    account["email"] = claims["email"].clone();
    account["issuer"] = claims["iss"].clone();
    account["client_id"] = issued.into();
    account["ext_agent_host_id"] = host_id.into();
    apply_token_response(&mut account, &token)?;
    data.insert("active".into(), subject.into());
    set_active(&mut data, account.clone());
    store.save(&data)?;
    Ok((account, first))
}

/// Revoke the refresh token, then clear the tokens. Keeps the issued client ID and the host ID. Returns whether
/// revocation was confirmed.
pub fn logout(store: &Store) -> Result<bool, AuthError> {
    let Some(account) = store.active()?.filter(|a| truthy(&a["refresh_token"])) else { return Ok(true) };
    let text = |key: &str| account[key].as_str().unwrap_or_default();
    let revoke = || -> Result<(), FormError> {
        let found = get_json(&format!("{}/.well-known/openid-configuration", store.auth_base), vec![], TIMEOUT)?;
        let Some(endpoint) = found["revocation_endpoint"].as_str() else {
            return Err(FormError::Unreadable("no revocation_endpoint".into()));
        };
        let fields =
            [("token", text("refresh_token")), ("token_type_hint", "refresh_token"), ("client_id", text("client_id"))];
        match post_form(endpoint, &fields) {
            Err(FormError::Unreadable(_)) => Ok(()), // accepted; what it says does not matter
            other => other.map(|_| ()),
        }
    };
    let mut revoked = false;
    for attempt in 1..=3 {
        match revoke() {
            Ok(()) => {
                revoked = true;
                break;
            }
            Err(FormError::Status(status, _)) if status < 500 => break,
            Err(_) if attempt < 3 => std::thread::sleep(Duration::from_secs(attempt)),
            Err(_) => {}
        }
    }
    let _lock = store.lock()?;
    let mut data = store.load()?;
    clear_tokens(&mut data);
    store.save(&data)?;
    Ok(revoked)
}

/// A model a credential may use.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub slug: String,
    pub name: String,
}

/// Models this credential may use, in the server's order. Plan sign-in returns {"models": [...]} with slug,
/// display_name and visibility (show only "list"); an API key returns the standard {"data": [{"id": ...}]}.
pub fn list_models(token: &str, api_base: &str, timeout: Duration) -> Result<Vec<Listed>, AuthError> {
    let url = format!("{}/models", api_base.trim_end_matches('/'));
    let data = get_json(&url, vec![("Authorization".into(), format!("Bearer {token}"))], timeout)
        .or_else(|e| failed(format!("the models could not be listed ({})", e.reason())))?;
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(String::from);
    if let Some(models) = data["models"].as_array() {
        let shown = models.iter().filter(|m| m.get("visibility").is_none_or(|v| v == "list"));
        let listed = |m: &Value| {
            let slug = text(&m["slug"])?;
            Some(Listed { name: text(&m["display_name"]).unwrap_or_else(|| slug.clone()), slug })
        };
        return Ok(shown.filter_map(listed).collect());
    }
    let ids = data["data"].as_array().into_iter().flatten().filter_map(|m| text(&m["id"]));
    Ok(ids.map(|id| Listed { name: id.clone(), slug: id }).collect())
}

/// The key named `variable`: from the environment, else the one saved under that name (auth.json).
pub fn api_key(store: &Store, variable: Option<&str>) -> Option<String> {
    let variable = variable.filter(|v| !v.is_empty())?;
    let set = std::env::var(variable).ok().filter(|v| !v.is_empty());
    set.or_else(|| store.api_keys().remove(variable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_are_encoded_and_decoded() {
        let text = urlencode(&[("a b", "é&=+/"), ("c", "~x")]);
        assert_eq!(text, "a+b=%C3%A9%26%3D%2B%2F&c=~x");
        assert_eq!(urldecode("%C3%A9%26+x%2"), "é& x%2");
    }

    #[test]
    fn an_id_token_must_be_for_this_sign_in() {
        let token = |claims: Value| format!("x.{}.y", b64url(claims.to_string().as_bytes()));
        let good = json!({"iss": "i", "aud": ["other", "c"], "exp": now() + 10.0, "nonce": "n", "sub": "s"});
        assert!(check_id_token(&token(good.clone()), "i", "c", "n").is_ok());
        for (key, value, word) in [
            ("iss", json!("x"), "issuer"),
            ("aud", json!("x"), "audience"),
            ("exp", json!(1), "expired"),
            ("nonce", json!("x"), "nonce"),
            ("sub", json!(""), "subject"),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(check_id_token(&token(bad), "i", "c", "n").unwrap_err().to_string().contains(word));
        }
        assert!(check_id_token("nonsense", "i", "c", "n").unwrap_err().to_string().starts_with("malformed"));
    }

    #[test]
    fn keys_are_saved_replaced_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(&dir.path().join("home"));
        assert!(store.api_keys().is_empty() && !store.has_login());
        assert!(store.set_api_key("A_KEY", Some("1")).unwrap());
        assert!(store.set_api_key("A_KEY", Some("2")).unwrap());
        assert!(!store.set_api_key("B_KEY", None).unwrap());
        assert_eq!(api_key(&store, Some("A_KEY")).as_deref(), Some("2"));
        assert_eq!(api_key(&store, None), None);
        assert!(store.set_api_key("A_KEY", None).unwrap());
        assert!(store.api_keys().is_empty());
        std::fs::write(&store.path, "{").unwrap();
        assert!(store.api_keys().is_empty() && store.active().is_err());
    }
}
