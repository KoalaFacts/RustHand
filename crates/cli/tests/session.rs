//! Sessions on disk, folder trust and what the first message carries.

use rusthand_app::context::{environment, git_root, project_files, resolve, Skill};
use rusthand_app::session::{first_user_text, info, set_title, transcript_items, Kept, New};
use rusthand_app::settings::{Config, Home};
use rusthand_runtime::agent::Agent;
use rusthand_runtime::providers::ANTHROPIC;
use rusthand_runtime::util::{read_json, shell_path, write_json};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct Place {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
}

fn place() -> Place {
    let dir = tempfile::tempdir().unwrap();
    let (home, work) = (Home(dir.path().join("home")), dir.path().join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    Place { home, work, _dir: dir }
}

impl Place {
    fn create(&self, interactive: bool) -> PathBuf {
        self.home.create(New { cwd: Some(&self.work), interactive, ..New::default() }).unwrap()
    }

    /// A session the person wrote to at `time`.
    fn used(&self, time: i64) -> PathBuf {
        let d = self.create(true);
        write_json(&d.join("messages.json"), &json!([{"time": time, "text": "hello"}])).unwrap();
        d
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn json_in(path: &Path) -> Value {
    read_json(path).unwrap().unwrap()
}

fn git(cwd: &Path, args: &[&str]) {
    assert!(Command::new("git").args(args).current_dir(cwd).output().unwrap().status.success());
}

fn has_git() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

#[test]
fn a_session_is_laid_out_for_the_runtime() {
    let p = place();
    let d = p.create(true);
    let prompt = std::fs::read_to_string(d.join("prompt.md")).unwrap();
    assert!(prompt.contains("interactive session with a person") && !prompt.contains("Displaying images"));
    let config = json_in(&d.join("config.json"));
    assert_eq!((&config["workdir"], &config["max_turns"]), (&json!(p.work.to_str()), &Value::Null));
    let seen = info(&d).unwrap();
    assert_eq!((seen.cwd(), seen.project()), (p.work.to_str().unwrap(), p.work.to_str()));
    assert_eq!(seen.id(), seen.data["id"].as_str().unwrap());
    assert!(Agent::new(&d).unwrap().start().is_ok());
    let web = p.home.create(New { cwd: Some(&p.work), web: true, ..New::default() }).unwrap();
    let prompt = std::fs::read_to_string(web.join("prompt.md")).unwrap();
    assert!(prompt.contains("Displaying images") && !prompt.contains("interactive session with a person"));
}

#[test]
fn a_session_without_a_project_gets_a_folder_that_outlives_it() {
    let p = place();
    let mut overrides = Config::new();
    overrides.insert("workdir".into(), "/".into());
    overrides.insert("project_instructions".into(), true.into());
    let first = p.home.create(New { overrides, ..New::default() }).unwrap();
    let second = p.home.create(New::default()).unwrap();
    let (a, b) = (info(&first).unwrap(), info(&second).unwrap());
    assert_eq!((a.project(), b.project()), (None, None));
    assert_eq!(Path::new(a.cwd()), p.home.0.join("workspaces").join(a.id()));
    assert_ne!(a.cwd(), b.cwd());
    let config = json_in(&first.join("config.json"));
    assert_eq!((config["workdir"].as_str(), &config["project_instructions"]), (Some(a.cwd()), &json!(false)));
    let kept = Path::new(a.cwd()).join("kept.txt");
    write(&kept, "keep this");
    let trashed = p.home.trash(&first).unwrap();
    assert!(!first.exists() && trashed.join(".trashed-at").exists() && kept.exists());
}

#[test]
fn a_session_another_process_works_in_is_not_trashed() {
    let p = place();
    let d = p.create(true);
    let agent = Agent::new(&d).unwrap();
    let lock = agent.lock().unwrap();
    assert!(p.home.trash(&d).unwrap_err().to_string().contains("stop it there first"));
    assert!(d.join("session.json").exists());
    drop(lock);
    assert!(p.home.trash(&d).unwrap().join("session.json").exists());
}

#[test]
fn a_session_records_whether_its_folder_is_trusted() {
    let p = place();
    let recorded = |d: PathBuf| json_in(&d.join("config.json"))["project_instructions"].clone();
    assert_eq!(p.home.trust(&p.work), None);
    assert_eq!(recorded(p.create(true)), false);
    p.home.set_trust(&p.work, true).unwrap();
    assert_eq!((p.home.trust(&p.work), p.home.trust(&p.work.join("sub"))), (Some(true), None));
    assert_eq!(recorded(p.create(false)), true);
    p.home.set_trust(&p.work, false).unwrap();
    assert_eq!(recorded(p.create(true)), false);
    let key = resolve(&p.work).to_string_lossy().into_owned();
    for odd in [json!({ &key: {"trusted": true} }), json!({ &key: ["trusted"] }), json!([key]), json!(key)] {
        p.home.save_setting("projects", odd.clone()).unwrap();
        assert_eq!(p.home.trust(&p.work), None, "{odd}");
        p.home.set_trust(&p.work, true).unwrap();
        assert_eq!(p.home.trust(&p.work), Some(true));
    }
}

#[test]
fn the_context_names_the_folder_its_instructions_and_the_skills() {
    let p = place();
    write(&p.work.join("AGENTS.md"), "\u{feff}Always answer in French.\r\nAlways.\r\n");
    write(&p.work.join("CLAUDE.md"), "not read beside AGENTS.md");
    write(&p.home.0.join("AGENTS.md"), "Be brief.");
    write(&p.work.join(".agents/skills/b/SKILL.md"), "---\nname: shared\ndescription: the project's\n---\n");
    write(&p.home.0.join("skills/a/SKILL.md"), "---\nname: shared\ndescription: mine\n---\n");
    let manual = "---\r\ndescription: only run by hand\r\ndisable-model-invocation: TRUE\r\n---\r\n";
    write(&p.home.0.join("skills/manual/SKILL.md"), manual);
    let block = p.home.context_block(&p.work, true);
    let cwd = shell_path(&p.work);
    assert!(block.starts_with(&format!("<context>\n<environment>\ncwd: {cwd}\nos: ")), "{block}");
    assert!(block.ends_with("\n</context>\n\n") && !block.contains('\r'));
    let file = shell_path(&resolve(&p.work).join("AGENTS.md"));
    let project = format!("<project_instructions path=\"{file}\">\nAlways answer in French.\nAlways.\n</");
    assert!(block.contains(&project), "{block}");
    let mine = block.find("Be brief.").unwrap();
    assert!(mine < block.find("Always answer").unwrap());
    assert!(block.contains("- shared: the project's (") && !block.contains("manual") && !block.contains("mine"));
    let alone = p.home.context_block(&p.work, false);
    assert!(!alone.contains("French") && alone.contains("- shared: mine ("));
    if cfg!(windows) {
        assert!(!block.contains('\\'), "{block}");
    }
    let hand: Vec<Skill> = p.home.skills(&p.work, true).into_iter().filter(|s| !s.model_invocation).collect();
    assert_eq!((hand.len(), hand[0].name.as_str()), (1, "manual"));
}

#[test]
fn nothing_is_added_for_what_is_not_there_and_long_files_are_cut() {
    let p = place();
    let bare = p.home.context_block(&p.work, true);
    assert_eq!(bare, format!("<context>\n<environment>\n{}\n</environment>\n</context>\n\n", environment(&p.work)));
    write(&p.work.join("AGENTS.md"), &"é".repeat(40_001));
    let block = p.home.context_block(&p.work, true);
    assert_eq!(block.matches('é').count(), 40_000);
    assert!(block.contains("\n…[truncated; full file: "));
}

#[test]
fn a_repositorys_files_are_read_from_its_root_down() {
    if !has_git() {
        return eprintln!("skipped: no git");
    }
    let p = place();
    git(&p.work, &["init", "-q"]);
    let sub = p.work.join("a").join("b");
    write(&p.work.join("CLAUDE.md"), "root");
    write(&sub.join("AGENTS.md"), "sub");
    let root = resolve(&p.work);
    assert_eq!(git_root(&sub), Some(root.clone()));
    let want = [root.join("CLAUDE.md"), root.join("a").join("b").join("AGENTS.md")];
    assert_eq!(project_files(&sub), want);
    p.home.set_trust(&sub, true).unwrap();
    assert_eq!(p.home.trust(&p.work), Some(true));
    assert!(environment(&sub).ends_with(&format!("\ngit repository: {}", shell_path(&root))));
}

#[test]
fn looking_at_a_repository_does_not_run_its_fsmonitor() {
    if !has_git() {
        return eprintln!("skipped: no git");
    }
    let p = place();
    git(&p.work, &["init", "-q"]);
    let ran = p.home.0.join("ran");
    git(&p.work, &["config", "core.fsmonitor", &format!("touch '{}'; false", shell_path(&ran))]);
    rusthand_app::context::git(&p.work, &["status"]).unwrap();
    assert!(!ran.exists());
}

#[test]
fn a_broken_record_does_not_hide_the_other_sessions() {
    let p = place();
    let healthy = p.used(1);
    let odd = p.used(2);
    set_title(&odd, "Saved").unwrap();
    for (i, bad) in [json!(null), json!([]), json!("broken"), json!(42)].into_iter().enumerate() {
        write(&p.home.sessions_dir().join(format!("broken{i}")).join("session.json"), &bad.to_string());
        write(&odd.join(".state").join("meta.json"), &bad.to_string());
        let listed: Vec<PathBuf> = p.home.all_sessions().into_iter().map(|s| s.path).collect();
        assert_eq!(listed, [odd.clone(), healthy.clone()], "{bad}");
        let seen = info(&odd).unwrap();
        assert_eq!((seen.title.as_str(), seen.meta, seen.has_messages), ("Saved", json!({}), true));
    }
    p.create(true); // never used: not listed
    assert_eq!(p.home.sessions_in(&p.work, true).len(), 2);
    assert_eq!(p.home.sessions_in(&p.home.0, true).len(), 0);
}

#[test]
fn a_session_is_found_by_a_unique_prefix() {
    let p = place();
    let d = p.create(true);
    let id = d.file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(p.home.find(&id), Some(d));
    assert_eq!(p.home.find("nothing"), None);
    p.create(true);
    assert_eq!(p.home.find("20"), None);
}

#[test]
fn a_session_is_titled_after_the_persons_first_line() {
    let p = place();
    let d = p.used(1);
    let context = "<context>demo</context>";
    for (content, want) in [
        (json!("First line\nSecond line"), "First line"),
        (json!(format!("{context}\n  你好\nSecond line")), "你好"),
        (json!([{"text": format!("{context}\nHello ")}, null, 7, {}, {"text": "world"}]), "Hello world"),
        (json!([{"text": 42}, {"text": "Readable title"}]), "Readable title"),
        (json!([{"type": "text", "text": "Hello "}, {"text": null}, {"text": "world\nNext"}]), "Hello world"),
        (json!(context), ""),
        (json!([{"text": format!("{context}\n")}]), ""),
        (json!(" \n\t"), ""),
        (json!([]), ""),
        (json!(123), ""),
    ] {
        let items = json!([{"role": "user", "content": content}]);
        for transcript in [items.clone(), json!({ "items": items })] {
            write_json(&d.join("transcript.json"), &transcript).unwrap();
            assert_eq!(first_user_text(&d), want, "{transcript}");
        }
    }
}

#[test]
fn a_branch_has_the_conversation_and_leaves_the_session_alone() {
    let p = place();
    let d = p.used(1);
    let items = json!([{"role": "user", "content": "hello from a bare list"}]);
    write_json(&d.join("transcript.json"), &items).unwrap();
    write(&d.join("log").join("journal.jsonl"), "{\"kind\": \"user\"}\n");
    write(&d.join("images").join("sub").join("x.png"), "png");
    write(&d.join(".state").join("meta.json"), "{\"turn\": 3, \"finish_summary\": \"x\"}");
    let before = std::fs::read(d.join("transcript.json")).unwrap();
    let branch = p.home.fork(&d, Kept { rewind_users: Some(2), ..Kept::default() }).unwrap();
    assert_eq!(json_in(&branch.join("transcript.json")), json!({ "items": items }));
    assert_eq!(std::fs::read(d.join("transcript.json")).unwrap(), before);
    let seen = info(&branch).unwrap();
    assert_eq!((seen.title.as_str(), seen.turns, seen.has_messages), ("hello from a bare list (branch)", 3, true));
    assert_eq!((seen.cwd(), &seen.meta["status"]), (p.work.to_str().unwrap(), &json!("idle")));
    assert!(branch.join("images").join("sub").join("x.png").exists());
    let journal = std::fs::read_to_string(branch.join("log").join("journal.jsonl")).unwrap();
    let last: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!((&last["kind"], &last["users"], &last["turn"]), (&json!("rewind"), &json!(2), &json!(3)));
    let again = p.home.fork(&branch, Kept { items: Some(vec![]), ..Kept::default() }).unwrap();
    assert_eq!(info(&again).unwrap().title, "hello from a bare list (branch)");
    assert!(transcript_items(&again).is_empty());
    for bad in [json!(null), json!({"items": 5}), json!({"items": [1]})] {
        write_json(&d.join("transcript.json"), &bad).unwrap();
        let branch = p.home.fork(&d, Kept::default()).unwrap();
        assert_eq!(info(&branch).unwrap().title, "Untitled (branch)");
    }
}

#[test]
fn settings_that_cannot_be_read_are_never_written_over() {
    let p = place();
    let path = p.home.settings_path();
    assert_eq!(p.home.read_settings().unwrap(), Config::new());
    for (raw, want) in [
        ("{\"model\": ", "is not valid JSON"),
        ("[]", "must hold a JSON object"),
        ("{\"compaction\": {\"odd\": 1}}", "unknown compaction setting"),
    ] {
        write(&path, raw);
        let why = p.home.read_settings().unwrap_err().to_string();
        assert!(why.contains(want) && why.contains("config.json"), "{why}");
        assert_eq!(p.home.load_settings(), Config::new());
        assert!(p.home.save_setting("model", "x".into()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    }
    write(&path, "\u{feff}{\"model\": \"é\"}");
    assert_eq!(p.home.read_settings().unwrap()["model"], "é");
    p.home.save_setting("theme", "dark".into()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\n \"model\": \"é\",\n \"theme\": \"dark\"\n}\n");
}

#[test]
fn settings_changed_at_once_are_all_kept() {
    let p = place();
    std::thread::scope(|s| {
        for i in 0..8 {
            let home = &p.home;
            s.spawn(move || home.save_setting(&format!("k{i}"), i.into()).unwrap());
        }
    });
    assert_eq!(p.home.read_settings().unwrap().len(), 8);
}

#[test]
fn a_choice_in_an_old_connection_does_not_change_the_default() {
    let p = place();
    let old = p.home.new_config(&p.work, true, &Config::new()).unwrap();
    p.home.save_session_setting(&old, "model", "gpt-6-sol".into()).unwrap();
    assert_eq!(p.home.read_settings().unwrap()["model"], "gpt-6-sol");
    let dropped = p.home.set_default_provider(ANTHROPIC, &Config::new()).unwrap();
    assert_eq!(dropped, ["model"]);
    p.home.save_session_setting(&old, "model", "gpt-6-luna".into()).unwrap();
    let data = p.home.read_settings().unwrap();
    assert_eq!((data.get("model"), &data["provider"]), (None, &json!(ANTHROPIC)));
    let now = p.home.new_config(&p.work, true, &Config::new()).unwrap();
    p.home.save_session_setting(&now, "model", "claude-opus-5".into()).unwrap();
    let data = p.home.read_settings().unwrap();
    let active = data["active_connection"].as_str().unwrap();
    assert_eq!(data["connections"][active]["config"]["model"], "claude-opus-5");
}
