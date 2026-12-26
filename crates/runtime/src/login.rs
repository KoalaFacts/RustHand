//! What the login shell gives, kept so that the next command need not start one (D13).
//!
//! `bash -lc` runs the profile each time, which takes seconds with Git for Windows. When the first command has run that
//! way, a login shell in the background tells its whole state: variables, functions, options, aliases, traps, umask.
//! Later commands start with `--noprofile` and take that state from [`give`], at the moment the profile would have run.
//!
//! It is only used when it is exact. A shell given the state must tell the same state as the login shell did, and so
//! must a second login shell: a profile that prints something, sets a random value or starts an agent each time is run
//! each time. The state holds secrets, so it is kept in memory and handed over in the environment only.

use crate::brand;
use crate::proc::Tree;
use crate::shellenv::{self, Env};
use crate::util::{shell_path, uuid4_hex};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// How long a shell may take to tell its state.
const LIMIT: Duration = Duration::from_secs(60);
/// After this the state is read anew, in the background: a profile can depend on more than the files it names.
const FRESH: Duration = Duration::from_secs(600);
const MOST_KEPT: usize = 8;
/// These differ from session to session.
const SESSION: [&str; 2] = [brand::SESSION_ENV, brand::UPSTREAM_SESSION_ENV];
/// Windows limits one variable to 32,767 characters, Linux to 128 KiB.
const PART: usize = 30_000;
/// macOS limits the arguments and the environment together to 1 MiB.
const LONGEST: usize = 400_000;

/// The files of a profile that bash and the system read by themselves; the second list is in the home folder. The
/// profile's trace names the others.
const SYSTEM_FILES: [&str; 6] =
    ["/etc/profile", "/etc/profile.d", "/etc/bash.bashrc", "/etc/bashrc", "/etc/paths", "/etc/paths.d"];
const HOME_FILES: [&str; 4] = [".bash_profile", ".bash_login", ".profile", ".bashrc"];

/// Prints the state of the shell it runs in, each part ended by a NUL. What comes before the first is not from here.
/// It has to do with bash 3.2 (macOS), and with few processes, which are slow to start on Windows.
const TELL: &str = r#"printf '\0%s\0' "$?"
{ set +x; } 2>/dev/null
exec 2>/dev/null
unset RUSTHAND_TELL
set +o; printf '\0'
set +eu
shopt -p; printf '\0'
trap -p; printf '\0'
trap - DEBUG ERR RETURN
umask -p; printf '\0'
alias -p; printf '\0'
declare -F; printf '\0'
declare -f; printf '\0'
complete -p; printf '\0'
enable -a; printf '\0'
ulimit -Sa; ulimit -Ha; pwd -P; printf '\0'
compgen -v | while IFS= read -r RUSTHAND_NAME; do
printf '%s=' "$RUSTHAND_NAME"; declare -p "$RUSTHAND_NAME"; printf '\0'
done
printf '\0'
case $OSTYPE in msys* | cygwin*)
while IFS= read -r RUSTHAND_NAME; do printf '%s\n' "$RUSTHAND_NAME"; done </proc/mounts
esac
printf '\0'
cd "$HOME" && { pwd -W || pwd; }; printf '\0'
printf 'end\0'
"#;
const END: &[u8] = b"\0end\0";

/// Variables bash itself changes from command to command.
const CHANGING: [&str; 23] = [
    "_",
    "BASHPID",
    "BASH_ALIASES",
    "BASH_ARGC",
    "BASH_ARGV",
    "BASH_CMDS",
    "BASH_COMMAND",
    "BASH_LINENO",
    "BASH_MONOSECONDS",
    "BASH_SOURCE",
    "BASH_SUBSHELL",
    "EPOCHREALTIME",
    "EPOCHSECONDS",
    "FUNCNAME",
    "HISTCMD",
    "LINENO",
    "PIPESTATUS",
    "PPID",
    "RANDOM",
    "RUSTHAND_NAME",
    "RUSTHAND_TELL",
    "SECONDS",
    "SRANDOM",
];

/// A shell's state, most of it as commands that bring it about.
#[derive(PartialEq)]
struct State {
    status: String,
    options: String,
    shopts: String,
    traps: String,
    umask: String,
    aliases: String,
    function_flags: String,
    functions: String,
    completions: String,
    builtins: String,
    /// Not carried over, only compared: the limits and the folder.
    limits: String,
    variables: BTreeMap<String, String>,
    /// Where Windows' folders are in bash's paths; empty elsewhere.
    mounts: String,
    home: String,
}

/// What was printed before the state, and the state.
fn parse(raw: Vec<u8>) -> Option<(String, State)> {
    let text = String::from_utf8(raw).ok()?;
    let mut parts = text.split('\0').map(String::from);
    let mut next = || parts.next();
    let printed = next()?;
    let mut state = State {
        status: next()?,
        options: next()?,
        shopts: next()?,
        traps: next()?,
        umask: next()?,
        aliases: next()?,
        function_flags: next()?,
        functions: next()?,
        completions: next()?,
        builtins: next()?,
        limits: next()?,
        variables: BTreeMap::new(),
        mounts: String::new(),
        home: String::new(),
    };
    loop {
        let one = next()?;
        if one.is_empty() {
            break;
        }
        let (name, text) = one.split_once('=')?;
        if !CHANGING.contains(&name) {
            state.variables.insert(name.into(), text.into());
        }
    }
    state.mounts = next()?;
    state.home = next()?.trim_end_matches('\n').into();
    let whole = next()? == "end" && state.variables.contains_key("BASH_VERSION") && !state.home.is_empty();
    whole.then_some((printed, state))
}

/// The attributes in `declare -x NAME="value"`.
fn flags(declared: &str) -> &str {
    declared.split(' ').nth(1).unwrap_or_default()
}

/// The commands that turn a shell in state `from` into one in state `to`.
fn difference(from: &State, to: &State) -> String {
    let new_lines = |from: &str, to: &str| {
        let old: BTreeSet<&str> = from.lines().collect();
        to.lines().filter(|line| !old.contains(line)).map(|line| format!("{line}\n")).collect::<String>()
    };
    let changed = |from: &str, to: &str| if from == to { String::new() } else { to.to_string() };
    let mut out = new_lines(&from.shopts, &to.shopts); // first: how a function is read depends on it
    out += &changed(&from.functions, &to.functions);
    // without attributes such a line would print the function
    let marked = new_lines(&from.function_flags, &to.function_flags);
    out.extend(marked.split_inclusive('\n').filter(|line| !line.starts_with("declare -f ")));
    out += &new_lines(&from.builtins, &to.builtins);
    for name in from.variables.keys().filter(|name| !to.variables.contains_key(*name)) {
        out += &format!("unset -v {name}\n");
    }
    for (name, declared) in &to.variables {
        match from.variables.get(name) {
            Some(old) if old == declared || flags(old).contains('r') => continue,
            Some(old) if flags(old) != flags(declared) => out += &format!("unset -v {name}\n"),
            _ => {}
        }
        out += declared;
    }
    out += &changed(&from.completions, &to.completions);
    out += &changed(&from.umask, &to.umask);
    out += &changed(&from.aliases, &to.aliases);
    out += &changed(&from.traps, &to.traps);
    out += &new_lines(&from.options, &to.options);
    // the command can ask how the profile ended; the subshell costs a process
    out + &match to.status.as_str() {
        "0" => "true\n".to_string(),
        "1" => "false\n".to_string(),
        other => format!("(exit {other})\n"),
    }
}

/// Let a shell started with `--noprofile -lc` and `env` begin in the state that `state` brings about. Bash reads the
/// file $BASH_ENV names where it would have read the profile; `file` holds only the names of variables.
pub fn give(env: &mut Env, state: &str, file: &Path) -> io::Result<()> {
    let (mut parts, mut rest) = (Vec::new(), state);
    while !rest.is_empty() {
        let end = (0..=rest.len().min(PART)).rev().find(|&i| rest.is_char_boundary(i)).unwrap_or(rest.len());
        let (part, after) = rest.split_at(end);
        parts.push((format!("RUSTHAND_LOGIN_{}", parts.len()), part));
        rest = after;
    }
    let names: String = parts.iter().map(|(name, _)| format!(" {name}")).collect();
    let values: String = parts.iter().map(|(name, _)| format!("${{{name}}}")).collect();
    std::fs::write(file, format!("eval \"unset BASH_ENV RUSTHAND_LOGIN{names}\n{values}\"\n"))?;
    for (name, part) in parts {
        shellenv::set(env, name, part);
    }
    shellenv::set(env, "RUSTHAND_LOGIN", shell_path(file));
    shellenv::set(env, "BASH_ENV", "$RUSTHAND_LOGIN"); // bash expands it, so a path itself could be misread
    Ok(())
}

/// Run a shell that tells its state. `None` when it does not, or not in time.
fn ask(bash: &Path, args: &[&str], cwd: &Path, mut env: Env) -> Option<(String, State)> {
    shellenv::set(&mut env, "RUSTHAND_TELL", TELL);
    let (mut from, to) = io::pipe().ok()?;
    let mut command = Command::new(bash);
    command.args(args).arg("eval \"$RUSTHAND_TELL\"").current_dir(cwd).env_clear().envs(env);
    command.stdin(Stdio::null()).stdout(to.try_clone().ok()?).stderr(to);
    let mut tree = Tree::spawn_helper(command).ok()?;
    let (sender, told) = mpsc::channel();
    // it reads to the end mark, not to the end: what the profile left running can hold the pipe
    std::thread::spawn(move || {
        let (mut raw, mut chunk) = (Vec::new(), [0; 65536]);
        while let Ok(n @ 1..) = from.read(&mut chunk) {
            let new = raw.len().saturating_sub(END.len());
            raw.extend_from_slice(&chunk[..n]);
            if raw[new..].windows(END.len()).any(|bytes| bytes == END) {
                break;
            }
        }
        let _ = sender.send(raw);
    });
    let raw = told.recv_timeout(LIMIT).ok();
    let ended = raw.is_some() && matches!(tree.wait(Some(Duration::from_secs(5))), Ok(Some(_)));
    if !ended {
        let _ = tree.kill();
        return None;
    }
    parse(raw?)
}

/// When a file was changed and how long it is; `None` when there is none.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let about = std::fs::metadata(path).ok()?;
    Some((about.modified().ok()?, about.len()))
}

/// A path as bash writes it, for this program. `mounts` has lines like `C:/Program\040Files/Git / ntfs binary 0 0`.
fn host_path(path: &str, mounts: &str) -> PathBuf {
    let inside = |line: &str| {
        let mut fields = line.split(' ').map(|field| field.replace("\\040", " "));
        let (host, place) = (fields.next()?, fields.next()?);
        let place = place.trim_end_matches('/');
        let rest = path.strip_prefix(place).filter(|rest| rest.starts_with('/'))?;
        Some((place.len(), format!("{host}{rest}")))
    };
    mounts.lines().filter_map(inside).max().map_or_else(|| path.into(), |(_, host)| host.into())
}

/// Every file that a traced profile (`bash -x`) names: those it reads, and those it looks for in vain, which may come
/// to be. `None` when it reads one whose folder the trace does not tell.
fn named_files(trace: &str) -> Option<BTreeSet<&str>> {
    static READS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^\+* ?(?:builtin |command )?(?:\.|source) +(?:-- +)?'?((?:[A-Za-z]:)?.)")
            .expect("a valid pattern")
    });
    static PATHS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"'((?:[A-Za-z]:)?/[^'\n]*)'|((?:[A-Za-z]:)?/[^\s'"=:;|&()<>]*)"#).expect("a valid pattern")
    });
    if READS.captures_iter(trace).any(|found| !found[1].ends_with(['/', '\\'])) {
        return None;
    }
    let paths = PATHS.captures_iter(trace).filter_map(|found| found.get(1).or(found.get(2)));
    let system = |path: &&str| ["/dev/", "/proc/", "/sys/"].iter().any(|folder| path.starts_with(folder));
    Some(paths.map(|path| path.as_str()).filter(|path| !system(path)).collect())
}

/// What a login shell gave.
struct Snapshot {
    taken: Instant,
    /// The files it depends on, as they were.
    files: Vec<(PathBuf, Stamp)>,
    /// `None` when only a login shell gives it.
    state: Option<Arc<str>>,
}

impl Snapshot {
    fn take(key: &Key) -> Snapshot {
        let (taken, mut files) = (Instant::now(), Vec::new());
        let state = read_login(key, &mut files).map(Arc::from);
        Snapshot { taken, files, state }
    }

    fn holds(&self) -> bool {
        self.files.iter().all(|(path, was)| stamp(path) == *was)
    }
}

fn read_login(Key { bash, cwd, env }: &Key, files: &mut Vec<(PathBuf, Stamp)>) -> Option<String> {
    const PLAIN: [&str; 2] = ["--noprofile", "-lc"];
    let quiet = |told: Option<(String, State)>| told.filter(|(printed, _)| printed.is_empty()).map(|(_, state)| state);
    let mut bare = env.clone();
    bare.retain(|name, _| name != "BASH_ENV"); // a login shell reads that file after the profile: it is part of it
    let before = quiet(ask(bash, &PLAIN, cwd, bare))?;
    let system = SYSTEM_FILES.iter().map(|path| host_path(path, &before.mounts));
    let own = HOME_FILES.iter().map(|name| Path::new(&before.home).join(name));
    files.extend(system.chain(own).map(|path| (path.clone(), stamp(&path))));
    let started = SystemTime::now();
    let login = quiet(ask(bash, &["-lc"], cwd, env.clone()))?;
    // the other shells are in a session: that the state is the same shows that it is good for every session
    let session = format!("session-{}", uuid4_hex());
    let mut inside = env.clone();
    SESSION.iter().for_each(|name| shellenv::set(&mut inside, name, &session));
    let outside = |mut state: State| {
        let kept = |name: &&str| state.variables.remove(*name) == Some(format!("declare -x {name}=\"{session}\"\n"));
        SESSION.iter().all(kept).then_some(state)
    };
    let (trace, again) = ask(bash, &["-x", "-lc"], cwd, inside.clone())?;
    if outside(again)? != login || trace.contains(&session) || login.home != before.home {
        return None;
    }
    for path in named_files(&trace)?.into_iter().map(|path| host_path(path, &before.mounts)) {
        if path.is_dir() || files.iter().any(|(known, _)| *known == path) {
            continue;
        }
        let now = stamp(&path);
        if now.is_some_and(|(changed, _)| changed >= started) {
            return None; // by the profile itself, or while it was read
        }
        files.push((path, now));
    }
    let state = difference(&before, &login);
    if state.len() > LONGEST {
        return None;
    }
    let file = std::env::temp_dir().join(format!("rusthand-login-{}.sh", uuid4_hex()));
    let given = give(&mut inside, &state, &file).ok().and_then(|()| quiet(ask(bash, &PLAIN, cwd, inside)));
    let _ = std::fs::remove_file(&file);
    (outside(given?)? == login).then_some(state)
}

/// What the state depends on besides files. The session is not part of it: [`read_login`] checks that.
#[derive(Clone, PartialEq)]
pub struct Key {
    bash: PathBuf,
    cwd: PathBuf,
    env: Env,
}

impl Key {
    pub fn new(bash: &Path, cwd: &Path, env: &Env) -> Key {
        let mut env = env.clone();
        env.retain(|name, _| !SESSION.iter().any(|own| name == own));
        Key { bash: bash.into(), cwd: cwd.into(), env }
    }
}

struct Kept {
    key: Key,
    snapshot: Option<Snapshot>,
    /// Whether a new one is being taken.
    taking: bool,
}

static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

fn kept() -> MutexGuard<'static, Vec<Kept>> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner())
}

/// The state for [`give`] that a login shell started like this would have. `None` when it is not known, or not
/// exactly: then the command needs the login shell.
pub fn state(key: &Key) -> Option<Arc<str>> {
    let mut all = kept();
    let one = all.iter_mut().find(|one| one.key == *key)?;
    one.snapshot.take_if(|snapshot| !snapshot.holds());
    one.snapshot.as_ref()?.state.clone()
}

/// Find out the state for the next command, in the background, unless it is known. This is for when a command has
/// ended: login shells beside its own slow it down by seconds.
pub fn learn(key: Key) {
    let mut all = kept();
    let at = all.iter().position(|one| one.key == key).unwrap_or_else(|| {
        if all.len() == MOST_KEPT {
            all.remove(0);
        }
        all.push(Kept { key: key.clone(), snapshot: None, taking: false });
        all.len() - 1
    });
    let one = &mut all[at];
    if one.taking || one.snapshot.as_ref().is_some_and(|snapshot| snapshot.taken.elapsed() < FRESH) {
        return;
    }
    let take = move || {
        // one at a time: many sessions that start together must not slow down their commands
        static TAKING: Mutex<()> = Mutex::new(());
        let _turn = TAKING.lock().unwrap_or_else(|e| e.into_inner());
        if !kept().iter().any(|one| one.key == key) {
            return; // given up for newer ones meanwhile
        }
        let snapshot = Snapshot::take(&key);
        if let Some(one) = kept().iter_mut().find(|one| one.key == key) {
            (one.snapshot, one.taking) = (Some(snapshot), false);
        }
    };
    one.taking = std::thread::Builder::new().spawn(take).is_ok();
}

/// Wait until nothing is being taken for this key.
#[cfg(test)]
pub fn settle(key: &Key) {
    while kept().iter().any(|one| one.key == *key && one.taking) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trace_names_the_files_a_profile_depends_on() {
        let trace = "+ . /etc/profile.d/a.sh\n++ '[' -f '/home/a b/.extra' ']'\n++ PATH=/x/bin:/y/bin\n\
            ++ source C:/tools/env.sh\n+ grep -q x /proc/version\n";
        let named: Vec<&str> = named_files(trace).unwrap().into_iter().collect();
        assert_eq!(named, ["/etc/profile.d/a.sh", "/home/a b/.extra", "/x/bin", "/y/bin", "C:/tools/env.sh"]);
        for relative in ["+ . ./env.sh", "++ source env.sh", "+ . 'my env.sh'"] {
            assert!(named_files(relative).is_none(), "{relative}");
        }
    }

    #[test]
    fn a_path_of_git_bash_is_found_where_it_is_mounted() {
        let mounts =
            "C:/Program\\040Files/Git / ntfs binary 0 0\nC:/Temp /tmp ntfs binary 0 0\nC: /c ntfs binary 0 0\n";
        for (path, host) in [
            ("/etc/profile", "C:/Program Files/Git/etc/profile"),
            ("/tmp/a", "C:/Temp/a"),
            ("/tmpfile", "C:/Program Files/Git/tmpfile"),
            ("/c/Users/x y", "C:/Users/x y"),
            ("D:/x", "D:/x"),
        ] {
            assert_eq!(host_path(path, mounts), Path::new(host));
        }
        assert_eq!(host_path("/etc/profile", ""), Path::new("/etc/profile"));
    }
}
