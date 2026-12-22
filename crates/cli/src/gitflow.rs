//! Git actions the person starts from the page's header and composer: the one-click action (commit, push, open a pull
//! request), the branch, and a worktree of its own for a new conversation. Nothing here runs for the model.

use crate::connections::{require, Refusal};
use crate::context::resolve;
use crate::gitrun::{run_command, GitError};
use crate::limits::find;
use crate::settings::Home;
use regex::Regex;
use rusthand_runtime::util::{clip, uuid4_hex};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, Refusal>;

const SHORT: Duration = Duration::from_secs(20);
const LONG: Duration = Duration::from_secs(120);
/// The header asks after every turn, and `gh` asks the network.
const PULL_REQUEST_TTL: Duration = Duration::from_secs(60);

fn refuse<T>(status: u16, message: impl Into<String>) -> Result<T> {
    Err(Refusal::new(status, message))
}

/// Run a program for the person in `cwd`; what it prints, or why it failed.
fn run(cwd: &Path, program: &Path, args: &[&str], limit: Duration) -> Result<String> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_uppercase().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    command.env("GIT_LITERAL_PATHSPECS", "1").env("GIT_TERMINAL_PROMPT", "0");
    let name = program.file_stem().unwrap_or_default().to_string_lossy();
    let done = run_command(command, limit).map_err(|e| match e {
        GitError::TooLong(_) => {
            Refusal::new(409, "The operation timed out. Check the terminal before trying it again.")
        }
        _ => Refusal::new(409, format!("Could not start {name}. Is it installed?")),
    })?;
    let out = String::from_utf8_lossy(&done.stdout).into_owned();
    if done.ok {
        return Ok(out);
    }
    let said =
        [done.stderr.as_str(), &out].into_iter().find(|s| !s.trim().is_empty()).unwrap_or("The operation failed.");
    let from = said.char_indices().rev().nth(3999).map_or(0, |(i, _)| i);
    refuse(409, &said[from..])
}

pub fn git(cwd: &Path, args: &[&str], limit: Duration) -> Result<String> {
    // no hook or fsmonitor of the project's runs from only looking; its commit hooks do run on a commit, as they should
    let fixed = ["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "credential.interactive=false"];
    run(cwd, Path::new("git"), &[&fixed, args].concat(), limit)
}

/// Git's answer, or nothing.
fn ask(root: &Path, args: &[&str]) -> String {
    git(root, args, SHORT).map(|out| out.trim().to_string()).unwrap_or_default()
}

pub fn git_root(cwd: &Path) -> Result<PathBuf> {
    git(cwd, &["rev-parse", "--show-toplevel"], SHORT).map(|top| resolve(Path::new(top.trim())))
}

/// The web page of a GitHub (or GitHub-like) remote, for its compare and pull request pages.
pub fn web_url(remote: &str) -> Option<String> {
    static FORMS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r"^[\w.-]+@([\w.-]+):([\w./-]+?)(?:\.git)?/?$",
            r"^(?:https|ssh)://(?:[^@/]+@)?([\w.-]+)(?::\d+)?/([\w./-]+?)(?:\.git)?/?$",
        ]
        .map(|form| Regex::new(form).expect("a valid pattern"))
    });
    let found = FORMS.iter().find_map(|form| form.captures(remote.trim()))?;
    Some(format!("https://{}/{}", &found[1], &found[2]))
}

fn default_branch(root: &Path, remote: &str) -> String {
    if !remote.is_empty() {
        let head = ask(root, &["symbolic-ref", "--quiet", "--short", &format!("refs/remotes/{remote}/HEAD")]);
        if let Some((_, branch)) = head.split_once('/') {
            return branch.into();
        }
    }
    let branches = branches(root);
    let usual = ["main", "master", "trunk"].into_iter().find(|b| branches.iter().any(|have| have == b));
    usual.unwrap_or_default().into()
}

/// The local branches, the one committed to last first.
fn branches(root: &Path) -> Vec<String> {
    let listed = ask(root, &["for-each-ref", "--sort=-committerdate", "--format=%(refname:short)", "refs/heads"]);
    listed.lines().map(String::from).collect()
}

type PullRequests = HashMap<(PathBuf, String), (Instant, Option<Value>)>;
static PULL_REQUESTS: LazyLock<Mutex<PullRequests>> = LazyLock::new(Default::default);

fn pull_requests() -> std::sync::MutexGuard<'static, PullRequests> {
    PULL_REQUESTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The open or last pull request of `branch`, through the GitHub CLI when it is installed and signed in.
fn pull_request(gh: &Path, root: &Path, branch: &str) -> Option<Value> {
    let key = (root.to_path_buf(), branch.to_string());
    if let Some((_, found)) = pull_requests().get(&key).filter(|(at, _)| at.elapsed() < PULL_REQUEST_TTL) {
        return found.clone();
    }
    let args = ["pr", "view", branch, "--json", "number,url,state,title"];
    let out = run(root, gh, &args, Duration::from_secs(8)).unwrap_or_default();
    let data: Value = serde_json::from_str(&out).unwrap_or_default();
    let found = data["url"]
        .as_str()
        .filter(|url| !url.is_empty())
        .map(|url| json!({"number": data["number"], "url": url, "state": data["state"], "title": data["title"]}));
    pull_requests().insert(key, (Instant::now(), found.clone()));
    found
}

/// The repository's main folder, for a linked worktree of it.
fn main_worktree(root: &Path) -> PathBuf {
    let listed = ask(root, &["worktree", "list", "--porcelain"]);
    let first = listed.lines().next().and_then(|line| line.strip_prefix("worktree "));
    first.map_or_else(|| root.to_path_buf(), |path| resolve(Path::new(path)))
}

/// The GitHub CLI, when it is installed.
pub fn find_gh() -> Option<PathBuf> {
    find("gh", &[])
}

/// What the header and the composer show about the repository `cwd` is in, and the one action offered. With `gh` it
/// also asks for the branch's pull request, over the network.
pub fn summary(cwd: &Path, gh: Option<&Path>) -> Result<Value> {
    let Ok(root) = git_root(cwd) else { return Ok(json!({"repo": false})) };
    let root = root.as_path();
    let branch = ask(root, &["branch", "--show-current"]);
    let status = git(root, &["--no-optional-locks", "status", "--porcelain=v1", "--untracked-files=normal"], SHORT)?;
    let files: Vec<&str> = status.lines().filter(|line| line.len() > 3).collect();
    let name = |line: &&str| line[3..].rsplit(" -> ").next().unwrap_or_default().trim_matches('"').to_string();
    let remotes = ask(root, &["remote"]);
    let upstream = ask(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
    let count = |text: &str| text.trim().parse::<i64>().unwrap_or(0);
    let (ahead, behind) = if !upstream.is_empty() {
        let counts = ask(root, &["rev-list", "--left-right", "--count", "HEAD...@{upstream}"]);
        counts.split_once(char::is_whitespace).map_or((0, 0), |(a, b)| (count(a), count(b)))
    } else if !branch.is_empty() {
        (count(&ask(root, &["rev-list", "--count", "HEAD"])), 0)
    } else {
        (0, 0)
    };
    let remote = match upstream.split_once('/') {
        Some((remote, _)) => remote,
        None => first_remote(&remotes),
    };
    let base = default_branch(root, remote);
    let main = main_worktree(root);
    let web = if remote.is_empty() { None } else { web_url(&ask(root, &["remote", "get-url", remote])) };
    let gh = gh.filter(|_| !remote.is_empty() && !branch.is_empty() && branch != base);
    let mut out = json!({
        "repo": true, "root": root.to_string_lossy(), "branch": branch, "changes": files.len(), "upstream": upstream,
        "changed": files.iter().take(20).map(name).collect::<Vec<_>>(), "ahead": ahead, "behind": behind,
        "remote": remote, "default": base, "web": web, "worktree": main != root, "main": main.to_string_lossy(),
        "gh": find_gh().is_some(), "branches": branches(root), "pr": gh.and_then(|gh| pull_request(gh, root, &branch)),
    });
    out["quick"] = quick_action(&out);
    Ok(out)
}

fn first_remote(remotes: &str) -> &str {
    let mut all = remotes.lines();
    all.clone().find(|r| *r == "origin").or(all.next()).unwrap_or_default()
}

/// The header's one button, after the state of the branch: what most people do next with it. The person still confirms
/// what it does (a commit asks for its message, a push or a pull request says where it goes).
pub fn quick_action(s: &Value) -> Value {
    let hint = |label: &str, why: &str| json!({"label": label, "action": null, "hint": why});
    let act = |label: &str, action: &str| json!({"label": label, "action": action});
    let set = |key: &str| s[key].as_str().is_some_and(|v| !v.is_empty());
    let some = |key: &str| s[key].as_i64().unwrap_or(0) > 0;
    if s["repo"] != true {
        return hint("Commit", "This folder is not a Git repository.");
    }
    if !set("branch") {
        return hint("Commit", "Switch to a branch first (the repository is on a detached HEAD).");
    }
    let open = s["pr"]["state"].as_str().is_some_and(|state| state.eq_ignore_ascii_case("open"));
    let on_default = s["branch"] == s["default"];
    let (remote, ahead, behind) = (set("remote"), some("ahead"), some("behind"));
    if some("changes") {
        return match (!remote || behind, open || on_default) {
            (true, _) => act("Commit", "commit"),
            (_, true) => act("Commit & push", "commit-push"),
            _ => act("Commit, push & PR", "commit-push-pr"),
        };
    }
    match (remote, behind, ahead) {
        (false, ..) => hint("Commit", "Nothing to commit, and no remote to push to."),
        (_, true, true) => hint("Sync", "The branch and its upstream have diverged: pull or rebase in the terminal."),
        (_, true, _) => act("Pull", "pull"),
        (_, _, true) if open || on_default => act("Push", "push"),
        (_, _, true) => act("Push & create PR", "push-pr"),
        _ if open => act("View PR", "view-pr"),
        _ if !on_default && set("upstream") => act("Create PR", "pr"),
        _ => hint("Up to date", "Nothing to commit or push."),
    }
}

pub fn commit_all(root: &Path, message: &str) -> Result<String> {
    require(!message.trim().is_empty(), "Write a commit message.")?;
    git(root, &["add", "--all"], SHORT)?;
    git(root, &["commit", "-m", clip(message, 10_000)], LONG)
}

pub fn push(root: &Path) -> Result<String> {
    let branch = ask(root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "Switch to a branch before pushing.")?;
    if !ask(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]).is_empty() {
        return git(root, &["push"], LONG);
    }
    let remotes = ask(root, &["remote"]);
    require(!remotes.is_empty(), "Add a remote in the Git panel before pushing.")?;
    git(root, &["push", "--set-upstream", first_remote(&remotes), &branch], LONG)
}

/// A pull request of the current branch into the default one: with the GitHub CLI (`gh`) when there is one, else the
/// compare page in the browser, where the person writes it.
pub fn create_pull_request(root: &Path, gh: Option<&Path>, title: &str, body: &str) -> Result<Value> {
    let s = summary(root, None)?;
    let text = |key: &str| s[key].as_str().unwrap_or_default();
    let (branch, base) = (text("branch"), text("default"));
    let into = if base.is_empty() { "the default branch" } else { base };
    let why = format!("Create a branch for this work first: pull requests go into {into}.");
    require(!branch.is_empty() && branch != base, &why)?;
    require(
        gh.is_some() || s["web"].is_string(),
        "Install the GitHub CLI (gh), or add a GitHub remote, to open a pull request from here.",
    )?;
    if text("upstream").is_empty() || s["ahead"] != 0 {
        push(root)?;
    }
    pull_requests().remove(&(root.to_path_buf(), branch.to_string()));
    if let Some(gh) = gh {
        let mut args = vec!["pr", "create", "--head", branch];
        if !base.is_empty() {
            args.extend(["--base", base]);
        }
        match title.trim() {
            "" => args.push("--fill"),
            _ => args.extend(["--title", clip(title, 300), "--body", clip(body, 20_000)]),
        }
        let out = run(root, gh, &args, LONG)?;
        let url = out.split_whitespace().rev().find(|word| word.starts_with("https://")).unwrap_or_default();
        return Ok(json!({"url": url, "output": out, "created": true}));
    }
    let base = quote(if base.is_empty() { "main" } else { base });
    let url = format!("{}/compare/{base}...{}?expand=1", text("web"), quote(branch));
    Ok(json!({"url": url, "created": false}))
}

/// A branch name as a part of a web address.
fn quote(name: &str) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-~".contains(&b);
    name.bytes().map(|b| if plain(b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// A name usable for a folder on every platform.
fn folder_name(name: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    let kept: String = name.chars().map(|c| if plain(c) { c } else { '-' }).take(60).collect();
    kept.trim_end_matches('.').to_string() // Windows drops a dot at the end
}

/// A worktree of `project`'s repository on a new `branch` (from `base`, else from what is checked out), in
/// `~/.rusthand/worktrees/<repository>/`: its own files and index, the same history.
pub fn new_worktree(home: &Home, project: &Path, branch: &str, base: &str) -> Result<PathBuf> {
    let root = git_root(project)?;
    let branch = branch.trim();
    require(!branch.is_empty(), "Name the branch.")?;
    require(!branch.starts_with('-') && branch.chars().count() <= 200, "Invalid branch name.")?;
    git(&root, &["check-ref-format", "--branch", branch], SHORT)?;
    if branches(&root).iter().any(|have| have == branch) {
        return refuse(409, format!("A branch named {branch} already exists. Choose another name."));
    }
    if !base.is_empty() {
        require(!base.starts_with('-'), "Invalid base branch.")?;
        git(&root, &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")], SHORT)?;
    }
    let repository = root.file_name().map(|n| folder_name(&n.to_string_lossy())).filter(|n| !n.is_empty());
    let parent = home.0.join("worktrees").join(repository.unwrap_or("repository".into()));
    let failed = |e: std::io::Error| Refusal::new(409, format!("{} could not be made ({e}).", parent.display()));
    std::fs::create_dir_all(&parent).map_err(failed)?;
    let target = parent.join(format!("{}-{}", folder_name(branch), &uuid4_hex()[..6]));
    let place = target.to_string_lossy();
    let mut args = vec!["worktree", "add", "-b", branch, &place];
    if !base.is_empty() {
        args.push(base);
    }
    git(&root, &args, LONG)?;
    Ok(resolve(&target))
}

/// Merge the branch of a linked worktree into the branch checked out in the repository's main folder. Refused, not half
/// done, when the main folder has changes of its own; a merge that conflicts is undone.
pub fn merge_back(worktree: &Path) -> Result<Value> {
    let root = git_root(worktree)?;
    let main = main_worktree(&root);
    require(main != root, "This conversation is not in a linked worktree.")?;
    let branch = ask(&root, &["branch", "--show-current"]);
    require(!branch.is_empty(), "The worktree is not on a branch.")?;
    let changed = |folder: &Path| -> Result<bool> {
        let args = ["--no-optional-locks", "status", "--porcelain=v1", "--untracked-files=no"];
        Ok(!git(folder, &args, SHORT)?.trim().is_empty())
    };
    if changed(&root)? {
        return refuse(409, "Commit the worktree's changes first: only commits are merged.");
    }
    let into = ask(&main, &["branch", "--show-current"]);
    if into.is_empty() {
        return refuse(409, "The main folder is not on a branch.");
    }
    let place = main.display();
    if changed(&main)? {
        let why = format!("The main folder ({place}) has uncommitted changes. Commit or stash them, then merge again.");
        return refuse(409, why);
    }
    match git(&main, &["merge", "--no-ff", "--no-edit", &branch], LONG) {
        Ok(output) => Ok(json!({"output": output, "into": into, "main": main.to_string_lossy(), "branch": branch})),
        Err(e) => {
            ask(&main, &["merge", "--abort"]);
            refuse(
                409,
                format!(
                    "The merge into {into} conflicts, so it was undone; nothing changed in {place}. Merge in a terminal \
                     to resolve it.\n\n{e}"
                ),
            )
        }
    }
}
