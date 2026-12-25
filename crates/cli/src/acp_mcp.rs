//! MCP servers that an ACP client supplies for one session, for as long as it is connected.
//!
//! The servers' addresses, headers and environments stay in this process. A session's folder holds their names, and how
//! `rusthand mcp`, run by the model from bash, reaches this process while it lives: a port of this machine and a secret
//! that means nothing afterwards. A name that a client once supplied never becomes a server of the person's own again.

use crate::mcp::{ask_kept, Client, McpError, Tools};
use crate::settings::{Config, Home};
use rusthand_runtime::brand;
use rusthand_runtime::net::Abort;
use rusthand_runtime::pyjson::{dumps, loads};
use rusthand_runtime::util::{read_json, truthy, uuid4_hex, write_json, FileLock};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MOST_SERVERS: usize = 64;
/// Calls at once, in one session.
const MOST_CALLS: usize = 32;
const LONGEST: Duration = Duration::from_secs(120);

fn marker(session: &Path) -> PathBuf {
    session.join(".state").join("acp-mcp.json")
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn failed<T>(why: &str) -> Result<T, McpError> {
    Err(McpError(why.into()))
}

fn is_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    name.len() <= 128 && name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(plain)
}

// ---- what a client asks for ------------------------------------------------------------------------------------------ //
/// The servers in `session/new` or `session/load` as this program's own specs, by name. What is wrong is said without
/// the values: they may hold secrets.
pub fn validate(raw: &Value, cwd: &Path, home: &Home) -> Result<Map<String, Value>, String> {
    let Some(raw) = raw.as_array().filter(|raw| raw.len() <= MOST_SERVERS) else {
        return Err(format!("mcpServers must be a list of at most {MOST_SERVERS} servers."));
    };
    let own = crate::mcp::servers(&home.load_settings());
    let mut out = Map::new();
    for item in raw {
        let Some(name) = item["name"].as_str().filter(|name| is_name(name)) else {
            return Err("MCP names must use letters, digits, underscore, dot or hyphen.".into());
        };
        if out.contains_key(name) || own.contains_key(name) {
            return Err("MCP server names must be unique and must not shadow global servers.".into());
        }
        let mut spec = match item.get("type").map_or(Some("stdio"), Value::as_str) {
            Some("http") => remote(item)?,
            Some("stdio") => process(item, cwd)?,
            _ => return Err("Only MCP stdio and Streamable HTTP are supported, not legacy SSE.".into()),
        };
        spec["_literal"] = true.into(); // a `${...}` in it is not ours to fill in
        out.insert(name.into(), spec);
    }
    Ok(out)
}

/// A list of name and value pairs as an object.
fn pairs(raw: &Value, fine: impl Fn(&str, &str) -> bool) -> Result<Map<String, Value>, String> {
    let Some(raw) = raw.as_array() else {
        return Err("MCP env/headers must be lists of name/value pairs.".into());
    };
    let mut out = Map::new();
    for pair in raw {
        match (pair["name"].as_str(), pair["value"].as_str()) {
            (Some(name), Some(value))
                if !name.is_empty()
                    && !out.contains_key(name)
                    && ![name, value].iter().any(|text| text.contains('\0'))
                    && fine(name, value) =>
            {
                out.insert(name.into(), value.into());
            }
            _ => return Err("Invalid MCP env/header pair.".into()),
        }
    }
    Ok(out)
}

fn remote(item: &Value) -> Result<Value, String> {
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c);
    let headers = pairs(&item["headers"], |name, value| name.chars().all(token) && !value.contains(['\r', '\n']))?;
    match item["url"].as_str().filter(|url| is_address(url)) {
        Some(url) => Ok(json!({"url": url, "headers": headers})),
        None => Err("MCP URLs must use HTTP(S), without userinfo or fragments.".into()),
    }
}

fn is_address(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    let place = rest.split(['/', '?']).next().unwrap_or_default();
    // the port follows the last colon, unless that is one of an IPv6 address
    let (host, port) = match place.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port),
        _ => (place, ""),
    };
    let scheme = scheme.to_ascii_lowercase();
    ["http", "https"].contains(&scheme.as_str())
        && !host.is_empty()
        && !place.contains('@')
        && !url.contains(|c: char| c == '#' || c.is_whitespace() || c.is_control())
        && (port.is_empty() || port.parse::<u16>().is_ok_and(|port| port != 0))
}

fn process(item: &Value, cwd: &Path) -> Result<Value, String> {
    let env = pairs(&item["env"], |name, _| !name.contains('='))?;
    let text = |v: &Value| v.as_str().is_some_and(|text| !text.contains('\0'));
    let args = item["args"].as_array().filter(|args| args.iter().all(text));
    match (&item["command"], args) {
        (command, Some(args)) if text(command) && command != "" => {
            Ok(json!({"command": command, "args": args, "env": env, "cwd": cwd.to_string_lossy()}))
        }
        _ => Err("MCP stdio servers require command, args and env.".into()),
    }
}

// ---- what a session's folder says ------------------------------------------------------------------------------------- //
/// The names a session's client supplies now, and those that one supplied before.
#[derive(Default)]
struct Binding {
    names: BTreeSet<String>,
    removed: BTreeSet<String>,
}

/// `None` for a session that no ACP client has had. `reconnect`: a client is about to bind it anew.
fn binding(session: &Path, reconnect: bool) -> Result<Option<Binding>, McpError> {
    let unreadable = || McpError("The session MCP binding is unreadable; reconnect the ACP client.".into());
    let names = |v: Option<&Value>| -> Result<BTreeSet<String>, McpError> {
        let all = match v {
            None => return Ok(BTreeSet::new()),
            Some(v) => v.as_array().ok_or_else(unreadable)?,
        };
        let name = |v: &Value| v.as_str().filter(|name| is_name(name)).map(String::from).ok_or_else(unreadable);
        all.iter().map(name).collect()
    };
    let info = read_json(&session.join("session.json")).map_err(|_| unreadable())?.unwrap_or_else(|| json!({}));
    let historic = info.get("acp_mcp_names");
    let known = match read_json(&marker(session)).map_err(|_| unreadable())? {
        Some(known) if known.is_object() => known,
        None if historic.is_none() => return Ok(None),
        None if reconnect => json!({"names": []}),
        _ => return Err(unreadable()),
    };
    let current = names(Some(&known["names"]))?;
    let mut removed = names(known.get("removed"))?;
    removed.extend(names(historic)?);
    removed.retain(|name| !current.contains(name));
    Ok(Some(Binding { names: current, removed }))
}

/// A fork has none of its session's servers, whose client is not its own, but knows their names: none of them may come to
/// mean a server of the person's own.
pub fn forget(session: &Path, fork: &Path) -> Result<(), McpError> {
    let Some(bound) = binding(session, true)? else { return Ok(()) };
    let wrong = |e: std::io::Error| McpError(e.to_string());
    let removed: BTreeSet<String> = bound.names.into_iter().chain(bound.removed).collect();
    let path = fork.join("session.json");
    let mut info = read_json(&path).map_err(wrong)?.unwrap_or_else(|| json!({}));
    info["acp_mcp_names"] = json!(removed);
    write_json(&path, &info).map_err(wrong)?;
    std::fs::create_dir_all(fork.join(".state")).map_err(wrong)?;
    write_json(&marker(fork), &json!({"port": null, "secret": null, "names": [], "removed": removed}))
        .map_err(wrong)?;
    Ok(())
}

/// The person's servers and those of the session's client, as specs for [`crate::mcp::open`].
pub fn servers(settings: &Config, session: &Path) -> Result<Map<String, Value>, McpError> {
    let mut known = crate::mcp::servers(settings);
    if let Some(bound) = binding(session, false)? {
        let session = session.to_string_lossy();
        for (names, gone) in [(bound.names, false), (bound.removed, true)] {
            for name in names {
                known.insert(name, json!({"_acp": session, "_acp_removed": gone}));
            }
        }
    }
    Ok(known)
}

/// A session's server, reached through the process that is connected to the ACP client.
pub struct Relayed {
    marker: PathBuf,
    name: String,
    removed: bool,
    limit: Duration,
}

impl Relayed {
    pub fn new(name: &str, spec: &Value, limit: Duration) -> Relayed {
        let session = Path::new(spec["_acp"].as_str().unwrap_or_default());
        Relayed { marker: marker(session), name: name.into(), removed: truthy(&spec["_acp_removed"]), limit }
    }

    fn request(&self, mut question: Value) -> Result<Value, McpError> {
        if self.removed {
            return failed("This MCP server is no longer supplied by the ACP client.");
        }
        question["name"] = self.name.as_str().into();
        question["timeout"] = self.limit.as_secs_f64().into();
        match ask_kept(&self.marker, question, self.limit + Duration::from_secs(2)) {
            Ok(mut answer) => Ok(answer["result"].take()),
            Err(_) => failed("Session MCP request failed or disconnected; reconnect the ACP client."),
        }
    }
}

impl Tools for Relayed {
    fn tools(&mut self) -> Result<Vec<Value>, McpError> {
        match self.request(json!({"method": "tools"}))? {
            Value::Array(tools) => Ok(tools),
            _ => Ok(Vec::new()),
        }
    }

    fn call(&mut self, tool: &str, arguments: &Value) -> Result<Value, McpError> {
        self.request(json!({"method": "call", "tool": tool, "arguments": arguments}))
    }
}

// ---- the side that is connected to the client ------------------------------------------------------------------------- //
/// One server: connected when it is first asked, and then kept.
struct Slot {
    name: String,
    spec: Value,
    client: Mutex<Option<Client>>,
    /// Cuts the connection, or kills the server's process with everything it started.
    line: Mutex<Option<Abort>>,
    active: AtomicBool,
}

impl Slot {
    fn stop(&self) {
        if let Some(line) = locked(&self.line).take() {
            line.abort();
        }
    }

    fn request(&self, question: &Value, allowed: impl Fn() -> bool) -> Result<Value, McpError> {
        // A call that waits could run after its command has timed out or its turn was cancelled.
        let mut client = match self.client.try_lock() {
            Ok(client) => client,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return failed("This session MCP server is busy."),
        };
        let seconds = question["timeout"].as_f64().filter(|s| s.is_finite()).unwrap_or(LONGEST.as_secs_f64());
        let limit = Duration::from_secs_f64(seconds.clamp(0.1, LONGEST.as_secs_f64()));
        self.active.store(true, Ordering::SeqCst);
        let answer = self.ask(&mut client, question, limit, allowed);
        self.active.store(false, Ordering::SeqCst);
        if answer.is_err() {
            self.stop();
            *client = None;
        }
        answer
    }

    fn ask(
        &self,
        client: &mut Option<Client>,
        question: &Value,
        limit: Duration,
        allowed: impl Fn() -> bool,
    ) -> Result<Value, McpError> {
        let line = {
            let mut line = locked(&self.line);
            if line.is_none() {
                *client = None; // it was cut as its last answer came
            }
            line.get_or_insert_default().clone()
        };
        // looked at once a cancellation finds the line: one that came before is seen here
        if !allowed() || line.is_aborted() {
            return failed("Session MCP request cancelled.");
        }
        let client = match client {
            Some(client) => client,
            None => client.insert(Client::connect_with(&self.spec, limit, &line)?),
        };
        client.wait_at_most(limit);
        match question["method"].as_str() {
            Some("tools") => client.tools().map(Value::from),
            Some("call") => client.call(question["tool"].as_str().unwrap_or_default(), &question["arguments"]),
            _ => failed("unknown method"),
        }
    }
}

struct Shared {
    slots: Vec<Slot>,
    secret: String,
    closed: AtomicBool,
    /// Goes up with every cancellation: a call from before is not started after it.
    epoch: AtomicU64,
    calls: AtomicUsize,
}

impl Shared {
    fn answer(&self, stream: &TcpStream, epoch: u64) -> Option<()> {
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut line = String::new();
        BufReader::new(stream).take(MAX_BYTES).read_line(&mut line).ok()?;
        let question = loads(&line).ok()?;
        if question["secret"] != self.secret.as_str() {
            return None;
        }
        let allowed = || !self.closed.load(Ordering::SeqCst) && self.epoch.load(Ordering::SeqCst) == epoch;
        let slot = self.slots.iter().find(|slot| question["name"] == slot.name.as_str());
        let answer = match slot.and_then(|slot| slot.request(&question, allowed).ok()) {
            Some(result) => json!({ "result": result }),
            // a server may put headers or addresses into its errors: the model never sees them
            None => json!({"error": "Session MCP request failed."}),
        };
        (&*stream).write_all((dumps(&answer) + "\n").as_bytes()).ok()
    }
}

/// Holds a session's servers while its client is connected. They end with it.
pub struct Broker {
    shared: Arc<Shared>,
    port: u16,
    marker: PathBuf,
    accepting: Option<JoinHandle<()>>,
    /// No second client can have the session.
    _lease: FileLock,
}

impl Broker {
    pub fn open(session: &Path, specs: Map<String, Value>) -> Result<Broker, String> {
        let wrong = |e: std::io::Error| e.to_string();
        let state = session.join(".state");
        std::fs::create_dir_all(&state).map_err(wrong)?;
        brand::make_private(&state);
        let lease = FileLock::take(&state.join("acp.lock")).map_err(wrong)?;
        let lease = lease.ok_or("This session is already connected to another ACP client.")?;
        let old = binding(session, true).map_err(|e| e.0)?.unwrap_or_default();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(wrong)?;
        let port = listener.local_addr().map_err(wrong)?.port();
        let secret = uuid4_hex();
        let mut removed: BTreeSet<String> = old.names.into_iter().chain(old.removed).collect();
        removed.retain(|name| !specs.contains_key(name));
        // The names are kept outside the state too: losing the marker must not make a server of the person's own out of
        // one of them.
        let path = session.join("session.json");
        let mut info = read_json(&path).map_err(wrong)?.unwrap_or_else(|| json!({}));
        let ever: BTreeSet<&String> = removed.iter().chain(specs.keys()).collect();
        info["acp_mcp_names"] = json!(ever);
        write_json(&path, &info).map_err(wrong)?;
        let names: Vec<&String> = specs.keys().collect();
        let at = json!({"port": port, "secret": secret, "names": names, "removed": removed});
        write_json(&marker(session), &at).map_err(wrong)?;
        let slot = |(name, spec)| Slot {
            name,
            spec,
            client: Mutex::default(),
            line: Mutex::default(),
            active: AtomicBool::new(false),
        };
        let shared = Arc::new(Shared {
            slots: specs.into_iter().map(slot).collect(),
            secret,
            closed: AtomicBool::new(false),
            epoch: AtomicU64::new(0),
            calls: AtomicUsize::new(0),
        });
        let own = shared.clone();
        let accepting = std::thread::spawn(move || accept(&own, &listener));
        Ok(Broker { shared, port, marker: marker(session), accepting: Some(accepting), _lease: lease })
    }

    /// Stop the calls that run: their answers would come too late.
    pub fn cancel(&self) {
        self.shared.epoch.fetch_add(1, Ordering::SeqCst);
        self.shared.slots.iter().filter(|slot| slot.active.load(Ordering::SeqCst)).for_each(Slot::stop);
    }
}

fn accept(shared: &Arc<Shared>, listener: &TcpListener) {
    for stream in listener.incoming() {
        if shared.closed.load(Ordering::SeqCst) {
            return;
        }
        let Ok(stream) = stream else { continue };
        if shared.calls.fetch_add(1, Ordering::SeqCst) >= MOST_CALLS {
            shared.calls.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (own, epoch) = (shared.clone(), shared.epoch.load(Ordering::SeqCst));
        std::thread::spawn(move || {
            let _ = own.answer(&stream, epoch);
            own.calls.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        for slot in &self.shared.slots {
            slot.stop();
            *locked(&slot.client) = None; // a call that ran has ended by now: its line is cut
        }
        // wake the thread that waits for connections
        let awake = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, self.port).into(), Duration::from_secs(1));
        if let (Ok(_), Some(accepting)) = (awake, self.accepting.take()) {
            let _ = accepting.join();
        }
        // the names stay, the way here does not
        if let Ok(Some(mut at)) = read_json(&self.marker) {
            at["port"] = Value::Null;
            at["secret"] = Value::Null;
            let _ = write_json(&self.marker, &at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(home: &Home, server: Value) -> Result<Map<String, Value>, String> {
        validate(&json!([server]), Path::new("/work"), home)
    }

    #[test]
    fn what_a_client_supplies_is_checked_and_kept_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home(dir.path().into());
        let http = |url: &str| json!({"name": "host", "type": "http", "url": url, "headers": []});
        let stdio =
            |name: &str, args: Value, env: Value| json!({"name": name, "command": "x", "args": args, "env": env});
        for bad in [
            stdio("bad name", json!([]), json!([])),
            json!({"name": "host", "type": "sse", "url": "http://localhost", "headers": []}),
            http("file:///etc/hosts"),
            http("http://user:pass@localhost"),
            http("http://localhost/#part"),
            http("http://"),
            http("http://localhost:0/"),
            stdio("host", json!([7]), json!([])),
            stdio("host", json!([]), json!([{"name": "x=y", "value": "z"}])),
            stdio("host", json!([]), json!([{"name": "x", "value": "1"}, {"name": "x", "value": "2"}])),
            stdio("host", json!([]), Value::Null),
            json!({}),
            json!(3),
        ] {
            assert!(check(&home, bad.clone()).is_err(), "{bad}");
        }
        for (name, value) in [("Authorization", "one\r\nX-Injected: two"), ("Bad Name", "v"), ("Bad:Name", "x")] {
            let mut server = http("http://localhost");
            server["headers"] = json!([{"name": name, "value": value}]);
            assert!(check(&home, server).is_err(), "{name}");
        }
        for url in ["http://127.0.0.1:80/mcp?a=b", "https://example.com", "http://[::1]:8080/x", "HTTP://[::1]"] {
            assert_eq!(check(&home, http(url)).unwrap()["host"]["url"], url);
        }
        let value = "line-one\n${LITERAL}\r\nline-three";
        let found = check(&home, stdio("host", json!(["-y"]), json!([{"name": "MULTILINE", "value": value}]))).unwrap();
        assert_eq!(
            found["host"],
            json!({"command": "x", "args": ["-y"], "env": {"MULTILINE": value}, "cwd": "/work",
            "_literal": true})
        );
        assert!(validate(&Value::Null, Path::new("/"), &home).is_err());
        home.save_setting("mcp_servers", json!({"host": {"command": "x"}})).unwrap();
        assert!(check(&home, stdio("host", json!([]), json!([]))).unwrap_err().contains("shadow"));
    }
}
