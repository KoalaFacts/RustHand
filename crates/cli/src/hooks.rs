//! Commands of the person's own that run around the model's, configured only in RustHand's config.json (never from a
//! repository). They wire notifications, audit logs or policy checks without changing the model's tools or prompt:
//!
//! ```json
//! {"hooks": {
//!     "pre_bash":  [{"command": "~/.rusthand/hooks/check.sh", "timeout_s": 10}],
//!     "post_bash": ["~/.rusthand/hooks/log.sh"],
//!     "post_turn": ["~/.rusthand/hooks/notify.sh"]
//! }}
//! ```
//!
//! Each hook receives a JSON event object on stdin. A non-zero exit from `pre_bash` blocks the command and returns its
//! stderr (or stdout) to the model as the refusal reason; the others only observe and never fail a turn. The hook
//! command itself is waited for; processes it starts in the background keep running after it exits. Hooks run in the
//! same bash as the model's commands (upstream uses `sh`).

use crate::settings::Home;
use rusthand_runtime::agent::Agent;
use rusthand_runtime::proc::{return_code, Tree};
use rusthand_runtime::pyjson::{dumps_unicode, round_to};
use rusthand_runtime::shell::{find_bash, prepare, NO_BASH};
use rusthand_runtime::shellenv;
use rusthand_runtime::util::{clip, general, uuid4_hex};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_TIMEOUT_S: f64 = 15.0;
const MAX_TIMEOUT_S: f64 = 120.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Hook {
    pub command: String,
    pub timeout_s: f64,
}

impl Home {
    /// The hooks set for an event: `on_session_start`, `pre_bash`, `post_bash` or `post_turn`.
    pub fn hooks(&self, event: &str) -> Vec<Hook> {
        let settings = self.load_settings();
        let entries = match settings.get("hooks").map(|hooks| &hooks[event]) {
            Some(Value::Array(entries)) => entries.clone(),
            Some(one) => vec![one.clone()],
            None => Vec::new(),
        };
        let read = |item: &Value| {
            let command = item.as_str().or(item["command"].as_str())?.trim();
            let set = &item["timeout_s"];
            let timeout = set.as_f64().or_else(|| set.as_str()?.trim().parse().ok()).filter(|t| !t.is_nan());
            let timeout_s = timeout.map_or(DEFAULT_TIMEOUT_S, |t| t.clamp(1.0, MAX_TIMEOUT_S));
            (!command.is_empty()).then(|| Hook { command: command.into(), timeout_s })
        };
        entries.iter().filter_map(read).collect()
    }
}

/// Run an event's hooks in order. With `blocking`, the first that refuses or fails ends it and its reason is returned.
pub fn run_event(hooks: &[Hook], event: &str, fields: Value, cwd: &Path, blocking: bool) -> Option<String> {
    let mut body = json!({ "event": event });
    if let (Some(body), Value::Object(fields)) = (body.as_object_mut(), fields) {
        body.extend(fields);
    }
    let body = dumps_unicode(&body) + "\n";
    let run = |hook| run_hook(hook, &body, cwd).unwrap_or_else(|e| Some(format!("hook could not run ({e})")));
    hooks.iter().filter_map(run).find(|_| blocking)
}

/// `Some` is why the hook did not end well.
fn run_hook(hook: &Hook, body: &str, cwd: &Path) -> io::Result<Option<String>> {
    let bash = find_bash().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, NO_BASH))?;
    // Files, not pipes: a process the hook leaves in the background would keep a pipe open.
    let files = Scratch::new()?;
    let mut stdin = files.open("in")?;
    stdin.write_all(body.as_bytes())?;
    stdin.seek(SeekFrom::Start(0))?;
    let (stdout, stderr) = (files.open("out")?, files.open("err")?);
    let folder = if cwd.is_dir() { cwd.to_path_buf() } else { std::env::current_dir()? };
    let mut shell = prepare(&bash, &hook.command, &folder, shellenv::current(), &files.0.join("command.sh"))?;
    shell.command.stdin(stdin).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
    let mut tree = Tree::spawn(std::mem::replace(&mut shell.command, std::process::Command::new("")))?;
    let Some(status) = tree.wait(Some(Duration::from_secs_f64(hook.timeout_s)))? else {
        tree.kill()?;
        return Ok(Some(format!("hook timed out after {}s", general(hook.timeout_s))));
    };
    if status.success() {
        return Ok(None);
    }
    let said = [stderr, stdout].into_iter().filter_map(|f| said(f).ok()).find(|text| !text.is_empty());
    Ok(Some(said.unwrap_or_else(|| format!("hook exited with status {}", return_code(status)))))
}

/// The beginning of what a hook wrote.
fn said(mut file: File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut raw = Vec::new();
    file.take(64 * 1024).read_to_end(&mut raw)?;
    Ok(clip(String::from_utf8_lossy(&raw).trim(), 1000).to_string())
}

/// A folder for one hook's input and output, gone when the hook has ended.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("rusthand-hook-{}", uuid4_hex()));
        std::fs::create_dir(&dir)?;
        rusthand_runtime::brand::make_private(&dir);
        Ok(Scratch(dir))
    }

    fn open(&self, name: &str) -> io::Result<File> {
        File::options().read(true).write(true).create_new(true).open(self.0.join(name))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // on Windows a file that a background process still holds stays; the system's cleanup takes it
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run the person's hooks around `agent`'s commands.
pub fn attach(home: &Home, agent: &mut Agent, cwd: &Path) {
    let id = agent.h.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let about = json!({"session": id, "cwd": cwd.to_string_lossy()});
    let with = move |more: Value| {
        let mut fields = about.clone();
        if let (Some(fields), Value::Object(more)) = (fields.as_object_mut(), more) {
            fields.extend(more);
        }
        fields
    };
    run_event(&home.hooks("on_session_start"), "on_session_start", with(json!({})), cwd, false);
    let (home_, cwd_, with_) = (home.clone(), cwd.to_path_buf(), with.clone());
    agent.pre_bash_hook = Some(Box::new(move |command| {
        run_event(&home_.hooks("pre_bash"), "pre_bash", with_(json!({ "command": command })), &cwd_, true)
    }));
    let (home, cwd) = (home.clone(), cwd.to_path_buf());
    agent.post_bash_hook = Some(Box::new(move |command, code, took| {
        let fields = json!({"command": command, "exit_code": code, "duration_s": round_to(took, 3)});
        run_event(&home.hooks("post_bash"), "post_bash", with(fields), &cwd, false);
    }));
}
