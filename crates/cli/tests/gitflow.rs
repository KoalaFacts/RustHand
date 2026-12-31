//! The header's Git action and worktrees, with local repositories only. The GitHub CLI is never given to them: the one
//! on this machine may be signed in.

#[path = "../../runtime/tests/common/programs.rs"]
mod programs;

use rusthand_app::context::resolve;
use rusthand_app::gitflow::{
    commit_all, create_pull_request, merge_back, new_worktree, push, quick_action, summary, web_url,
};
use rusthand_app::settings::Home;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn git(cwd: &Path, args: &[&str]) -> String {
    let done = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
    String::from_utf8(done.stdout).unwrap().trim().to_string()
}

struct Place {
    dir: TempDir,
    cwd: PathBuf,
}

/// A repository with one commit on main; `None` without git.
fn repository() -> Option<Place> {
    programs::start_fewer();
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("skipped: no git");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = resolve(dir.path()).join("project");
    std::fs::create_dir(&cwd).unwrap();
    git(&cwd, &["init", "-q", "-b", "main"]);
    let settings = [("user.name", "Test"), ("user.email", "t@example.invalid"), ("commit.gpgsign", "false")];
    for (key, value) in settings.into_iter().chain([("core.autocrlf", "false")]) {
        git(&cwd, &["config", key, value]);
    }
    std::fs::write(cwd.join("a.txt"), "one\n").unwrap();
    git(&cwd, &["add", "."]);
    git(&cwd, &["commit", "-qm", "initial"]);
    Some(Place { dir, cwd })
}

fn action(cwd: &Path) -> Value {
    summary(cwd, None).unwrap()["quick"]["action"].clone()
}

#[test]
fn the_quick_action_follows_the_branch() {
    for (state, want) in [
        (json!({"repo": false}), None),
        (json!({"branch": "", "changes": 1}), None),
        (json!({"changes": 2, "remote": ""}), Some("commit")),
        (json!({"changes": 2, "behind": 1}), Some("commit")),
        (json!({"changes": 2, "branch": "main"}), Some("commit-push")),
        (json!({"changes": 2}), Some("commit-push-pr")),
        (json!({"changes": 2, "pr": {"state": "OPEN"}}), Some("commit-push")),
        (json!({"behind": 3}), Some("pull")),
        (json!({"behind": 3, "ahead": 1}), None),
        (json!({"ahead": 1, "branch": "main"}), Some("push")),
        (json!({"ahead": 1}), Some("push-pr")),
        (json!({"pr": {"state": "OPEN"}}), Some("view-pr")),
        (json!({}), Some("pr")),
        (json!({"branch": "main"}), None),
        (json!({"remote": ""}), None),
    ] {
        let mut s = json!({"repo": true, "branch": "feature", "changes": 0, "remote": "origin", "upstream": "origin/x",
            "ahead": 0, "behind": 0, "default": "main", "pr": null});
        s.as_object_mut().unwrap().extend(state.as_object().unwrap().clone());
        let found = quick_action(&s);
        assert_eq!(found["action"].as_str(), want, "{state}");
        assert!(found["label"].is_string() && (want.is_some() || found["hint"].is_string()));
    }
}

#[test]
fn remotes_have_web_addresses() {
    for (remote, want) in [
        ("git@github.com:me/proj.git", Some("https://github.com/me/proj")),
        ("https://github.com/me/proj.git", Some("https://github.com/me/proj")),
        ("https://token@github.com/me/proj", Some("https://github.com/me/proj")),
        ("ssh://git@gitlab.example.com:22/team/proj.git", Some("https://gitlab.example.com/team/proj")),
        ("/some/local/path", None),
        (r"C:\repos\proj", None),
        ("C:/repos/proj", None),
    ] {
        assert_eq!(web_url(remote).as_deref(), want, "{remote}");
    }
}

#[test]
fn work_is_committed_pushed_and_offered_as_a_pull_request() {
    let Some(p) = repository() else { return };
    let (cwd, remote) = (p.cwd.as_path(), p.dir.path().join("remote.git"));
    let place = remote.to_str().unwrap();
    git(p.dir.path(), &["init", "-q", "--bare", "-b", "main", place]);
    assert_eq!(summary(p.dir.path(), None).unwrap(), json!({"repo": false}));
    assert_eq!(summary(cwd, None).unwrap()["quick"]["label"], "Commit");
    assert!(push(cwd).unwrap_err().message.contains("Add a remote"));
    git(cwd, &["remote", "add", "origin", place]);
    push(cwd).unwrap();
    std::fs::write(cwd.join("说明 b.txt"), "two\n").unwrap();
    let s = summary(cwd, None).unwrap();
    assert_eq!((&s["branch"], &s["changes"], &s["changed"]), (&json!("main"), &json!(1), &json!(["说明 b.txt"])));
    assert_eq!((&s["quick"]["action"], &s["upstream"]), (&json!("commit-push"), &json!("origin/main")));
    assert_eq!(commit_all(cwd, " ").unwrap_err().status, 400);
    commit_all(cwd, "add b").unwrap();
    assert_eq!(action(cwd), "push");
    push(cwd).unwrap();
    assert_eq!(git(&remote, &["log", "--format=%s", "-1", "main"]), "add b");
    assert_eq!(action(cwd), Value::Null);
    assert!(create_pull_request(cwd, None, "", "").unwrap_err().message.contains("Create a branch"));

    git(cwd, &["switch", "-q", "-c", "feature/x"]);
    std::fs::write(cwd.join("c.txt"), "three\n").unwrap();
    assert_eq!(action(cwd), "commit-push-pr");
    commit_all(cwd, "add c").unwrap();
    assert!(create_pull_request(cwd, None, "", "").unwrap_err().message.contains("Install the GitHub CLI"));
    git(cwd, &["remote", "set-url", "origin", "git@github.com:me/proj.git"]);
    git(cwd, &["remote", "set-url", "--push", "origin", place]); // what is pushed stays on this machine
    let made = create_pull_request(cwd, None, "", "").unwrap();
    let want = "https://github.com/me/proj/compare/main...feature%2Fx?expand=1";
    assert_eq!(made, json!({"url": want, "created": false}));
    assert!(git(&remote, &["branch"]).contains("feature/x"));
}

#[test]
fn a_worktree_has_its_own_branch_and_merges_back() {
    let Some(p) = repository() else { return };
    let home = Home(p.dir.path().join("home"));
    let work = new_worktree(&home, &p.cwd, "fh/task", "").unwrap();
    assert!(work.starts_with(resolve(&home.0.join("worktrees").join("project"))));
    assert_eq!(git(&work, &["branch", "--show-current"]), "fh/task");
    let s = summary(&work, None).unwrap();
    assert_eq!((&s["worktree"], &s["main"]), (&json!(true), &json!(p.cwd.to_str())));
    assert_eq!(summary(&p.cwd, None).unwrap()["worktree"], false);
    let again = new_worktree(&home, &p.cwd, "fh/task", "").unwrap_err();
    assert!(again.status == 409 && again.message.contains("already exists"));
    for (branch, base) in [("", ""), ("-x", ""), ("a..b", ""), ("ok", "-x"), ("ok", "nowhere")] {
        assert!(new_worktree(&home, &p.cwd, branch, base).is_err(), "{branch} {base}");
    }
    assert!(merge_back(&p.cwd).unwrap_err().message.contains("not in a linked worktree"));

    std::fs::write(work.join("a.txt"), "from the worktree\n").unwrap();
    assert!(merge_back(&work).unwrap_err().message.contains("Commit the worktree"));
    git(&work, &["commit", "-qam", "work"]);
    std::fs::write(p.cwd.join("a.txt"), "not committed\n").unwrap();
    assert!(merge_back(&work).unwrap_err().message.contains("uncommitted changes"));
    git(&p.cwd, &["commit", "-qam", "the same line"]);
    let conflict = merge_back(&work).unwrap_err();
    assert!(conflict.message.contains("conflicts, so it was undone"), "{conflict}");
    assert_eq!(git(&p.cwd, &["status", "--porcelain"]), "");
    git(&p.cwd, &["reset", "-q", "--hard", "HEAD~1"]);
    let merged = merge_back(&work).unwrap();
    assert_eq!((&merged["into"], &merged["branch"]), (&json!("main"), &json!("fh/task")));
    assert_eq!(std::fs::read_to_string(p.cwd.join("a.txt")).unwrap(), "from the worktree\n");
}
