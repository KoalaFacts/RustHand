//! How much of a plan is left, for the services that can say. Nothing is estimated: a service without a reader has no
//! row.
//!
//! ChatGPT: the sign-in's own token cannot read the plan's limits, but the Codex CLI can, through its app server
//! (`account/rateLimits/read`). So that is asked, when it is installed and signed in; its numbers are those of the
//! account Codex is signed in to.

use rusthand_runtime::auth::USAGE_URL;
use rusthand_runtime::brand::{user_home, VERSION};
use rusthand_runtime::proc::Tree;
use rusthand_runtime::pyjson::{dumps, loads};
use rusthand_runtime::util::{clip, now, truthy};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::Mutex;
use std::time::Duration;

const CODEX_TIMEOUT: Duration = Duration::from_secs(15);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
/// The page may be opened often; the service is asked at most this often.
const CACHE_S: f64 = 60.0;
const PACKAGE: [&str; 3] = ["install", "-g", "@openai/codex"];

/// A program by the names it can have here, on PATH and then in `places`.
pub fn find(name: &str, places: &[PathBuf]) -> Option<PathBuf> {
    let names = if cfg!(windows) { vec![format!("{name}.exe"), format!("{name}.cmd")] } else { vec![name.to_string()] };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).chain(places.iter().cloned()).collect();
    let runs = |file: &PathBuf| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        file.is_file()
    };
    dirs.iter().flat_map(|dir| names.iter().map(move |name| dir.join(name))).find(runs)
}

/// Where the programs installed with Node.js are, which a server started from the desktop (with the short PATH of a
/// graphical session) would not find by PATH alone.
fn beside_node() -> Vec<PathBuf> {
    let node = find("node", &[]).and_then(|node| node.canonicalize().ok());
    let mut places: Vec<PathBuf> = node.iter().filter_map(|n| n.parent().map(Path::to_path_buf)).collect();
    if cfg!(windows) {
        places.extend(std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("npm")));
    } else {
        places.push(user_home().join(".local").join("bin"));
        places.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    places
}

pub fn find_codex() -> Option<PathBuf> {
    find("codex", &beside_node())
}

pub fn find_npm() -> Option<PathBuf> {
    find("npm", &beside_node())
}

/// Talk to an app server over standard input and output (a JSON object a line) and return the reply to each call.
fn ask(mut command: Command, calls: &[(&str, Value)], limit: Duration) -> io::Result<Vec<Value>> {
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut tree = Tree::spawn(command)?;
    let (Some(mut to), Some(from)) = (tree.child.stdin.take(), tree.child.stdout.take()) else {
        return Err(io::ErrorKind::BrokenPipe.into());
    };
    let killer = tree.killer();
    let (done, ended) = channel::<()>();
    // a server that never answers must not hold the request
    let watch = std::thread::spawn(move || {
        if ended.recv_timeout(limit).is_err_and(|e| e == std::sync::mpsc::RecvTimeoutError::Timeout) {
            killer.kill();
        }
    });
    let mut lines = BufReader::new(from).lines();
    let mut call = |id: Option<usize>, method: &str, params: &Value| -> io::Result<Value> {
        let mut request = json!({ "method": method });
        if let Some(id) = id {
            request["id"] = id.into();
        }
        if !params.is_null() {
            request["params"] = params.clone();
        }
        writeln!(to, "{}", dumps(&request))?;
        to.flush()?;
        let Some(id) = id else { return Ok(Value::Null) };
        for line in lines.by_ref() {
            // notifications arrive between replies
            if let Some(reply) = loads(&line?).ok().filter(|r| r["id"] == id) {
                return Ok(reply);
            }
        }
        Err(io::Error::other("the app server closed before it answered"))
    };
    let mut talk = || {
        let client = json!({"clientInfo": {"name": "rusthand", "title": "RustHand", "version": VERSION}});
        call(Some(0), "initialize", &client)?;
        call(None, "initialized", &Value::Null)?;
        calls.iter().enumerate().map(|(i, (method, params))| call(Some(i + 1), method, params)).collect()
    };
    let replies = talk();
    drop(done);
    let _ = tree.kill();
    let _ = watch.join();
    replies
}

fn windows(snapshot: &Value) -> Vec<Value> {
    let read = |id: &str| {
        let w = &snapshot[id];
        let above_zero = |key: &str| w[key].as_f64().filter(|n| *n > 0.0);
        Some(json!({"id": id, "used_percent": w["usedPercent"].as_f64()?.clamp(0.0, 100.0),
            "minutes": above_zero("windowDurationMins").map(|m| m as i64), "resets_at": above_zero("resetsAt")}))
    };
    ["primary", "secondary"].into_iter().filter_map(read).collect()
}

/// The ChatGPT plan's limits as the Codex CLI at `codex` reports them.
fn chatgpt(codex: Option<PathBuf>) -> Value {
    // "service" is the name a session on this plan has: how the page pairs the two
    let base = json!({"source": "Codex CLI", "manage": USAGE_URL, "service": "ChatGPT plan"});
    let with = |more: Value| {
        let mut out = base.clone();
        if let (Some(out), Value::Object(more)) = (out.as_object_mut(), more) {
            out.extend(more);
        }
        out
    };
    let Some(codex) = codex else {
        let install = format!("npm {}", PACKAGE.join(" "));
        return with(json!({"state": "missing", "install": install, "login": "codex login",
            "can_install": find_npm().is_some()}));
    };
    let mut command = Command::new(codex);
    command.arg("app-server");
    // account/read first: it refreshes a token that has expired since Codex was last used
    let calls = [("account/read", json!({"refreshToken": true})), ("account/rateLimits/read", Value::Null)];
    let limits = match ask(command, &calls, CODEX_TIMEOUT) {
        Ok(replies) => replies.into_iter().next_back().unwrap_or_default(),
        Err(e) => return with(json!({"state": "error", "detail": clip(&e.to_string(), 200)})),
    };
    if !limits["error"].is_null() {
        let message = limits["error"]["message"].as_str().unwrap_or_default();
        let low = message.to_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"].iter().any(|word| low.contains(word));
        let detail = clip(message.lines().next().unwrap_or_default(), 200);
        let state = if signed_out { "signed_out" } else { "error" };
        return with(json!({"state": state, "login": "codex login", "detail": detail}));
    }
    let result = &limits["result"];
    let own = &result["rateLimitsByLimitId"]["codex"];
    let snapshot = if truthy(own) { own } else { &result["rateLimits"] };
    let windows = windows(snapshot);
    if windows.is_empty() {
        return with(json!({"state": "error", "detail": "Codex returned no limits for this account."}));
    }
    let plan = snapshot["planType"].as_str().unwrap_or_default();
    with(json!({"state": "ok", "plan": plan, "windows": windows}))
}

static CACHE: Mutex<Option<Value>> = Mutex::new(None);

fn cache() -> std::sync::MutexGuard<'static, Option<Value>> {
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The limits of one service, or `None` when nothing can report them. Kept for a minute unless `fresh`.
pub fn read(service: &str, fresh: bool) -> Option<Value> {
    if service != "chatgpt" {
        return None;
    }
    let kept = cache().clone().filter(|v| !fresh && now() - v["checked"].as_f64().unwrap_or(0.0) < CACHE_S);
    if kept.is_some() {
        return kept;
    }
    let mut value = chatgpt(find_codex());
    value["checked"] = now().into();
    *cache() = Some(value.clone());
    Some(value)
}

/// Install the program that reports a service's limits, as the person asked. The command is fixed: nothing a page
/// sends becomes part of it.
pub fn install(service: &str) -> Value {
    let failed = |detail: &str| json!({"ok": false, "detail": detail});
    if service != "chatgpt" {
        return failed("Nothing to install for this service.");
    }
    let Some(npm) = find_npm() else {
        return failed("npm was not found. Install Node.js first, then try again.");
    };
    let mut command = Command::new(npm);
    command.args(PACKAGE).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    let mut tree = match Tree::spawn(command) {
        Ok(tree) => tree,
        Err(e) => return failed(&e.to_string()),
    };
    let from = tree.child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut raw = Vec::new();
        let _ = from.map(|mut from| from.read_to_end(&mut raw));
        String::from_utf8_lossy(&raw).into_owned()
    });
    let ended = tree.wait(Some(INSTALL_TIMEOUT));
    let Ok(Some(status)) = ended else {
        let _ = tree.kill();
        return failed("The installation did not finish in time.");
    };
    *cache() = None;
    let said = reader.join().unwrap_or_default();
    let lines: Vec<&str> = said.trim().lines().collect();
    let tail = lines[lines.len().saturating_sub(6)..].join("\n");
    json!({"ok": status.success() && find_codex().is_some(), "detail": clip(&tail, 600)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_without_a_reader_has_no_limits_and_nothing_to_install() {
        assert_eq!(read("anthropic", true), None);
        assert_eq!(install("chatgpt; echo x")["ok"], false);
        let found = chatgpt(None);
        assert_eq!((&found["state"], &found["manage"]), (&json!("missing"), &json!(USAGE_URL)));
        assert_eq!(found["install"], "npm install -g @openai/codex");
    }

    /// A stand-in for `codex app-server` that gives `reply` for the limits.
    #[cfg(unix)]
    fn codex(dir: &Path, reply: &Value) -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("codex");
        std::fs::write(dir.join("reply"), &dumps(reply)[1..]).unwrap();
        let script = "#!/bin/sh\nwhile read -r line; do\n  id=${line##*\\\"id\\\": }; id=${id%%[!0-9]*}\n  case $line in\n    \
                      *rateLimits/read*) printf '{\"id\": %s, ' \"$id\"; cat \"${0%/*}/reply\"; echo;;\n    \
                      *initialized*) ;;\n    *) echo '{\"method\": \"noise\"}'; echo \"{\\\"id\\\": $id, \\\"result\\\": {}}\";;\n  \
                      esac\ndone\n";
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        Some(path)
    }

    #[cfg(unix)]
    #[test]
    fn the_plans_limits_come_from_the_codex_app_server() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = json!({"planType": "plus",
            "primary": {"usedPercent": 4, "windowDurationMins": 300, "resetsAt": 1796487151},
            "secondary": {"usedPercent": 141.5, "windowDurationMins": 10080, "resetsAt": 0}});
        let reply = json!({"result": {"rateLimits": {}, "rateLimitsByLimitId": {"codex": snapshot}}});
        let found = chatgpt(codex(dir.path(), &reply));
        assert_eq!((&found["state"], &found["plan"]), (&json!("ok"), &json!("plus")), "{found}");
        let want = json!([{"id": "primary", "used_percent": 4.0, "minutes": 300, "resets_at": 1796487151.0},
            {"id": "secondary", "used_percent": 100.0, "minutes": 10080, "resets_at": null}]);
        assert_eq!(found["windows"], want);
        let error = json!({"error": {"message": "failed to fetch: 401 Unauthorized; body=...\nmore"}});
        let found = chatgpt(codex(dir.path(), &error));
        assert_eq!((&found["state"], &found["login"]), (&json!("signed_out"), &json!("codex login")));
        assert_eq!(found["detail"], "failed to fetch: 401 Unauthorized; body=...");
    }

    #[cfg(unix)]
    #[test]
    fn a_server_that_does_not_answer_is_stopped() {
        let start = std::time::Instant::now();
        let mut command = Command::new("sleep");
        command.arg("20");
        assert!(ask(command, &[], Duration::from_millis(200)).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
