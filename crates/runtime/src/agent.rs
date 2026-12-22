//! One ReAct loop; the model decides everything else, including what stays in its context.
//!
//! A run lives in a session directory. Only transcript edits are adopted at run time:
//!
//! - `prompt.md`: system prompt; loaded once at startup
//! - `config.json`: runtime settings; loaded once at startup (each key documented in the file)
//! - `task.md`: the task statement (first user message of a headless run)
//! - `transcript.json`: the input items sent to the model, rewritten after every turn; an edited file replaces the
//!   in-memory transcript before the next call (reverted, with the error shown, if the API rejects it)
//! - `log/`: journal.jsonl (every call/tool/note), harness.log, outputs/ (full tool outputs), result.md
//! - `.state/`: meta.json (counters, hashes), transcript.last_good.json, last_error.txt, session.lock
//!
//! The call trace ([`crate::calltrace`]) is kept outside this tree, where the model does not look for the context it
//! removed.
//!
//! This file is the agent's state and its files; `call.rs` has the model call, `bash.rs` the tool, and `turn.rs` the
//! loop.

use crate::auth::{self, Store};
use crate::brand;
use crate::calltrace::{trace_dir, Trace};
use crate::compaction;
use crate::control::Control;
use crate::errors::{url_host, CallError, SessionBusy};
use crate::images::{estimate_tokens, viewed_images};
use crate::link::{local_error, Link};
use crate::progress;
use crate::providers::{self, convert, text, whole, Provider};
use crate::pyjson::{self, round_to};
use crate::tools::{tool_specs, NO_RESULT};
use crate::util::{self, commas, now, read_json, sha, shell_path, write_json};
use serde_json::{json, Map, Value};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// Every setting with its default, and `_doc` saying what each is for.
pub const DEFAULT_CONFIG: &str = include_str!("../assets/default-config.json");

pub fn default_config() -> &'static Value {
    static CONFIG: LazyLock<Value> =
        LazyLock::new(|| serde_json::from_str(DEFAULT_CONFIG).expect("the bundled configuration"));
    &CONFIG
}

/// Whether the ChatGPT sign-in signs this configuration's calls. Only OpenAI's own address gets it, and not when the
/// configuration names a key of its own (`--api-key-env`): a gateway or a local server set as api_base must never be
/// sent the person's ChatGPT token. auth "chatgpt" asks for it outright.
pub fn plan_signs(cfg: &Value, store: &Store) -> bool {
    if text(&cfg["provider"]).unwrap_or(providers::RESPONSES) != providers::RESPONSES {
        return false;
    }
    let mode = text(&cfg["auth"]).unwrap_or("auto");
    if mode != "auto" {
        return mode == "chatgpt";
    }
    let own = providers::responses::Responses;
    let base = text(&cfg["api_base"]).unwrap_or(own.api_base());
    if base.trim_end_matches('/') != own.api_base() {
        return false;
    }
    let variable = text(&cfg["api_key_env"]).filter(|v| *v != own.api_key_env());
    if auth::api_key(store, variable).is_some() {
        return false;
    }
    store.has_login()
}

/// The account commands run as.
fn user_name() -> String {
    let set = |v| std::env::var(v).ok().filter(|name| !name.is_empty());
    let named = ["LOGNAME", "USER", "LNAME", "USERNAME"].into_iter().find_map(set);
    #[cfg(unix)]
    let named = named.or_else(|| {
        let uid = rustix::process::getuid().as_raw().to_string();
        let users = std::fs::read_to_string("/etc/passwd").ok()?;
        let line = users.lines().find(|line| line.split(':').nth(2) == Some(&uid))?;
        line.split(':').next().map(String::from)
    });
    named.unwrap_or_else(|| "the current user".into())
}

/// Tells the agent whether a snapshot of the files has been taken, so that a command can be undone to it.
pub type Gate = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;
/// Sees a command before it runs; a reason keeps it from running.
pub type PreBashHook = Box<dyn Fn(&str) -> Option<String> + Send>;
/// Sees a command after it ran: the command, its exit code, and its duration in seconds.
pub type PostBashHook = Box<dyn Fn(&str, i32, f64) + Send>;
/// Waits for some seconds, or ends the turn when it is cancelled.
pub type Sleeper = Box<dyn Fn(&Control, f64) -> Result<(), CallError> + Send>;

pub struct Agent {
    /// The session directory.
    pub h: PathBuf,
    pub state_dir: PathBuf,
    pub out_dir: PathBuf,
    pub cfg: Value,
    pub prompt: String,
    pub items: Vec<Value>,
    pub(crate) transcript_sha: String,
    /// Number of items in the transcript.json we last wrote.
    saved_len: usize,
    saved_bytes: usize,
    /// An edited transcript has not yet been accepted by the API.
    pub edited_pending: bool,
    /// The estimated context after an edit, until a request reports usage.
    pub context_est: Option<i64>,
    /// Harness notes queued for the next turn.
    pub notes: Vec<String>,
    /// [`Agent::start`] has read the session's transcript and metadata.
    pub state_loaded: bool,
    pub meta: Value,
    pub link: Link,
    /// For other threads: cancelling the turn and sending it messages.
    pub control: Control,
    /// Message counts of the last requests (Claude's cache points).
    pub request_ends: Vec<usize>,
    pub provider: Box<dyn Provider>,
    pub store: Store,
    pub user: String,
    /// How the person signs in again where they are (an interface: /login).
    pub login_hint: String,
    pub tools_gate: Option<Gate>,
    pub pre_bash_hook: Option<PreBashHook>,
    pub post_bash_hook: Option<PostBashHook>,
    /// The wait before the first retry, in seconds.
    pub retry_delay_s: f64,
    pub sleeper: Sleeper,
    /// Seconds waited between the retries of the current call.
    pub(crate) retry_waited: f64,
}

impl Agent {
    pub fn new(root: &Path) -> io::Result<Agent> {
        // absolute: the prompt names the transcript by a path that has to hold wherever a command runs
        let h = std::path::absolute(root)?;
        let (log_dir, state_dir) = (h.join("log"), h.join(".state"));
        let out_dir = log_dir.join("outputs");
        for dir in [&log_dir, &state_dir, &out_dir] {
            std::fs::create_dir_all(dir)?;
        }
        let control = Control::default();
        let trace = Trace::open(&trace_dir(&h))?;
        Ok(Agent {
            state_dir,
            out_dir,
            cfg: default_config().clone(),
            prompt: String::new(),
            items: Vec::new(),
            transcript_sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
            context_est: None,
            notes: Vec::new(),
            state_loaded: false,
            meta: json!({
                "turn": 0, "t0": now(), "status": "running", "finish_summary": null, "model_calls": 0,
                "input_tokens": 0, "cached_tokens": 0, "cache_write_tokens": 0, "output_tokens": 0,
                "reasoning_tokens": 0, "cost_usd": 0.0, "last_context_tokens": 0, "model_latency_s": 0.0,
                "throttle_waits": 0, "throttle_wait_s": 0.0, "tool_calls": 0, "bash_calls": 0, "patches": 0,
                "images": 0, "restarts": 0, "crashes": 0, "transcript_edits": 0, "config_reloads": 0,
                "prompt_reloads": 0, "src_hash": "", "transcript_sha": "", "version": brand::VERSION,
                "cost_known": true, "session_id": util::uuid4_hex(), "auth": null,
            }),
            link: Link::new(control.clone(), log_dir, trace),
            control,
            request_ends: Vec::new(),
            provider: providers::get(None).expect("the default provider"),
            store: Store::default(),
            user: user_name(),
            login_hint: format!("`{} login`", brand::COMMAND),
            tools_gate: None,
            pre_bash_hook: None,
            post_bash_hook: None,
            retry_delay_s: crate::errors::RETRY_DELAY_S,
            sleeper: Box::new(|control, seconds| control.sleep(seconds)),
            retry_waited: 0.0,
            h,
        })
    }

    pub fn tools(&self) -> Vec<Value> {
        tool_specs(&self.user)
    }

    pub fn transcript_path(&self) -> PathBuf {
        self.h.join("transcript.json")
    }

    // ---- counters ------------------------------------------------------------------------------------------------- //
    pub fn count(&self, key: &str) -> i64 {
        self.meta[key].as_i64().unwrap_or(0)
    }

    pub(crate) fn add(&mut self, key: &str, n: i64) {
        self.meta[key] = (self.count(key) + n).into();
    }

    pub(crate) fn amount(&self, key: &str) -> f64 {
        self.meta[key].as_f64().unwrap_or(0.0)
    }

    pub(crate) fn set_turn(&mut self, turn: i64) {
        self.meta["turn"] = turn.into();
        self.link.turn = turn;
    }

    /// A limit from config.json: `None` when it is null or zero. One that is no number ends the run: ignoring it
    /// would lift the limit.
    pub(crate) fn limit(&self, key: &str) -> Result<Option<f64>, CallError> {
        let value = &self.cfg[key];
        if !util::truthy(value) {
            return Ok(None);
        }
        let number = value.as_f64().or_else(|| value.as_str()?.trim().parse().ok());
        number.map(Some).ok_or_else(|| {
            let wrong = io::Error::new(io::ErrorKind::InvalidInput, format!("{key} must be a number, not {value}"));
            local_error("config.json", wrong)
        })
    }

    // ---- files ---------------------------------------------------------------------------------------------------- //
    pub fn load_config(&mut self) -> Result<(), CallError> {
        let path = self.h.join("config.json");
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                write_json(&path, default_config()).map_err(|e| local_error("config.json", e))?
            }
            Err(e) => return Err(local_error("config.json", e)),
        };
        let read = || -> Result<Map<String, Value>, String> {
            let Value::Object(data) = pyjson::loads_bytes(&raw)? else {
                return Err("config.json must be a JSON object".into());
            };
            compaction::validate(data.get("compaction").unwrap_or(&Value::Null))?;
            if data.get("progress_updates").is_some_and(|v| !v.is_boolean()) {
                return Err("progress_updates must be true or false".into());
            }
            Ok(data)
        };
        match read() {
            Ok(data) => {
                let mut cfg = default_config().as_object().cloned().unwrap_or_default();
                cfg.extend(data);
                self.cfg = cfg.into();
            }
            Err(why) => self.notes.push(format!(
                "[harness] config.json is not valid JSON ({why}); the previous settings stay in effect."
            )),
        }
        Ok(())
    }

    /// Read prompt.md. It names the transcript by its real path, wherever this session lives, and an image in the
    /// words of the API whose format transcript.json is in.
    pub fn load_prompt(&mut self) -> Result<(), CallError> {
        let path = self.h.join("prompt.md");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let text = "You are a coding agent.\n";
                std::fs::write(&path, text).map_err(|e| local_error("prompt.md", e))?;
                text.into()
            }
            Err(e) => return Err(local_error("prompt.md", e)),
        };
        self.prompt = text
            .replace("{transcript_path}", &shell_path(&self.transcript_path()))
            .replace("{image_part}", self.provider.image_part());
        if self.cfg["progress_updates"] == true {
            self.prompt += progress::PROMPT;
        }
        Ok(())
    }

    /// Interactive, between turns: move the session to another API (a /model pick of a model that another API serves,
    /// e.g. Claude after GPT through one gateway). transcript.json is converted to that API's format, earlier
    /// reasoning is left out (it only verifies for the model that wrote it), and the model is told. `settings` are
    /// more settings to change, as a JSON object.
    pub fn switch_api(&mut self, model: &str, provider: &str, settings: &Value) -> Result<(), String> {
        let said = |e: CallError| e.to_string();
        self.load_transcript_if_edited("between turns").map_err(said)?;
        let old = self.provider.name();
        let Some(items) = convert::convert(&self.items, old, provider) else {
            return Err(format!("a session cannot move from {old} to {provider}; start a new one with /new"));
        };
        let new = providers::get(Some(provider))?;
        let (before, previous) = (self.items.len(), util::py_str(&self.cfg["model"]));
        self.items = items;
        self.cfg["model"] = model.into();
        self.cfg["provider"] = provider.into();
        for (key, value) in settings.as_object().into_iter().flatten() {
            self.cfg[key] = value.clone();
        }
        self.provider = new;
        self.load_prompt().map_err(said)?; // the image note names the new format
        self.request_ends.clear();
        self.edited_pending = false;
        if before > 0 {
            self.notes.push(format!(
                "[harness] the person switched the model from {previous} to {model}. {} was converted to the {} API \
                 format; earlier reasoning could not be carried over.",
                shell_path(&self.transcript_path()),
                convert::format_name(provider)
            ));
            let fields = json!({"model": model, "before": old, "after": provider, "items_before": before,
                "items_after": self.items.len()});
            self.link.journal("api_switch", fields).map_err(said)?;
            self.save_transcript(true).map_err(said)?;
            self.save_meta().map_err(said)?;
        }
        Ok(())
    }

    /// A harness note to the model: a developer message, on Claude a mid-conversation system message where the model
    /// takes one (else user text), on Chat Completions user text.
    pub fn append_note(&mut self, note: &str) {
        let model = self.cfg["model"].as_str().unwrap_or_default();
        self.provider.add_note(&mut self.items, model, note);
    }

    pub(crate) fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let notes = std::mem::take(&mut self.notes).join("\n");
            self.append_note(&notes);
        }
    }

    /// Give tool calls left without a result (a crash mid-turn) an error result, so the next request is valid.
    pub(crate) fn repair_tool_pairs(&mut self) -> Result<usize, CallError> {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they \
                 returned; each got an error result. Re-run them if still needed."
            ));
            self.link.journal("tool_result_repair", json!({ "added": added }))?;
            self.save_transcript(true)?;
            self.save_meta()?;
        }
        Ok(added)
    }

    /// Write transcript.json. An edited transcript becomes "last good" only once the API has accepted it; a crashed
    /// turn (`good` false) never does.
    pub fn save_transcript(&mut self, good: bool) -> Result<(), CallError> {
        self.meta["transcript_edit_pending"] = self.edited_pending.into();
        let path = self.transcript_path();
        let write = || -> io::Result<Vec<u8>> {
            let raw = write_json(&path, &json!({"items": self.items}))?;
            if good && !self.edited_pending {
                std::fs::copy(&path, self.last_good())?;
            }
            Ok(raw)
        };
        let raw = write().map_err(|e| local_error("transcript.json", e))?;
        self.saved_bytes = raw.len();
        self.transcript_sha = sha(&raw);
        self.saved_len = self.items.len();
        self.meta["transcript_sha"] = self.transcript_sha.as_str().into();
        Ok(())
    }

    pub(crate) fn last_good(&self) -> PathBuf {
        self.state_dir.join("transcript.last_good.json")
    }

    /// Adopt an edited transcript.json. Items appended since the file was written (this turn's model output and tool
    /// results, when the edit happened mid-turn through bash) are kept after the edited items.
    pub fn load_transcript_if_edited(&mut self, when: &str) -> Result<(), CallError> {
        let raw = match std::fs::read(self.transcript_path()) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(local_error("transcript.json", e)),
        };
        let hash = sha(&raw);
        if hash == self.transcript_sha {
            return Ok(());
        }
        let items = match items_in(&raw) {
            Ok(items) => items,
            Err(why) => {
                self.notes.push(format!(
                    "[harness] transcript.json was edited but could not be loaded ({why}); the previous transcript is \
                     used."
                ));
                self.transcript_sha = hash;
                return Ok(());
            }
        };
        let before = self.saved_len.min(self.items.len());
        let tail = self.items.split_off(before);
        let old = std::mem::take(&mut self.items);
        let traced = self.link.trace.edit(self.link.turn, when, &old, &items);
        traced.map_err(|e| local_error("the call trace", e))?;
        self.transcript_sha = hash;
        self.edited_pending = true;
        self.add("transcript_edits", 1);
        let (after, kept) = (
            items.len(),
            match tail.len() {
                0 => String::new(),
                n => format!("; the {n} items of the current turn were appended after them"),
            },
        );
        self.notes.push(format!("[harness] loaded your edited transcript.json ({before} -> {after} items{kept})."));
        // tokens: the context before the edit (the last request's real input, or the previous edit's estimate when two
        // edits come before the next request), and an estimate of the edited context until the next request
        let was = self.context_est.filter(|n| *n != 0).unwrap_or_else(|| self.count("last_context_tokens"));
        let (estimate, images_before, images_after) = estimate_tokens(was, &old, &items);
        self.context_est = estimate;
        // the model viewing images (adding them, as the prompt says to) rather than editing what it has seen
        let viewed = if when == "between turns" { None } else { viewed_images(&old, &items) };
        let was = Some(was).filter(|n| *n != 0);
        self.link.journal(
            "transcript_edit",
            json!({"when": when, "items_before": before, "items_after": after, "tail": tail.len(),
                "bytes_before": self.saved_bytes, "bytes_after": raw.len(), "tokens_before": was,
                "tokens_after_est": estimate, "images_before": images_before, "images_after": images_after,
                "viewed": viewed}),
        )?;
        self.link.observe(
            "transcript_edit",
            json!({"when": when, "before": before, "after": after, "bytes_before": self.saved_bytes,
                "bytes_after": raw.len(), "tokens_before": was, "tokens_after_est": estimate,
                "images_before": images_before, "images_after": images_after, "viewed": viewed}),
        );
        self.items = items;
        self.items.extend(tail);
        Ok(())
    }

    /// Between turns: take up what another process did with this session since this one last saved it (the terminal and
    /// the browser both open on it). That process saved its transcript and, with it, its hash in meta.json; a person's
    /// edit of transcript.json leaves meta.json as it was, and is taken up as an edit.
    pub fn sync(&mut self) -> Result<bool, CallError> {
        let disk = read_json(&self.state_dir.join("meta.json")).map_err(|e| local_error("meta.json", e))?;
        let Some(theirs) = disk.as_ref().and_then(|d| text(&d["transcript_sha"])) else { return Ok(false) };
        if theirs == self.transcript_sha {
            return Ok(false);
        }
        match std::fs::read(self.transcript_path()) {
            Ok(raw) if sha(&raw) == theirs => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(local_error("transcript.json", e)),
        }
        self.load_state()?;
        self.context_est = None;
        Ok(true)
    }

    pub fn save_meta(&mut self) -> Result<(), CallError> {
        self.meta["elapsed_s"] = round_to(now() - self.amount("t0"), 1).into();
        write_json(&self.state_dir.join("meta.json"), &self.meta).map_err(|e| local_error("meta.json", e))?;
        Ok(())
    }

    /// Resume after a restart. Returns true when a previous state existed.
    pub fn load_state(&mut self) -> Result<bool, CallError> {
        let meta = read_json(&self.state_dir.join("meta.json")).map_err(|e| local_error("meta.json", e))?;
        let Some(Value::Object(saved)) = meta.filter(util::truthy) else { return Ok(false) };
        if let Some(meta) = self.meta.as_object_mut() {
            meta.extend(saved);
        }
        self.link.turn = self.count("turn");
        self.edited_pending = util::truthy(&self.meta["transcript_edit_pending"]);
        let Ok(raw) = std::fs::read(self.transcript_path()) else { return Ok(true) };
        match items_in(&raw) {
            Ok(items) => {
                self.items = items;
                self.transcript_sha = sha(&raw);
            }
            Err(_) => {
                self.items = self.last_good_items()?;
                self.transcript_sha.clear();
            }
        }
        self.saved_len = self.items.len();
        Ok(true)
    }

    pub(crate) fn last_good_items(&self) -> Result<Vec<Value>, CallError> {
        let read = std::fs::read(self.last_good());
        let items = read.and_then(|raw| items_in(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)));
        items.map_err(|e| local_error("transcript.last_good.json", e))
    }

    // ---- credentials ---------------------------------------------------------------------------------------------- //
    /// The secret for the next call and which credential it is: "chatgpt", "google", "api_key" or "none".
    pub fn credentials(&self, force_refresh: bool) -> Result<(Option<String>, &'static str), CallError> {
        let mode = text(&self.cfg["auth"]).unwrap_or("auto");
        if mode == "google" {
            return Ok((Some(crate::google::token(force_refresh)?), "google"));
        }
        if plan_signs(&self.cfg, &self.store) {
            return Ok((Some(self.store.access_token(force_refresh)?), "chatgpt"));
        }
        if mode == "auto" || mode == "api_key" {
            let variable = text(&self.cfg["api_key_env"]).unwrap_or(self.provider.api_key_env());
            if let Some(key) = auth::api_key(&self.store, Some(variable)) {
                return Ok((Some(key), "api_key"));
            }
        }
        Ok((None, "none"))
    }

    /// The host calls go to, for messages.
    pub(crate) fn service(&self) -> String {
        Some(url_host(self.cfg["api_base"].as_str().unwrap_or_default()))
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "the service".into())
    }

    // ---- lifecycle ------------------------------------------------------------------------------------------------ //
    /// Lock the session directory, so that two processes (e.g. terminal and browser) cannot corrupt one session. The
    /// lock is held until the file is dropped.
    pub fn lock(&self) -> Result<File, RunError> {
        let open = || {
            std::fs::create_dir_all(&self.state_dir)?;
            OpenOptions::new().create(true).append(true).open(self.state_dir.join("session.lock"))
        };
        let file = open().map_err(|e| local_error("session.lock", e))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => {
                Err(RunError::Busy(SessionBusy(self.h.file_name().unwrap_or_default().to_string_lossy().into())))
            }
            Err(TryLockError::Error(e)) => Err(local_error("session.lock", e).into()),
        }
    }

    /// Load state, config and prompt. Returns whether an earlier run of this session was resumed.
    pub fn start(&mut self) -> Result<bool, CallError> {
        let resumed = self.load_state()?;
        self.state_loaded = true;
        self.load_config()?;
        self.provider = providers::get(text(&self.cfg["provider"]))
            .map_err(|why| local_error("config.json", io::Error::new(io::ErrorKind::InvalidInput, why)))?;
        self.load_prompt()?;
        self.meta["src_hash"] = format!("{}/{}", brand::COMMAND, brand::VERSION).into();
        if resumed {
            self.repair_tool_pairs()?;
        }
        Ok(resumed)
    }

    pub fn status_line(&self) -> String {
        let cost = match self.meta["cost_known"] == false {
            true => String::new(),
            false => format!(" | ${:.2}", self.amount("cost_usd")),
        };
        let window = whole(&self.cfg["context_window"]).map(|w| format!(" / {}", commas(w))).unwrap_or_default();
        let count = |key: &str| commas(self.count(key));
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost} | {:.1} min elapsed",
            self.count("turn"),
            count("last_context_tokens"),
            count("input_tokens"),
            count("cached_tokens"),
            count("output_tokens"),
            (now() - self.amount("t0")) / 60.0
        )
    }

    pub(crate) fn finish(&mut self, status: &str, summary: &str) -> Result<(), CallError> {
        self.meta["status"] = status.into();
        self.meta["finish_summary"] = summary.into();
        let result = std::fs::write(self.link.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"));
        result.map_err(|e| local_error("result.md", e))?;
        self.link.journal("finish", json!({"status": status, "summary": util::clip(summary, 2000)}))?;
        self.save_transcript(true)?;
        self.save_meta()?;
        let cost = match self.meta["cost_known"] == false {
            true => "cost unknown".to_string(),
            false => format!("${:.2}", self.amount("cost_usd")),
        };
        self.link.log(&format!("finished: {status} after {} turns, {cost}", self.count("turn")));
        Ok(())
    }
}

/// The items of a transcript file: `{"items": [...]}` or the bare list.
fn items_in(raw: &[u8]) -> Result<Vec<Value>, String> {
    let data = pyjson::loads_bytes(raw)?;
    let items = match data {
        Value::Object(mut map) => map.shift_remove("items").ok_or("there is no \"items\"")?,
        other => other,
    };
    match items {
        Value::Array(items) if items.iter().all(Value::is_object) => Ok(items),
        _ => Err("expected {\"items\": [ {...}, ... ]}".into()),
    }
}

/// Why a turn did not run to an end of its own.
#[derive(Clone, Debug, PartialEq)]
pub enum RunError {
    /// Another process owns the session: nothing was loaded or saved.
    Busy(SessionBusy),
    /// It was cancelled, or this machine got in the way (the session's files, say).
    Stopped(CallError),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Busy(e) => e.fmt(f),
            RunError::Stopped(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for RunError {}

impl From<CallError> for RunError {
    fn from(e: CallError) -> Self {
        RunError::Stopped(e)
    }
}
