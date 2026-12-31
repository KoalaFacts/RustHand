//! Checkpoints, /undo and rewinding, with real git repositories.

#[path = "../../runtime/tests/common/programs.rs"]
mod programs;

use rusthand_app::context::resolve;
use rusthand_app::settings::Home;
use rusthand_app::snapshots::{SnapshotError, Snapshots};
use rusthand_runtime::util::{shell_path, write_json};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

struct Place {
    dir: TempDir,
    home: Home,
    work: PathBuf,
    snaps: Snapshots,
}

/// A folder holding `files`, and a session in it.
fn place(files: &[(&str, &str)]) -> Place {
    programs::start_fewer();
    let dir = tempfile::tempdir().unwrap();
    let (home, work) = (Home(dir.path().join("home")), dir.path().join("work"));
    std::fs::create_dir_all(&work).unwrap();
    for (name, text) in files {
        write(&work, name, text);
    }
    let snaps = session(&home, "s1", &work);
    Place { dir, home, work, snaps }
}

fn session(home: &Home, id: &str, work: &Path) -> Snapshots {
    let dir = home.sessions_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    write_json(&dir.join("config.json"), &json!({"workdir": work.to_str()})).unwrap();
    Snapshots::new(home, &dir, work)
}

fn write(folder: &Path, name: &str, text: impl AsRef<[u8]>) {
    let path = folder.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(folder: &Path, name: &str) -> String {
    std::fs::read_to_string(folder.join(name)).unwrap()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let fixed = ["user.name=t", "user.email=t@t", "commit.gpgsign=false", "gc.auto=0", "maintenance.auto=false"];
    let settings = fixed.iter().flat_map(|s| ["-c", s]);
    let done = Command::new("git").args(settings).args(args).current_dir(cwd).output().unwrap();
    assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
    String::from_utf8(done.stdout).unwrap().trim().to_string()
}

/// A repository with one commit.
fn repository(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    write(path, "tracked.txt", "original\n");
    git(path, &["add", "tracked.txt"]);
    git(path, &["commit", "-qm", "initial"]);
}

/// Work in a repository that a snapshot cannot hold.
fn advance(path: &Path) {
    write(path, "tracked.txt", "local commit\n");
    git(path, &["add", "tracked.txt"]);
    git(path, &["commit", "-qm", "local-only commit"]);
    write(path, "tracked.txt", "uncommitted edit\n");
    write(path, "draft.txt", "untracked draft\n");
}

/// Every file under a folder with its bytes.
fn contents(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(contents(&path));
        } else {
            out.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    out
}

/// Fail naming the files that differ.
fn assert_same(now: &BTreeMap<PathBuf, Vec<u8>>, before: &BTreeMap<PathBuf, Vec<u8>>) {
    let all = now.keys().chain(before.keys());
    let differ: Vec<String> = all
        .filter(|path| now.get(*path) != before.get(*path))
        .map(|path| {
            format!(
                "{}: {:?} -> {:?} bytes",
                path.display(),
                before.get(path).map(Vec::len),
                now.get(path).map(Vec::len)
            )
        })
        .collect();
    assert!(differ.is_empty(), "{differ:#?}");
}

impl Place {
    fn end(&self, commit: &str) {
        let end = self.snaps.diff(commit, None, 0, "").unwrap().to;
        self.snaps.finish(commit, &end).unwrap();
    }

    /// A whole turn that makes `edits` (`None` removes the file).
    fn turn(&self, edits: &[(&str, Option<&str>)]) -> String {
        let commit = self.snaps.checkpoint("turn").unwrap();
        for (name, text) in edits {
            match text {
                Some(text) => write(&self.work, name, text),
                None => std::fs::remove_file(self.work.join(name)).unwrap(),
            }
        }
        self.end(&commit);
        commit
    }

    fn change(&self, name: &str, from: &str, to: &str) {
        let text = read(&self.work, name);
        assert!(text.contains(from));
        write(&self.work, name, text.replace(from, to));
    }

    fn tracked(&self, commit: &str) -> Vec<String> {
        let store = std::fs::read_dir(self.home.0.join("snapshots")).unwrap().next().unwrap().unwrap().path();
        let out = git(&store, &[&format!("--git-dir={}", store.display()), "ls-tree", "-r", "--name-only", commit]);
        out.lines().map(String::from).collect()
    }
}

const LINES: &str = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\n";

fn no_git() -> bool {
    let missing = Command::new("git").arg("--version").output().is_err();
    if missing {
        eprintln!("skipped: no git");
    }
    missing
}

#[test]
fn undo_restores_changed_and_deleted_files_and_removes_new_ones() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a1"), ("b.txt", "b1")]);
    let commit = p.snaps.checkpoint("edit things").unwrap();
    write(&p.work, "a.txt", "a2");
    std::fs::remove_file(p.work.join("b.txt")).unwrap();
    write(&p.work, "new/deep/说明.txt", "c\n");
    let mut changes = p.snaps.changes_since(&commit).unwrap();
    changes.sort();
    let want = [('A', "new/deep/说明.txt"), ('D', "b.txt"), ('M', "a.txt")].map(|(s, path)| (s, path.to_string()));
    assert_eq!(changes, want);
    let diff = p.snaps.diff(&commit, None, 400_000, "new").unwrap();
    assert_eq!((diff.files.len(), diff.files[0].added, diff.cut), (1, 1, false));
    assert!(diff.patch.contains("b/new/deep/说明.txt"), "{}", diff.patch);
    assert!(p.snaps.diff(&commit, None, 10, "").unwrap().cut);
    let (last, done) = p.snaps.undo(false, false).unwrap().unwrap();
    assert_eq!((last.label.as_str(), done.len()), ("edit things", 3));
    assert_eq!((read(&p.work, "a.txt"), read(&p.work, "b.txt")), ("a1".into(), "b1".into()));
    assert!(!p.work.join("new").exists() && p.snaps.entries().is_empty());
    assert_eq!(p.snaps.undo(false, false).unwrap(), None);
}

/// Git for Windows converts line endings unless told not to, and a project's .gitattributes can ask for it anywhere.
#[test]
fn files_come_back_byte_for_byte() {
    if no_git() {
        return;
    }
    let p = place(&[(".gitattributes", "* text=auto\n*.sh text eol=lf\n*.bat text eol=crlf\n*.id ident\n")]);
    let texts =
        [("crlf.txt", "a\r\nb\r\n"), ("lf.txt", "a\nb\n"), ("x.sh", "a\r\n"), ("x.bat", "a\n"), ("x.id", "$Id$\n")];
    for (name, text) in texts {
        write(&p.work, name, text);
    }
    git(&p.work, &["init", "-q"]);
    git(&p.work, &["config", "core.autocrlf", "true"]);
    p.turn(&texts.map(|(name, _)| (name, Some("changed\n"))));
    p.snaps.undo(true, false).unwrap().unwrap();
    for (name, text) in texts {
        assert_eq!(read(&p.work, name), text, "{name}");
    }
}

#[test]
fn the_projects_own_repository_is_never_touched() {
    if no_git() {
        return;
    }
    let p = place(&[(".gitignore", "build/\n"), ("a.txt", "a1")]);
    git(&p.work, &["init", "-q"]);
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "init"]);
    write(&p.work, "staged.txt", "s");
    git(&p.work, &["add", "staged.txt"]);
    let state = || (git(&p.work, &["rev-parse", "HEAD"]), git(&p.work, &["status", "--porcelain"]));
    let (before, objects) = (state(), contents(&p.work.join(".git").join("objects")));
    p.snaps.checkpoint("turn 1").unwrap();
    write(&p.work, "build/out.bin", "ignored output");
    write(&p.work, "a.txt", "a2");
    p.snaps.undo(false, false).unwrap();
    assert_eq!((read(&p.work, "a.txt"), read(&p.work, "build/out.bin")), ("a1".into(), "ignored output".into()));
    assert_eq!(state(), before);
    assert_eq!(contents(&p.work.join(".git").join("objects")), objects);
}

#[test]
fn sessions_in_one_folder_share_a_store_that_borrows_the_projects_objects() {
    if no_git() {
        return;
    }
    let p = place(&[]);
    for k in 0..20 {
        write(&p.work, &format!("f{k}.py"), format!("print({k})\n").repeat(50));
    }
    git(&p.work, &["init", "-q"]);
    git(&p.work, &["config", "core.autocrlf", "false"]);
    git(&p.work, &["add", "-A"]);
    git(&p.work, &["commit", "-qm", "init"]);
    write(&p.work, "f0.py", "changed\n"); // not committed: this one is stored
    let other = session(&p.home, "s2", &p.work);
    p.snaps.checkpoint("first").unwrap();
    let stores: Vec<PathBuf> =
        std::fs::read_dir(p.home.0.join("snapshots")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(stores.len(), 1);
    let objects =
        || contents(&stores[0].join("objects")).keys().filter(|p| !p.parent().unwrap().ends_with("info")).count();
    let stored = objects();
    assert!(stored <= 4, "{stored}"); // the changed file, a tree, a commit: no copies
    other.checkpoint("second session").unwrap();
    assert!(objects() <= stored + 1);
    write(&p.work, "f1.py", "broken\n");
    other.undo(false, false).unwrap();
    assert_eq!((read(&p.work, "f1.py"), read(&p.work, "f0.py")), ("print(1)\n".repeat(50), "changed\n".into()));
    let labels: Vec<String> = p.snaps.entries().into_iter().map(|e| e.label).collect();
    assert_eq!(labels, ["first"]); // each session keeps its own checkpoints
}

#[test]
fn there_is_no_undo_in_the_home_directory_or_at_the_top_of_a_drive() {
    let p = place(&[]);
    let home = rusthand_runtime::brand::user_home();
    let top = resolve(&p.work).ancestors().last().unwrap().to_path_buf();
    for folder in [home, top] {
        let snaps = Snapshots::new(&p.home, &p.home.sessions_dir().join("s1"), &folder);
        assert!(snaps.disabled().unwrap().contains("undo is off") && snaps.checkpoint("x").is_none());
    }
}

#[test]
fn large_files_and_what_can_be_made_again_stay_out() {
    if no_git() {
        return;
    }
    let p = place(&[("node_modules/x/index.js", "module"), ("code.py", "print(1)")]);
    write(&p.work, "data [1].bin", vec![b'x'; 1024 * 1024 + 1]);
    let commit = p.snaps.checkpoint("first").unwrap();
    assert_eq!(p.tracked(&commit), ["code.py"]);
    write(&p.work, "data [1].bin", "small now"); // still not a "new" file to undo
    write(&p.work, "code.py", "print(2)");
    assert_eq!(p.snaps.changes_since(&commit).unwrap(), [('M', "code.py".to_string())]);
    p.snaps.undo(false, false).unwrap();
    assert_eq!((read(&p.work, "data [1].bin"), read(&p.work, "code.py")), ("small now".into(), "print(1)".into()));
}

#[test]
fn a_nested_repository_without_a_commit_does_not_turn_undo_off() {
    if no_git() {
        return;
    }
    let p = place(&[("docs/notes.md", "draft"), ("code.py", "print(1)")]);
    git(&p.work.join("docs"), &["init", "-q"]);
    repository(&p.work.join("lib"));
    let commit = p.snaps.checkpoint("first").unwrap();
    assert_eq!(p.tracked(&commit), ["code.py", "lib"]); // one with commits is a gitlink
    write(&p.work, "code.py", "print(2)");
    write(&p.work, "docs/notes.md", "edited");
    assert_eq!(p.snaps.changes_since(&commit).unwrap(), [('M', "code.py".to_string())]);
    p.snaps.undo(false, false).unwrap();
    assert_eq!((read(&p.work, "code.py"), read(&p.work, "docs/notes.md")), ("print(1)".into(), "edited".into()));
    assert_eq!(p.snaps.disabled(), None);
}

// ---- someone else's edits ------------------------------------------------------------------------------------------- //
#[test]
fn a_rewind_takes_back_only_the_turns_lines() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", LINES), ("b.txt", "b0\n")]);
    let first = p.turn(&[("a.txt", Some(&LINES.replace("line 1\n", "agent 1\n")))]);
    p.change("a.txt", "line 8\n", "mine 8\n");
    p.turn(&[("b.txt", Some("b1\n"))]);
    p.change("a.txt", "line 5\n", "mine 5\n");
    let preview = p.snaps.preview_restore_to(&first).unwrap();
    let (a, b) = (&preview[0], &preview[1]);
    assert_eq!((a.file.path.as_str(), a.kept, a.conflict, a.file.added, a.file.deleted), ("a.txt", true, false, 1, 1));
    assert_eq!((b.file.path.as_str(), b.kept, b.file.status, b.file.added), ("b.txt", false, 'M', 1));
    p.snaps.restore_to(&first, true, false).unwrap();
    assert_eq!(read(&p.work, "a.txt"), LINES.replace("line 8", "mine 8").replace("line 5", "mine 5"));
    assert_eq!(read(&p.work, "b.txt"), "b0\n");
    assert!(p.snaps.entries().is_empty() && p.snaps.overwritten().is_none());
}

#[test]
fn an_edit_of_the_same_lines_stops_the_rewind_until_forced_and_can_be_put_back() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a0\n"), ("b.txt", "b0\n"), ("notes.txt", "n0\n"), ("pic.bin", "\0one")]);
    let first = p.turn(&[("a.txt", Some("a1-agent\n")), ("pic.bin", Some("\0two")), ("new.txt", Some("agent\n"))]);
    for (name, text) in
        [("a.txt", "a1-human\n"), ("notes.txt", "n1-human\n"), ("pic.bin", "\0three"), ("new.txt", "mine\n")]
    {
        write(&p.work, name, text);
    }
    p.turn(&[("b.txt", Some("b1-agent\n")), ("notes.txt", Some("n1-human\n"))]);
    let conflicts = ["a.txt", "new.txt", "pic.bin"].map(String::from).to_vec();
    let preview = p.snaps.preview_restore_to(&first).unwrap();
    let marked: Vec<String> = preview.iter().filter(|f| f.conflict).map(|f| f.file.path.clone()).collect();
    assert_eq!((marked, preview.len()), (conflicts.clone(), 4));
    let stopped = p.snaps.restore_to(&first, true, false).unwrap_err();
    assert_eq!(stopped, SnapshotError::Conflict(conflicts.clone()));
    assert!(stopped.to_string().starts_with("a.txt, new.txt, pic.bin changed after the agent edited them"));
    assert_eq!((read(&p.work, "a.txt"), p.snaps.entries().len()), ("a1-human\n".into(), 2));

    p.snaps.restore_to(&first, true, true).unwrap();
    let texts = ["a.txt", "b.txt", "notes.txt", "pic.bin"].map(|name| read(&p.work, name));
    assert_eq!(texts, ["a0\n", "b0\n", "n1-human\n", "\0one"]);
    assert!(!p.work.join("new.txt").exists());
    let (before, paths) = p.snaps.overwritten().unwrap();
    assert_eq!(paths, conflicts);
    p.snaps.restore_paths(&before, &["a.txt", "new.txt"]).unwrap();
    let texts = ["a.txt", "b.txt", "new.txt", "pic.bin"].map(|name| read(&p.work, name));
    assert_eq!(texts, ["a1-human\n", "b0\n", "mine\n", "\0one"]);
}

#[test]
fn a_file_the_person_already_put_back_is_left_alone() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a0\n")]);
    let commit = p.turn(&[("a.txt", Some("a1\n"))]);
    write(&p.work, "a.txt", "a0\n");
    assert!(p.snaps.preview_restore_to(&commit).unwrap().is_empty());
    assert!(p.snaps.restore_to(&commit, true, false).unwrap().is_empty());
}

#[test]
fn a_turn_that_another_session_overlapped_is_not_undone() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a0\n")]);
    let other = session(&p.home, "s2", &p.work);
    let elsewhere = session(&p.home, "s3", &p.dir.path().join("home"));
    let theirs = other.checkpoint("theirs").unwrap();
    elsewhere.checkpoint("another folder").unwrap();
    p.turn(&[("a.txt", Some("a1\n"))]);
    let why = p.snaps.undo(true, false).unwrap_err().to_string();
    assert!(why.contains("Another session overlapped"), "{why}");
    assert_eq!((read(&p.work, "a.txt"), p.snaps.entries().len()), ("a1\n".into(), 1));
    other.finish(&theirs, &theirs).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    p.turn(&[("a.txt", Some("a2\n"))]); // after theirs had ended
    p.snaps.undo(true, false).unwrap();
    assert_eq!(read(&p.work, "a.txt"), "a1\n");
}

// ---- nested repositories -------------------------------------------------------------------------------------------- //
#[test]
fn nothing_is_restored_when_that_would_erase_a_repository() {
    if no_git() {
        return;
    }
    for (added, linked) in [(false, false), (true, false), (false, true)] {
        let p = place(&[("a.txt", "before\n")]);
        let (inner, storage) = (p.work.join("inner"), p.dir.path().join("storage"));
        let make = || match linked {
            true => {
                repository(&storage);
                git(&storage, &["worktree", "add", "-qb", "inner-work", inner.to_str().unwrap()]);
                assert!(inner.join(".git").is_file());
            }
            false => repository(&inner),
        };
        if !added {
            make();
        }
        let commit = p.snaps.checkpoint("edit both").unwrap();
        write(&p.work, "a.txt", "changed\n");
        if added {
            make();
        }
        advance(&inner);
        p.end(&commit);
        let (before, entries) = (contents(&p.work), p.snaps.entries());
        let refusals = [
            p.snaps.undo(true, false).map(drop),
            p.snaps.restore(&commit).map(drop),
            p.snaps.restore_paths(&commit, &["a.txt", "inner"]).map(drop),
            p.snaps.restore_to(&commit, false, true).map(drop),
            p.snaps.preview_restore_to(&commit).map(drop),
        ];
        for refused in refusals {
            let why = refused.unwrap_err().to_string();
            assert!(why.contains("nested Git repository at inner."), "{why}");
        }
        assert_same(&contents(&p.work), &before);
        assert_eq!(p.snaps.entries(), entries);
        // the other files can still be put back
        assert_eq!(p.snaps.restore_paths(&commit, &["a.txt"]).unwrap(), [('M', "a.txt".to_string())]);
        assert_eq!(read(&p.work, "a.txt"), "before\n");
    }
}

#[test]
fn a_repository_inside_a_new_folder_or_around_an_old_file_is_safe_too() {
    if no_git() {
        return;
    }
    let p = place(&[("container", "was a file\n"), ("inner/old.txt", "old\n"), ("plain", "file\n")]);
    let commit = p.snaps.checkpoint("replace things").unwrap();
    std::fs::remove_file(p.work.join("container")).unwrap();
    std::fs::remove_file(p.work.join("inner").join("old.txt")).unwrap();
    std::fs::remove_file(p.work.join("plain")).unwrap();
    write(&p.work, "plain/now/a folder.txt", "x");
    repository(&p.work.join("container").join("deep").join("inner"));
    repository(&p.work.join("inner"));
    let before = contents(&p.work);
    for (path, want) in [("container", "container/deep/inner"), ("inner/old.txt", "at inner.")] {
        let why = p.snaps.restore_paths(&commit, &[path]).unwrap_err().to_string();
        assert!(why.contains(want), "{why}");
    }
    assert_same(&contents(&p.work), &before);
    p.snaps.restore_paths(&commit, &["plain", "plain/now/a folder.txt"]).unwrap();
    assert_eq!(read(&p.work, "plain"), "file\n");
}

#[cfg(unix)]
#[test]
fn removing_a_link_leaves_what_it_points_to() {
    let p = place(&[]);
    let outside = p.dir.path().join("outside");
    repository(&outside);
    let commit = p.snaps.checkpoint("add links").unwrap();
    std::os::unix::fs::symlink(&outside, p.work.join("link")).unwrap();
    std::fs::create_dir(p.work.join("container")).unwrap();
    std::os::unix::fs::symlink(&outside, p.work.join("container").join("link")).unwrap();
    p.end(&commit);
    let before = contents(&outside);
    p.snaps.undo(true, false).unwrap();
    assert!(!p.work.join("link").exists() && !p.work.join("container").exists());
    assert_eq!(contents(&outside), before);
}

#[test]
fn a_checkpoint_in_the_background_opens_its_gate_when_it_is_taken() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a0\n")]);
    let snaps = Arc::new(session(&p.home, "s2", &p.work));
    let (send, got) = std::sync::mpsc::channel();
    let gate = snaps.checkpoint_in_background("turn", move |commit| send.send(commit).unwrap());
    let commit = got.recv_timeout(Duration::from_secs(120)).unwrap().unwrap();
    let start = std::time::Instant::now();
    while !gate() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(snaps.entries()[0].commit, commit);
    assert!(shell_path(&p.work).contains('/'));
}

/// `rusthand gc` tidies the store. The store is set up here so that a maintenance started by a commit leaves a file.
#[test]
fn a_checkpoint_starts_no_git_maintenance() {
    if no_git() {
        return;
    }
    let p = place(&[("a.txt", "a1")]);
    p.snaps.checkpoint("turn 1").unwrap();
    let store = std::fs::read_dir(p.home.0.join("snapshots")).unwrap().next().unwrap().unwrap().path();
    for (name, value) in [
        ("maintenance.auto", "true"),
        ("maintenance.autoDetach", "false"),
        ("maintenance.gc.enabled", "false"),
        ("maintenance.commit-graph.enabled", "true"),
        ("maintenance.commit-graph.auto", "-1"),
    ] {
        git(&store, &["config", name, value]);
    }
    let graph = store.join("objects").join("info").join("commit-graphs");
    p.snaps.checkpoint("turn 2").unwrap();
    assert!(!graph.exists());
    git(&store, &["maintenance", "run", "--auto", "--quiet"]);
    assert!(graph.exists(), "maintenance leaves no file here, so this test shows nothing");
}
