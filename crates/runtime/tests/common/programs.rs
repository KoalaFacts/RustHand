//! Bash and git as the tests start them. On Windows starting a program is what most of a test's time goes into.

use rusthand_runtime::shell::{find_bash, BASH_ENV};
use std::path::{Path, PathBuf};
use std::sync::Once;

/// Let what this process starts from now on need fewer programs, and end with it. Only on Windows: elsewhere a program
/// starts in milliseconds, so there the tests run the login shell for each command and change nothing in this process.
///
/// - Commands run without the profile, which takes Git for Windows seconds, through a small script in bash's place.
///   RustHand asks a shell in the background for what the profile gives: the script refuses, so that it asks no other.
///   The tests about the login shell are in `shell.rs` of the runtime, which this does not reach, and
///   `a_command_starts_in_a_login_shell` in `cli.rs`.
/// - `git commit` does not start `git maintenance`, which finds nothing to do in repositories this small. RustHand
///   takes away variables that begin with GIT_, so git reads it from a file beside the person's own settings.
/// - What a failed test left running ends when this program does.
pub fn start_fewer() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if !cfg!(windows) {
            return;
        }
        #[cfg(windows)]
        end_with_this_process();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("fewer");
        let settings = write(dir.join("git").join("config"), "[maintenance]\n\tauto = false\n[gc]\n\tauto = 0\n");
        std::env::set_var("XDG_CONFIG_HOME", settings.ancestors().nth(2).unwrap());
        // cmd reads the script in the console's code page: a path in other letters would not be found
        let Some(bash) = find_bash().filter(|path| path.to_str().is_some_and(|path| path.is_ascii())) else { return };
        let bash = bash.display().to_string().replace('%', "%%");
        let script = format!("@if defined RUSTHAND_TELL exit /b 1\r\n@\"{bash}\" --noprofile %*\r\n");
        std::env::set_var(BASH_ENV, write(dir.join("bash.cmd"), &script));
    });
}

/// Put this process, and so all that it starts, in a job that ends with its only handle: when this process does.
#[cfg(windows)]
fn end_with_this_process() {
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let size = size_of_val(&limits) as u32;
    // SAFETY: the job is new and stays open; the pointer and the size are those of `limits`.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        assert_ne!(
            SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size),
            0
        );
        assert_ne!(AssignProcessToJobObject(job, GetCurrentProcess()), 0);
    }
}

/// Another test program may be running this file: it is replaced in one step, and only when it is different.
fn write(path: PathBuf, text: &str) -> PathBuf {
    if !std::fs::read_to_string(&path).is_ok_and(|now| now == text) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let new = path.with_extension(std::process::id().to_string());
        std::fs::write(&new, text).unwrap();
        std::fs::rename(&new, &path).unwrap();
    }
    path
}
