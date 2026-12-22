//! The subcommands that work on kept sessions: `sessions`, `trace` and `gc`.

use crate::cli::{Gc, Sessions, Trace};
use crate::commands::{bytes, size_of, Outcome};
use crate::context::{same_folder, unix_lines};
use crate::export;
use crate::gitrun;
use crate::session::{info, TRASHED_AT};
use crate::settings::Home;
use crate::terminal::{attended, read_line};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::calltrace::{trace_dir, Reader};
use rusthand_runtime::pyjson::{dumps_with, Style};
use rusthand_runtime::util::{clip, commas, general, FileLock};
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

fn named(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Print text that may be piped into something that stops reading.
fn print(text: &str) -> Outcome {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(0),
    }
}

pub fn sessions(home: &Home, args: &Sessions) -> Outcome {
    if args.action == "list" {
        return list(home, args);
    }
    let Some(dir) = args.id.as_ref().and_then(|id| home.find(id)) else {
        let id = args.id.as_deref().unwrap_or_default();
        return Err(format!("No single session matches '{id}' (see `{COMMAND} sessions`).").into());
    };
    if args.action == "export" {
        let page = |name: &String| [".html", ".htm"].iter().any(|end| name.to_lowercase().ends_with(end));
        let as_html = args.html || args.output.as_ref().is_some_and(page);
        let text = if as_html { export::html(&dir) } else { export::markdown(&dir) };
        let Some(output) = &args.output else { return print(&(text + "\n")) };
        std::fs::write(output, text)?;
        println!("Exported to {output}");
        return Ok(0);
    }
    let title = info(&dir).map(|i| i.title).filter(|t| !t.is_empty()).unwrap_or("untitled".into());
    if !args.yes {
        if !attended() {
            return Err("Deleting asks first: pass --yes to go on without a question.".into());
        }
        if read_line(&format!("Delete session {} ({title})? [y/N]", named(&dir)), "")?.to_lowercase() != "y" {
            return Ok(1);
        }
    }
    // not while a turn writes into it
    let lock = FileLock::take(&dir.join(".state").join("session.lock"))?;
    drop(lock.ok_or("the model is working in that session in another RustHand; stop it there first")?);
    std::fs::remove_dir_all(&dir)?;
    let _ = std::fs::remove_dir_all(trace_dir(&dir));
    println!("Deleted {}", named(&dir));
    Ok(0)
}

fn list(home: &Home, args: &Sessions) -> Outcome {
    let cwd = std::env::current_dir()?;
    let mut rows = home.all_sessions();
    if !args.all {
        rows.retain(|s| same_folder(s.cwd(), &cwd.to_string_lossy()));
    }
    let mut out = String::new();
    for s in rows.iter().take(args.limit) {
        let when = local(s.updated);
        let title = if s.title.is_empty() { "(untitled)" } else { clip(&s.title, 60) };
        let millions = s.meta["input_tokens"].as_f64().unwrap_or(0.0) / 1e6;
        let calls = s.meta["model_calls"].as_i64().unwrap_or(0);
        let place = if args.all { format!("  {}", s.cwd()) } else { String::new() };
        out += &format!("{}  {when}  {calls:>4} calls  {millions:>6.2}M in  {title}{place}\n", s.id());
    }
    if rows.is_empty() {
        out = if args.all { "No sessions yet.\n" } else { "No sessions here yet.\n" }.into();
    }
    print(&out)
}

/// A time as "2026-12-22 09:30", where the person is.
fn local(at: f64) -> String {
    rusthand_runtime::util::local_time_at(at, "%Y-%m-%d %H:%M")
}

/// What every model call of a session was sent and got back.
pub fn trace(home: &Home, args: &Trace) -> Outcome {
    let dir = match &args.id {
        Some(id) => {
            home.find(id).ok_or_else(|| format!("No single session matches '{id}' (see `{COMMAND} sessions`)."))?
        }
        None => {
            let latest = home.sessions_in(&std::env::current_dir()?, false).into_iter().next();
            latest.map(|s| s.path).ok_or("No session here yet (pass a session ID).")?
        }
    };
    let kept = trace_dir(&dir);
    let reader = Reader::open(&kept)?;
    let Some((last, _)) = reader.requests.last_key_value() else {
        return Err(format!("{} has no call trace.", named(&dir)).into());
    };
    if let Some(n) = args.request {
        if !reader.requests.contains_key(&n) {
            return Err(format!("No request {n}; this session has 1 to {last}.").into());
        }
        let body = reader.body(n).ok_or(format!("A part of request {n} is missing from the trace."))?;
        let style = Style { ensure_ascii: false, indent: Some(1), ..Style::default() };
        let text = dumps_with(&body, style) + "\n";
        let Some(output) = &args.output else { return print(&text) };
        std::fs::write(output, text)?;
        let wrong = if reader.check(n) { "" } else { " (it does NOT match the recorded hash)" };
        println!("Request {n} written to {output}{wrong}");
        return Ok(0);
    }
    let total = reader.requests.len();
    if args.verify {
        let bad: Vec<String> = reader.requests.keys().filter(|n| !reader.check(**n)).map(u64::to_string).collect();
        let which = if bad.is_empty() { String::new() } else { format!("; these do not: {}", bad.join(", ")) };
        println!("{} of {total} requests rebuild exactly as sent{which}", total - bad.len());
        return Ok(i32::from(!bad.is_empty()));
    }
    let failed = reader.responses.values().flatten().filter(|r| r["ok"] != true).count();
    let mut out = format!(
        "{} · {total} requests ({failed} failed) · {} context edits · trace {:.1} MB\n{:>4}  {:>4}  {:>5}  {:>4}  \
         outcome\n",
        named(&dir),
        reader.edits.len(),
        size_of(&kept) as f64 / 1e6,
        "#",
        "turn",
        "items",
        "new"
    );
    let mut edits: Vec<&Value> = reader.edits.iter().collect();
    let length = |v: &Value| v.as_array().map_or(0, Vec::len);
    for (n, request) in &reader.requests {
        let turn = request["turn"].as_i64().unwrap_or(0);
        // an edit recorded in turn t is first sent with turn t + 1
        edits.retain(|edit| {
            let due = edit["turn"].as_i64() == Some(turn - 1);
            if due {
                out += &format!(
                    "      edit ({}): {} items removed, {} written, {} in the transcript after it\n",
                    edit["when"].as_str().unwrap_or_default(),
                    length(&edit["removed"]),
                    length(&edit["added"]),
                    length(&edit["after"])
                );
            }
            !due
        });
        let what = match reader.responses.get(n).and_then(|all| all.last()) {
            None => "no outcome (cut short)".to_string(),
            Some(r) if r["ok"] == true => {
                let count = |key: &str| commas(r["usage"][key].as_i64().unwrap_or(0));
                format!("ok · {} in, {} out", count("input_tokens"), count("output_tokens"))
            }
            Some(r) => {
                let status = r["status"].as_i64().map(|s| s.to_string());
                let status = status.or(r["status"].as_str().map(String::from));
                let why = status.or(r["error_type"].as_str().map(String::from));
                format!("failed: {}", why.unwrap_or("no answer".into()))
            }
        };
        let items = request["items"].as_i64().unwrap_or(0);
        out += &format!("{n:>4}  {turn:>4}  {items:>5}  {:>4}  {what}\n", length(&request["add"]));
    }
    out += &format!("{COMMAND} trace ID --request N prints a request exactly as sent; --verify checks them all.\n");
    print(&out)
}

// ---- gc ----------------------------------------------------------------------------------------------------------- //
struct Sweep {
    dry: bool,
    freed: u64,
    said: Vec<String>,
}

impl Sweep {
    fn remove(&mut self, path: &Path, label: &str) {
        let size = size_of(path);
        if !self.dry {
            let folder = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
            let gone = if folder { std::fs::remove_dir_all(path) } else { remove_link(path) };
            if let Err(e) = gone {
                self.said.push(format!("  could not remove {label} ({e})"));
                return;
            }
        }
        self.freed += size;
        self.said.push(format!("  {} {label} ({})", if self.dry { "would remove" } else { "removed" }, bytes(size)));
    }
}

/// Remove a file or a link. On Windows a link to a folder is removed as a folder; what it points to stays.
pub fn remove_link(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path).or_else(|e| if cfg!(windows) { std::fs::remove_dir(path) } else { Err(e) })
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    out.sort();
    out
}

fn changed(path: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(path).and_then(|m| m.modified()).ok()
}

/// Reclaim disk space: old trash, traces of deleted sessions, snapshots of folders that are gone, old outputs.
pub fn gc(home: &Home, args: &Gc) -> Outcome {
    let days = if args.days.is_finite() { args.days.clamp(0.0, 36_500.0) } else { 30.0 };
    let age = Duration::from_secs_f64(days * 86400.0);
    let old = |at: Option<SystemTime>| at.is_some_and(|at| at.elapsed().is_ok_and(|passed| passed > age));
    let mut sweep = Sweep { dry: args.dry_run, freed: 0, said: Vec::new() };
    let mut known: HashSet<String> = HashSet::new();
    for entry in entries(&home.0.join("trash")) {
        let name = named(&entry);
        if old(changed(&entry.join(TRASHED_AT)).or_else(|| changed(&entry))) {
            sweep.remove(&entry, &format!("trash/{name}"));
            continue;
        }
        // A session in the trash can still be moved back, so its trace stays with it. One whose name was taken there
        // has "-<unix time>" added.
        if let Some((head, tail)) = name.rsplit_once('-') {
            if tail.len() == 10 && tail.bytes().all(|b| b.is_ascii_digit()) {
                known.insert(head.into());
            }
        }
        known.insert(name);
    }
    let sessions: Vec<PathBuf> = entries(&home.sessions_dir()).into_iter().filter(|d| d.is_dir()).collect();
    known.extend(sessions.iter().map(|d| named(d)));
    for entry in entries(&home.0.join("trace")).into_iter().filter(|d| d.is_dir() && !known.contains(&named(d))) {
        sweep.remove(&entry, &format!("trace/{} (orphaned)", named(&entry)));
    }
    for dir in &sessions {
        let outputs = dir.join("log").join("outputs");
        let used = changed(&dir.join(".state").join("meta.json")).or_else(|| changed(dir));
        if old(used) && !entries(&outputs).is_empty() {
            sweep.remove(&outputs, &format!("sessions/{}/log/outputs", named(dir)));
        }
    }
    for repo in entries(&home.0.join("snapshots")).into_iter().filter(|d| d.is_dir()) {
        if let Ok(raw) = std::fs::read(repo.join("workdir")) {
            let folder = unix_lines(&raw);
            // An unmounted drive looks like a deleted project, so the repository also has to be old.
            if !Path::new(folder.trim()).exists() && old(changed(&repo)) {
                sweep.remove(&repo, &format!("snapshots/{} (missing workdir)", named(&repo)));
                continue;
            }
        }
        if !sweep.dry && repo.join("HEAD").exists() {
            let place = format!("--git-dir={}", repo.display());
            let _ = gitrun::run(&home.0, &[&place, "gc", "--auto", "--quiet"], Duration::from_secs(60));
        }
    }
    for log in entries(&home.0).into_iter().filter(|p| named(p).starts_with("web.log.")) {
        sweep.remove(&log, &named(&log));
    }
    if sweep.said.is_empty() {
        println!("Nothing to clean (threshold: {} days).", general(days));
    } else {
        println!("{}", sweep.said.join("\n"));
        println!("{} {}.", if sweep.dry { "Would free" } else { "Freed" }, bytes(sweep.freed));
    }
    Ok(0)
}
