//! Process trees (D14): start a command so that everything it starts can be stopped together.
//!
//! Unix: the command leads a session of its own, and its process group is killed. Windows: the command runs in a Job
//! Object, which is terminated. What a command leaves running in the background after it ends (`nohup CMD &`) is
//! left alone on both.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A running command and the processes it started.
pub struct Tree {
    pub child: Child,
    group: Killer,
}

/// Stops a [`Tree`], from any thread. Once the command has ended it does nothing.
#[derive(Clone)]
pub struct Killer(Arc<Mutex<Option<os::Group>>>);

impl Killer {
    fn lock(&self) -> MutexGuard<'_, Option<os::Group>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Kill the command and everything it started, at once.
    pub fn kill(&self) {
        if let Some(group) = &*self.lock() {
            group.kill();
        }
    }
}

impl Tree {
    /// Start `command` as the leader of a new tree.
    pub fn spawn(mut command: Command) -> io::Result<Tree> {
        let _starting = starting();
        let (child, group) = os::spawn(&mut command)?;
        Ok(Tree { child, group: Killer(Arc::new(Mutex::new(Some(group)))) })
    }

    /// Start a command that only this process has a use for. On Windows it ends with this process, however that ends:
    /// it would hold this program's output and the folder it runs in.
    pub fn spawn_helper(mut command: Command) -> io::Result<Tree> {
        let _starting = starting();
        let (child, group) = os::spawn_helper(&mut command)?;
        Ok(Tree { child, group: Killer(Arc::new(Mutex::new(Some(group)))) })
    }

    pub fn killer(&self) -> Killer {
        self.group.clone()
    }

    /// The command's exit status once it has ended. The lock keeps [`Killer::kill`] from meeting a process ID that
    /// the system has already given to another process.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let mut group = self.group.lock();
        let status = self.child.try_wait()?;
        if status.is_some() {
            if let Some(group) = group.take() {
                group.release();
            }
        }
        Ok(status)
    }

    /// Wait for the command to end, at most until `limit` has passed (`None`: as long as it takes).
    pub fn wait(&mut self, limit: Option<Duration>) -> io::Result<Option<ExitStatus>> {
        let start = Instant::now();
        let mut pause = Duration::from_micros(500);
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            let left = limit.map(|l| l.saturating_sub(start.elapsed()));
            if left == Some(Duration::ZERO) {
                return Ok(None);
            }
            std::thread::sleep(left.map_or(pause, |l| pause.min(l)));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }

    /// Kill the whole tree and collect the command's status.
    pub fn kill(&mut self) -> io::Result<ExitStatus> {
        self.group.kill();
        let status = self.child.wait()?;
        *self.group.lock() = None;
        Ok(status)
    }
}

/// Held while a command starts, and for good once this process ends.
static STARTING: Mutex<()> = Mutex::new(());

fn starting() -> MutexGuard<'static, ()> {
    STARTING.lock().unwrap_or_else(|e| e.into_inner())
}

/// End this process, but not while another thread is halfway through starting a command: on Windows that command would
/// stay suspended for ever.
pub fn exit(code: i32) -> ! {
    let _none_starts = starting();
    std::process::exit(code)
}

/// Start a program that outlives this one: a server for later runs. It has no terminal and none of this program's
/// output, whose reader would otherwise wait for it to end.
pub fn spawn_detached(mut command: Command) -> io::Result<()> {
    use std::process::Stdio;
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = os::spawn_detached(&mut command)?;
    std::thread::spawn(move || child.wait()); // collects the process, should it end first
    Ok(())
}

/// A status as Python's `returncode`: the exit code, or minus the signal that ended the process.
pub fn return_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    status.code().unwrap_or(-1)
}

#[cfg(unix)]
mod os {
    use super::*;
    use rustix::process::{kill_process_group, setsid, Pid, Signal};
    use std::os::unix::process::CommandExt;

    pub struct Group(Pid);

    impl Group {
        pub fn kill(&self) {
            let _ = kill_process_group(self.0, Signal::KILL);
        }

        pub fn release(self) {}
    }

    pub fn spawn(command: &mut Command) -> io::Result<(Child, Group)> {
        // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
        unsafe {
            command.pre_exec(|| {
                setsid()?;
                Ok(())
            });
        }
        let child = command.spawn()?;
        let pid = Pid::from_child(&child);
        Ok((child, Group(pid)))
    }

    pub fn spawn_helper(command: &mut Command) -> io::Result<(Child, Group)> {
        spawn(command)
    }

    pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
        spawn(command).map(|(child, _)| child)
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, ERROR_NO_MORE_FILES, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, DETACHED_PROCESS,
        THREAD_SUSPEND_RESUME,
    };

    pub struct Group(OwnedHandle);

    impl Group {
        pub fn kill(&self) {
            // SAFETY: the job handle is owned by self and open.
            unsafe { TerminateJobObject(self.0.as_raw_handle() as HANDLE, 1) };
        }

        /// Leave alone what still runs in it.
        pub fn release(self) {
            let _ = self.limit(0);
        }

        fn limit(&self, flags: JOB_OBJECT_LIMIT) -> io::Result<()> {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = flags;
            let size = size_of_val(&limits) as u32;
            // SAFETY: the job handle is owned by self and open; the pointer and the size are those of `limits`.
            let set = unsafe {
                SetInformationJobObject(
                    self.0.as_raw_handle() as HANDLE,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size,
                )
            };
            if set == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    /// Takes ownership of a handle a system call returned, or the call's error.
    fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that nothing else owns.
        Ok(unsafe { OwnedHandle::from_raw_handle(handle as _) })
    }

    pub fn spawn(command: &mut Command) -> io::Result<(Child, Group)> {
        // SAFETY: no attributes and no name; the result is checked.
        let job = owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?;
        // Suspended until it is in the job, so that nothing it starts can be outside.
        command.creation_flags(CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        // SAFETY: both handles are open for the length of the call.
        let assigned =
            unsafe { AssignProcessToJobObject(job.as_raw_handle() as HANDLE, child.as_raw_handle() as HANDLE) };
        let started = if assigned == 0 { Err(io::Error::last_os_error()) } else { resume(child.id()) };
        if let Err(e) = started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, Group(job)))
    }

    /// The job ends with its last handle, which this process has. The command is not suspended first: should this
    /// process end right here, one that nobody resumes would stay for ever.
    pub fn spawn_helper(command: &mut Command) -> io::Result<(Child, Group)> {
        // SAFETY: no attributes and no name; the result is checked.
        let group = Group(owned(unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) })?);
        group.limit(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        let mut child = command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW).spawn()?;
        // SAFETY: both handles are open for the length of the call.
        let assigned =
            unsafe { AssignProcessToJobObject(group.0.as_raw_handle() as HANDLE, child.as_raw_handle() as HANDLE) };
        if assigned == 0 {
            let e = io::Error::last_os_error();
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, group))
    }

    pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
        // a new process gets every handle that may be inherited, not only the three it is given
        for name in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: plain system calls; a handle that is missing or closed makes the second fail, which is fine.
            unsafe { SetHandleInformation(GetStdHandle(name), HANDLE_FLAG_INHERIT, 0) };
        }
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP).spawn()
    }

    /// Let a process that was created suspended run: resume its only thread. (std does not hand out its handle.)
    fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: plain system calls on a snapshot handle that is owned here, with a correctly sized entry.
        unsafe {
            let snapshot = owned(CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0))?;
            let handle = snapshot.as_raw_handle() as HANDLE;
            let mut entry: THREADENTRY32 = std::mem::zeroed();
            entry.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut found = false;
            let mut more = Thread32First(handle, &mut entry);
            while more != 0 {
                if entry.th32OwnerProcessID == pid {
                    let thread = owned(OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID))?;
                    if ResumeThread(thread.as_raw_handle() as HANDLE) == u32::MAX {
                        return Err(io::Error::last_os_error());
                    }
                    found = true;
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                more = Thread32Next(handle, &mut entry);
            }
            if found {
                return Ok(());
            }
            let e = io::Error::last_os_error();
            Err(if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                io::Error::other("the new process has no thread to resume")
            } else {
                e
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// A command of the system's own shell; `sh` is only assumed on Unix.
    fn shell(unix: &str, windows: &str) -> Command {
        let mut c = if cfg!(windows) { Command::new("cmd.exe") } else { Command::new("sh") };
        c.args(if cfg!(windows) { ["/c", windows] } else { ["-c", unix] });
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        c
    }

    fn sleeper() -> Command {
        shell("sleep 30", "ping -n 30 127.0.0.1")
    }

    #[test]
    fn exit_codes_come_back() {
        let mut tree = Tree::spawn(shell("exit 3", "exit 3")).unwrap();
        let status = tree.wait(None).unwrap().unwrap();
        assert_eq!(return_code(status), 3);
        tree.killer().kill(); // nothing left to kill
    }

    #[test]
    fn a_wait_ends_at_its_limit_and_the_tree_can_be_killed() {
        let start = Instant::now();
        let mut tree = Tree::spawn(sleeper()).unwrap();
        assert!(tree.wait(Some(Duration::from_millis(60))).unwrap().is_none());
        assert!(start.elapsed() >= Duration::from_millis(60));
        let status = tree.kill().unwrap();
        assert!(!status.success() && start.elapsed() < Duration::from_secs(10));
        if cfg!(unix) {
            assert_eq!(return_code(status), -9);
        }
    }

    #[test]
    fn another_thread_can_kill_it() {
        let mut tree = Tree::spawn(sleeper()).unwrap();
        let killer = tree.killer();
        let stop = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            killer.kill();
        });
        let start = Instant::now();
        assert!(!tree.wait(None).unwrap().unwrap().success());
        assert!(start.elapsed() < Duration::from_secs(10));
        stop.join().unwrap();
    }

    /// The point of the module: a grandchild that holds the output pipe dies with the command.
    #[test]
    fn what_the_command_started_dies_with_it() {
        let mut command = shell("sleep 30 & wait", "cmd /c ping -n 30 127.0.0.1");
        command.stdout(Stdio::piped());
        let mut tree = Tree::spawn(command).unwrap();
        let mut out = tree.child.stdout.take().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        tree.kill().unwrap();
        std::io::copy(&mut out, &mut std::io::sink()).unwrap(); // ends only when nobody holds the pipe
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// Not a test: this program run again, to end while its threads start commands.
    #[test]
    fn ends_while_commands_start() {
        if std::env::var_os("RUSTHAND_TEST_EXIT").is_none() {
            return;
        }
        for _ in 0..4 {
            std::thread::spawn(|| loop {
                let _ = Tree::spawn(shell("exit", "exit")).map(|mut tree| tree.wait(None));
            });
        }
        std::thread::sleep(Duration::from_millis(400));
        exit(0);
    }

    /// Not a test: this program run again, to end without [`exit`] while a helper runs.
    #[cfg(windows)]
    #[test]
    fn ends_while_a_helper_runs() {
        if std::env::var_os("RUSTHAND_TEST_EXIT").is_some() {
            let _helper = Tree::spawn_helper(sleeper()).unwrap();
            std::process::exit(0);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_helper_ends_with_the_program_but_what_it_left_running_stays_when_it_ended_first() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "proc::tests::ends_while_a_helper_runs"]).env("RUSTHAND_TEST_EXIT", "1");
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        let start = Instant::now();
        assert!(command.output().unwrap().status.success()); // read until nobody holds the pipe
        assert!(start.elapsed() < Duration::from_secs(20));

        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first.cmd"), dir.path().join("second.cmd"));
        std::fs::write(&first, "@start /b cmd /c .\\second.cmd\r\n").unwrap();
        std::fs::write(&second, "@ping -n 3 127.0.0.1 >nul\r\n@echo done>mark\r\n").unwrap();
        let mut command = shell("", ".\\first.cmd");
        command.current_dir(dir.path());
        let mut tree = Tree::spawn_helper(command).unwrap();
        assert!(tree.wait(None).unwrap().unwrap().success());
        drop(tree);
        let mark = dir.path().join("mark");
        assert!(!mark.exists());
        while !mark.exists() && start.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(mark.exists());
    }

    /// On Windows a command starts suspended: one that nobody resumes stays for ever, and holds this process's output.
    #[test]
    fn no_command_is_left_half_started_at_the_end() {
        for _ in 0..5 {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "proc::tests::ends_while_commands_start"]).env("RUSTHAND_TEST_EXIT", "1");
            let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
            let mut said = child.stderr.take().unwrap();
            let (sender, closed) = std::sync::mpsc::channel();
            std::thread::spawn(move || sender.send(std::io::copy(&mut said, &mut std::io::sink())));
            child.wait().unwrap();
            assert!(closed.recv_timeout(Duration::from_secs(10)).is_ok(), "a command it started is still there");
        }
    }

    #[cfg(unix)]
    #[test]
    fn background_jobs_outlive_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("mark");
        let line = format!("(sleep 0.3; echo done > '{}') &", mark.display());
        let mut tree = Tree::spawn(shell(&line, "")).unwrap();
        assert!(tree.wait(None).unwrap().unwrap().success());
        assert!(!mark.exists());
        std::thread::sleep(Duration::from_millis(900));
        assert!(mark.exists());
    }
}
