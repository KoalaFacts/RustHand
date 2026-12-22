//! Sessions on disk. A session is a runtime directory under `$RUSTHAND_HOME/sessions/<id>/` with the runtime's usual
//! layout (prompt.md, config.json, transcript.json, log/, .state/) plus session.json (cwd, created, mode).

use crate::assets::PROMPT;
use crate::context::same_folder;
use crate::settings::{Config, Home};
use rusthand_runtime::agent::Agent;
use rusthand_runtime::pyjson::{dumps, round_to};
use rusthand_runtime::util::{clip, local_time, now, read_json, replace, truthy, uuid4_hex, write_json};
use serde_json::{json, Value};
use std::error::Error;
use std::fs::{OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// In a trashed session: when it was put there.
pub const TRASHED_AT: &str = ".trashed-at";
/// Added to the system prompt in web and desktop sessions only, the interfaces that render Markdown images; the
/// terminal interface and headless runs keep prompt.md as it is.
const DISPLAY_NOTE: &str = "\n## Displaying images\n\n\
In the web and desktop interfaces, show a local image in your reply with `![description](path/to/image.png)`.\n\
Paths can be absolute or relative to the working directory. Images must be in the working directory, session directory,\n\
or system temporary directory. Adding an image to your transcript lets you inspect it; it does not display it in your\n\
reply.\n";
/// Added to the system prompt in interactive sessions only.
const INTERACTIVE_NOTE: &str = "\nThis is an interactive session with a person. A reply without a tool call ends your \
turn and is shown to them; their next message continues the session.\n";

/// How a session is started.
#[derive(Clone, Debug, Default)]
pub struct New<'a> {
    /// The folder to work in; `None` gives the session a folder of its own.
    pub cwd: Option<&'a Path>,
    pub interactive: bool,
    pub web: bool,
    pub overrides: Config,
    /// The folder is only where it works, not a project whose instructions are wanted.
    pub no_project: bool,
    pub worktree: Option<Worktree>,
}

/// A project's own branch and folder, trusted as the project's main folder is.
#[derive(Clone, Debug, PartialEq)]
pub struct Worktree {
    pub project: PathBuf,
    pub branch: String,
    pub base: String,
}

/// What lists show of a session.
#[derive(Clone, Debug)]
pub struct Info {
    pub path: PathBuf,
    /// session.json
    pub data: Value,
    /// The runtime's counters.
    pub meta: Value,
    pub title: String,
    pub turns: i64,
    pub updated: f64,
    /// When the person last sent a message: what lists are ordered by, so a session does not move while it works.
    pub asked: f64,
    pub has_messages: bool,
}

impl Info {
    pub fn id(&self) -> String {
        self.path.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    pub fn cwd(&self) -> &str {
        self.data["cwd"].as_str().unwrap_or_default()
    }

    pub fn interactive(&self) -> bool {
        truthy(&self.data["interactive"])
    }

    /// The selected folder, not the working directory; older sessions were always started in a project.
    pub fn project(&self) -> Option<&str> {
        self.data.get("project").unwrap_or(&self.data["cwd"]).as_str()
    }

    fn used(&self) -> bool {
        self.turns != 0 || self.has_messages
    }
}

/// What a branch keeps of its session; the default is everything.
#[derive(Clone, Debug, Default)]
pub struct Kept {
    pub items: Option<Vec<Value>>,
    pub messages: Option<Value>,
    /// The journal is shown without the person's messages from this number on.
    pub rewind_users: Option<usize>,
}

impl Home {
    pub fn create(&self, new: New) -> Result<PathBuf> {
        let id = format!("{}-{}", local_time("%Y%m%d-%H%M%S"), &uuid4_hex()[..6]);
        let dir = self.sessions_dir().join(&id);
        std::fs::create_dir_all(&dir)?;
        let project = new.cwd.is_some() && !new.no_project;
        let cwd = match new.cwd {
            Some(cwd) => cwd.to_path_buf(),
            None => {
                // outside the session: trashing its conversation must not remove files a branch still works on
                let own = self.0.join("workspaces").join(&id);
                std::fs::create_dir_all(&own)?;
                std::path::absolute(own)?
            }
        };
        let note = |on: bool, text: &'static str| if on { text } else { "" };
        let prompt = [PROMPT, note(new.web, DISPLAY_NOTE), note(new.interactive, INTERACTIVE_NOTE)].concat();
        std::fs::write(dir.join("prompt.md"), prompt)?;
        let mut config = self.new_config(&cwd, new.interactive, &new.overrides)?;
        // Decided once, when the session starts: a folder the person has not said they trust keeps its AGENTS.md and
        // project skills out of the context, wherever the session was started from.
        if project {
            let trusted_in = new.worktree.as_ref().map_or(&cwd, |w| &w.project);
            let trusted = self.trust(trusted_in) == Some(true);
            config.entry("project_instructions").or_insert(trusted.into());
        } else {
            config.insert("workdir".into(), cwd.to_string_lossy().into());
            config.insert("project_instructions".into(), false.into());
        }
        write_json(&dir.join("config.json"), &config.into())?;
        let folder = cwd.to_string_lossy();
        let mut info = json!({"id": id, "cwd": folder, "project": if project { Some(&folder) } else { None },
            "created": local_time("%Y-%m-%dT%H:%M:%S%z"), "interactive": new.interactive});
        if let (Some(worktree), true) = (new.worktree, project) {
            info["project"] = worktree.project.to_string_lossy().into();
            info["worktree"] = json!({"branch": worktree.branch, "base": worktree.base});
        }
        write_json(&dir.join("session.json"), &info)?;
        Ok(dir)
    }

    fn session_dirs(&self) -> impl Iterator<Item = PathBuf> {
        let entries = std::fs::read_dir(self.sessions_dir()).into_iter().flatten().flatten();
        entries.map(|e| e.path()).filter(|d| d.is_dir())
    }

    fn sessions(&self, wanted: impl Fn(&Info) -> bool) -> Vec<Info> {
        let mut found: Vec<Info> = self.session_dirs().filter_map(|d| info(&d)).collect();
        found.retain(|s| s.used() && wanted(s));
        found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
        found
    }

    /// Every session the person has sent a message in, or that has run a model call; the one they wrote to last first.
    pub fn all_sessions(&self) -> Vec<Info> {
        self.sessions(|_| true)
    }

    /// Those started in `cwd`; the interactive ones, unless told otherwise.
    pub fn sessions_in(&self, cwd: &Path, interactive_only: bool) -> Vec<Info> {
        let cwd = cwd.to_string_lossy();
        self.sessions(|s| same_folder(s.cwd(), &cwd) && (s.interactive() || !interactive_only))
    }

    /// The one session whose ID starts with `prefix`.
    pub fn find(&self, prefix: &str) -> Option<PathBuf> {
        let named = |d: &PathBuf| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with(prefix));
        let mut matches = self.session_dirs().filter(named);
        matches.next().filter(|_| matches.next().is_none())
    }

    /// A new session in the same folder holding the conversation of the one in `dir`: the transcript, the journal it
    /// is shown from, the message records, the images and the file snapshots; titled "… (branch)". `dir` is left as
    /// it is, and so are the files in the folder: both sessions work on them.
    pub fn fork(&self, dir: &Path, kept: Kept) -> Result<PathBuf> {
        let source = info(dir).ok_or("this session's session.json cannot be read")?;
        let items = kept.items.unwrap_or_else(|| transcript_items(dir));
        let cwd = match source.cwd() {
            "" => std::env::current_dir()?,
            cwd => cwd.into(),
        };
        let interactive = source.data.get("interactive").is_none_or(truthy);
        let no_project = source.project().is_none();
        let new = self.create(New { cwd: Some(&cwd), interactive, no_project, ..New::default() })?;
        for name in ["config.json", "prompt.md", "snapshots.json", "images", "snapshots.git"] {
            copy(&dir.join(name), &new.join(name))?;
        }
        let journal = Path::new("log").join("journal.jsonl");
        std::fs::create_dir_all(new.join("log"))?;
        copy(&dir.join(&journal), &new.join(&journal))?;
        let mut meta = source.meta;
        if let Some(users) = kept.rewind_users {
            // what came after, taken back as a rewind takes it back
            let line = json!({"ts": round_to(now(), 3), "turn": meta.get("turn").unwrap_or(&json!(0)),
                "kind": "rewind", "users": users});
            let mut file = OpenOptions::new().create(true).append(true).open(new.join(&journal))?;
            file.write_all((dumps(&line) + "\n").as_bytes())?;
        }
        let messages = kept.messages.or_else(|| read_json(&dir.join("messages.json")).ok().flatten());
        write_json(&new.join("messages.json"), &messages.unwrap_or_else(|| json!([])))?;
        meta["status"] = "idle".into();
        meta["finish_summary"] = Value::Null;
        std::fs::create_dir_all(new.join(".state"))?;
        write_json(&new.join(".state").join("meta.json"), &meta)?;
        let mut agent = Agent::new(&new)?; // writes the transcript with its hash and last good copy
        agent.link.log_to_stderr = false;
        agent.start()?;
        agent.items = items;
        agent.save_transcript(true)?;
        agent.save_meta()?;
        let title = if source.title.is_empty() { "Untitled" } else { &source.title };
        let title = if title.ends_with("(branch)") { title.to_string() } else { format!("{title} (branch)") };
        set_title(&new, &title)?;
        Ok(new)
    }

    /// Take a session out of every list by moving it to trash/: not deleted, so a mistake can be undone by moving it
    /// back. Refused while a turn runs in it elsewhere.
    pub fn trash(&self, dir: &Path) -> Result<PathBuf> {
        std::fs::create_dir_all(dir.join(".state"))?;
        // Taken even when no turn has made the lock file yet (a branch that never ran).
        let lock = OpenOptions::new().create(true).append(true).open(dir.join(".state").join("session.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let why = "the model is working in that session in another RustHand; stop it there first";
                return Err(why.into());
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        // Held until the folder has moved, so that a turn starting meanwhile is refused instead of writing into it.
        // Windows cannot move a folder with an open file in it; there, a turn that starts in this moment has the lock
        // file open itself, which makes the move fail.
        let lock = (!cfg!(windows)).then_some(lock);
        let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let trash = self.0.join("trash");
        std::fs::create_dir_all(&trash)?;
        let mut target = trash.join(&name);
        if target.exists() {
            target = trash.join(format!("{name}-{}", now() as i64));
        }
        // written before the session is where gc looks
        std::fs::write(dir.join(TRASHED_AT), "")?;
        replace(dir, &target)?;
        drop(lock);
        Ok(target)
    }
}

/// Copy a file or a folder; one that is not there is passed over.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if from.is_file() {
        std::fs::copy(from, to)?;
    }
    Ok(())
}

fn modified(path: &Path) -> f64 {
    let at = std::fs::metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
    at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// What session.json and the runtime say of a session; `None` when session.json is no JSON object.
pub fn info(dir: &Path) -> Option<Info> {
    let read = |path: &Path| read_json(path).ok().flatten();
    let data = read(&dir.join("session.json")).filter(Value::is_object)?;
    let meta_path = dir.join(".state").join("meta.json");
    let meta = read(&meta_path).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let updated = modified(&if truthy(&meta) { meta_path } else { dir.join("session.json") });
    let records = read(&dir.join("messages.json")).unwrap_or_default();
    let last = records.as_array().and_then(|r| r.last()).and_then(|r| r["time"].as_f64());
    let title = data["title"].as_str().filter(|t| !t.is_empty()).map(String::from);
    Some(Info {
        title: title.unwrap_or_else(|| first_user_text(dir)),
        turns: meta["turn"].as_i64().unwrap_or(0),
        updated,
        asked: last.filter(|t| *t != 0.0).unwrap_or(updated),
        has_messages: last.is_some(),
        path: dir.into(),
        data,
        meta,
    })
}

/// The items of transcript.json, whether wrapped in `{"items": [...]}` or edited as a bare list.
pub fn transcript_items(dir: &Path) -> Vec<Value> {
    let mut data = read_json(&dir.join("transcript.json")).ok().flatten().unwrap_or_default();
    let items = if data.is_object() { data["items"].take() } else { data };
    match items {
        Value::Array(items) => items.into_iter().filter(Value::is_object).collect(),
        _ => Vec::new(),
    }
}

/// The person's first words in the session, without the context block that precedes them.
pub fn first_user_text(dir: &Path) -> String {
    let items = transcript_items(dir);
    let Some(first) = items.iter().find(|it| it["role"] == "user") else { return String::new() };
    // Chat Completions keeps a message without images as a bare string, the other APIs as a list of parts
    let text = match &first["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|c| c["text"].as_str()).collect(),
        _ => String::new(),
    };
    let said = text.rsplit("</context>").next().unwrap_or_default().trim();
    clip_title(said.lines().next().unwrap_or_default(), 80)
}

/// A first line too long to be a title, ended at a word with an ellipsis: cut mid-word, it reads as a fault.
pub fn clip_title(line: &str, limit: usize) -> String {
    if line.chars().count() <= limit {
        return line.into();
    }
    let mut cut = clip(line, limit - 1);
    // text without spaces (Chinese, a path) is cut where it is
    if let Some(space) = cut.rfind(' ').filter(|at| cut[..*at].chars().count() > limit / 2) {
        cut = &cut[..space];
    }
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

pub fn set_title(dir: &Path, title: &str) -> io::Result<()> {
    let path = dir.join("session.json");
    let mut data = read_json(&path)?.ok_or(io::ErrorKind::NotFound)?;
    data["title"] = title.into();
    write_json(&path, &data).map(drop)
}
