//! What the person types: slash-command and @file completion, history, image paths in a message, and `!command`.

use crate::context::same_folder;
use crate::gitrun;
use regex::Regex;
use rusthand_runtime::brand::user_home;
use rusthand_runtime::images::image_part;
use rusthand_runtime::proc::{return_code, Killer, Tree};
use rusthand_runtime::shell::{find_bash, prepare, NO_BASH};
use rusthand_runtime::shellenv;
use rusthand_runtime::util::{local_time, truncate_middle, uuid4_hex};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const SKIPPED_FOLDERS: [&str; 12] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "build",
    ".tox",
    ".next",
    "target",
];
const MOST_FILES: usize = 20_000;
/// How long a list of files is used.
const FRESH: Duration = Duration::from_secs(15);

// ---- @file -------------------------------------------------------------------------------------------------------- //
/// Written by tools, never by a person: left out of the suggestions even where nothing ignores them (no .gitignore).
fn generated(path: &str) -> bool {
    static GENERATED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(^|/)(__pycache__|\.pytest_cache|\.mypy_cache|\.ruff_cache|node_modules)/|\.py[co]$|\.DS_Store$")
            .expect("a valid pattern")
    });
    GENERATED.is_match(path)
}

/// The project's files for @ completion: `git ls-files` (tracked and untracked, not ignored) in a repository, otherwise
/// a walk that skips hidden and dependency directories. Paths have forward slashes on every platform.
pub struct FileIndex {
    root: PathBuf,
    files: Vec<String>,
    folders: Vec<String>,
    loaded: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: &Path) -> FileIndex {
        FileIndex { root: root.into(), files: Vec::new(), folders: Vec::new(), loaded: None }
    }

    pub fn list(&mut self) -> &[String] {
        if self.loaded.is_none_or(|at| at.elapsed() > FRESH) {
            self.files = self.scan();
            // the folders the files are in, as "src/" ("look at @src/" is asked as often as about one file)
            let folders = self.files.iter().flat_map(|f| f.match_indices('/').map(|(i, _)| f[..=i].to_string()));
            self.folders = folders.collect::<BTreeSet<String>>().into_iter().collect();
            self.loaded = Some(Instant::now());
        }
        &self.files
    }

    fn scan(&self) -> Vec<String> {
        // NUL delimiters keep names that git otherwise quotes, with tabs, quotes and backslashes in them
        let args = ["ls-files", "-z", "-co", "--exclude-standard"];
        if let Some(done) = gitrun::run(&self.root, &args, Duration::from_secs(5)).ok().filter(|done| done.ok) {
            let listed = String::from_utf8_lossy(&done.stdout);
            let files = listed.split('\0').filter(|f| !f.is_empty() && !generated(f));
            return files.take(MOST_FILES).map(String::from).collect();
        }
        let mut found = Vec::new();
        walk(&self.root, "", &mut found);
        found
    }

    /// The files and folders that fit what was typed, the best first.
    pub fn matches(&mut self, query: &str, limit: usize) -> Vec<String> {
        let query = query.to_lowercase();
        self.list();
        let paths = self.files.iter().chain(&self.folders);
        let ranked = paths.filter_map(|p| Some((rank(p.trim_end_matches('/'), &query)?, p.chars().count(), p)));
        let mut ranked: Vec<(u8, usize, &String)> = ranked.collect();
        ranked.sort();
        ranked.into_iter().take(limit).map(|(_, _, path)| path.clone()).collect()
    }
}

fn rank(path: &str, query: &str) -> Option<u8> {
    let path = path.to_lowercase();
    let name = path.rsplit('/').next().unwrap_or_default();
    if path.starts_with(query) {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(1);
    }
    if name.contains(query) {
        return Some(2);
    }
    if path.contains(query) {
        return Some(3);
    }
    let mut letters = path.chars();
    query.chars().all(|c| letters.any(|l| l == c)).then_some(4) // the letters in order: a loose match
}

/// Add the files under `folder`; links to folders are not followed.
fn walk(folder: &Path, inside: &str, found: &mut Vec<String>) {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut entries: Vec<(String, PathBuf)> =
        entries.map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect();
    entries.sort();
    let (folders, files): (Vec<_>, Vec<_>) = entries.into_iter().partition(|(_, path)| path.is_dir());
    for (name, _) in files {
        let path = format!("{inside}{name}");
        if found.len() < MOST_FILES && !generated(&path) {
            found.push(path);
        }
    }
    for (name, path) in folders {
        let skipped = name.starts_with('.') || SKIPPED_FOLDERS.contains(&name.as_str()) || path.is_symlink();
        if !skipped && found.len() < MOST_FILES {
            walk(&path, &format!("{inside}{name}/"), found);
        }
    }
}

/// What can stand in place of the end of `before` (the text up to the cursor): how many bytes of it are replaced, and
/// the choices. `commands` are given with their slash.
pub fn complete(before: &str, commands: &[&str], files: &mut FileIndex) -> (usize, Vec<String>) {
    if before.starts_with('/') && !before.contains(' ') {
        let mut fitting: Vec<String> =
            commands.iter().filter(|c| c.starts_with(before)).map(|c| c.to_string()).collect();
        fitting.sort();
        return (before.len(), fitting);
    }
    let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
    match word.strip_prefix('@') {
        Some(query) => {
            let paths = files.matches(query, 30);
            (word.len(), paths.into_iter().map(|path| format!("@{path}")).collect())
        }
        None => (0, Vec::new()),
    }
}

// ---- history ------------------------------------------------------------------------------------------------------ //
/// What was sent, from every folder, in one file: before each message a line with the time and the folder it was sent
/// from, then its lines, each after a `+` (upstream's format).
pub struct History {
    file: PathBuf,
    cwd: String,
}

impl History {
    pub fn new(file: &Path, cwd: &Path) -> History {
        History { file: file.into(), cwd: cwd.to_string_lossy().into_owned() }
    }

    /// The folder messages are sent from, from now on.
    pub fn set_folder(&mut self, cwd: &Path) {
        self.cwd = cwd.to_string_lossy().into_owned();
    }

    /// Every message, newest first: this folder's, then the rest.
    pub fn load(&self) -> Vec<String> {
        let raw = std::fs::read(&self.file).unwrap_or_default();
        let (mut here, mut elsewhere) = (Vec::new(), Vec::new());
        let (mut lines, mut own): (Vec<&str>, bool) = (Vec::new(), false);
        let text = String::from_utf8_lossy(&raw);
        // the empty line at the end closes the last message
        for line in text.split('\n').chain([""]) {
            if let Some(line) = line.strip_prefix('+') {
                lines.push(line);
                continue;
            }
            if !lines.is_empty() {
                (if own { &mut here } else { &mut elsewhere }).push(std::mem::take(&mut lines).join("\n"));
            }
            if let Some(about) = line.strip_prefix("# ") {
                own = about.split_once(" · ").is_some_and(|(_, folder)| same_folder(folder.trim(), &self.cwd));
            }
        }
        here.into_iter().rev().chain(elsewhere.into_iter().rev()).collect()
    }

    pub fn add(&self, message: &str) -> io::Result<()> {
        let mut entry = format!("\n# {} · {}\n", local_time("%Y-%m-%d %H:%M:%S%.6f"), self.cwd);
        for line in message.split('\n') {
            entry += &format!("+{line}\n");
        }
        // in one write: another window may be adding to the file too
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&self.file)?;
        file.write_all(entry.as_bytes())
    }
}

// ---- images named in a message ------------------------------------------------------------------------------------- //
/// Unquoted, a path runs to the first space a shell would split it at. No-break spaces are not such a space: macOS
/// names screenshots "Screenshot 2026-11-03 at 11.27.37\u{202f}AM.png", and a terminal escapes the plain spaces of a
/// dragged-in file but not that one.
static IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    let ending = r"\.(?:png|jpe?g|gif|webp)";
    let plain = r#"(?:[^\s'"\\]|[\x{a0}\x{202f}]|\\.)+"#;
    let form = format!(r#"(?i)'([^']+?{ending})'|"([^"]+?{ending})"|({plain}{ending})(?:$|[\s,.;:)!?])"#);
    Regex::new(&form).expect("a valid pattern")
});

/// Turns a Windows path into one of this system's (WSL's `wslpath`).
type Translate<'a> = &'a dyn Fn(&str) -> Option<String>;

fn wslpath(raw: &str) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let mut command = Command::new("wslpath");
    command.args(["-a", "-u", raw]);
    let done = gitrun::run_command(command, Duration::from_secs(2)).ok().filter(|done| done.ok)?;
    let path = String::from_utf8(done.stdout).ok()?;
    Some(path.trim_end_matches(['\r', '\n']).to_string()).filter(|path| path.starts_with('/'))
}

/// `C:\x`, `C:/x`, `\\server\share`: absolute on Windows.
fn windows_absolute(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let slash = |i: usize| bytes.get(i).is_some_and(|b| matches!(b, b'\\' | b'/'));
    let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':') && slash(2);
    drive || slash(0) && slash(1) && bytes.len() > 2 && !slash(2)
}

/// `\\server\share`, `\\?\`, `\\.\`, `\??\`, with either slash: a path into another computer or a device. Looking whether there
/// is such a file already makes Windows sign in to that computer.
fn elsewhere(raw: &str) -> bool {
    let raw = raw.replace('/', "\\");
    raw.starts_with(r"\\") || raw.starts_with(r"\??")
}

/// The WSL system's own files as Windows names them.
fn in_wsl(raw: &str) -> bool {
    let raw = raw.replace('/', "\\").to_lowercase();
    [r"\\wsl$\", r"\\wsl.localhost\"].iter().any(|own| raw.starts_with(own))
}

/// The file `raw` names, relative to `cwd` unless absolute; a typed or copied screenshot name with a plain space before
/// AM/PM also finds the file macOS wrote with a narrow no-break space there, and the other way round.
fn existing(raw: &str, cwd: &Path) -> Option<PathBuf> {
    static HALF_DAY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \x{202f}]([AP]M\.\w+)$").expect("a valid pattern"));
    let home =
        |raw: &str| raw.strip_prefix("~/").is_some_and(elsewhere) || raw.strip_prefix("~\\").is_some_and(elsewhere);
    if elsewhere(raw) || home(raw) {
        return None;
    }
    let path = match raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\").filter(|_| cfg!(windows))) {
        Some(rest) => user_home().join(rest),
        None => cwd.join(raw),
    };
    if path.is_file() {
        return Some(path);
    }
    let name = path.file_name()?.to_str()?;
    let other = |space: &str| path.with_file_name(HALF_DAY.replace(name, format!("{space}$1")).as_ref());
    [" ", "\u{202f}"].iter().map(|space| other(space)).find(|other| *other != path && other.is_file())
}

/// Tries the name as it is first: backslashes may be part of a Unix name, and separate the parts of a Windows path.
fn image_file(raw: &str, cwd: &Path, shell_escaped: bool, translate: Translate) -> Option<PathBuf> {
    if let Some(path) = existing(raw, cwd) {
        return Some(path);
    }
    if windows_absolute(raw) {
        if elsewhere(raw) && !in_wsl(raw) {
            return None;
        }
        // a Windows path can be pasted into WSL unchanged
        return translate(raw).and_then(|path| existing(&path, cwd));
    }
    if !shell_escaped || !raw.contains('\\') {
        return None;
    }
    let mut plain = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        plain.extend(if c == '\\' { chars.next() } else { Some(c) });
    }
    existing(&plain, cwd)
}

/// The images named in a message (dragged into the terminal, quoted, or typed) as (path, `input_image` part), and a
/// note for each that could not be attached.
pub fn find_images(text: &str, cwd: &Path, most_bytes: usize) -> (Vec<(PathBuf, Value)>, Vec<String>) {
    find_images_with(text, cwd, most_bytes, &wslpath)
}

fn find_images_with(
    text: &str,
    cwd: &Path,
    most_bytes: usize,
    translate: Translate,
) -> (Vec<(PathBuf, Value)>, Vec<String>) {
    let (mut images, mut problems, mut seen) = (Vec::new(), Vec::new(), BTreeSet::new());
    let mut from = 0;
    while let Some(found) = IMAGE.captures_at(text, from) {
        let bare = found.get(3);
        let Some(raw) = found.get(1).or(found.get(2)).or(bare) else { break };
        // what follows a bare path was only looked at
        from = bare.map_or_else(|| found.get(0).map_or(text.len(), |all| all.end()), |raw| raw.end());
        let Some(path) = image_file(raw.as_str(), cwd, bare.is_some(), translate) else { continue };
        if !seen.insert(path.clone()) {
            continue;
        }
        let why = match std::fs::read(&path) {
            Ok(data) if data.len() > most_bytes => "too large".to_string(),
            Ok(data) => match image_part(&data) {
                Some(part) => {
                    images.push((path, part));
                    continue;
                }
                None => "not a valid image".into(),
            },
            Err(e) => e.to_string(),
        };
        problems.push(format!("{} was not attached ({why})", path.display()));
    }
    (images, problems)
}

/// The image file that `text` names, when the whole text is one path (a file dragged into the terminal).
pub fn image_path(text: &str, cwd: &Path) -> Option<PathBuf> {
    image_path_with(text, cwd, &wslpath)
}

fn image_path_with(text: &str, cwd: &Path, translate: Translate) -> Option<PathBuf> {
    let raw = text.trim();
    let quoted = ['\'', '"'].iter().find_map(|q| raw.strip_prefix(*q)?.strip_suffix(*q));
    let raw = quoted.unwrap_or(raw);
    let low = raw.to_lowercase();
    let named = [".png", ".jpg", ".jpeg", ".gif", ".webp"].iter().any(|ending| low.ends_with(ending));
    if raw.contains('\n') || !named {
        return None;
    }
    image_file(raw, cwd, quoted.is_none(), translate)
}

// ---- !command ----------------------------------------------------------------------------------------------------- //
/// What a running command has written so far.
pub type Output = Arc<Mutex<Vec<u8>>>;

/// Run the person's own `!command` in their shell environment. Returns (exit code, output, its middle left out when it
/// is longer than `most` characters). `started` gets what stops it, and everything it started; `output` gets the output
/// as it comes, for the screen to show it live.
pub fn run_shell(
    command: &str,
    cwd: &Path,
    most: usize,
    started: impl FnOnce(Killer),
    output: &Output,
) -> io::Result<(i32, String)> {
    let bash = find_bash().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, NO_BASH))?;
    let script = std::env::temp_dir().join(format!("rusthand-command-{}.sh", uuid4_hex()));
    let mut shell = prepare(&bash, command, cwd, shellenv::current(), &script)?;
    let (mut from, to) = io::pipe()?;
    shell.command.stdin(Stdio::null()).stdout(to.try_clone()?).stderr(to);
    let mut tree = Tree::spawn(std::mem::replace(&mut shell.command, Command::new("")))?;
    started(tree.killer());
    let mut chunk = [0; 65536];
    loop {
        match from.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => output.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                let _ = tree.kill();
                return Err(e);
            }
        }
    }
    let code = tree.wait(None)?.map_or(-1, return_code);
    let raw = output.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if cfg!(windows) {
        text = text.replace("\r\n", "\n");
    }
    Ok((code, truncate_middle(&text, most, None)))
}

/// The end of what a running command has written, for its live tail: a line that a progress bar redraws with carriage
/// returns as it now stands.
pub fn shown_so_far(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(&raw[raw.len().saturating_sub(200_000)..]).replace("\r\n", "\n");
    let now = |line: &str| line.trim_end_matches('\r').rsplit('\r').next().unwrap_or_default().to_string();
    text.split('\n').map(now).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    const LIMIT: usize = 4_000_000;

    fn write(folder: &Path, name: &str, data: &[u8]) -> PathBuf {
        let path = folder.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, data).unwrap();
        path
    }

    fn no_translation(raw: &str) -> Option<String> {
        panic!("{raw} needs no translation")
    }

    #[test]
    fn a_repositorys_files_are_offered_but_not_the_ignored_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["src/main.py", "src/domain.py", "out/main.bin", "docs/说明 é.md", "x/__pycache__/main.pyc"] {
            write(root, name, b"");
        }
        write(root, ".gitignore", b"out/\n");
        let made = Command::new("git").args(["init", "-q"]).current_dir(root).status();
        let mut files = FileIndex::new(root);
        if made.is_ok_and(|status| status.success()) {
            assert!(!files.list().contains(&"out/main.bin".to_string()));
        }
        assert!(files.list().contains(&"docs/说明 é.md".to_string()));
        assert_eq!(files.matches("src/m", 30)[0], "src/main.py");
        assert_eq!(files.matches("srcmn", 30)[0], "src/main.py"); // the shorter path first
        assert_eq!(files.matches("src", 30)[0], "src/");
        assert!(files.matches("pyc", 30).is_empty());
        let commands = ["/new", "/model", "/mcp"];
        assert_eq!(complete("/m", &commands, &mut files), (2, vec!["/mcp".into(), "/model".into()]));
        let (replaced, found) = complete("look at @dom", &commands, &mut files);
        assert_eq!((replaced, found[0].as_str()), (4, "@src/domain.py"));
        assert_eq!(complete("plain words", &commands, &mut files), (0, vec![]));
        assert_eq!(complete("@src ", &commands, &mut files).1.len(), 0);
    }

    #[test]
    fn without_git_hidden_and_dependency_folders_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["node_modules/x/index.js", ".cache/c.txt", "notes.md", "a/b.txt", "target/x.o"] {
            write(dir.path(), name, b"");
        }
        let mut found = Vec::new();
        walk(dir.path(), "", &mut found);
        assert_eq!(found, ["notes.md", "a/b.txt"]);
    }

    #[test]
    fn history_starts_with_the_messages_of_this_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history");
        let (here, there) = (History::new(&file, Path::new("/here")), History::new(&file, Path::new("/there")));
        assert!(here.load().is_empty());
        for (history, text) in [(&here, "one\n\n+two é"), (&there, "elsewhere"), (&here, "# three")] {
            history.add(text).unwrap();
        }
        assert_eq!(here.load(), ["# three", "one\n\n+two é", "elsewhere"]);
        assert_eq!(there.load(), ["elsewhere", "# three", "one\n\n+two é"]);
        let old = "\n# 2026-11-03 11:27:37.123456 · /here\n+from upstream\n";
        std::fs::write(&file, old).unwrap();
        assert_eq!(here.load(), ["from upstream"]);
    }

    #[test]
    fn images_in_a_message_are_found_however_they_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let shot = write(cwd, "Screen Shot.png", PNG);
        let photo = write(cwd, "pics/a.JPG", b"\xff\xd8\xff\0\0\0\0\0\0\0\0\0\0");
        let fake = write(cwd, "fake.png", b"<html>not an image</html>");
        let text = format!(
            "compare Screen\\ Shot.png with 'pics/a.JPG', and \"{}\" again; also fake.png and missing.png.",
            shot.display()
        );
        let (images, problems) = find_images_with(&text, cwd, LIMIT, &|_| None);
        let paths: Vec<&PathBuf> = images.iter().map(|(path, _)| path).collect();
        assert_eq!(paths, [&shot, &photo]);
        assert!(images[0].1["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));
        assert_eq!(problems, [format!("{} was not attached (not a valid image)", fake.display())]);
        let (none, problems) = find_images_with("pics/a.JPG fake.png", cwd, 5, &no_translation);
        assert!(none.is_empty() && problems.len() == 2 && problems[0].ends_with("(too large)"));
        for text in ["Screen\\ Shot.png", " 'Screen Shot.png'\n", "\"Screen Shot.png\"", "Screen Shot.png"] {
            assert_eq!(image_path_with(text, cwd, &no_translation), Some(shot.clone()), "{text}");
        }
        assert_eq!(image_path_with("see Screen\\ Shot.png\nnow", cwd, &no_translation), None);
    }

    #[test]
    fn a_macos_screenshot_is_found_with_either_space_before_am() {
        let dir = tempfile::tempdir().unwrap();
        let first = write(dir.path(), "Shot at 11.27.37\u{202f}AM.png", PNG);
        let second = write(dir.path(), "Shot at 11.27.50\u{202f}AM.png", PNG);
        let text = "Shot\\ at\\ 11.27.37\u{202f}AM.png Shot\\ at\\ 11.27.50\\ AM.png \n对齐一下";
        let (images, problems) = find_images_with(text, dir.path(), LIMIT, &no_translation);
        assert_eq!(images.into_iter().map(|(path, _)| path).collect::<Vec<_>>(), [first, second]);
        assert!(problems.is_empty());
    }

    #[test]
    fn a_windows_path_pasted_into_wsl_is_translated() {
        let dir = tempfile::tempdir().unwrap();
        let shot = write(dir.path(), "mounted drive/shot.png", PNG);
        for raw in [
            r"C:\Users\me\Pictures\shot.png",
            "C:/Users/me/Pictures/shot.png",
            r"\\wsl$\Ubuntu\home\me\shot.png",
            r"\\wsl.localhost\Ubuntu\home\me\shot.png",
            r"C:\Pictures\$draft\(old)\shot.png",
        ] {
            for quote in ["", "'", "\""] {
                let asked = Mutex::new(Vec::new());
                let translate = |path: &str| {
                    asked.lock().unwrap().push(path.to_string());
                    Some(shot.to_string_lossy().into_owned())
                };
                let text = format!("what is in {quote}{raw}{quote}?");
                let (images, problems) = find_images_with(&text, dir.path(), LIMIT, &translate);
                assert!(images.len() == 1 && images[0].0 == shot && problems.is_empty(), "{text}");
                assert_eq!(
                    image_path_with(&format!(" {quote}{raw}{quote} \n"), dir.path(), &translate),
                    Some(shot.clone())
                );
                assert_eq!(*asked.lock().unwrap(), [raw, raw]);
            }
        }
        assert_eq!(image_path_with(r"C:\Pictures\shot.png", dir.path(), &|_| None), None);
        for raw in ["missing.png", "/missing/shot.png", "~/missing.png", "C:shot.png", r"relative\shot.png"] {
            assert_eq!(image_path_with(raw, dir.path(), &no_translation), None, "{raw}");
        }
    }

    #[test]
    fn a_network_or_device_path_is_never_looked_at() {
        let dir = tempfile::tempdir().unwrap();
        for raw in [
            r"\\server\share\x.png",
            "//server/share/x.png",
            r"/\server/share/x.png",
            r"\/server\share\x.png",
            r"\\?\UNC\server\share\x.png",
            r"\\.\pipe\x.png",
            r"\??\UNC\server\share\x.png",
            r"~/\\server\share\x.png",
            r"\\\\server\\share\\x.png",
        ] {
            assert!(elsewhere(raw.trim_start_matches("~/")), "{raw}");
            for quote in ["", "'", "\""] {
                let text = format!("{quote}{raw}{quote}");
                assert_eq!(image_path_with(&text, dir.path(), &no_translation), None, "{text}");
                let (images, problems) = find_images_with(&text, dir.path(), LIMIT, &no_translation);
                assert!(images.is_empty() && problems.is_empty(), "{text}");
            }
        }
        for raw in ["x.png", "/x.png", r"C:\x.png", r"pics\x.png", "~/x.png"] {
            assert!(!elsewhere(raw), "{raw}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn paths_as_windows_writes_them_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let shot = write(dir.path(), "My Pictures/shot.png", PNG);
        let plain = write(dir.path(), "pics/b.png", PNG);
        let text = format!("\"{}\" and {} and pics\\b.png", shot.display(), plain.display());
        let (images, problems) = find_images(&text, dir.path(), LIMIT);
        assert_eq!((images.len(), problems.len()), (2, 0), "{text}");
        assert_eq!(image_path(&shot.to_string_lossy(), dir.path()), Some(shot));
    }

    #[test]
    fn a_command_of_the_persons_runs_and_can_be_stopped() {
        if find_bash().is_none() {
            return eprintln!("skipped: no bash");
        }
        let dir = tempfile::tempdir().unwrap();
        let output = Output::default();
        let ran = run_shell("echo out; echo err >&2; pwd; exit 3", dir.path(), 1000, |_| {}, &output).unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        assert!(ran.0 == 3 && ran.1.starts_with("out\nerr\n") && ran.1.trim_end().ends_with(name), "{ran:?}");
        let output = Output::default();
        let seen = output.clone();
        let (sender, killed) = std::sync::mpsc::channel();
        let stop = |killer: Killer| {
            std::thread::spawn(move || {
                let start = Instant::now();
                while seen.lock().unwrap().is_empty() && start.elapsed() < Duration::from_secs(120) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                sender.send(Instant::now()).unwrap();
                killer.kill();
            });
        };
        let ran = run_shell("echo started; sleep 30 & sleep 30", dir.path(), 1000, stop, &output).unwrap();
        let took = killed.recv().unwrap().elapsed();
        assert!(ran.0 != 0 && ran.1 == "started\n" && took < Duration::from_secs(20), "{ran:?} {took:?}");
    }

    #[test]
    fn a_progress_bar_is_shown_as_it_stands() {
        assert_eq!(shown_so_far(b"a\r\n10%\r50%\r90%\rdone\nlast\r"), "a\ndone\nlast");
        assert_eq!(shown_so_far(&[b'x'; 300_000]).len(), 200_000);
    }
}
