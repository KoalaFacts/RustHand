//! Reading from the person at a terminal, or from a pipe.

use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::Mutex;

pub fn attended() -> bool {
    io::stdin().is_terminal()
}

fn line() -> io::Result<String> {
    let mut text = String::new();
    io::stdin().lock().read_line(&mut text)?;
    Ok(text.trim().trim_start_matches('\u{feff}').to_string())
}

fn ask(prompt: &str) {
    print!("{prompt}");
    let _ = io::stdout().flush();
}

/// A key typed without echo, or the first line of a pipe; never an argument, which the shell would record.
pub fn read_secret(prompt: &str) -> io::Result<String> {
    if !attended() {
        return line();
    }
    static HIDDEN: Mutex<Option<echo::Hidden>> = Mutex::new(None);
    let show = || drop(HIDDEN.lock().unwrap_or_else(|e| e.into_inner()).take());
    // Ctrl+C must not leave a terminal that shows nothing of what is typed
    let _ = ctrlc::set_handler(move || {
        show();
        println!();
        rusthand_runtime::proc::exit(130);
    });
    ask(prompt);
    *HIDDEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(echo::off()?);
    let typed = line();
    show();
    println!();
    typed
}

/// A line typed at a terminal, or `offered` when nothing is typed or nobody is there to type it.
pub fn read_line(prompt: &str, offered: &str) -> io::Result<String> {
    if !attended() {
        return Ok(offered.into());
    }
    match offered {
        "" => ask(&format!("{prompt}: ")),
        _ => ask(&format!("{prompt} [{offered}]: ")),
    }
    let typed = line()?;
    Ok(if typed.is_empty() { offered.into() } else { typed })
}

#[cfg(unix)]
mod echo {
    use rustix::termios::{tcgetattr, tcsetattr, LocalModes, OptionalActions, Termios};
    use std::io;

    /// Typing is shown again when this is dropped.
    pub struct Hidden(Termios);

    pub fn off() -> io::Result<Hidden> {
        let before = tcgetattr(io::stdin())?;
        let mut quiet = before.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        tcsetattr(io::stdin(), OptionalActions::Flush, &quiet)?;
        Ok(Hidden(before))
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            let _ = tcsetattr(io::stdin(), OptionalActions::Flush, &self.0);
        }
    }
}

#[cfg(windows)]
mod echo {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{GetConsoleMode, SetConsoleMode, ENABLE_ECHO_INPUT};

    /// Typing is shown again when this is dropped.
    pub struct Hidden(u32);

    pub fn off() -> io::Result<Hidden> {
        let mut mode = 0;
        // SAFETY: the process's own input handle, and a place for the answer.
        if unsafe { GetConsoleMode(io::stdin().as_raw_handle() as _, &mut mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        set(mode & !ENABLE_ECHO_INPUT)?;
        Ok(Hidden(mode))
    }

    fn set(mode: u32) -> io::Result<()> {
        // SAFETY: the process's own input handle.
        match unsafe { SetConsoleMode(io::stdin().as_raw_handle() as _, mode) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            let _ = set(self.0);
        }
    }
}
