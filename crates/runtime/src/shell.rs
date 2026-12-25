//! Finding `bash` and starting a command with it (D13).
//!
//! On Unix the command goes on bash's command line, as upstream does. On Windows bash is Git for Windows', and the
//! command goes through a file: a Windows command line is limited to 32,767 characters, which the files models write
//! with here-documents exceed, and a program parses its own command line, by rules that differ for quotes and
//! backslashes.

use crate::shellenv::{self, Env};
use crate::util::shell_path;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Names the bash to use, before any other.
pub const BASH_ENV: &str = "RUSTHAND_BASH";
pub const NO_BASH: &str = "no bash was found: install Git for Windows (https://git-scm.com/download/win), or set \
RUSTHAND_BASH to a bash.exe";
/// Linux limits one argument to 128 KiB.
const LONGEST_ARGUMENT: usize = 100_000;

/// The bash commands run with, or `None` when there is none.
pub fn find_bash() -> Option<PathBuf> {
    let env = shellenv::current();
    if let Some(named) = lookup(&env, BASH_ENV) {
        return Some(PathBuf::from(named));
    }
    if cfg!(windows) {
        return windows_candidates(&env).into_iter().find(|p| p.is_file());
    }
    on_path(&env, "bash").or_else(|| on_path(&env, "sh"))
}

fn lookup<'a>(env: &'a Env, name: &str) -> Option<&'a OsString> {
    let found = env.iter().find(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case(name) } else { *k == name });
    found.map(|(_, v)| v).filter(|v| !v.is_empty())
}

fn path_dirs(env: &Env) -> Vec<PathBuf> {
    lookup(env, "PATH").map(|path| std::env::split_paths(path).collect()).unwrap_or_default()
}

fn on_path(env: &Env, name: &str) -> Option<PathBuf> {
    let runnable = |p: &PathBuf| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        }
        #[cfg(not(unix))]
        p.is_file()
    };
    path_dirs(env).into_iter().map(|dir| dir.join(name)).find(runnable)
}

/// The program a person means by `name`: as it is when it has a folder in it, else from PATH, whose folders count in
/// their order. On Windows npm installs a launcher `name.cmd`, beside a shell script `name` that is no program there.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let folder = Path::new(name).components().count() > 1;
    let mut names = Vec::new();
    if !cfg!(windows) || folder || Path::new(name).extension().is_some() {
        names.push(name.to_string());
    }
    if cfg!(windows) {
        names.extend(["exe", "cmd", "bat", "com"].map(|ending| format!("{name}.{ending}")));
    }
    if folder {
        return names.into_iter().map(PathBuf::from).find(|p| p.is_file());
    }
    let env = shellenv::current();
    if !cfg!(windows) {
        return on_path(&env, name);
    }
    path_dirs(&env)
        .into_iter()
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)).collect::<Vec<_>>())
        .find(|p| p.is_file())
}

/// Where Git for Windows' bash can be, best first: on PATH, beside the git on PATH, then where its installers put it.
fn windows_candidates(env: &Env) -> Vec<PathBuf> {
    let dirs = path_dirs(env);
    let mut out: Vec<PathBuf> = dirs.iter().filter(|dir| !is_wsl(dir, env)).map(|dir| dir.join("bash.exe")).collect();
    // git's own directory is <root>\cmd (or <root>\bin, or <root>\mingw64\bin)
    for dir in dirs.iter().filter(|dir| dir.join("git.exe").is_file()) {
        out.extend(dir.ancestors().skip(1).take(2).map(|root| root.join("bin").join("bash.exe")));
    }
    let under = |name: &str, rest: &[&str]| {
        lookup(env, name).map(|root| rest.iter().fold(PathBuf::from(root), |path, part| path.join(part)))
    };
    out.extend(
        [
            under("ProgramFiles", &["Git", "bin", "bash.exe"]),
            under("ProgramW6432", &["Git", "bin", "bash.exe"]),
            under("ProgramFiles(x86)", &["Git", "bin", "bash.exe"]),
            under("LOCALAPPDATA", &["Programs", "Git", "bin", "bash.exe"]),
            under("USERPROFILE", &["scoop", "apps", "git", "current", "bin", "bash.exe"]),
        ]
        .into_iter()
        .flatten(),
    );
    out
}

/// Whether a directory on PATH holds the launcher of the Windows Subsystem for Linux: that `bash.exe` runs commands
/// in another system, with other files.
fn is_wsl(dir: &Path, env: &Env) -> bool {
    let text = dir.to_string_lossy().to_lowercase().replace('/', "\\");
    let system = lookup(env, "SystemRoot").map(|r| r.to_string_lossy().to_lowercase()).unwrap_or("c:\\windows".into());
    text.starts_with(&system) || text.contains("\\microsoft\\windowsapps")
}

/// `bash -lc command`, ready to start in `cwd`. `script` is a file it may use, which [`Shell::done`] removes.
pub struct Shell {
    pub command: Command,
    script: Option<PathBuf>,
}

pub fn prepare(bash: &Path, line: &str, cwd: &Path, mut env: Env, script: &Path) -> io::Result<Shell> {
    prepare_for(bash, line, cwd, &mut env, script, cfg!(windows) || line.len() > LONGEST_ARGUMENT)
}

fn prepare_for(
    bash: &Path,
    line: &str,
    cwd: &Path,
    env: &mut Env,
    script: &Path,
    through_file: bool,
) -> io::Result<Shell> {
    let mut command = Command::new(bash);
    if through_file {
        std::fs::write(script, line)?;
        // the variable is gone before the command starts; bash reads the whole file first
        command.args(["-lc", "f=$RUSTHAND_COMMAND; unset RUSTHAND_COMMAND; set --; . \"$f\""]);
        shellenv::set(env, "RUSTHAND_COMMAND", shell_path(script));
    } else {
        command.args(["-lc", line]);
    }
    if cfg!(windows) {
        shellenv::set(env, "CHERE_INVOKING", "1"); // a login shell stays in the directory it was started in
    }
    command.current_dir(cwd).env_clear().envs(env.iter());
    Ok(Shell { command, script: through_file.then(|| script.to_path_buf()) })
}

impl Drop for Shell {
    fn drop(&mut self) {
        if let Some(script) = &self.script {
            let _ = std::fs::remove_file(script);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    #[test]
    fn the_wsl_launcher_is_never_taken_for_git_bash() {
        let vars = env(&[("SystemRoot", "C:\\Windows")]);
        for dir in
            ["C:\\Windows\\System32", "c:/windows/sysnative", "C:\\Users\\x\\AppData\\Local\\Microsoft\\WindowsApps"]
        {
            assert!(is_wsl(Path::new(dir), &vars), "{dir}");
        }
        assert!(!is_wsl(Path::new("C:\\Program Files\\Git\\usr\\bin"), &vars));
    }

    #[test]
    fn git_bash_is_looked_for_beside_git_and_where_it_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = dir.path().join("Git").join("cmd");
        std::fs::create_dir_all(&cmd).unwrap();
        std::fs::write(cmd.join("git.exe"), "").unwrap();
        let mut vars = env(&[("ProgramFiles", "C:\\Program Files")]);
        vars.insert("PATH".into(), std::env::join_paths([&cmd]).unwrap());
        let found = windows_candidates(&vars);
        assert_eq!(found[0], cmd.join("bash.exe"));
        assert_eq!(found[1], dir.path().join("Git").join("bin").join("bash.exe"));
        assert_eq!(found.last().unwrap(), &Path::new("C:\\Program Files").join("Git").join("bin").join("bash.exe"));
    }

    /// The Windows way, run on every system that has a bash.
    #[test]
    fn a_command_through_a_file_does_what_it_does_on_the_command_line() {
        let Some(bash) = find_bash() else { return };
        let dir = tempfile::tempdir().unwrap();
        let line = "echo \"$0-$#-${RUSTHAND_COMMAND:-gone}\"; cat <<'E'\na\\b \"q\" $x 很\nE\npwd | grep -c .\nexit 7";
        let run = |through_file| {
            let script = dir.path().join("command.sh");
            let mut env = shellenv::current();
            let mut shell = prepare_for(&bash, line, dir.path(), &mut env, &script, through_file).unwrap();
            let out = shell.command.output().unwrap();
            drop(shell);
            assert!(!script.exists());
            (String::from_utf8_lossy(&out.stdout).into_owned(), out.status.code())
        };
        let (text, code) = run(true);
        assert!(text.contains("-0-gone\na\\b \"q\" $x 很\n1\n"), "{text}");
        assert_eq!((code, run(false)), (Some(7), (text, Some(7))));
    }
}
