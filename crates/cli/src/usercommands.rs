//! Slash commands that are messages: the person's own (a Markdown file each), the skills by name, and two that come
//! with RustHand (/init, /review). Typed as `/name more words`, they send their text to the model, with the words put
//! in at `$ARGUMENTS` (or after it). They decide nothing for the model: they are what the person would type, kept.
//!
//! Where they are looked for, a later one replacing an earlier one of the same name:
//!   `~/.rusthand/commands/NAME.md`                   the person's own
//!   `<repository>/.freehand/commands/NAME.md`        the project's, in a folder the person trusts (as its skills);
//!   `<repository>/.rusthand/commands/NAME.md`        upstream's folder first, then RustHand's
//!
//! A file may open with `---` lines holding `description: ...`, shown in the `/` menu.

use crate::context::{front_matter, git_root, resolve, unix_lines};
use crate::settings::Home;
use rusthand_runtime::util::{clip, shell_path};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The interface's own commands, which keep their meaning.
pub const OWN: &[&str] = &[
    "diff", "undo", "copy", "fork", "context", "thinking", "export", "new", "resume", "rename", "status", "quit",
    "model", "effort", "usage", "login", "logout", "mcp", "skills", "theme", "vim", "mouse", "help",
];

const BUILTIN: [(&str, &str, &str); 2] = [
    (
        "init",
        "write an AGENTS.md for this repository",
        "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set \
         it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and \
         rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, \
         improve it rather than starting over.\n\n$ARGUMENTS",
    ),
    (
        "review",
        "review the uncommitted changes",
        "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer \
         would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each \
         with the file and line. Do not change any file.\n\n$ARGUMENTS",
    ),
];

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Builtin(&'static str),
    Skill(PathBuf),
    File(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct UserCommand {
    /// Without the `/`.
    pub name: String,
    pub description: String,
    pub kind: Kind,
}

/// Whether `name` can be typed as a command: `[a-z0-9][a-z0-9_-]{0,39}`.
fn typeable(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    name.len() <= 40 && name.starts_with(plain) && name.chars().all(|c| plain(c) || c == '_' || c == '-')
}

fn command_dirs(home: &Home, cwd: &Path, project: bool) -> Vec<PathBuf> {
    let mut dirs = vec![home.0.join("commands")];
    if project {
        let cwd = resolve(cwd);
        let mut bases = vec![git_root(&cwd).unwrap_or_else(|| cwd.clone()), cwd];
        bases.dedup();
        for base in bases {
            dirs.extend([".freehand", ".rusthand"].map(|name| base.join(name).join("commands")));
        }
    }
    dirs
}

/// Every command here, by name. Those in `taken` are left out.
pub fn available(home: &Home, cwd: &Path, project: bool, taken: &[&str]) -> Vec<UserCommand> {
    let mut found: BTreeMap<String, UserCommand> = BTreeMap::new();
    let mut add = |name: String, about: &str, kind: Kind| {
        let about = about.split_whitespace().collect::<Vec<_>>().join(" ");
        let command = UserCommand { name: name.clone(), description: clip(&about, 200).into(), kind };
        found.insert(name, command);
    };
    for (name, about, text) in BUILTIN {
        add(name.into(), about, Kind::Builtin(text));
    }
    for skill in home.skills(cwd, project) {
        let name = skill.name.to_lowercase();
        if typeable(&name) {
            let about = if skill.description.is_empty() { "a skill" } else { &skill.description };
            add(name, about, Kind::Skill(skill.path));
        }
    }
    for root in command_dirs(home, cwd, project) {
        let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
        let mut files: Vec<PathBuf> =
            entries.map(|e| e.path()).filter(|f| f.extension() == Some("md".as_ref())).collect();
        files.sort();
        for file in files {
            let name = file.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
            let Some(raw) = typeable(&name).then(|| std::fs::read(&file).ok()).flatten() else {
                continue;
            };
            let text = unix_lines(&raw);
            let about = front_matter(&text).remove("description").filter(|d| !d.is_empty());
            add(name, &about.unwrap_or_else(|| first_line(&text)), Kind::File(file));
        }
    }
    found.into_values().filter(|c| !taken.contains(&c.name.as_str())).collect()
}

/// The message a `/name words` stands for, or `None` when there is no such command here.
pub fn expand(home: &Home, cwd: &Path, text: &str, project: bool, taken: &[&str]) -> Option<String> {
    let text = text.trim();
    let (head, args) = text.split_once(' ').unwrap_or((text, ""));
    let (name, args) = (head.strip_prefix('/')?.to_lowercase(), args.trim());
    let command = available(home, cwd, project, taken).into_iter().find(|c| c.name == name)?;
    let body = match command.kind {
        Kind::Builtin(body) => body.to_string(),
        Kind::Skill(path) => {
            format!("Use the `{name}` skill: read {} first and follow it.\n\n$ARGUMENTS", shell_path(&path))
        }
        Kind::File(path) => without_front_matter(&unix_lines(&std::fs::read(path).ok()?)).to_string(),
    };
    let body = match body.contains("$ARGUMENTS") {
        true => body.replace("$ARGUMENTS", args),
        false if args.is_empty() => body,
        false => format!("{}\n\n{args}", body.trim_end()),
    };
    Some(body.trim().to_string())
}

fn without_front_matter(text: &str) -> &str {
    let mut at = 0;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        at += line.len();
        match (i, line.trim() == "---") {
            (0, false) => return text,
            (1.., true) => return &text[at..],
            _ => {}
        }
    }
    text
}

fn first_line(text: &str) -> String {
    let line = without_front_matter(text).lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
    line.trim().trim_start_matches('#').trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: PathBuf, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn commands_come_from_files_skills_and_rusthand_and_take_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let (home, project) = (Home(dir.path().join("home")), dir.path().join("proj"));
        let mine = home.0.join("commands");
        let issue = "---\r\ndescription: fix a GitHub issue\r\n---\r\nFix issue $ARGUMENTS, with a test.";
        write(mine.join("fix-issue.md"), issue);
        write(mine.join("Bad Name.md"), "ignored");
        let theirs = "# The project's own\nFix it the project's way.";
        write(project.join(".freehand").join("commands").join("fix-issue.md"), theirs);
        let skill = "---\nname: deploy\ndescription: ship it\n---\nsteps";
        write(project.join(".agents").join("skills").join("deploy").join("SKILL.md"), skill);
        let found = available(&home, &project, true, &["review"]);
        let names: Vec<(&str, &str)> = found.iter().map(|c| (c.name.as_str(), c.description.as_str())).collect();
        let init = ("init", "write an AGENTS.md for this repository");
        assert_eq!(names, [("deploy", "ship it"), ("fix-issue", "The project's own"), init]);
        let said = |text: &str, trusted: bool| expand(&home, &project, text, trusted, &[]);
        assert_eq!(said("/fix-issue 42", true).unwrap(), format!("{theirs}\n\n42"));
        assert_eq!(said("/fix-issue 42", false).unwrap(), "Fix issue 42, with a test.");
        assert!(said("/deploy staging", true).unwrap().contains("deploy/SKILL.md first"));
        assert_eq!(said("/deploy", false), None); // an untrusted folder's skills stay out
        assert!(said("/init", false).unwrap().starts_with("Look through this repository"));
        assert!(said("/review", false).unwrap().ends_with("Do not change any file."));
        assert_eq!((said("/nothing here", false), said("init", false)), (None, None));
    }
}
