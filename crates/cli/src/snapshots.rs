//! Per-turn snapshots of the working directory, for /undo.
//!
//! Every folder worked in has one private git repository under `~/.rusthand/snapshots/`, shared by all its sessions:
//! its work tree is the folder, and before every turn the current files are committed there; /undo compares that
//! checkpoint with the files now and restores what the turn changed. A session only keeps the list of its own
//! checkpoints (snapshots.json), so a second session in a folder adds what changed, not another copy of everything. In
//! a git repository the private one borrows the project's object store (objects/info/alternates): files the project has
//! committed are already there and are not stored again. Nothing is ever written to the project's own repository, index
//! or branches. Files the project's .gitignore excludes are not snapshotted (and so not restored).
//!
//! Files come back byte for byte: line endings are left alone whatever git's settings and the project's .gitattributes
//! say (Git for Windows converts them unless told not to).

use crate::context::resolve;
use crate::gitrun::{self, Done, GitError};
use crate::manage::remove_link;
use crate::settings::Home;
use rusthand_runtime::brand::user_home;
use rusthand_runtime::util::{clip, now, read_json, sha, uuid4_hex, write_json, FileLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// For one git command. It is there for a git that hangs: on a busy computer a small command can take a minute.
const LONG: Duration = Duration::from_secs(120);
/// Where the terminal takes no input meanwhile and nothing is lost by giving up ([`Snapshots::hurried`]).
const SHORT: Duration = Duration::from_secs(30);
/// A larger file is left out (data, media, archives: rarely what a turn edits, and copying them would cost seconds
/// before the first model call and hundreds of megabytes). Once left out it stays out, so undo never mistakes it for a
/// new file.
const MOST_FILE_BYTES: u64 = 1024 * 1024;
/// What can be made again.
const LEFT_OUT: &str =
    "node_modules/\n.venv/\nvenv/\n__pycache__/\n*.pyc\n.mypy_cache/\n.pytest_cache/\n.ruff_cache/\n\
.tox/\n.DS_Store\n";
/// The files as they are: no line ending is changed and no filter of the project's runs.
const ATTRIBUTES: &str = "* -text -filter -ident !working-tree-encoding\n";
/// Characters of paths given to one command: Windows allows about 32,000 in all.
const MOST_ARGUMENTS: usize = 20_000;

#[derive(Clone, Debug, PartialEq)]
pub enum SnapshotError {
    /// Someone changed the same lines a turn changed. Nothing was restored; forcing it overwrites these paths.
    Conflict(Vec<String>),
    Failed(String),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let paths = match self {
            SnapshotError::Failed(why) => return f.write_str(why),
            SnapshotError::Conflict(paths) => paths,
        };
        let more = if paths.len() > 10 { format!(" and {} more", paths.len() - 10) } else { String::new() };
        let them = if paths.len() > 1 { "them" } else { "it" };
        write!(
            f,
            "{}{more} changed after the agent edited {them}, in the same places. Nothing was restored, so those \
             changes are kept.",
            paths[..paths.len().min(10)].join(", ")
        )
    }
}

impl std::error::Error for SnapshotError {}

impl From<io::Error> for SnapshotError {
    fn from(e: io::Error) -> Self {
        SnapshotError::Failed(e.to_string())
    }
}

type Result<T> = std::result::Result<T, SnapshotError>;

fn failed<T>(why: impl Into<String>) -> Result<T> {
    Err(SnapshotError::Failed(why.into()))
}

/// The files as they were before a turn.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Checkpoint {
    pub commit: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub time: f64,
    /// The session that made it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The files as they were at the turn's end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<f64>,
}

/// A file that differs: `A` it is there now and was not (undo removes it), `D` it is gone (undo brings it back), `M`.
pub type Change = (char, String);

/// A file in a diff.
#[derive(Clone, Debug, PartialEq)]
pub struct FileDiff {
    pub path: String,
    pub status: char,
    pub binary: bool,
    pub added: u64,
    pub deleted: u64,
}

#[derive(Clone, Debug)]
pub struct Diff {
    pub commit: String,
    pub to: String,
    pub files: Vec<FileDiff>,
    pub patch: String,
    /// The patch was longer than was asked for.
    pub cut: bool,
}

/// What a rewind would do to a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub file: FileDiff,
    /// Someone else's change in the file stays.
    pub kept: bool,
    pub conflict: bool,
}

/// The content a file is to have.
#[derive(Clone, Debug, PartialEq)]
enum Version {
    Object { mode: String, id: String },
    Merged(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    /// No one else touched it.
    Restore,
    /// Taken back around someone else's change.
    Kept,
    /// Someone changed the same lines; the result is the file before the first turn.
    Conflict,
}

struct Step {
    path: String,
    how: How,
    /// `None`: no file.
    result: Option<Version>,
    /// The commit the result is in.
    source: String,
}

#[derive(Default)]
struct State {
    disabled: Option<String>,
    overwritten: Option<(String, Vec<String>)>,
}

pub struct Snapshots {
    git_dir: PathBuf,
    index: PathBuf,
    workdir: PathBuf,
    limit: Duration,
    state: Mutex<State>,
}

/// The folder's snapshot repository, shared by every session that works in it.
fn store_for(home: &Home, workdir: &Path) -> PathBuf {
    let full = resolve(workdir);
    let mut text = full.to_string_lossy().into_owned();
    if cfg!(windows) {
        text = text.to_lowercase(); // one folder, however its name is typed
    }
    let name = full.file_name().map_or("root".into(), |n| n.to_string_lossy().into_owned());
    home.0.join("snapshots").join(format!("{name}-{}", &sha(text.as_bytes())[..16]))
}

impl Snapshots {
    pub fn new(home: &Home, session: &Path, workdir: &Path) -> Snapshots {
        // a session copied over from an old upstream version keeps its own store
        let own = session.join("snapshots.git");
        let git_dir = if own.join("HEAD").exists() { own } else { store_for(home, workdir) };
        let full = resolve(workdir);
        let everything = full == resolve(&user_home()) || full.parent().is_none();
        let why = format!("undo is off when working directly in {}", workdir.display());
        let state = State { disabled: everything.then_some(why), overwritten: None };
        let workdir = workdir.to_path_buf();
        Snapshots { git_dir, index: session.join("snapshots.json"), workdir, limit: LONG, state: Mutex::new(state) }
    }

    /// The same checkpoints, to look at only: a git that hangs is given up sooner.
    pub fn hurried(&self) -> Snapshots {
        Snapshots {
            git_dir: self.git_dir.clone(),
            index: self.index.clone(),
            workdir: self.workdir.clone(),
            limit: SHORT,
            state: Mutex::new(State { disabled: self.disabled(), overwritten: None }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Why there is no undo here.
    pub fn disabled(&self) -> Option<String> {
        self.state().disabled.clone()
    }

    /// After a forced restore: the commit of the files before it, and the paths it overwrote.
    pub fn overwritten(&self) -> Option<(String, Vec<String>)> {
        self.state().overwritten.clone()
    }

    /// What was overwritten has been offered back.
    pub fn forget_overwritten(&self) {
        self.state().overwritten = None;
    }

    /// One git at a time in the repository, across threads and processes: the terminal and the browser may work in the
    /// same folder at once.
    fn lock(&self) -> Result<FileLock> {
        Ok(FileLock::wait(&self.git_dir.join("rusthand.lock"))?)
    }

    fn raw_git(&self, args: &[&str]) -> Result<Done> {
        let place =
            [format!("--git-dir={}", self.git_dir.display()), format!("--work-tree={}", self.workdir.display())];
        let fixed = [
            "user.name=rusthand",
            "user.email=rusthand@localhost",
            "commit.gpgsign=false",
            "core.autocrlf=false",
            "core.safecrlf=false",
            "core.longpaths=true",
            // `rusthand gc` does it; without the second, each commit still starts a `git maintenance` that finds nothing
            // to do
            "gc.auto=0",
            "maintenance.auto=false",
        ];
        let settings = fixed.iter().flat_map(|setting| ["-c", setting]);
        let all: Vec<&str> = place.iter().map(String::as_str).chain(settings).chain(args.iter().copied()).collect();
        run_in_store(&self.git_dir, &self.workdir, &all, self.limit).or_else(|e| failed(format!("{e}")))
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let done = self.raw_git(args)?;
        if !done.ok {
            return failed(done.problem());
        }
        Ok(String::from_utf8_lossy(&done.stdout).into_owned())
    }

    // ---- checkpoints ---------------------------------------------------------------------------------------------- //
    /// This session's checkpoints, oldest first.
    pub fn entries(&self) -> Vec<Checkpoint> {
        let data = read_json(&self.index).ok().flatten().unwrap_or_default();
        serde_json::from_value(data).unwrap_or_default()
    }

    fn save(&self, entries: &[Checkpoint]) -> Result<()> {
        write_json(&self.index, &json!(entries))?;
        Ok(())
    }

    fn commit(&self, message: &str) -> Result<String> {
        if !self.git_dir.join("HEAD").exists() {
            self.git(&["init", "-q"])?;
            let info = self.git_dir.join("info");
            std::fs::create_dir_all(&info)?;
            append(&info.join("exclude"), LEFT_OUT)?;
            std::fs::write(self.git_dir.join("workdir"), format!("{}\n", resolve(&self.workdir).display()))?;
            self.borrow_objects();
        }
        let attributes = self.git_dir.join("info").join("attributes");
        if !attributes.exists() {
            std::fs::write(attributes, ATTRIBUTES)?;
        }
        // A nested repository with no commit yet cannot be a gitlink, and `add` fails on it. It is skipped only until it
        // has a commit, so the restore check still sees it then.
        let mut nested = self.leave_out_large()?;
        nested.retain(|path| {
            git_in(&self.workdir.join(path), &["rev-parse", "--verify", "-q", "HEAD"], self.limit).is_none()
        });
        let skipped = nested.iter().map(|path| format!(":(exclude,literal){}", path.trim_end_matches('/')));
        let skipped: Vec<String> = skipped.collect();
        let add = ["add", "-A", "--", "."].into_iter().chain(skipped.iter().map(String::as_str));
        self.git(&add.collect::<Vec<_>>())?;
        self.git(&["commit", "-q", "--allow-empty", "--no-verify", "-m", message])?;
        self.head()
    }

    /// The commit just made. Read from its file when it is there: starting git takes a tenth of a second on Windows.
    fn head(&self) -> Result<String> {
        let read = |name: &str| std::fs::read_to_string(self.git_dir.join(name)).ok();
        let id = read("HEAD").and_then(|head| read(head.trim().strip_prefix("ref: ")?));
        match id.map(|id| id.trim().to_string()).filter(|id| id.len() >= 40) {
            Some(id) => Ok(id),
            None => Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_string()),
        }
    }

    /// In a git repository: read the project's objects instead of storing a copy (they are never written to).
    fn borrow_objects(&self) {
        let Some(common) = git_in(&self.workdir, &["rev-parse", "--git-common-dir"], self.limit) else { return };
        let objects = resolve(&self.workdir.join(common.trim())).join("objects");
        let info = self.git_dir.join("objects").join("info");
        if objects.is_dir() && std::fs::create_dir_all(&info).is_ok() {
            // git wants forward slashes on Windows too
            let _ = std::fs::write(info.join("alternates"), rusthand_runtime::util::shell_path(&objects) + "\n");
        }
    }

    /// Exclude files not in the snapshots yet that are too large, for good. Returns the nested git repositories not in
    /// the snapshots yet ("name/").
    fn leave_out_large(&self) -> Result<Vec<String>> {
        let listed = self.git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
        let (nested, files): (Vec<&str>, Vec<&str>) =
            listed.split('\0').filter(|p| !p.is_empty()).partition(|p| p.ends_with('/'));
        let large = |path: &&&str| {
            std::fs::metadata(self.workdir.join(path)).is_ok_and(|meta| meta.is_file() && meta.len() > MOST_FILE_BYTES)
        };
        let excluded: String = files.iter().filter(large).map(|path| format!("/{}\n", literal(path))).collect();
        if !excluded.is_empty() {
            append(&self.git_dir.join("info").join("exclude"), &excluded)?;
        }
        Ok(nested.into_iter().map(String::from).collect())
    }

    /// Record the files as they are before a turn. Returns the commit, or `None` when there is no undo.
    pub fn checkpoint(&self, label: &str) -> Option<String> {
        if self.disabled().is_some() {
            return None;
        }
        let label = clip(label, 200);
        let made = || {
            let _lock = self.lock()?;
            let commit = self.commit(&format!("before: {label}"))?;
            let mut entries = self.entries();
            let owner = self.index.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned());
            let entry =
                Checkpoint { commit: commit.clone(), label: label.into(), time: now(), owner, ..Default::default() };
            entries.push(entry);
            self.save(&entries)?;
            Ok(commit)
        };
        made()
            .map_err(|e: SnapshotError| self.state().disabled = Some(format!("undo is off for this session: {e}")))
            .ok()
    }

    /// [`Snapshots::checkpoint`] in a thread of its own, so a turn's first model call does not wait for it; `then` gets
    /// the commit. The answer says whether both are done: the agent runs no command before
    /// ([`Agent::tools_gate`](rusthand_runtime::agent::Agent::tools_gate)).
    pub fn checkpoint_in_background(
        self: &Arc<Self>,
        label: &str,
        then: impl FnOnce(Option<String>) + Send + 'static,
    ) -> rusthand_runtime::agent::Gate {
        /// Set even when the thread ends in a panic: a turn must not wait for ever.
        struct Finished(Arc<AtomicBool>);
        impl Drop for Finished {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let done = Arc::new(AtomicBool::new(false));
        let (own, label, finished) = (self.clone(), label.to_string(), Finished(done.clone()));
        std::thread::spawn(move || {
            let _finished = finished;
            then(own.checkpoint(&label));
        });
        Arc::new(move || done.load(Ordering::Acquire))
    }

    /// Record the end of a turn, so undo cannot claim later edits as that turn's work.
    pub fn finish(&self, commit: &str, end: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut entries = self.entries();
        for entry in entries.iter_mut().filter(|e| e.commit == commit) {
            entry.end = Some(end.into());
            entry.end_time = Some(now());
        }
        self.save(&entries)
    }

    // ---- looking -------------------------------------------------------------------------------------------------- //
    /// Every file that differs between `commit` and the files now.
    pub fn changes_since(&self, commit: &str) -> Result<Vec<Change>> {
        let _lock = self.lock()?;
        self.changes(commit)
    }

    fn changes(&self, commit: &str) -> Result<Vec<Change>> {
        let now = self.commit("now")?;
        self.names(commit, &now, &[])
    }

    fn names(&self, from: &str, to: &str, spec: &[&str]) -> Result<Vec<Change>> {
        let args = ["diff", "--name-status", "--no-renames", "-z", from, to];
        let out = self.git(&[&args, spec].concat())?;
        let parts: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
        Ok(parts
            .as_chunks()
            .0
            .iter()
            .map(|[status, path]| (status.chars().next().unwrap_or('M'), path.to_string()))
            .collect())
    }

    /// What changed between `commit` and `to` (the files now when `None`): each file with its status and line counts,
    /// and the unified diff, cut at `most` characters. `path` narrows it to a file or a folder.
    pub fn diff(&self, commit: &str, to: Option<&str>, most: usize, path: &str) -> Result<Diff> {
        let _lock = self.lock()?;
        let to = match to {
            Some(to) => to.to_string(),
            None => self.commit("now")?,
        };
        let literal = format!(":(literal){path}");
        let spec: &[&str] = if path.is_empty() { &[] } else { &["--", &literal] };
        let files = self.files(commit, &to, spec)?;
        let mut patch = String::new();
        if most > 0 {
            let args =
                ["diff", "--no-renames", "--no-color", "--no-ext-diff", "--no-textconv", "--unified=3", commit, &to];
            patch = self.git(&[&args, spec].concat())?;
        }
        let kept = clip(&patch, most).len();
        let cut = kept < patch.len();
        patch.truncate(kept);
        Ok(Diff { commit: commit.into(), to, files, patch, cut })
    }

    fn files(&self, from: &str, to: &str, spec: &[&str]) -> Result<Vec<FileDiff>> {
        let status: BTreeMap<String, char> =
            self.names(from, to, spec)?.into_iter().map(|(s, path)| (path, s)).collect();
        let args = ["diff", "--numstat", "--no-renames", "-z", from, to];
        let out = self.git(&[&args, spec].concat())?;
        let read = |row: &str| {
            let mut parts = row.splitn(3, '\t');
            let (added, deleted, path) = (parts.next()?, parts.next()?, parts.next()?.to_string());
            let status = status.get(&path).copied().unwrap_or('M');
            let count = |n: &str| n.parse().unwrap_or(0);
            Some(FileDiff { path, status, binary: added == "-", added: count(added), deleted: count(deleted) })
        };
        Ok(out.split('\0').filter_map(read).collect())
    }

    // ---- planning ------------------------------------------------------------------------------------------------- //
    /// What going back before `entries` (oldest first) does to each file they changed. The turns' own edits are taken
    /// back newest first, as `git revert` would, so what changed between and after them stays. Also returns the commit
    /// of the files now. `None` for checkpoints without a recorded end.
    fn plan(&self, entries: &[Checkpoint]) -> Result<Option<(String, Vec<Step>)>> {
        let turns: Option<Vec<(&str, &str)>> =
            entries.iter().map(|e| Some((e.commit.as_str(), e.end.as_deref()?))).collect();
        let Some(turns) = turns.filter(|t| !t.is_empty()) else { return Ok(None) };
        self.check_overlap(entries)?;
        let now = self.commit("before safe restore")?;
        let mut owned = BTreeSet::new();
        for (before, end) in &turns {
            owned.extend(self.names(before, end, &[])?.into_iter().map(|(_, path)| path));
        }
        let owned: Vec<String> = owned.into_iter().collect();
        let mut trees = BTreeMap::new();
        for commit in turns.iter().flat_map(|(before, end)| [*before, *end]).chain([now.as_str()]) {
            if !trees.contains_key(commit) {
                trees.insert(commit.to_string(), self.tree(commit, &owned)?);
            }
        }
        let version = |commit: &str, path: &str| trees[commit].get(path).cloned();
        let mut steps = Vec::new();
        for path in owned {
            let current = version(&now, &path);
            let (mut result, mut how, mut source) = (current.clone(), How::Restore, now.as_str());
            for (before, end) in turns.iter().rev() {
                let (was, became) = (version(before, &path), version(end, &path));
                if was == became {
                    continue;
                }
                if result == became {
                    (result, source) = (was, before);
                    continue;
                }
                let Some(merged) = self.merge(&result, &became, &was)? else {
                    (how, source) = (How::Conflict, turns[0].0);
                    result = version(source, &path);
                    break;
                };
                (result, how) = (Some(Version::Merged(merged)), How::Kept);
            }
            let same = match &result {
                Some(Version::Merged(text)) => self.text(&current)?.as_ref() == Some(text),
                other => *other == current,
            };
            if !same {
                steps.push(Step { path, how, result, source: source.to_string() });
            }
        }
        Ok(Some((now, steps)))
    }

    /// Checkpoints can overlap across processes. A snapshot of the whole folder cannot say whose edits it holds then.
    fn check_overlap(&self, entries: &[Checkpoint]) -> Result<()> {
        let (Some(first), Some(last)) = (entries.first(), entries.last()) else { return Ok(()) };
        let session = self.index.parent().unwrap_or(Path::new(""));
        let here = resolve(&self.workdir);
        for other in std::fs::read_dir(session.parent().unwrap_or(session)).into_iter().flatten().flatten() {
            let (dir, name) = (other.path(), other.file_name().to_string_lossy().into_owned());
            if dir == session {
                continue;
            }
            let read = |file: &str| read_json(&dir.join(file)).ok().flatten();
            let Some(theirs) = read("snapshots.json") else { continue };
            let theirs: Vec<Checkpoint> = serde_json::from_value(theirs).unwrap_or_default();
            let overlaps = |e: &Checkpoint| {
                e.owner.as_deref() == Some(&name)
                    && !entries.iter().any(|own| own.commit == e.commit)
                    && e.time < last.end_time.unwrap_or(0.0)
                    && e.end_time.unwrap_or(f64::INFINITY) > first.time
            };
            let same_folder = || {
                let config = read("config.json").unwrap_or_default();
                config["workdir"].as_str().is_some_and(|w| resolve(Path::new(w)) == here)
            };
            if theirs.iter().any(overlaps) && same_folder() {
                return failed(
                    "Another session overlapped this turn in the same folder. Authorship is ambiguous; review the diff \
                     and restore individual changes in Git, or use separate worktrees for parallel work.",
                );
            }
        }
        Ok(())
    }

    /// Those of `paths` that `commit` has.
    fn tree(&self, commit: &str, paths: &[String]) -> Result<BTreeMap<String, Version>> {
        let mut found = BTreeMap::new();
        for some in batches(paths) {
            let args = [&["ls-tree", "-r", "-z", "--full-tree", commit, "--"], &some[..]].concat();
            for row in self.git(&args)?.split('\0') {
                let Some((about, path)) = row.split_once('\t') else { continue };
                let mut about = about.split(' ');
                if let (Some(mode), _, Some(id)) = (about.next(), about.next(), about.next()) {
                    if paths.binary_search(&path.to_string()).is_ok() {
                        found.insert(path.to_string(), Version::Object { mode: mode.into(), id: id.into() });
                    }
                }
            }
        }
        Ok(found)
    }

    /// A version's bytes when its lines can be merged: not absent, binary, a link or a nested repository.
    fn text(&self, version: &Option<Version>) -> Result<Option<Vec<u8>>> {
        let bytes = match version {
            Some(Version::Merged(bytes)) => bytes.clone(),
            Some(Version::Object { mode, id }) if mode == "100644" || mode == "100755" => {
                let done = self.raw_git(&["cat-file", "blob", id])?;
                if !done.ok {
                    return failed(done.problem());
                }
                done.stdout
            }
            _ => return Ok(None),
        };
        Ok(Some(bytes).filter(|b| !b.contains(&0)))
    }

    /// `ours` with the change from `base` to `theirs` applied, or `None` when they overlap.
    fn merge(
        &self,
        ours: &Option<Version>,
        base: &Option<Version>,
        theirs: &Option<Version>,
    ) -> Result<Option<Vec<u8>>> {
        let (Some(ours), Some(base), Some(theirs)) = (self.text(ours)?, self.text(base)?, self.text(theirs)?) else {
            return Ok(None);
        };
        let files = Scratch::with(&[("current", &ours), ("turn-end", &base), ("turn-start", &theirs)])?;
        let done = gitrun::run(&files.0, &["merge-file", "-p", "current", "turn-end", "turn-start"], LONG);
        Ok(done.ok().filter(|done| done.ok).map(|done| done.stdout))
    }

    // ---- going back ----------------------------------------------------------------------------------------------- //
    /// Take back the last turn's edits and drop its checkpoint; `None` when there is none.
    pub fn undo(&self, require_end: bool, force: bool) -> Result<Option<(Checkpoint, Vec<Change>)>> {
        let _lock = self.lock()?;
        let mut entries = self.entries();
        let Some(last) = entries.pop() else { return Ok(None) };
        let changes =
            match self.plan(std::slice::from_ref(&last))? {
                Some((now, steps)) => self.apply(&now, &steps, force)?,
                None if require_end => return failed(
                    "This checkpoint has no recorded turn end. Its authorship cannot be established; inspect the diff \
                     and restore individual files in Git instead.",
                ),
                None => self.put_back(&last.commit, self.changes(&last.commit)?)?,
            };
        self.save(&entries)?;
        Ok(Some((last, changes)))
    }

    fn position(entries: &[Checkpoint], commit: &str) -> usize {
        entries.iter().position(|e| e.commit == commit).unwrap_or(entries.len())
    }

    /// What rewinding to `commit` would do to each file, without doing it.
    pub fn preview_restore_to(&self, commit: &str) -> Result<Vec<Preview>> {
        let _lock = self.lock()?;
        let entries = self.entries();
        let Some((now, steps)) = self.plan(&entries[Self::position(&entries, commit)..])? else {
            return failed("These checkpoints have no recorded turn end. Use Git to restore reviewed files.");
        };
        let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
        let current = self.tree(&now, &paths)?;
        self.check_restore(&changes_of(&steps, &current))?;
        let mut stats: BTreeMap<String, FileDiff> = BTreeMap::new();
        for (source, paths) in by_source(&steps) {
            for some in batches(&paths) {
                let spec: Vec<String> = some.iter().map(|path| format!(":(literal){path}")).collect();
                let spec: Vec<&str> = std::iter::once("--").chain(spec.iter().map(String::as_str)).collect();
                stats.extend(self.files(&now, source, &spec)?.into_iter().map(|f| (f.path.clone(), f)));
            }
        }
        let mut out = Vec::new();
        for step in &steps {
            let was = current.get(&step.path).cloned();
            let status = status(was.is_some(), step.result.is_some());
            let mut file = FileDiff { path: step.path.clone(), status, binary: false, added: 0, deleted: 0 };
            if let Some(Version::Merged(text)) = &step.result {
                (file.added, file.deleted) = line_counts(&self.text(&was)?.unwrap_or_default(), text)?;
            } else if let Some(found) = stats.remove(&step.path) {
                file = FileDiff { status, ..found };
            }
            out.push(Preview { file, kept: step.how == How::Kept, conflict: step.how == How::Conflict });
        }
        Ok(out)
    }

    /// Rewind: take back the edits of the turns from `commit` on, whose checkpoints are dropped. A change someone else
    /// made to the same lines stops it ([`SnapshotError::Conflict`]) unless `force`; the files as they were are then in
    /// [`Snapshots::overwritten`], for [`Snapshots::restore_paths`].
    pub fn restore_to(&self, commit: &str, require_end: bool, force: bool) -> Result<Vec<Change>> {
        let _lock = self.lock()?;
        let entries = self.entries();
        let at = Self::position(&entries, commit);
        let changes = match self.plan(&entries[at..])? {
            Some((now, steps)) => self.apply(&now, &steps, force)?,
            None if require_end => {
                return failed("These checkpoints have no recorded turn end. Use Git to restore reviewed files.")
            }
            None => self.put_back(commit, self.changes(commit)?)?,
        };
        self.save(&entries[..at])?;
        Ok(changes)
    }

    /// Put back only `paths`, of the files that changed since `commit`; the checkpoint stays.
    pub fn restore_paths(&self, commit: &str, paths: &[&str]) -> Result<Vec<Change>> {
        let _lock = self.lock()?;
        let mut changes = self.changes(commit)?;
        changes.retain(|(_, path)| paths.contains(&path.as_str()));
        self.put_back(commit, changes)
    }

    /// Put back every file that changed since `commit`.
    pub fn restore(&self, commit: &str) -> Result<Vec<Change>> {
        let _lock = self.lock()?;
        self.put_back(commit, self.changes(commit)?)
    }

    fn apply(&self, now: &str, steps: &[Step], force: bool) -> Result<Vec<Change>> {
        let conflicts = steps.iter().filter(|s| s.how == How::Conflict).map(|s| s.path.clone());
        let conflicts: Vec<String> = conflicts.collect();
        if !conflicts.is_empty() && !force {
            return Err(SnapshotError::Conflict(conflicts));
        }
        let paths: Vec<String> = steps.iter().map(|s| s.path.clone()).collect();
        let changes = changes_of(steps, &self.tree(now, &paths)?);
        self.check_restore(&changes)?;
        for step in steps {
            match &step.result {
                None => self.remove(&step.path)?,
                Some(Version::Merged(text)) => {
                    let target = self.clear(&step.path)?;
                    if let Some(folder) = target.parent() {
                        std::fs::create_dir_all(folder)?;
                    }
                    std::fs::write(target, text)?;
                }
                Some(Version::Object { .. }) => drop(self.clear(&step.path)?),
            }
        }
        for (source, mut paths) in by_source(steps) {
            paths.retain(|path| steps.iter().any(|s| s.path == *path && s.result.is_some()));
            self.check_out(source, &paths)?;
        }
        // the files as they were, should the person want back what the overwrite replaced
        self.state().overwritten = (!conflicts.is_empty()).then(|| (now.to_string(), conflicts));
        Ok(changes)
    }

    fn put_back(&self, commit: &str, changes: Vec<Change>) -> Result<Vec<Change>> {
        self.check_restore(&changes)?;
        let mut wanted = Vec::new();
        for (status, path) in &changes {
            if *status == 'A' {
                self.remove(path)?;
            } else {
                self.clear(path)?;
                wanted.push(path.clone());
            }
        }
        self.check_out(commit, &wanted)?;
        Ok(changes)
    }

    fn check_out(&self, commit: &str, paths: &[String]) -> Result<()> {
        for some in batches(paths) {
            self.git(&[&["--literal-pathspecs", "checkout", commit, "--"], &some[..]].concat())?;
        }
        Ok(())
    }

    /// Refuse a restore that would erase a nested repository: a gitlink holds a commit's ID, not the repository.
    fn check_restore(&self, changes: &[Change]) -> Result<()> {
        let unreadable = |e: io::Error| {
            let why = format!("Cannot check restore paths: {e}. No files were changed; checkpoints were kept.");
            SnapshotError::Failed(why)
        };
        let mut checked = BTreeSet::new();
        for (_, path) in changes {
            let target = self.workdir.join(path);
            // Old file paths can now be inside a repository, even when that repository is not selected.
            for parent in target.ancestors().skip(1).take_while(|p| *p != self.workdir) {
                if !checked.insert(parent.to_path_buf()) {
                    break;
                }
                self.check_no_repository(parent).map_err(unreadable)??;
            }
            if is_folder(&target) {
                self.check_folder(&target).map_err(unreadable)??;
            }
        }
        Ok(())
    }

    /// Links are not followed: removing a link does not remove the repository it points to.
    fn check_folder(&self, folder: &Path) -> io::Result<Result<()>> {
        if let Err(why) = self.check_no_repository(folder)? {
            return Ok(Err(why));
        }
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            if is_folder(&path) {
                if let Err(why) = self.check_folder(&path)? {
                    return Ok(Err(why));
                }
            }
        }
        Ok(Ok(()))
    }

    fn check_no_repository(&self, folder: &Path) -> io::Result<Result<()>> {
        match std::fs::symlink_metadata(folder.join(".git")) {
            Ok(_) => {
                let place = folder.strip_prefix(&self.workdir).unwrap_or(folder);
                let place = place.to_string_lossy().replace('\\', "/");
                Ok(failed(format!(
                    "Cannot restore files: nested Git repository at {place}. The checkpoint does not contain its files \
                     or history. No files were changed; checkpoints were kept. Restore other files individually or use \
                     Git for this repository."
                )))
            }
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(Ok(())),
            Err(e) => Err(e),
        }
    }

    /// Remove a file, and the folders this leaves empty.
    fn remove(&self, path: &str) -> io::Result<()> {
        let target = self.workdir.join(path);
        let gone = if is_folder(&target) { std::fs::remove_dir_all(&target) } else { remove_link(&target) };
        gone.or_else(|e| if e.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(e) })?;
        for parent in target.ancestors().skip(1).take_while(|p| *p != self.workdir) {
            if std::fs::remove_dir(parent).is_err() {
                break; // it is not empty
            }
        }
        Ok(())
    }

    /// Make room for a file where a folder is now. Returns the file's path.
    fn clear(&self, path: &str) -> io::Result<PathBuf> {
        let target = self.workdir.join(path);
        if is_folder(&target) {
            std::fs::remove_dir_all(&target)?;
        }
        Ok(target)
    }
}

/// A folder itself, not a link to one.
fn is_folder(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// `git gc` in a snapshot repository, unless a session is using it: a later `rusthand gc` does it then.
pub fn tidy(git_dir: &Path) {
    let Ok(Some(_lock)) = FileLock::take(&git_dir.join("rusthand.lock")) else { return };
    // in the background it would go on without the lock
    let args = ["--git-dir=.", "-c", "gc.autoDetach=false", "gc", "--auto", "--quiet"];
    let _ = run_in_store(git_dir, git_dir, &args, Duration::from_secs(60));
}

/// Run git on the snapshot repository `git_dir`, whose rusthand.lock the caller holds. A git that is killed leaves its
/// lock files, and every later one would fail on them: those that were not there before it are removed.
fn run_in_store(git_dir: &Path, cwd: &Path, args: &[&str], limit: Duration) -> std::result::Result<Done, GitError> {
    let mut locks = git_locks(git_dir);
    locks.retain(|lock| lock.try_exists().is_ok_and(|there| !there));
    let done = gitrun::run(cwd, args, limit);
    if matches!(done, Err(GitError::TooLong(_))) {
        // Windows can keep a file open for a moment after its process has ended
        let start = Instant::now();
        loop {
            locks.retain(|lock| std::fs::remove_file(lock).is_err_and(|e| e.kind() != io::ErrorKind::NotFound));
            if locks.is_empty() || start.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    done
}

/// The lock files git's commands for the snapshots can leave: `add` and `checkout` the index's, `commit` also those of
/// HEAD and its branch, `init` the settings', `gc` those of the references and the commit graph.
fn git_locks(git_dir: &Path) -> Vec<PathBuf> {
    let names = ["index.lock", "HEAD.lock", "config.lock", "packed-refs.lock", "objects/info/commit-graph.lock"];
    let mut locks: Vec<PathBuf> = names.iter().map(|name| git_dir.join(name)).collect();
    let head = std::fs::read_to_string(git_dir.join("HEAD")).unwrap_or_default();
    if let Some(branch) = head.trim().strip_prefix("ref: ").filter(|name| name.starts_with("refs/heads/")) {
        locks.push(git_dir.join(format!("{branch}.lock")));
    }
    locks
}

/// Git's output in another repository than the snapshots', when it succeeds.
fn git_in(cwd: &Path, args: &[&str], limit: Duration) -> Option<String> {
    let done = gitrun::run(cwd, args, limit).ok().filter(|done| done.ok)?;
    Some(String::from_utf8_lossy(&done.stdout).into_owned())
}

fn append(path: &Path, text: &str) -> io::Result<()> {
    std::fs::OpenOptions::new().create(true).append(true).open(path)?.write_all(text.as_bytes())
}

/// Paths in groups that fit on a command line.
fn batches(paths: &[String]) -> Vec<Vec<&str>> {
    let mut out: Vec<Vec<&str>> = Vec::new();
    let mut size = MOST_ARGUMENTS;
    for path in paths {
        if size + path.len() + 12 > MOST_ARGUMENTS {
            out.push(Vec::new());
            size = 0;
        }
        size += path.len() + 12; // quotes, a space, and the ":(literal)" some callers put before it
        out.last_mut().expect("just pushed").push(path);
    }
    out
}

fn status(there: bool, wanted: bool) -> char {
    match (there, wanted) {
        (false, _) => 'D',
        (_, false) => 'A',
        _ => 'M',
    }
}

fn changes_of(steps: &[Step], current: &BTreeMap<String, Version>) -> Vec<Change> {
    let change = |s: &Step| (status(current.contains_key(&s.path), s.result.is_some()), s.path.clone());
    steps.iter().map(change).collect()
}

/// The files to take from a commit as they are, by commit; also those that are not in it and are to be removed.
fn by_source(steps: &[Step]) -> BTreeMap<&str, Vec<String>> {
    let mut out: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for step in steps.iter().filter(|s| !matches!(s.result, Some(Version::Merged(_)))) {
        out.entry(&step.source).or_default().push(step.path.clone());
    }
    out
}

/// Lines (added, deleted) between two texts, as git counts them.
fn line_counts(old: &[u8], new: &[u8]) -> Result<(u64, u64)> {
    let files = Scratch::with(&[("old", old), ("new", new)])?;
    let args = ["diff", "--no-index", "--numstat", "--no-ext-diff", "--", "old", "new"];
    let done = gitrun::run(&files.0, &args, LONG).or_else(|e| failed(e.to_string()))?;
    let text = String::from_utf8_lossy(&done.stdout).into_owned();
    let mut counts = text.split('\t').map(|n| n.trim().parse().unwrap_or(0));
    Ok((counts.next().unwrap_or(0), counts.next().unwrap_or(0)))
}

/// Files for one command, gone after it.
struct Scratch(PathBuf);

impl Scratch {
    fn with(files: &[(&str, &[u8])]) -> io::Result<Scratch> {
        let dir = std::env::temp_dir().join(format!("rusthand-merge-{}", uuid4_hex()));
        std::fs::create_dir(&dir)?;
        rusthand_runtime::brand::make_private(&dir);
        let scratch = Scratch(dir);
        for (name, data) in files {
            std::fs::write(scratch.0.join(name), data)?;
        }
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A path as a gitignore pattern that matches only itself.
fn literal(path: &str) -> String {
    let mut out = String::new();
    for c in path.chars() {
        if "*?[]\\!#".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    match out.strip_suffix(' ') {
        Some(rest) => format!("{rest}\\ "),
        None => out,
    }
}

impl From<&Preview> for Value {
    /// As the interfaces take it.
    fn from(p: &Preview) -> Value {
        json!({"path": p.file.path, "status": p.file.status, "binary": p.file.binary, "added": p.file.added,
            "deleted": p.file.deleted, "kept": p.kept, "conflict": p.conflict})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusthand_runtime::util::shell_path;

    struct Place {
        dir: tempfile::TempDir,
        work: PathBuf,
        store: PathBuf,
    }

    impl Place {
        fn session(&self, id: &str) -> Snapshots {
            let session = self.dir.path().join(id);
            std::fs::create_dir_all(&session).unwrap();
            Snapshots::new(&Home(self.dir.path().join("home")), &session, &self.work)
        }

        /// A checkpoint whose `git add` is stopped at its limit while it holds index.lock: a filter that does not end
        /// keeps it there, and leaves a mark if it sees the lock.
        fn stopped_add(&self) {
            let mark = self.dir.path().join("seen");
            let lock = self.store.join("index.lock");
            let filter = format!("test -e '{}' && : > '{}'; sleep 600", shell_path(&lock), shell_path(&mark));
            self.session("setup").git(&["config", "filter.slow.clean", &filter]).unwrap();
            let attributes = self.store.join("info").join("attributes");
            std::fs::write(&attributes, format!("{ATTRIBUTES}slow.txt filter=slow\n")).unwrap();
            std::fs::write(self.work.join("slow.txt"), "slow").unwrap();
            // a busy computer may need longer to come as far as the filter
            let mut limit = Duration::from_secs(2);
            while !mark.exists() {
                assert!(limit < LONG, "git add never ran the filter while it held index.lock");
                let snaps = Snapshots { limit, ..self.session("stopped") };
                assert_eq!(snaps.checkpoint("stopped"), None);
                let why = format!("undo is off for this session: git took longer than {}s", limit.as_secs());
                assert_eq!(snaps.disabled(), Some(why));
                limit *= 2;
            }
            std::fs::write(&attributes, ATTRIBUTES).unwrap();
        }
    }

    /// A folder with a store that has one checkpoint; `None` without git.
    fn place() -> Option<Place> {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            eprintln!("skipped: no git");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("a.txt"), "a1").unwrap();
        let mut place = Place { dir, work, store: PathBuf::new() };
        let first = place.session("first");
        first.checkpoint("first").unwrap();
        place.store = first.git_dir;
        Some(place)
    }

    #[test]
    fn undo_works_again_after_a_git_add_was_stopped() {
        let Some(p) = place() else { return };
        p.stopped_add();
        let next = p.session("next");
        assert!(next.checkpoint("next").is_some(), "{:?}", next.disabled());
        std::fs::write(p.work.join("a.txt"), "a2").unwrap();
        next.undo(false, false).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(p.work.join("a.txt")).unwrap(), "a1");
    }

    #[test]
    fn a_lock_that_was_there_before_stays() {
        let Some(p) = place() else { return };
        let fails_on = |name: &str| {
            let snaps = p.session("next");
            assert_eq!(snaps.checkpoint("next"), None);
            let why = snaps.disabled().unwrap();
            assert!(why.contains(name), "{why}");
            assert!(p.store.join(name).exists());
        };
        // `add` does not need HEAD.lock, so it comes as far as its limit
        std::fs::write(p.store.join("HEAD.lock"), "").unwrap();
        p.stopped_add();
        assert!(!p.store.join("index.lock").exists());
        fails_on("HEAD.lock");
        std::fs::write(p.store.join("index.lock"), "").unwrap();
        fails_on("index.lock");
        assert!(p.store.join("rusthand.lock").exists());
    }
}
