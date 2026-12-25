//! What the first message of a session carries besides the task: the environment, the instructions in AGENTS.md
//! files, and which skills there are. Also whether the person trusts the folder those come from.

use crate::gitrun;
use crate::mcp;
use crate::settings::{Home, SettingsError};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::shell::find_program;
use rusthand_runtime::util::{clip, local_time, shell_path};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Per directory, the first that exists.
const PROJECT_FILES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// Characters of one instruction file that are sent.
const MOST_CHARS: usize = 40_000;
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// `path` as people write it: the home folder as `~`.
pub fn short_path(path: &Path) -> String {
    match path.strip_prefix(rusthand_runtime::brand::user_home()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The absolute path without links. On Windows without the `\\?\` that the system puts before it, which other
/// programs do not understand.
pub fn resolve(path: &Path) -> PathBuf {
    let found = path.canonicalize().or_else(|_| std::path::absolute(path)).unwrap_or_else(|_| path.into());
    if cfg!(windows) {
        let text = found.to_string_lossy();
        if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{share}"));
        }
        if let Some(plain) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(plain);
        }
    }
    found
}

/// Whether two recorded folders are the same one. Windows ignores case in names.
pub fn same_folder(a: &str, b: &str) -> bool {
    a == b || cfg!(windows) && a.to_lowercase().replace('/', "\\") == b.to_lowercase().replace('/', "\\")
}

/// Git's output when it succeeds within a few seconds.
pub fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let done = gitrun::run(cwd, args, GIT_TIMEOUT).ok().filter(|done| done.ok)?;
    Some(String::from_utf8_lossy(&done.stdout).into_owned())
}

/// The top of the repository `cwd` is in.
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    let out = git(cwd, &["rev-parse", "--show-toplevel"])?;
    let top = out.trim();
    (!top.is_empty()).then(|| resolve(Path::new(top)))
}

/// What a trust decision is recorded for: the repository a folder is in, or the folder itself.
pub fn project_key(cwd: &Path) -> String {
    let cwd = resolve(cwd);
    git_root(&cwd).unwrap_or(cwd).to_string_lossy().into_owned()
}

impl Home {
    /// Whether the person trusts this folder (`projects` in config.json); `None` until they have said.
    pub fn trust(&self, cwd: &Path) -> Option<bool> {
        let settings = self.load_settings();
        let projects = settings.get("projects")?.as_object()?;
        let key = project_key(cwd);
        // a value edited by hand into something else is asked about again
        match projects.iter().find(|(k, _)| same_folder(k, &key))?.1.as_str()? {
            "trusted" => Some(true),
            "untrusted" => Some(false),
            _ => None,
        }
    }

    pub fn set_trust(&self, cwd: &Path, trusted: bool) -> Result<(), SettingsError> {
        let key = project_key(cwd);
        self.change_settings(|data| {
            let mut projects = match data.get("projects") {
                Some(Value::Object(projects)) => projects.clone(),
                _ => Default::default(),
            };
            projects.retain(|k, _| !same_folder(k, &key));
            projects.insert(key, if trusted { "trusted" } else { "untrusted" }.into());
            data.insert("projects".into(), projects.into());
            Ok(())
        })
    }

    /// The person's own instructions for every session.
    pub fn user_file(&self) -> Option<PathBuf> {
        Some(self.0.join("AGENTS.md")).filter(|f| f.is_file())
    }

    /// Where skills are looked for: the person's own, then (in a folder they trust) the repository's and cwd's. The
    /// folders upstream uses are read too, so a project set up for it works as it is.
    pub fn skill_dirs(&self, cwd: &Path, project: bool) -> Vec<PathBuf> {
        let mut dirs = vec![self.0.join("skills")];
        if project {
            let cwd = resolve(cwd);
            let mut bases = vec![git_root(&cwd).unwrap_or_else(|| cwd.clone()), cwd];
            bases.dedup();
            for base in bases {
                dirs.extend([".agents", ".freehand", ".rusthand"].map(|name| base.join(name).join("skills")));
            }
        }
        dirs
    }

    /// Skills as the Agent Skills format has them: a directory with a SKILL.md that opens with a name and a
    /// description. One per name; a later directory (the project's) replaces an earlier one (the person's).
    pub fn skills(&self, cwd: &Path, project: bool) -> Vec<Skill> {
        let mut found: Vec<Skill> = Vec::new();
        for root in self.skill_dirs(cwd, project) {
            let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
            let mut files: Vec<PathBuf> = entries.map(|e| e.path().join("SKILL.md")).filter(|f| f.is_file()).collect();
            files.sort();
            for skill in files.into_iter().filter_map(read_skill) {
                match found.iter_mut().find(|s| s.name == skill.name) {
                    Some(earlier) => *earlier = skill,
                    None => found.push(skill),
                }
            }
        }
        found
    }

    /// Environment and instructions, sent once at the start of a session as part of the first message: the person's
    /// own AGENTS.md, the project's, where the skills are, and which MCP servers there are. `project` is false in a
    /// folder the person does not trust, whose AGENTS.md and skills are then left out. Nothing is added for what is not
    /// there.
    pub fn context_block(&self, cwd: &Path, project: bool) -> String {
        let servers: Vec<String> = mcp::servers(&self.load_settings()).keys().cloned().collect();
        self.context_with(cwd, project, &servers)
    }

    /// The same for a session that reaches these MCP servers.
    pub fn context_with(&self, cwd: &Path, project: bool, servers: &[String]) -> String {
        let mut parts = vec![format!("<environment>\n{}\n</environment>", environment(cwd))];
        let mine = self.user_file().map(|f| (f, "user_instructions"));
        let theirs = if project { project_files(cwd) } else { Vec::new() };
        let theirs = theirs.into_iter().map(|f| (f, "project_instructions"));
        for (file, tag) in mine.into_iter().chain(theirs) {
            let Ok(raw) = std::fs::read(&file) else { continue };
            let text = unix_lines(&raw);
            let path = shell_path(&file);
            let mut kept = clip(&text, MOST_CHARS).to_string();
            if kept.len() < text.len() {
                kept += &format!("\n…[truncated; full file: {path}]");
            }
            parts.push(format!("<{tag} path=\"{path}\">\n{}\n</{tag}>", kept.trim()));
        }
        let skills = self.skills(cwd, project);
        let listed = skills.iter().filter(|s| s.model_invocation);
        let rows: Vec<String> =
            listed.map(|s| format!("- {}: {} ({})", s.name, s.description, shell_path(&s.path))).collect();
        if !rows.is_empty() {
            parts.push(format!(
                "<skills>\nInstructions the person keeps for particular kinds of task, one file each. Read a file \
                 when your task matches its description.\n{}\n</skills>",
                rows.join("\n")
            ));
        }
        if !servers.is_empty() {
            parts.push(mcp::note(servers, &format!("{} mcp", own_command())));
        }
        format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
    }
}

/// How a command the model runs reaches this program: by its name when that is this one on PATH, else by its path.
pub fn own_command() -> String {
    let Ok(own) = std::env::current_exe() else { return COMMAND.into() };
    let on_path = find_program(COMMAND).and_then(|found| found.canonicalize().ok());
    if on_path.is_some_and(|found| own.canonicalize().is_ok_and(|own| own == found)) {
        return COMMAND.into();
    }
    let path = shell_path(&own);
    match path.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        true => path,
        false => format!("'{}'", path.replace('\'', "'\"'\"'")),
    }
}

/// The text of a file as Python reads it: Windows line endings become `\n`, and a byte order mark goes.
pub fn unix_lines(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    text.trim_start_matches('\u{feff}').replace("\r\n", "\n").replace('\r', "\n")
}

/// AGENTS.md (or CLAUDE.md) from the repository root down to cwd, outermost first.
pub fn project_files(cwd: &Path) -> Vec<PathBuf> {
    let cwd = resolve(cwd);
    let root = git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let mut dirs: Vec<&Path> = cwd.ancestors().take_while(|dir| dir.starts_with(&root)).collect();
    if dirs.is_empty() {
        dirs.push(&cwd);
    }
    let first = |dir: &Path| PROJECT_FILES.iter().map(|name| dir.join(name)).find(|f| f.is_file());
    dirs.into_iter().rev().filter_map(first).collect()
}

pub fn environment(cwd: &Path) -> String {
    let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty());
    let shell = shell.unwrap_or_else(|| if cfg!(windows) { "bash" } else { "sh" }.into());
    let shell = shell.rsplit(['/', '\\']).next().unwrap_or("sh").trim_end_matches(".exe").to_string();
    let mut lines = vec![
        format!("cwd: {}", shell_path(cwd)),
        format!("os: {} ({})", os::name(), os::machine()),
        format!("shell: {shell} (commands run in bash -lc)"),
        format!("date: {}", local_time("%Y-%m-%d")),
    ];
    if let Some(root) = git_root(cwd) {
        lines.push(format!("git repository: {}", shell_path(&root)));
    }
    lines.join("\n")
}

#[cfg(unix)]
mod os {
    /// "Linux 6.8.0", or "macOS 15.1".
    pub fn name() -> String {
        if cfg!(target_os = "macos") {
            let out = std::process::Command::new("/usr/bin/sw_vers").arg("-productVersion").output();
            let version = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            return format!("macOS {version}");
        }
        let uname = rustix::system::uname();
        format!("{} {}", uname.sysname().to_string_lossy(), uname.release().to_string_lossy())
    }

    pub fn machine() -> String {
        rustix::system::uname().machine().to_string_lossy().into_owned()
    }
}

#[cfg(windows)]
mod os {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

    /// "Windows 11 (build 22631)". The documented version calls answer 6.2 to a program without a manifest.
    pub fn name() -> String {
        let size = std::mem::size_of::<OSVERSIONINFOW>() as u32;
        let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size, ..Default::default() };
        // SAFETY: a correctly sized structure that lives through the call.
        unsafe { RtlGetVersion(&mut info) };
        let release = match (info.dwMajorVersion, info.dwBuildNumber) {
            (10, 22000..) => "11".to_string(),
            (10, _) => "10".to_string(),
            (major, _) => format!("{major}.{}", info.dwMinorVersion),
        };
        format!("Windows {release} (build {})", info.dwBuildNumber)
    }

    pub fn machine() -> String {
        match std::env::consts::ARCH {
            "x86_64" => "AMD64".into(),
            "aarch64" => "ARM64".into(),
            other => other.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    /// Whether it may be offered to the model. `disable-model-invocation: true` in its SKILL.md keeps it out of the
    /// model's context while leaving it to the person as a slash command.
    pub model_invocation: bool,
}

fn read_skill(path: PathBuf) -> Option<Skill> {
    let text = unix_lines(&std::fs::read(&path).ok()?);
    let meta = front_matter(clip(&text, 8000));
    let get = |key: &str| meta.get(key).map(String::as_str).filter(|v| !v.is_empty());
    let folder = || path.parent()?.file_name().map(|n| n.to_string_lossy().into_owned());
    let name = get("name").map(String::from).or_else(folder)?;
    let description = get("description").unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    let off = get("disable-model-invocation").unwrap_or_default().trim().to_lowercase();
    Some(Skill {
        name,
        description: clip(&description, 500).into(),
        model_invocation: !matches!(off.as_str(), "true" | "yes" | "1"),
        path,
    })
}

/// The `key: value` lines between the two `---` lines that open a SKILL.md; a value may be quoted, or run over
/// indented lines after `>` or `|`. Nothing else of YAML is read: a skill needs its name and description only.
pub fn front_matter(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut lines = text.lines();
    if lines.next().is_none_or(|first| first.trim() != "---") {
        return out;
    }
    let mut last: Option<String> = None;
    for line in lines.take_while(|line| line.trim() != "---") {
        if let (Some(key), true) = (&last, line.starts_with([' ', '\t'])) {
            let value: &mut String = out.entry(key.clone()).or_default();
            *value = format!("{value} {}", line.trim()).trim().to_string();
            continue;
        }
        let Some((name, value)) = line.split_once(':') else { continue };
        if name.trim().is_empty() || name.trim_start().starts_with('#') {
            continue;
        }
        let value = match value.trim() {
            ">" | "|" | ">-" | "|-" => "",
            value => value.trim_matches(['"', '\'']),
        };
        out.insert(name.trim().to_string(), value.to_string());
        last = Some(name.trim().to_string());
    }
    out
}
