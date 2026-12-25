//! The program in a real terminal: a pseudo-terminal on Unix, ConPTY on Windows, and a reader of what it draws there.

#[path = "../../runtime/tests/common/mod.rs"]
mod common;

use common::providers::FakeResponses;
use common::say;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use rusthand_app::context::resolve;
use rusthand_app::settings::Home;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Starting Git takes seconds on a busy Windows computer.
const LIMIT: Duration = Duration::from_secs(90);

struct Terminal {
    _dir: TempDir,
    home: Home,
    work: PathBuf,
    screen: Arc<Mutex<vt100::Parser>>,
    /// Everything that was written, codes and all.
    raw: Arc<Mutex<Vec<u8>>>,
    keyboard: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

fn size(columns: u16, rows: u16) -> PtySize {
    PtySize { rows, cols: columns, pixel_width: 0, pixel_height: 0 }
}

/// Start the program in a trusted folder whose sessions go to `url`. `None` where there is no pseudo-terminal: Wine has
/// one that shows nothing, and says so in `RUSTHAND_UNDER_WINE` (PORTING_STATUS.md).
fn start(url: &str, args: &[&str], env: &[(&str, &str)]) -> Option<Terminal> {
    if std::env::var_os("RUSTHAND_UNDER_WINE").is_some() {
        eprintln!("skipped: Wine's pseudo-terminal shows nothing");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = resolve(dir.path());
    let (home, work) = (Home(root.join("home")), root.join("work"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home.0).unwrap();
    home.save_setting("api_base", url.into()).unwrap();
    home.save_setting("session_titles", "off".into()).unwrap();
    home.set_trust(&work, true).unwrap();
    let pair = match native_pty_system().openpty(size(100, 30)) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("skipped: no pseudo-terminal ({e})");
            return None;
        }
    };
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_rusthand"));
    command.args(args);
    command.cwd(&work);
    command.env("RUSTHAND_HOME", &home.0);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    for name in ["NO_COLOR", "COLORFGBG", "SSH_CONNECTION", "VISUAL"] {
        command.env_remove(name);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    let child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let screen = Arc::new(Mutex::new(vt100::Parser::new(30, 100, 1000)));
    let raw: Arc<Mutex<Vec<u8>>> = Arc::default();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let keyboard = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
    let (shown, kept, answers) = (screen.clone(), raw.clone(), keyboard.clone());
    std::thread::spawn(move || {
        let mut bytes = [0; 8192];
        while let Ok(n) = reader.read(&mut bytes) {
            if n == 0 {
                break;
            }
            kept.lock().unwrap().extend_from_slice(&bytes[..n]);
            shown.lock().unwrap().process(&bytes[..n]);
            if bytes[..n].windows(4).any(|w| w == b"\x1b[6n") {
                // ConPTY starts nothing before it knows where the cursor is
                answers.lock().unwrap().write_all(b"\x1b[1;1R").unwrap();
            }
        }
    });
    Some(Terminal { _dir: dir, home, work, screen, raw, keyboard, master: pair.master, child })
}

impl Terminal {
    fn send(&self, keys: &str) {
        let mut keyboard = self.keyboard.lock().unwrap();
        keyboard.write_all(keys.as_bytes()).and_then(|()| keyboard.flush()).unwrap();
    }

    fn text(&self) -> String {
        self.screen.lock().unwrap().screen().contents()
    }

    fn until(&self, what: &str, done: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let text = self.text();
            if done(&text) {
                return text;
            }
            assert!(start.elapsed() < LIMIT, "waiting for {what}:\n{text}\n{:?}", self.written());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The end of what was written, as it was.
    fn written(&self) -> String {
        let raw = self.raw.lock().unwrap();
        String::from_utf8_lossy(&raw[raw.len().saturating_sub(300)..]).into_owned()
    }

    fn sees(&self, text: &str) -> String {
        self.until(&format!("{text:?}"), |shown| shown.contains(text))
    }

    fn wrote(&self, bytes: &str) -> bool {
        String::from_utf8_lossy(&self.raw.lock().unwrap()).contains(bytes)
    }

    fn ends(&mut self) {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "{status:?}\n{}", self.text());
                break;
            }
            assert!(start.elapsed() < LIMIT, "still running:\n{}", self.text());
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(200)); // the rest of what it wrote
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[test]
fn a_conversation_on_the_whole_screen_which_is_given_back() {
    let srv = FakeResponses::new([vec![say("Hello from the **model**.")]]);
    let Some(mut t) = start(&srv.url, &[], &[]) else { return };
    let text = t.sees("? for shortcuts");
    assert!(text.contains("RustHand  v") && text.contains("Ask anything"), "{text}");
    t.send("hi there");
    t.sees("› hi there");
    t.send("\r");
    let text = t.sees("Worked for");
    assert!(text.contains(" ├─ Hello from the model.") && text.contains(" › hi there"), "{text}");
    t.master.resize(size(60, 20)).unwrap();
    t.screen.lock().unwrap().screen_mut().set_size(20, 60);
    // the reader cuts its screen at once: the footer is there again when the program has drawn for the new size
    t.until("the new size", |text| {
        let fits = text.contains(&"─".repeat(60)) && !text.contains(&"─".repeat(61));
        fits && text.contains("Hello from the model.") && text.contains("? for shortcuts")
    });
    // a paste of many lines is one placeholder, whichever way the terminal gives it
    let lines: String = (1..=30).map(|i| format!("line {i}\r")).collect();
    t.send(&if cfg!(windows) { format!("{lines}end") } else { format!("\x1b[200~{lines}end\x1b[201~") });
    t.sees("[Pasted text #1 +31 lines]");
    t.send("\x03");
    t.sees("Cleared");
    t.send("\x04");
    t.ends();
    let text = t.text();
    assert!(text.contains("Hello from the model.") && text.contains("Session saved ·"), "{text}");
    if cfg!(unix) {
        assert!(t.wrote("\x1b[?1049h") && t.wrote("\x1b[?1049l"));
        assert!(
            !t.screen.lock().unwrap().screen().alternate_screen() && !t.screen.lock().unwrap().screen().hide_cursor()
        );
        assert!(!t.screen.lock().unwrap().screen().bracketed_paste());
    }
    assert!(t.home.all_sessions().len() == 1 && t.work.is_dir());
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn colours_follow_the_terminals_background() {
        let srv = FakeResponses::new([vec![say("x")]]);
        let mut t = start(&srv.url, &[], &[]).unwrap();
        t.sees("? for shortcuts");
        assert!(t.wrote("\x1b]11;?\x1b\\") && t.wrote("\x1b[?2031$p"));
        let accent = |t: &Terminal, r, g, b| {
            let start = Instant::now();
            let found = || {
                let parser = t.screen.lock().unwrap();
                let color = vt100::Color::Rgb(r, g, b);
                (0..30).any(|row| {
                    parser.screen().cell(row, 0).is_some_and(|c| c.contents() == "›" && c.fgcolor() == color)
                })
            };
            while !found() {
                assert!(start.elapsed() < Duration::from_secs(10), "{}", t.text());
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        accent(&t, 0xA4, 0x8B, 0xFF);
        t.send("draft\x1b]11;rgb:ffff/ffff/ffff\x1b\\");
        accent(&t, 0x6B, 0x3F, 0xF2);
        t.send("\x1b[?2031;2$y");
        t.until("the subscription", |_| t.wrote("\x1b[?2031h\x1b[?996n"));
        t.send("\x1b[?997;1n more");
        accent(&t, 0xA4, 0x8B, 0xFF);
        t.sees("› draft more"); // reports are no typing
        t.send("\x03\x04");
        t.ends();
        assert!(t.wrote("\x1b[?2031l") && srv.requests().is_empty());
    }

    #[test]
    fn a_message_is_written_in_the_persons_editor() {
        let dir = tempfile::tempdir().unwrap();
        let editor = dir.path().join("my editor");
        let script = "#!/bin/sh\necho EDITING\nread answer\nprintf 'first line\\n%s\\n' \"$answer\" > \"$1\"\n";
        std::fs::write(&editor, script).unwrap();
        std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let srv = FakeResponses::new([vec![say("x")]]);
        let mut t = start(&srv.url, &[], &[("VISUAL", &format!("'{}'", editor.display()))]).unwrap();
        t.sees("? for shortcuts");
        t.send("draft\x07");
        t.sees("EDITING");
        t.send("typed for the editor\n"); // which has the keyboard to itself, and a line ends as it does in a shell
        let text = t.sees("› first line");
        assert!(text.contains("  typed for the editor") && text.contains("? for shortcuts"), "{text}");
        t.send("\x1b[27;2;13~more"); // Shift-Enter as xterm writes it
        t.sees("  more");
        assert!(srv.requests().is_empty());
        t.send("\x03");
        t.sees("Cleared");
        t.send("\x03");
        t.sees("Press Ctrl-C again to quit");
        t.send("\x03");
        t.ends();
    }

    #[test]
    fn without_a_terminal_it_says_what_to_do() {
        let run =
            std::process::Command::new(env!("CARGO_BIN_EXE_rusthand")).stdin(std::process::Stdio::null()).output();
        let run = run.unwrap();
        assert_eq!(run.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&run.stderr).contains("needs a terminal; use `rusthand -p"));
    }
}

#[test]
fn a_session_with_each_agent_program_starts_and_answers() {
    let bin = tempfile::tempdir().unwrap();
    // each stand-in prints what the real program prints last
    for (program, line) in [
        (
            "claude",
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"c-1","result":"Hello from it."}"#,
        ),
        ("codex", r#"{"type":"item.completed","item":{"id":"i","type":"agent_message","text":"Hello from it."}}"#),
        (
            "agy",
            r#"{"event":"result","result":{"conversation_id":"g","status":"SUCCESS","response":"Hello from it."}}"#,
        ),
    ] {
        let end = if program == "codex" { "\n{\"type\":\"turn.completed\",\"usage\":{}}\n" } else { "\n" };
        std::fs::write(bin.path().join(format!("{program}.jsonl")), format!("{line}{end}")).unwrap();
        #[cfg(windows)]
        let (name, script) =
            (format!("{program}.cmd"), format!("@findstr \"^\" >nul\r\n@type \"%~dp0{program}.jsonl\"\r\n"));
        #[cfg(not(windows))]
        let (name, script) =
            (program, format!("#!/bin/sh\ncat >/dev/null\ncat \"$(dirname \"$0\")/{program}.jsonl\"\n"));
        let path = bin.path().join(name);
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let known = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(bin.path().to_path_buf()).chain(std::env::split_paths(&known));
    let path = std::env::join_paths(dirs).unwrap().into_string().unwrap();
    for (provider, label) in [("claude-code", "Claude Code"), ("codex", "Codex"), ("antigravity", "Antigravity")] {
        let Some(mut t) = start("http://127.0.0.1:1", &["--provider", provider], &[("PATH", &path)]) else { return };
        let text = t.sees("? for shortcuts");
        assert!(text.contains(&format!("{label}'s own sign-in")), "{text}");
        t.send("hi there");
        t.sees("› hi there");
        t.send("\r");
        let text = t.sees("Worked for");
        assert!(text.contains(" ├─ Hello from it."), "{provider}: {text}");
        t.send("\x04");
        t.ends();
    }
}
