//! Running git, for RustHand itself.

use rusthand_runtime::proc::Tree;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

/// How a command of git's ended.
#[derive(Debug)]
pub struct Done {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Done {
    /// What it said went wrong.
    pub fn problem(&self) -> String {
        let said = if self.stderr.trim().is_empty() {
            String::from_utf8_lossy(&self.stdout).into_owned()
        } else {
            self.stderr.clone()
        };
        rusthand_runtime::util::clip(said.trim(), 500).to_string()
    }
}

#[derive(Debug)]
pub enum GitError {
    Missing,
    /// It took longer than this; it and all it started were killed, and it has ended.
    TooLong(Duration),
    Failed(io::Error),
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::Missing => f.write_str("git is not installed"),
            GitError::TooLong(limit) => write!(f, "git took longer than {}s", limit.as_secs()),
            GitError::Failed(e) => write!(f, "git could not run ({e})"),
        }
    }
}

impl std::error::Error for GitError {}

/// Run git in `cwd`.
///
/// A repository's own .git/config can name a command (core.fsmonitor) that `git status` would run: it is turned off,
/// or looking at a folder nobody has trusted yet would run code from it. Paths come back as they are rather than
/// quoted. Variables that point git at another repository are taken out of its environment.
pub fn run(cwd: &Path, args: &[impl AsRef<OsStr>], limit: Duration) -> Result<Done, GitError> {
    let mut command = Command::new("git");
    command.args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false"]).args(args).current_dir(cwd);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_uppercase().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command.env("GIT_TERMINAL_PROMPT", "0"); // nobody is at a terminal to answer
                                             // Looking at a repository must not write to it: git would refresh its index, and get in the way of the person's git.
    command.env("GIT_OPTIONAL_LOCKS", "0");
    run_command(command, limit)
}

/// Run any command and take in what it prints.
pub fn run_command(mut command: Command, limit: Duration) -> Result<Done, GitError> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut tree = Tree::spawn(command).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => GitError::Missing,
        _ => GitError::Failed(e),
    })?;
    let stdout = tree.child.stdout.take().map(|from: ChildStdout| reader(from));
    let stderr = tree.child.stderr.take().map(|from: ChildStderr| reader(from));
    let status = match tree.wait(Some(limit)).map_err(GitError::Failed)? {
        Some(status) => status,
        None => {
            tree.kill().map_err(GitError::Failed)?;
            return Err(GitError::TooLong(limit));
        }
    };
    let taken = |thread: Option<JoinHandle<Vec<u8>>>| thread.and_then(|t| t.join().ok()).unwrap_or_default();
    let (stdout, stderr) = (taken(stdout), taken(stderr));
    Ok(Done { ok: status.success(), stdout, stderr: String::from_utf8_lossy(&stderr).into_owned() })
}

fn reader(mut from: impl Read + Send + 'static) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut raw = Vec::new();
        let _ = from.read_to_end(&mut raw);
        raw
    })
}
