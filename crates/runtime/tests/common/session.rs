//! A session directory laid out for a headless run, and ways to look into it afterwards.

use rusthand_runtime::agent::Agent;
use rusthand_runtime::auth::Store;
use rusthand_runtime::pyjson::loads;
use rusthand_runtime::util::{read_json, shell_path, write_json};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

pub const PROMPT: &str = include_str!("../../../cli/assets/prompt.md");

/// What a display was told, in order.
pub type Seen = Arc<Mutex<Vec<(String, Value)>>>;

pub struct Session {
    pub dir: TempDir,
    pub h: PathBuf,
    pub work: PathBuf,
}

impl Session {
    /// A session whose calls go to `url`, with more settings in `config`.
    pub fn new(url: &str, config: Value) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let (h, work) = (dir.path().join("session"), dir.path().join("work"));
        std::fs::create_dir_all(&h).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(h.join("prompt.md"), PROMPT).unwrap();
        std::fs::write(h.join("task.md"), "Create hello.txt containing hello.\n").unwrap();
        let mut cfg = json!({"api_base": url, "model": "fake", "workdir": work.to_str(), "bash_timeout_s": 20,
            "auth": "none", "pricing_per_token": {"input": 1e-5, "cached_input": 1e-6, "output": 5e-5}});
        cfg.as_object_mut().unwrap().extend(config.as_object().unwrap().clone());
        write_json(&h.join("config.json"), &cfg).unwrap();
        Session { dir, h, work }
    }

    /// The agent of this session, quiet, quick to retry, and without the credentials of whoever runs the tests.
    pub fn agent(&self) -> Agent {
        let mut agent = Agent::new(&self.h).unwrap();
        agent.link.log_to_stderr = false;
        agent.retry_delay_s = 0.01;
        agent.store = Store::new(&self.dir.path().join("home"));
        agent
    }

    pub fn configure(&self, key: &str, value: Value) {
        let path = self.h.join("config.json");
        let mut cfg = read_json(&path).unwrap().unwrap();
        cfg[key] = value;
        write_json(&path, &cfg).unwrap();
    }

    pub fn meta(&self) -> Value {
        read_json(&self.h.join(".state").join("meta.json")).unwrap().unwrap()
    }

    pub fn items(&self) -> Vec<Value> {
        let data = read_json(&self.h.join("transcript.json")).unwrap().unwrap();
        data["items"].as_array().unwrap().clone()
    }

    /// The journal's records of one kind.
    pub fn journal(&self, kind: &str) -> Vec<Value> {
        let text = std::fs::read_to_string(self.h.join("log").join("journal.jsonl")).unwrap_or_default();
        text.lines().map(|line| loads(line).unwrap()).filter(|rec| rec["kind"] == kind).collect()
    }

    /// The results the model got from its tool calls (Responses format).
    pub fn outputs(&self) -> Vec<String> {
        let results = self.items().into_iter().filter(|i| i["type"] == "function_call_output");
        results.map(|i| i["output"].as_str().unwrap().to_string()).collect()
    }
}

/// A bash command that puts `items` into transcript.json, the way a model edits its context.
pub fn edit_command(dir: &Path, items: &Value) -> String {
    let file = dir.join("edited.json");
    write_json(&file, &json!({ "items": items })).unwrap();
    format!("cp '{}' \"$RUSTHAND_SESSION/transcript.json\"", shell_path(&file))
}

/// Record everything the agent shows.
pub fn watch(agent: &mut Agent) -> Seen {
    let seen = Seen::default();
    let into = seen.clone();
    agent.link.observer = Some(Box::new(move |kind, data| into.lock().unwrap().push((kind.to_string(), data.clone()))));
    seen
}

/// What was shown of one kind.
pub fn shown(seen: &Seen, kind: &str) -> Vec<Value> {
    seen.lock().unwrap().iter().filter(|(k, _)| k == kind).map(|(_, d)| d.clone()).collect()
}

/// The harness notes in a Responses transcript.
pub fn notes(items: &[Value]) -> Vec<String> {
    let texts = items.iter().filter(|i| i["role"] == "developer").map(|i| &i["content"][0]["text"]);
    texts.map(|t| t.as_str().unwrap().to_string()).collect()
}
