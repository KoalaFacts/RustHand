//! The terminal itself: its size, what is drawn on it, and what it sends. The session owns the whole screen while it
//! runs (the alternate one, so the shell's stays as it was) and leaves the conversation in the scrollback at the end.

use super::keys::Input;
use super::text::{line_width, visible, Line, Rgb, Style};
use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What a session needs of a terminal.
pub trait Screen {
    /// Columns and rows.
    fn size(&self) -> (usize, usize);

    /// Show these rows from the top, and the cursor at a row and column.
    fn draw(&mut self, rows: &[Line], cursor: Option<(usize, usize)>);

    /// Draw every row again next time: something else wrote on the screen.
    fn forget(&mut self);

    /// Say something to the terminal that is not shown.
    fn say(&mut self, sequence: &str);

    /// Whether what the terminal answers comes back as an answer. Where it does not, it must not be asked anything.
    fn answers(&self) -> bool {
        true
    }

    fn mouse(&mut self, on: bool);

    /// Let another program have the terminal while `work` runs.
    fn lend(&mut self, work: &mut dyn FnMut());

    /// To the shell, until it brings the program back.
    fn suspend(&mut self);

    /// Give the terminal back for good, with `rows` in its scrollback: on the alternate screen the conversation would
    /// go with it, and nothing of the session would be left to scroll back to.
    fn leave(&mut self, rows: &[Line]);
}

/// Whether there is a terminal at both ends.
pub fn attended() -> bool {
    io::stdin().is_terminal() && io::stdout().is_terminal()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Colors {
    /// Any colour.
    True,
    /// The 256 of xterm's table.
    Table,
    None,
}

impl Colors {
    fn of_terminal() -> Colors {
        let var = |name: &str| std::env::var(name).unwrap_or_default().to_lowercase();
        let (color, term) = (var("COLORTERM"), var("TERM"));
        if !var("NO_COLOR").is_empty() || term == "dumb" {
            Colors::None
        } else if cfg!(windows) || ["truecolor", "24bit"].contains(&color.as_str()) || term.ends_with("-direct") {
            Colors::True
        } else {
            Colors::Table
        }
    }
}

/// The nearest entry of the 256-colour table: its 6×6×6 cube, or its greys.
fn nearest(Rgb(r, g, b): Rgb) -> u8 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let (r, g, b) = (i32::from(r), i32::from(g), i32::from(b));
    let step = |v: i32| (0..6).min_by_key(|i| (STEPS[*i] - v).abs()).unwrap_or(0);
    let far = |x: i32, y: i32, z: i32| (x - r).pow(2) + (y - g).pow(2) + (z - b).pow(2);
    let (x, y, z) = (step(r), step(g), step(b));
    let grey = (((r + g + b) / 3 - 8 + 5) / 10).clamp(0, 23);
    let level = 8 + 10 * grey;
    if far(level, level, level) < far(STEPS[x], STEPS[y], STEPS[z]) {
        232 + grey as u8
    } else {
        (16 + 36 * x + 6 * y + z) as u8
    }
}

fn sgr(style: Style, colors: Colors) -> String {
    let mut out = String::from("\x1b[0");
    for (on, code) in [(style.bold, ";1"), (style.italic, ";3"), (style.underline, ";4"), (style.reverse, ";7")] {
        out += if on { code } else { "" };
    }
    for (color, layer) in [(style.fg, 38), (style.bg, 48)] {
        let Some(color) = color else { continue };
        let _ = match colors {
            Colors::True => write!(out, ";{layer};2;{};{};{}", color.0, color.1, color.2),
            Colors::Table => write!(out, ";{layer};5;{}", nearest(color)),
            Colors::None => Ok(()),
        };
    }
    out.push('m');
    out
}

/// A row as the terminal takes it.
fn encoded(line: &Line, colors: Colors) -> String {
    let mut out = String::new();
    let mut style = Style::PLAIN;
    for part in line {
        if part.style != style {
            out += &sgr(part.style, colors);
            style = part.style;
        }
        // a line break here would move everything below it
        out += &visible(part.text.replace('\n', "␊"));
    }
    if style != Style::PLAIN {
        out += "\x1b[0m";
    }
    out
}

const ENTER: &str = "\x1b[?1049h\x1b[?2004h\x1b[?7l\x1b[2J";
const LEAVE: &str = "\x1b[?2004l\x1b[?7h\x1b[0m\x1b[?1049l\x1b[?25h";
#[cfg(not(windows))]
const MOUSE: [&str; 2] = ["\x1b[?1006l\x1b[?1002l\x1b[?1000l", "\x1b[?1000h\x1b[?1002h\x1b[?1006h"];

/// Keeps the thread that reads the keyboard away from it.
#[derive(Clone, Default)]
struct Turnstile {
    closed: Arc<AtomicBool>,
    reading: Arc<Mutex<()>>,
}

impl Turnstile {
    fn shut(&self) {
        self.closed.store(true, Ordering::Release);
        // the reader may be waiting for a key: it looks up a few times a second
        drop(self.reading.lock());
    }

    fn open(&self) {
        self.closed.store(false, Ordering::Release);
    }
}

pub struct Tty {
    colors: Colors,
    /// What each row shows.
    drawn: Vec<String>,
    mouse: bool,
    keyboard: Turnstile,
    left: bool,
}

fn put(text: &str) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

impl Tty {
    /// Take the terminal over. What it sends goes to `input`, until that says there is nobody to read it.
    pub fn open(input: impl Fn(Input) -> bool + Send + 'static) -> io::Result<Tty> {
        #[cfg(windows)]
        if !crossterm::ansi_support::supports_ansi() {
            return Err(io::Error::other("this console does not support the interface; use Windows Terminal"));
        }
        crossterm::terminal::enable_raw_mode()?;
        put(ENTER);
        // a message about a fault must not be lost with the screen it is written on
        let (screen, before) = (std::thread::current().id(), std::panic::take_hook());
        std::panic::set_hook(Box::new(move |fault| {
            if std::thread::current().id() == screen {
                put(LEAVE);
                let _ = crossterm::terminal::disable_raw_mode();
            }
            before(fault);
        }));
        let keyboard = Turnstile::default();
        let reader = keyboard.clone();
        std::thread::Builder::new().name("keyboard".into()).spawn(move || {
            listen(&reader, &input);
            input(Input::Closed);
        })?;
        Ok(Tty { colors: Colors::of_terminal(), drawn: Vec::new(), mouse: false, keyboard, left: false })
    }

    fn give(&mut self) {
        self.keyboard.shut();
        self.set_mouse(false);
        put(LEAVE);
        let _ = crossterm::terminal::disable_raw_mode();
    }

    fn take(&mut self) {
        let _ = crossterm::terminal::enable_raw_mode();
        put(ENTER);
        self.set_mouse(self.mouse);
        self.drawn.clear();
        self.keyboard.open();
    }

    #[cfg(not(windows))]
    fn set_mouse(&self, on: bool) {
        put(MOUSE[usize::from(on)]);
    }

    #[cfg(windows)]
    fn set_mouse(&self, on: bool) {
        use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
        let _ = match on {
            true => crossterm::execute!(io::stdout(), EnableMouseCapture),
            false => crossterm::execute!(io::stdout(), DisableMouseCapture),
        };
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        if !self.left {
            self.give();
        }
    }
}

impl Screen for Tty {
    /// On Windows the console gives a terminal's answer to `crossterm` as if it was typed.
    fn answers(&self) -> bool {
        !cfg!(windows)
    }

    fn size(&self) -> (usize, usize) {
        let (columns, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        (usize::from(columns.max(1)), usize::from(rows.max(1)))
    }

    fn draw(&mut self, rows: &[Line], cursor: Option<(usize, usize)>) {
        let (columns, height) = self.size();
        // all at once, where the terminal can (mode 2026): no half-drawn frame
        let mut out = String::from("\x1b[?2026h\x1b[?25l");
        let new: Vec<String> = rows.iter().take(height).map(|row| encoded(row, self.colors)).collect();
        if self.drawn.is_empty() {
            out += "\x1b[0m\x1b[2J";
        }
        for (i, row) in new.iter().enumerate() {
            if self.drawn.get(i) != Some(row) {
                // clearing after a full row would take its last cell
                let clear = if line_width(&rows[i]) < columns { "\x1b[K" } else { "" };
                let _ = write!(out, "\x1b[{};1H{row}{clear}", i + 1);
            }
        }
        for i in new.len()..self.drawn.len().min(height) {
            let _ = write!(out, "\x1b[{};1H\x1b[K", i + 1);
        }
        if let Some((row, column)) = cursor {
            let _ = write!(out, "\x1b[{};{}H\x1b[?25h", row.min(height - 1) + 1, column.min(columns - 1) + 1);
        }
        out += "\x1b[?2026l";
        put(&out);
        self.drawn = new;
    }

    fn forget(&mut self) {
        self.drawn.clear();
    }

    fn say(&mut self, sequence: &str) {
        put(sequence);
    }

    fn mouse(&mut self, on: bool) {
        self.mouse = on;
        self.set_mouse(on);
    }

    fn lend(&mut self, work: &mut dyn FnMut()) {
        self.give();
        work();
        self.take();
    }

    fn leave(&mut self, rows: &[Line]) {
        self.give();
        self.left = true;
        let text: String = rows.iter().map(|row| encoded(row, self.colors) + "\n").collect();
        put(&text);
    }

    fn suspend(&mut self) {
        #[cfg(unix)]
        {
            self.give();
            let _ = rustix::process::kill_current_process_group(rustix::process::Signal::TSTP);
            self.take();
        }
    }
}

/// Read what the terminal sends until nobody wants it.
#[cfg(unix)]
fn listen(turnstile: &Turnstile, input: &impl Fn(Input) -> bool) {
    use super::keys::Parser;
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use std::io::Read;
    use std::os::fd::AsFd;

    let mut parser = Parser::default();
    let stdin = io::stdin();
    let mut bytes = [0; 4096];
    // unbuffered: what is left for another program must stay in the terminal
    let Ok(copy) = stdin.as_fd().try_clone_to_owned() else { return };
    let mut keyboard = std::fs::File::from(copy);
    loop {
        if turnstile.closed.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let _reading = turnstile.reading.lock();
        // an Esc on its own is acted on soon; reports and pastes may take longer
        let wait = Timespec { tv_sec: 0, tv_nsec: if parser.waiting() { 50_000_000 } else { 100_000_000 } };
        let ready = poll(&mut [PollFd::new(&keyboard, PollFlags::IN)], Some(&wait));
        let inputs = match ready {
            Ok(0) => parser.flush(),
            Ok(_) => match keyboard.read(&mut bytes) {
                Ok(0) => return,
                Ok(n) => parser.feed(&bytes[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            },
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return,
        };
        if !inputs.into_iter().all(input) {
            return;
        }
    }
}

#[cfg(windows)]
fn listen(turnstile: &Turnstile, input: &impl Fn(Input) -> bool) {
    use super::keys::{burst, Mouse};
    use crossterm::event::{poll, read, Event, KeyEventKind, MouseButton, MouseEventKind};

    loop {
        if turnstile.closed.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        let _reading = turnstile.reading.lock();
        match poll(Duration::from_millis(100)) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => return,
        }
        let mut inputs = Vec::new();
        let mut keys = Vec::new();
        // everything that is there; of what may be a paste, also what comes right after
        while poll(Duration::from_millis(if keys.len() > 3 { 15 } else { 0 })).unwrap_or(false) {
            let Ok(event) = read() else { return };
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => keys.push(key),
                Event::Paste(text) => inputs.push(Input::Paste(text)),
                Event::Mouse(mouse) => {
                    let (row, column) = (usize::from(mouse.row), usize::from(mouse.column));
                    inputs.extend(
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left) => Some(Mouse::Press(row, column)),
                            MouseEventKind::Drag(MouseButton::Left) => Some(Mouse::Drag(row, column)),
                            MouseEventKind::Up(MouseButton::Left) => Some(Mouse::Release),
                            MouseEventKind::ScrollUp => Some(Mouse::Wheel(1)),
                            MouseEventKind::ScrollDown => Some(Mouse::Wheel(-1)),
                            _ => None,
                        }
                        .map(Input::Mouse),
                    );
                }
                _ => {}
            }
        }
        match burst(&keys) {
            Some(text) => inputs.push(Input::Paste(text)),
            None => inputs.extend(keys.into_iter().map(Input::Key)),
        }
        if !inputs.into_iter().all(input) {
            return;
        }
    }
}

/// Put `text` on the clipboard: with the system's own tool, else by asking the terminal (OSC 52), which also works
/// over ssh. Returns what to say to the terminal, if anything.
pub fn copy(text: &str) -> Option<String> {
    use base64::Engine;
    use rusthand_runtime::shell::find_program;
    use std::process::{Command, Stdio};

    let tools: &[&[&str]] = match () {
        () if cfg!(windows) => &[],
        () if cfg!(target_os = "macos") => &[&["pbcopy"]],
        () => &[&["wl-copy"], &["xclip", "-selection", "clipboard"]],
    };
    let far = std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty());
    let shown = |name: &str| {
        let set = |variable: &str| std::env::var_os(variable).is_some_and(|v| !v.is_empty());
        match name {
            "wl-copy" => set("WAYLAND_DISPLAY"),
            "xclip" => set("DISPLAY"),
            _ => true,
        }
    };
    for tool in tools.iter().filter(|tool| !far && shown(tool[0])) {
        let Some(program) = find_program(tool[0]) else { continue };
        let mut command = Command::new(program);
        command.args(&tool[1..]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        let Ok(mut child) = command.spawn() else { continue };
        let written = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        if written && child.wait().is_ok_and(|status| status.success()) {
            return None;
        }
    }
    Some(format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text)))
}

#[cfg(test)]
mod tests {
    use super::super::text::{span, Span};
    use super::*;

    #[test]
    fn text_cannot_steer_the_terminal() {
        let hostile = "a\x1b]52;c;eA==\x07b\x7f\u{9b}2J\rc\td";
        let row = vec![span(Style::PLAIN.bold(), hostile)];
        assert_eq!(encoded(&row, Colors::None), "\x1b[0;1ma␛]52;c;eA==␇b␡\u{fffd}2J␍c    d\x1b[0m");
        let raw = Span { style: Style::PLAIN, text: "a\x1b[2J\nb".into() };
        assert_eq!(encoded(&vec![raw], Colors::None), "a␛[2J␊b");
        // measured as it is shown
        assert_eq!(line_width(&row), 25);
    }

    #[test]
    fn rows_are_written_in_as_few_codes_as_they_need() {
        let red = Style::fg(Rgb(255, 0, 0)).bold();
        let line = vec![span(Style::PLAIN, "a"), span(red, "b"), span(red, "c")];
        assert_eq!(encoded(&line, Colors::True), "a\x1b[0;1;38;2;255;0;0mbc\x1b[0m");
        assert_eq!(encoded(&line, Colors::Table), "a\x1b[0;1;38;5;196mbc\x1b[0m");
        assert_eq!(encoded(&line, Colors::None), "a\x1b[0;1mbc\x1b[0m");
        assert_eq!(encoded(&vec![span(Style::PLAIN, "plain")], Colors::True), "plain");
    }

    #[test]
    fn colours_have_a_near_one_in_the_table() {
        for (color, entry) in [(0x000000, 16), (0xffffff, 231), (0x9c9ca1, 247), (0xa48bff, 141), (0x26262b, 235)] {
            assert_eq!(nearest(Rgb::hex(color)), entry, "{color:06x}");
        }
    }
}
