//! The live bottom of the screen: the line of what the model is doing, the input between two rules, then the menu of
//! commands and files, the list of shortcuts, or a footer with the model, the context bar and the cost.
//!
//! Nothing here touches the terminal: `key` and `paste` say what the session has to do, `draw` gives the rows.

use super::attachments::Attachments;
use super::buffer::Buffer;
use super::meter::{self, Kind, Slam};
use super::palette::Palette;
use super::slash;
use super::text::{fit, line_width, pad, plain, span, width, Line, Style};
use super::vi::{Mode, Vi};
use crate::inputs::{FileIndex, History};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where a terminal takes Ctrl-V for itself (Windows Terminal does), Alt-V pastes an image; both work everywhere.
const PASTE_IMAGE: &str = if cfg!(windows) { "alt+v" } else { "ctrl+v" };
pub const SHORTCUTS: [(&str, &str); 18] = [
    ("/", "commands"),
    ("@", "mention a file"),
    ("!", "shell command"),
    ("enter", "send"),
    ("alt+enter", "new line"),
    ("↑ ↓", "history"),
    ("ctrl+r", "search history"),
    ("ctrl+g", "edit in $EDITOR"),
    ("alt+p", "switch model"),
    ("esc", "stop the model"),
    ("esc esc", "rewind, or clear"),
    ("ctrl+o", "command output"),
    (PASTE_IMAGE, "paste an image"),
    ("pgup pgdn", "scroll"),
    ("ctrl+f", "search"),
    ("alt+↑ ↓", "your messages"),
    ("ctrl+l", "redraw"),
    ("ctrl+d", "quit"),
];
const MENU_ROWS: usize = 8;
const INPUT_ROWS: usize = 12;
/// A context bar shorter than this is a percentage instead.
const BAR_MIN: usize = 8;

/// What a key asks of the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    Nothing,
    Send(String),
    /// Esc Esc on an empty input.
    Rewind,
    /// Ctrl-R: search what was sent.
    SearchSent,
    /// Alt-P: the model picker.
    PickModel,
    Interrupt,
    /// ↑ on an empty input: the last queued message comes back into it.
    TakeBack,
    PasteImage,
    /// Ctrl-G: the message in the person's editor.
    Edit,
    /// Ctrl-O: the commands with their whole output.
    Expand,
    Redraw,
    Suspend,
    /// By pages of the log: up below zero.
    Scroll(isize),
    ToNewest,
    /// To the message of the person's before (below zero) or after the one at the top.
    ToMessage(isize),
    /// Ctrl-F: mark `query` in the log and move `step` matches; the answer goes into `found`.
    Find {
        query: String,
        step: isize,
    },
    EndFind,
    Quit,
}

/// What the area shows that the session knows.
pub struct Scene<'a> {
    pub palette: &'a Palette,
    /// What the model is doing, while it works.
    pub activity: &'a [Line],
    /// The model and its effort.
    pub model: &'a str,
    /// The share of the context window in use.
    pub level: Option<f64>,
    pub cost: &'a str,
}

/// The rows of the area, and where the cursor is in them.
pub struct View {
    pub rows: Vec<Line>,
    pub cursor: (usize, usize),
}

struct Choice {
    insert: String,
    label: String,
    about: String,
}

/// Ctrl-F.
struct Find {
    query: Buffer,
    /// Enter was pressed: n and N move from here on, as in less.
    moving: bool,
}

pub struct Area {
    pub buffer: Buffer,
    pub attached: Attachments,
    /// The model is working.
    pub busy: bool,
    /// Messages wait for the model's next step.
    pub queued: bool,
    /// ... or for the next turn: this one cannot be told anything more.
    pub later: bool,
    /// The log is scrolled back.
    pub scrolled: bool,
    /// Which match of a search is shown, and how many there are.
    pub found: (usize, usize),
    pub slam: Option<Slam>,
    pub bar: Kind,
    commands: Vec<(String, String)>,
    files: FileIndex,
    cwd: PathBuf,
    vi: Option<Vi>,
    menu: Vec<Choice>,
    menu_at: usize,
    menu_closed: bool,
    /// The page of the shortcuts that is shown.
    help: Option<usize>,
    find: Option<Find>,
    flash: Option<(String, Instant)>,
    /// Ctrl-X was pressed: the next key completes the command.
    chord: bool,
    last_escape: Option<Instant>,
    last_ctrl_c: Option<Instant>,
    last_ctrl_d: Option<Instant>,
    /// The first row of a long input that is shown.
    top: usize,
    /// Where the footer's bar is: (column, cells).
    bar_origin: (usize, usize),
}

fn recent(at: Option<Instant>, within: f64) -> bool {
    at.is_some_and(|at| at.elapsed().as_secs_f64() < within)
}

/// The letter a key types, if it types one. AltGr is Ctrl and Alt on Windows, and types what a key has on its third
/// level; with an ASCII letter or digit those two are a shortcut.
pub fn typed(key: &KeyEvent) -> Option<char> {
    let KeyCode::Char(c) = key.code else { return None };
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    match key.modifiers & both {
        KeyModifiers::NONE => Some(c),
        held if held == both && !c.is_ascii_alphanumeric() => Some(c),
        _ => None,
    }
}

/// A letter with Ctrl alone, or with Alt alone.
fn held(key: &KeyEvent, modifier: KeyModifiers) -> Option<char> {
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    match key.code {
        KeyCode::Char(c) if key.modifiers & both == modifier => Some(c.to_ascii_lowercase()),
        _ => None,
    }
}

/// The keys of a line editor that people know from their shell. False when the key is not one of them.
pub fn edit(b: &mut Buffer, key: &KeyEvent) -> bool {
    let at = b.cursor();
    let by_word = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if let Some(c) = typed(key) {
        b.insert(c.encode_utf8(&mut [0; 4]));
        return true;
    }
    if let Some(c) = held(key, KeyModifiers::CONTROL) {
        match c {
            'a' => b.move_to(b.line_start(at)),
            'e' => b.move_to(b.line_end(at)),
            'b' => b.move_to(b.left(at)),
            'h' => b.backspace(),
            'p' => b.up(1),
            'n' => b.down(1),
            // the end of the line, or the line break when there is nothing else
            'k' => b.kill(at..if b.line_end(at) > at { b.line_end(at) } else { b.right(at) }),
            'u' => b.kill(if b.line_start(at) < at { b.line_start(at) } else { b.left(at) }..at),
            'w' => b.kill(b.selected().unwrap_or_else(|| b.word_left(at, true)..at)),
            'y' => b.yank(),
            '_' | '7' | '/' => b.undo(),
            ' ' | '@' | '2' => b.mark = Some(at),
            't' => {
                let end = if at < b.line_end(at) { b.right(at) } else { at };
                let middle = b.left(end);
                let start = b.left(middle);
                if start >= b.line_start(at) && start < middle && !b.holds_placeholder(b.whole(start..end)) {
                    let turned = format!("{}{}", &b.text()[middle..end], &b.text()[start..middle]);
                    b.replace(start..end, &turned);
                }
            }
            _ => return false,
        }
        return true;
    }
    if let Some(c) = held(key, KeyModifiers::ALT) {
        let word = at..b.word_right(at, false);
        match c {
            'b' => b.move_to(b.word_left(at, false)),
            'f' => b.move_to(word.end),
            'd' => b.kill(word),
            'y' => b.yank_earlier(),
            '<' => b.first_or_last(false),
            '>' => b.first_or_last(true),
            'w' => {
                if let Some(range) = b.selected() {
                    b.keep(super::buffer::Cut { text: b.text()[range].into(), lines: false });
                    b.mark = None;
                }
            }
            'u' | 'l' | 'c' if b.holds_placeholder(b.whole(word.clone())) => b.move_to(word.end),
            'u' => drop(b.replace(word.clone(), &b.text()[word].to_uppercase())),
            'l' => drop(b.replace(word.clone(), &b.text()[word].to_lowercase())),
            'c' => {
                let mut start = true;
                let change = |c: char| -> String {
                    let first = start;
                    start = start && !c.is_alphanumeric();
                    if first {
                        c.to_uppercase().collect()
                    } else {
                        c.to_lowercase().collect()
                    }
                };
                let text: String = b.text()[word.clone()].chars().map(change).collect();
                b.replace(word, &text);
            }
            _ => return false,
        }
        return true;
    }
    match key.code {
        KeyCode::Left if by_word => b.move_to(b.word_left(at, false)),
        KeyCode::Right if by_word => b.move_to(b.word_right(at, false)),
        KeyCode::Left => b.move_to(b.left(at)),
        KeyCode::Right => b.move_to(b.right(at)),
        KeyCode::Home if by_word => b.move_to(0),
        KeyCode::End if by_word => b.move_to(b.text().len()),
        KeyCode::Home => b.move_to(b.line_start(at)),
        KeyCode::End => b.move_to(b.line_end(at)),
        KeyCode::Backspace if by_word => b.kill(b.word_left(at, false)..at),
        KeyCode::Delete if by_word => b.kill(at..b.word_right(at, false)),
        KeyCode::Backspace => b.backspace(),
        KeyCode::Delete => b.delete(),
        KeyCode::Up => b.up(1),
        KeyCode::Down => b.down(1),
        KeyCode::Tab => b.insert("    "),
        _ => return false,
    }
    true
}

impl Area {
    pub fn new(cwd: &Path, history: Option<History>, vim: bool) -> Area {
        let mut area = Area {
            buffer: Buffer::new(history),
            attached: Attachments::default(),
            busy: false,
            queued: false,
            later: false,
            scrolled: false,
            found: (0, 0),
            slam: None,
            bar: Kind::default(),
            commands: Vec::new(),
            files: FileIndex::new(cwd),
            cwd: cwd.into(),
            vi: None,
            menu: Vec::new(),
            menu_at: 0,
            menu_closed: false,
            help: None,
            find: None,
            flash: None,
            chord: false,
            last_escape: None,
            last_ctrl_c: None,
            last_ctrl_d: None,
            top: 0,
            bar_origin: (0, 12),
        };
        area.set_commands(slash::all().map(|(name, about)| (name.into(), about.into())).collect());
        area.set_vim(vim);
        area
    }

    /// What the `/` menu offers, in this order.
    pub fn set_commands(&mut self, commands: Vec<(String, String)>) {
        self.commands = commands;
    }

    /// Work in another folder: its files are offered, and its messages come first in the history.
    pub fn set_folder(&mut self, cwd: &Path, files: FileIndex) {
        self.cwd = cwd.into();
        self.files = files;
        self.buffer.set_folder(cwd);
    }

    pub fn vim(&self) -> bool {
        self.vi.is_some()
    }

    pub fn set_vim(&mut self, on: bool) {
        self.vi = on.then(Vi::default);
    }

    fn vi_commands(&self) -> bool {
        self.vi.as_ref().is_some_and(|vi| vi.mode != Mode::Insert)
    }

    /// Start a new message with `text` in the input.
    pub fn start(&mut self, text: &str) {
        self.buffer.reset(text);
        self.find = None;
        self.changed();
    }

    /// Put `text` in the input, before whatever is being typed there.
    pub fn give_back(&mut self, text: &str) {
        let typed = self.buffer.text();
        let joined = if typed.trim().is_empty() { text.into() } else { format!("{text}\n\n{typed}") };
        self.buffer.restore(&joined, text.len());
        self.changed();
    }

    /// Put `text` in the input in place of what is there.
    pub fn restore(&mut self, text: &str) {
        self.buffer.restore(text, text.len());
        self.changed();
    }

    /// Say something in the footer for a moment.
    pub fn flash(&mut self, text: &str, seconds: f64) {
        self.flash = Some((text.into(), Instant::now() + Duration::from_secs_f64(seconds)));
    }

    fn flashing(&self) -> Option<&str> {
        self.flash.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(text, _)| text.as_str())
    }

    fn shell_mode(&self) -> bool {
        self.buffer.text().starts_with('!')
    }

    fn changed(&mut self) {
        self.menu_closed = false;
        self.help = None;
        self.menu = self.suggest();
        self.menu_at = 0;
    }

    fn suggest(&mut self) -> Vec<Choice> {
        let before = self.buffer.before();
        if before.starts_with('/') && !before.contains([' ', '\n']) {
            let starts = self.commands.iter().filter(|(name, _)| name.starts_with(before));
            let inside = |name: &str| before.len() > 1 && !name.starts_with(before) && name[1..].contains(&before[1..]);
            let choices = starts.chain(self.commands.iter().filter(|(name, _)| inside(name)));
            let choice = |(name, about): &(String, String)| Choice {
                insert: name.clone(),
                label: name.clone(),
                about: about.clone(),
            };
            return choices.map(choice).collect();
        }
        let word = before.rsplit(char::is_whitespace).next().unwrap_or_default();
        let Some(query) = word.strip_prefix('@') else { return Vec::new() };
        let choice = |path: String| {
            // a folder goes in without the space after it, and the menu stays open on what is inside it
            let folder = path.ends_with('/');
            let insert = format!("@{path}{}", if folder { "" } else { " " });
            Choice { insert, label: path, about: if folder { "folder".into() } else { String::new() } }
        };
        self.files.matches(query, 30).into_iter().map(choice).collect()
    }

    fn menu_visible(&self) -> bool {
        !self.menu.is_empty() && !self.menu_closed
    }

    fn accept(&mut self) -> String {
        let insert = self.menu[self.menu_at].insert.clone();
        let before = self.buffer.before();
        let token = match insert.starts_with('/') {
            true => before.len(),
            false => before.rsplit(char::is_whitespace).next().unwrap_or_default().len(),
        };
        let at = self.buffer.cursor();
        self.buffer.replace(at - token..at, &insert);
        self.changed();
        self.menu_closed = !insert.ends_with('/');
        insert
    }

    fn submit(&mut self) -> Act {
        let text = self.buffer.text().to_string();
        // what a placeholder stands for: recalled later, "[Pasted text #1 +60 lines]" would point at nothing
        let kept = self.attached.for_history(&text);
        self.buffer.remember(&kept);
        Act::Send(text)
    }

    /// Esc Esc or Ctrl-C on what is typed: cleared, not lost.
    fn clear(&mut self) {
        let kept = self.attached.for_history(self.buffer.text());
        self.buffer.remember(&kept);
        self.start("");
        self.flash("Cleared · ↑ brings it back", 2.0);
    }

    // ---- keys ----------------------------------------------------------------------------------------------------- //
    pub fn paste(&mut self, data: &str, most_image_bytes: usize) -> Act {
        let data = data.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(find) = &mut self.find {
            find.query.insert(&data.replace('\n', " "));
            return self.find_again();
        }
        let (text, problem) = self.attached.paste(&data, &self.cwd, most_image_bytes);
        if let Some(problem) = problem {
            self.flash(&problem, 4.0);
        }
        self.buffer.insert(&text);
        self.changed();
        Act::Nothing
    }

    /// The image Ctrl-V found on the clipboard, if there was one.
    pub fn paste_image(&mut self, image: Option<Vec<u8>>, most_bytes: usize) {
        let added = match image {
            Some(image) => self.attached.add_image(image, "clipboard", None, most_bytes),
            None => Err("No image on the clipboard".into()),
        };
        match added {
            Ok(token) => {
                self.buffer.insert(&token);
                self.changed();
            }
            Err(problem) => self.flash(&problem, 4.0),
        }
    }

    pub fn key(&mut self, key: &KeyEvent) -> Act {
        let ctrl = held(key, KeyModifiers::CONTROL);
        let alt = held(key, KeyModifiers::ALT);
        let modified = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        // the same whatever has the keys
        match (key.code, ctrl) {
            (_, Some('z')) => return Act::Suspend,
            (_, Some('o')) => return Act::Expand,
            (_, Some('l')) => return Act::Redraw,
            (_, Some('c')) => return self.ctrl_c(),
            (KeyCode::PageUp | KeyCode::PageDown, _) => {
                let step = if key.code == KeyCode::PageUp { -1 } else { 1 };
                match &mut self.help {
                    Some(page) => *page = page.saturating_add_signed(step),
                    None => return Act::Scroll(step),
                }
                return Act::Nothing;
            }
            (KeyCode::End, _) if self.scrolled => return Act::ToNewest,
            (KeyCode::Up, _) if modified => return Act::ToMessage(-1),
            (KeyCode::Down, _) if modified => return Act::ToMessage(1),
            _ => {}
        }
        if self.find.is_some() {
            return self.find_key(key, ctrl);
        }
        if std::mem::take(&mut self.chord) {
            match ctrl {
                Some('e') => return Act::Edit,
                Some('u') => self.buffer.undo(),
                _ => {}
            }
            self.changed();
            return Act::Nothing;
        }
        match (ctrl, alt) {
            (Some('f'), _) => {
                self.find = Some(Find { query: Buffer::new(None), moving: false });
                self.found = (0, 0);
                return Act::Nothing;
            }
            (Some('d'), _) => return self.ctrl_d(),
            (Some('v'), _) | (_, Some('v')) => return Act::PasteImage,
            (Some('g'), _) if !self.menu_visible() => return Act::Edit,
            (Some('x'), _) if !self.menu_visible() => {
                self.chord = true;
                return Act::Nothing;
            }
            (Some('r'), _) if !self.menu_visible() => return Act::SearchSent,
            (_, Some('p')) if self.busy => {
                self.flash("Alt-P switches the model once it is done (esc stops it)", 2.0);
                return Act::Nothing;
            }
            (_, Some('p')) => return Act::PickModel,
            (Some('j'), _) => {
                self.buffer.insert("\n");
                self.changed();
                return Act::Nothing;
            }
            _ => {}
        }
        let up = key.code == KeyCode::Up || ctrl == Some('p');
        let down = key.code == KeyCode::Down || ctrl == Some('n');
        match key.code {
            KeyCode::Enter => return self.enter(key),
            KeyCode::Esc => return self.escape(),
            KeyCode::Tab if self.menu_visible() => {
                self.accept();
                return Act::Nothing;
            }
            _ if self.menu_visible() && (up || down) => {
                let step = if up { self.menu.len() - 1 } else { 1 };
                self.menu_at = (self.menu_at + step) % self.menu.len();
                return Act::Nothing;
            }
            _ if key.code == KeyCode::Up && self.buffer.is_empty() && self.busy && self.queued => return Act::TakeBack,
            KeyCode::Up | KeyCode::Down if self.help.is_some() => {
                let step = if up { -1 } else { 1 };
                self.help = self.help.map(|page| page.saturating_add_signed(step));
                return Act::Nothing;
            }
            KeyCode::Char('?') if typed(key).is_some() && self.buffer.is_empty() && !self.vi_commands() => {
                self.help = if self.help.is_some() { None } else { Some(0) };
                return Act::Nothing;
            }
            _ => {}
        }
        let text = self.buffer.text().to_string();
        let at = self.buffer.cursor();
        match &mut self.vi {
            Some(vi) if vi.mode != Mode::Insert => {
                match (typed(key), key.code) {
                    (Some(c), _) => vi.key(c, &mut self.buffer),
                    (_, KeyCode::Backspace) => vi.key('h', &mut self.buffer),
                    (_, KeyCode::Delete) => vi.key('x', &mut self.buffer),
                    (_, KeyCode::Tab) => {}
                    _ => _ = edit(&mut self.buffer, key),
                }
                vi.rest(&mut self.buffer);
            }
            _ => _ = edit(&mut self.buffer, key),
        }
        if self.buffer.text() != text {
            self.changed();
        } else if self.buffer.cursor() != at && self.menu_visible() {
            self.menu = self.suggest(); // what is before the cursor is another word now
            self.menu_at = 0;
        }
        Act::Nothing
    }

    fn enter(&mut self, key: &KeyEvent) -> Act {
        // Shift-, Ctrl- and Alt-Enter, where the terminal tells them apart
        if !key.modifiers.is_empty() {
            self.buffer.insert("\n");
            self.changed();
            return Act::Nothing;
        }
        if self.menu_visible() {
            let insert = self.accept();
            if slash::NEEDS_ARGUMENT.contains(&insert.as_str()) {
                self.buffer.insert(" ");
                self.changed();
            } else if insert.starts_with('/') {
                return self.submit();
            }
            return Act::Nothing;
        }
        if self.buffer.before().ends_with('\\') {
            // a backslash before the cursor: a new line
            let at = self.buffer.cursor();
            self.buffer.replace(at - 1..at, "\n");
            self.changed();
            return Act::Nothing;
        }
        self.submit()
    }

    fn escape(&mut self) -> Act {
        if self.vi.as_ref().is_some_and(|vi| vi.mode == Mode::Insert) {
            // as in vi: to normal mode first; there it does what Esc does here
            self.menu_closed = true;
            self.vi.as_mut().map(|vi| vi.escape(&mut self.buffer));
        } else if self.menu_visible() {
            self.menu_closed = true;
        } else if self.help.take().is_some() || self.vi.as_mut().is_some_and(|vi| vi.escape(&mut self.buffer)) {
        } else if self.busy {
            return Act::Interrupt;
        } else if recent(self.last_escape.take(), 1.0) {
            if self.buffer.is_empty() {
                return Act::Rewind;
            }
            self.clear();
        } else {
            self.last_escape = Some(Instant::now());
            let clear = !self.buffer.is_empty();
            self.flash(if clear { "Esc again to clear the input" } else { "Esc again to rewind" }, 1.0);
        }
        Act::Nothing
    }

    fn ctrl_c(&mut self) -> Act {
        if self.find.take().is_some() {
            return Act::EndFind;
        }
        if self.busy {
            return Act::Interrupt;
        }
        if !self.buffer.is_empty() {
            self.clear();
        } else if recent(self.last_ctrl_c, 1.5) {
            return Act::Quit;
        } else {
            self.last_ctrl_c = Some(Instant::now());
            self.flash("Press Ctrl-C again to quit", 1.5);
        }
        Act::Nothing
    }

    fn ctrl_d(&mut self) -> Act {
        if !self.buffer.is_empty() {
            self.buffer.delete();
            self.changed();
        } else if self.busy && !recent(self.last_ctrl_d, 3.0) {
            // said here, not in the conversation: it is about this key, not about the work
            self.last_ctrl_d = Some(Instant::now());
            self.flash("The model is working: Esc stops the turn; Ctrl-D again stops it and quits", 3.0);
        } else {
            return Act::Quit;
        }
        Act::Nothing
    }

    // ---- Ctrl-F ----------------------------------------------------------------------------------------------------- //
    fn find_again(&mut self) -> Act {
        let Some(find) = &mut self.find else { return Act::Nothing };
        find.moving = false;
        Act::Find { query: find.query.text().into(), step: 0 }
    }

    fn find_key(&mut self, key: &KeyEvent, ctrl: Option<char>) -> Act {
        let Some(find) = &mut self.find else { return Act::Nothing };
        let letter = typed(key).filter(|_| find.moving);
        let older = matches!(key.code, KeyCode::Enter | KeyCode::Up) || matches!(ctrl, Some('f' | 'p'));
        let newer = key.code == KeyCode::Down || ctrl == Some('n');
        if key.code == KeyCode::Esc {
            self.find = None;
            return Act::EndFind;
        }
        if older || newer || matches!(letter, Some('n' | 'N')) {
            find.moving = true;
            let step = if newer || letter == Some('N') { 1 } else { -1 };
            return match find.query.is_empty() {
                true => Act::Nothing,
                false => Act::Find { query: find.query.text().into(), step },
            };
        }
        let before = find.query.text().to_string();
        edit(&mut find.query, key);
        if find.query.text() == before {
            return Act::Nothing;
        }
        self.find_again()
    }

    // ---- drawing ------------------------------------------------------------------------------------------------------ //
    pub fn draw(&mut self, columns: usize, height: usize, scene: &Scene) -> View {
        let p = scene.palette;
        let rule = |shell: bool| vec![span(if shell { p.shell() } else { p.rule() }, "─".repeat(columns))];
        let shell = self.shell_mode();
        let mut rows: Vec<Line> = vec![if self.busy { vec![span(p.rule(), " ┆")] } else { Vec::new() }];
        let footer = self.footer(columns, scene); // first: the stage needs to know where its bar is
        if let Some(slam) = &self.slam {
            let stage = meter::stage(slam, columns, p, self.bar_origin, slam.clock(), self.bar);
            rows.extend(stage.iter().map(|row| merged(row)));
        } else if self.busy {
            rows.extend(scene.activity.iter().cloned());
            rows.push(Vec::new());
        }
        rows.push(rule(shell));
        let above = rows.len();
        let (input, at) = match &self.find {
            Some(find) => {
                let mut line = vec![span(p.accent().bold(), "⌕ "), span(p.dim(), "search: ")];
                let room = columns.saturating_sub(11).max(1);
                let before = fit_end(find.query.before(), room);
                let at = 10 + width(&before);
                line.push(span(Style::PLAIN, fit(&format!("{before}{}", find.query.after()), room + 1)));
                (vec![line], (0, at))
            }
            None => self.input(columns, p),
        };
        rows.extend(input);
        rows.push(rule(shell));
        if self.menu_visible() {
            rows.extend(self.menu_rows(columns, p));
        } else if self.help.is_some() {
            rows.extend(self.help_rows(columns, height, p));
        } else {
            rows.push(footer);
        }
        View { rows, cursor: (above + at.0, at.1) }
    }

    /// The input as it is wrapped, at most `INPUT_ROWS` of it, and where the cursor is.
    fn input(&mut self, columns: usize, p: &Palette) -> (Vec<Line>, (usize, usize)) {
        let text = self.buffer.text();
        // in shell mode the typed ! is the mark, set off from the command by a space
        let bangs = if !self.shell_mode() { 0 } else { 1 + usize::from(text.starts_with("!!")) };
        let mut rows: Vec<Line> = vec![if bangs > 0 { Vec::new() } else { vec![span(p.accent().bold(), "› ")] }];
        let mut col = if bangs > 0 { 0 } else { 2 };
        let selected: Range<usize> = match &self.vi {
            Some(vi) => vi.selection(&self.buffer),
            None => self.buffer.selected(),
        }
        .unwrap_or(0..0);
        let mut cursor = (0, col);
        let next = |rows: &mut Vec<Line>| {
            rows.push(vec![span(Style::PLAIN, "  ")]);
            2
        };
        for (i, c) in text.char_indices() {
            let shown = match c {
                '\t' => "    ".to_string(),
                '\n' => String::new(),
                c if c.is_control() => format!("^{}", char::from_u32(c as u32 ^ 0x40).unwrap_or('?')),
                c => c.to_string(),
            };
            if col + width(&shown) > columns.max(4) {
                col = next(&mut rows);
            }
            if i == self.buffer.cursor() {
                cursor = (rows.len() - 1, col);
            }
            let mut style = if i < bangs { p.shell().bold() } else { Style::PLAIN };
            style.reverse = selected.contains(&i);
            let row = rows.last_mut().expect("there is a row");
            col += width(&shown);
            match row.last_mut() {
                Some(last) if last.style == style => last.text.push_str(&shown),
                _ => row.push(span(style, shown)),
            }
            if i + 1 == bangs {
                row.push(span(p.shell(), " "));
                col += 1;
            }
            if c == '\n' {
                col = next(&mut rows);
            }
        }
        if self.buffer.cursor() == text.len() {
            if col >= columns.max(4) {
                col = next(&mut rows);
            }
            cursor = (rows.len() - 1, col);
        }
        if text.is_empty() {
            let hint = match self.busy {
                true if self.later => "Write to the model; it reads this once it is done",
                true => "Write to the model; it reads this before its next step",
                false => "Ask anything · / commands · @ files",
            };
            rows[0].push(span(p.dim(), fit(hint, columns.saturating_sub(2))));
        }
        self.top = self.top.clamp((cursor.0 + 1).saturating_sub(INPUT_ROWS), cursor.0);
        self.top = self.top.min(rows.len().saturating_sub(INPUT_ROWS));
        let shown = rows.into_iter().skip(self.top).take(INPUT_ROWS).collect();
        (shown, (cursor.0 - self.top, cursor.1))
    }

    /// The commands or files that match what is typed: the row Enter takes is marked and in the accent.
    fn menu_rows(&self, columns: usize, p: &Palette) -> Vec<Line> {
        let start = self.menu_at.saturating_sub(MENU_ROWS / 2).min(self.menu.len().saturating_sub(MENU_ROWS));
        // as wide as the longest label of the whole list, so the descriptions do not shift while it scrolls
        let longest = self.menu.iter().map(|choice| width(&choice.label)).max().unwrap_or(0);
        let label = (longest + 3).min(40).min(columns.saturating_sub(4).max(10));
        let row = |(i, choice): (usize, &Choice)| {
            let on = i == self.menu_at;
            let (mark, name, about) = match on {
                true => (" ❯ ", p.accent().bold(), p.accent()),
                false => ("   ", Style::PLAIN, p.dim()),
            };
            let mut line = vec![span(p.accent(), mark), span(name, pad(&fit(&choice.label, label - 1), label))];
            let room = columns.saturating_sub(label + 4);
            if !choice.about.is_empty() && room >= 12 {
                line.push(span(about, fit(&choice.about, room)));
            }
            line
        };
        let mut rows: Vec<Line> = self.menu.iter().enumerate().skip(start).take(MENU_ROWS).map(row).collect();
        if self.menu.len() > MENU_ROWS {
            let count = format!("   {} of {} · ↑↓ for more", self.menu_at + 1, self.menu.len());
            rows.push(vec![span(p.dim(), count)]);
        }
        rows
    }

    /// The shortcuts in as many columns as fit, each key in its own column so the eye can run down them.
    fn help_rows(&mut self, columns: usize, height: usize, p: &Palette) -> Vec<Line> {
        let mut lines = shortcut_rows(&SHORTCUTS, columns.saturating_sub(1), p);
        let available = height.saturating_sub(if self.busy { 7 } else { 5 }).max(2);
        if lines.len() <= available {
            return lines;
        }
        let count = available - 1;
        let pages = lines.len().div_ceil(count);
        let page = self.help.unwrap_or(0).min(pages - 1);
        self.help = Some(page);
        lines = lines.into_iter().skip(page * count).take(count).collect();
        lines.push(vec![span(p.dim(), format!(" {}/{pages} · ↑↓ more · esc close", page + 1))]);
        lines
    }

    fn hints(&self, p: &Palette) -> Line {
        if let Some(find) = &self.find {
            let got = match self.found {
                _ if find.query.is_empty() => "type to search".into(),
                (_, 0) => "no match".into(),
                (which, count) => format!("{which} of {count}"),
            };
            return vec![span(p.accent(), got), span(p.dim(), " · enter/n older · N newer · esc close")];
        }
        match self.vi.as_ref().map(|vi| vi.mode) {
            Some(Mode::Normal) => {
                return vec![span(p.accent(), "-- NORMAL --"), span(p.dim(), " · i or a to type")];
            }
            Some(Mode::Visual { .. }) => return vec![span(p.accent(), "-- VISUAL --")],
            _ => {}
        }
        if self.shell_mode() {
            let about = " · the model sees the output · !! keeps it private";
            return vec![span(p.shell().bold(), "! shell"), span(p.dim(), about)];
        }
        vec![span(p.dim(), if self.busy { "enter queues a message" } else { "? for shortcuts" })]
    }

    /// The model and a hint on the left; context and cost on the right. A row too short for all of it first shortens
    /// the bar, then gives things up in this order: the bar (a percentage stays), the cost, the hint, the context.
    /// Something just said takes the hint's place and is never given up. While a slam plays the bar is up on the stage,
    /// so its place here stays empty.
    fn footer(&mut self, columns: usize, scene: &Scene) -> Line {
        let p = scene.palette;
        let flash = self.flashing().filter(|_| self.find.is_none()).map(|text| vec![span(p.warn(), text)]);
        let keep = flash.is_some() || self.find.is_some(); // the search's count is never given up either
        let hint = flash.unwrap_or_else(|| self.hints(p));
        let nominal = if scene.level.is_some() { meter::bar_width(columns, self.bar) } else { 0 };
        let build = |cells: usize, cost: bool, hinted: bool, context: bool| {
            let mut left = vec![span(p.dim(), format!("  {}", scene.model))];
            if hinted {
                left.push(span(Style::PLAIN, "   "));
                left.extend(hint.iter().cloned());
            }
            let mut right: Line = Vec::new();
            let mut label = String::new();
            if let Some(level) = scene.level.filter(|_| context) {
                label = match cells {
                    0 => format!("{}% context", (level * 100.0).round_ties_even()),
                    _ => "context ".into(),
                };
                right.push(span(p.dim(), label.as_str()));
                if cells > 0 {
                    let bar = merged(&meter::footer(level, cells, p, self.bar));
                    let empty = vec![span(Style::PLAIN, " ".repeat(line_width(&bar)))];
                    right.extend(if self.slam.is_some() { empty } else { bar });
                }
            }
            if cost && !scene.cost.is_empty() {
                let gap = if right.is_empty() { "" } else { "   " };
                right.push(span(p.dim(), format!("{gap}{}", scene.cost)));
            }
            right.push(span(Style::PLAIN, "  "));
            let size = line_width(&left) + line_width(&right) + 2;
            (left, right, cells, width(&label), size)
        };
        let steps = [
            (nominal, true, true, true),
            (0, true, true, true),
            (0, false, true, true),
            (0, false, keep, true),
            (0, false, keep, false),
        ];
        let mut fitted = None;
        for (cells, cost, hinted, context) in steps {
            let mut built = build(cells, cost, hinted, context);
            let over = built.4.saturating_sub(columns);
            if over > 0 && cells >= over + BAR_MIN {
                built = build(cells - over, cost, hinted, context);
            }
            if built.4 <= columns {
                fitted = Some(built);
                break;
            }
        }
        let Some((mut line, right, cells, label, _)) = fitted else {
            // narrower still: what was just said, or the model
            let room = columns.saturating_sub(2).max(1);
            let said = if keep { plain(&hint) } else { scene.model.into() };
            let style = if keep { hint[0].style } else { p.dim() };
            return vec![span(style, format!("  {}", fit(&said, room)))];
        };
        let right_width = line_width(&right);
        self.bar_origin = (columns.saturating_sub(right_width) + label, if cells > 0 { cells } else { 12 });
        line.push(span(Style::PLAIN, " ".repeat(columns.saturating_sub(line_width(&line) + right_width))));
        line.extend(right);
        line
    }
}

/// `keys` in up to three columns, filled down the columns: related keys stay together.
pub fn shortcut_rows(keys: &[(&str, &str)], room: usize, p: &Palette) -> Vec<Line> {
    let key = keys.iter().map(|(key, _)| width(key)).max().unwrap_or(0) + 1;
    let what = keys.iter().map(|(_, what)| width(what)).max().unwrap_or(0) + 1;
    let columns = (room / (2 + key + what)).clamp(1, 3);
    let rows = keys.len().div_ceil(columns);
    let row = |r: usize| {
        let cells = keys.iter().skip(r).step_by(rows);
        let pair =
            |(k, w): &(&str, &str)| [span(p.accent(), format!("  {}", pad(k, key))), span(p.dim(), pad(w, what))];
        cells.flat_map(pair).collect()
    };
    (0..rows).map(row).collect()
}

fn merged(cells: &[meter::Cell]) -> Line {
    let mut line: Line = Vec::new();
    for cell in cells {
        match line.last_mut() {
            Some(last) if last.style == cell.style => last.text.push(cell.ch),
            _ => line.push(span(cell.style, cell.ch)),
        }
    }
    line
}

/// The end of `text` that fits in `cells`.
pub fn fit_end(text: &str, cells: usize) -> String {
    let mut used = 0;
    let fits = |c: &char| {
        used += super::text::char_width(*c);
        used <= cells
    };
    let mut end: Vec<char> = text.chars().rev().take_while(fits).collect();
    end.reverse();
    end.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::plain_lines;
    use super::*;

    fn area() -> Area {
        Area::new(Path::new("/nowhere"), None, false)
    }

    /// Type `keys`: a letter as itself, `^x` with Ctrl, `~x` with Alt, and names in angle brackets.
    fn send(area: &mut Area, keys: &str) -> Act {
        let (mut last, mut rest) = (Act::Nothing, keys);
        while let Some(c) = rest.chars().next() {
            let named = [
                ("<esc>", KeyCode::Esc),
                ("<enter>", KeyCode::Enter),
                ("<left>", KeyCode::Left),
                ("<up>", KeyCode::Up),
                ("<down>", KeyCode::Down),
                ("<back>", KeyCode::Backspace),
                ("<del>", KeyCode::Delete),
                ("<tab>", KeyCode::Tab),
                ("<home>", KeyCode::Home),
            ];
            let mut modifiers = KeyModifiers::NONE;
            match c {
                '^' => modifiers = KeyModifiers::CONTROL,
                '~' => modifiers = KeyModifiers::ALT,
                _ => {}
            }
            if !modifiers.is_empty() {
                rest = &rest[1..];
            }
            let code = match named.iter().find(|(name, _)| rest.starts_with(name)) {
                Some((name, code)) => {
                    rest = &rest[name.len()..];
                    *code
                }
                None => {
                    let c = rest.chars().next().unwrap();
                    rest = &rest[c.len_utf8()..];
                    KeyCode::Char(c)
                }
            };
            last = area.key(&KeyEvent::new(code, modifiers));
        }
        last
    }

    fn scene<'a>(model: &'a str, level: Option<f64>, cost: &'a str) -> Scene<'a> {
        Scene { palette: &DARK, activity: &[], model, level, cost }
    }

    fn footer(area: &mut Area, columns: usize) -> String {
        plain(&area.footer(columns, &scene("gpt-6.1-sol · high", Some(0.42), "≈$1.23")))
    }

    #[test]
    fn the_footer_gives_up_the_least_important_first_as_the_terminal_narrows() {
        let wide = footer(&mut area(), 160);
        assert!(
            wide.starts_with("  gpt-6.1-sol · high   ? for shortcuts") && wide.trim_end().ends_with("42%   ≈$1.23")
        );
        assert_eq!(wide.matches('━').count(), 48);
        let at_100 = footer(&mut area(), 100);
        assert!((BAR_MIN..40).contains(&at_100.matches('━').count()), "{at_100}");
        assert!(at_100.contains("≈$1.23") && at_100.contains("? for shortcuts"));
        let at_80 = footer(&mut area(), 80);
        assert!(at_80.trim_end().ends_with(&format!("context {}  42%   ≈$1.23", "━".repeat(16))), "{at_80}");
        let words = |columns: usize| footer(&mut area(), columns).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(words(70), "gpt-6.1-sol · high ? for shortcuts 42% context ≈$1.23");
        assert_eq!(words(60), "gpt-6.1-sol · high ? for shortcuts 42% context");
        assert_eq!(words(40), "gpt-6.1-sol · high 42% context");
        assert_eq!(words(30), "gpt-6.1-sol · high");
        for columns in [160, 120, 100, 80, 60, 30, 20, 5, 1] {
            let mut area = area();
            assert!(width(&footer(&mut area, columns)) <= columns.max(3), "{columns}");
            area.flash("Copied 120 characters", 2.0);
            let said = footer(&mut area, columns);
            assert!(said.contains("Copied 120 characters") || columns <= 20, "{said}");
            assert!(width(&said) <= columns.max(3));
        }
        let mut busy = area();
        busy.busy = true;
        assert!(footer(&mut busy, 120).contains("enter queues a message"));
    }

    #[test]
    fn the_menu_and_the_shortcuts_fit_a_narrow_terminal() {
        for (columns, key_rows) in [(60, 9), (80, 9), (120, 6)] {
            let mut area = area();
            send(&mut area, "/");
            let menu = area.menu_rows(columns, &DARK);
            let lines: Vec<String> = menu.iter().map(|line| plain(line)).collect();
            assert!(lines[0].starts_with(" ❯ /diff") && lines[1].starts_with("   /undo"));
            assert!(lines.len() == MENU_ROWS + 1 && lines[8].starts_with("   1 of 23"), "{}", lines[8]);
            assert!(lines.iter().all(|line| width(line) <= columns));
            assert_eq!(menu[0][1].style, DARK.accent().bold());
            let mut area = self::area();
            send(&mut area, "?");
            let keys = area.help_rows(columns, 40, &DARK);
            assert!(keys.len() == key_rows && keys.iter().all(|line| line_width(line) <= columns));
            let paged = area.help_rows(columns, 9, &DARK);
            assert!(paged.len() == 4 && plain(&paged[3]).starts_with(" 1/"));
            send(&mut area, "<down>");
            assert!(plain(&area.help_rows(columns, 9, &DARK)[3]).starts_with(" 2/"));
        }
    }

    #[test]
    fn the_menu_lines_up_with_wide_names_and_fills_in_what_is_picked() {
        let mut area = area();
        area.set_commands(vec![("/中文".into(), "wide".into()), ("/ab".into(), "narrow".into())]);
        send(&mut area, "/");
        let rows = area.menu_rows(60, &DARK);
        assert_eq!(line_width(&rows[0][..2]), line_width(&rows[1][..2]));
        assert_eq!(send(&mut area, "<down><enter>"), Act::Send("/ab".into()));

        let mut area = self::area();
        assert_eq!(send(&mut area, "/ren<enter>"), Act::Nothing);
        assert_eq!(area.buffer.text(), "/rename ");
        area.start("");
        assert_eq!(send(&mut area, "/quitt<enter>"), Act::Send("/quitt".into())); // no such command: said, not guessed
        area.start("");
        assert_eq!(send(&mut area, "/sume<enter>"), Act::Send("/resume".into())); // found inside the name
        area.start("");
        send(&mut area, "/m<esc>");
        assert!(!area.menu_visible());
        send(&mut area, "o");
        assert!(area.menu_visible());
    }

    #[test]
    fn files_and_folders_are_offered_after_an_at_sign() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/main.rs"), "").unwrap();
        let mut area = Area::new(dir.path(), None, false);
        send(&mut area, "look at @sr");
        assert_eq!(area.menu[0].about, "folder");
        send(&mut area, "<tab>");
        assert!(area.buffer.text() == "look at @src/" && area.menu_visible());
        send(&mut area, "ma<enter>");
        assert!(area.buffer.text() == "look at @src/main.rs " && !area.menu_visible());
    }

    #[test]
    fn a_paste_is_taken_out_whole_put_back_and_kept_as_its_text() {
        let body: String = (1..=30).map(|i| format!("内容{i}\n")).collect();
        for keys in ["^w", "<home>^d", "<left><left><left>~d", "<back><back>"] {
            let mut area = area();
            area.paste(&body.replace('\n', "\r\n"), 100);
            assert_eq!(area.buffer.text(), "[Pasted text #1 +30 lines] ");
            send(&mut area, keys);
            assert_eq!(area.buffer.text().trim(), "", "{keys}");
            if keys == "^w" {
                send(&mut area, "^y");
                assert_eq!(area.buffer.text(), "[Pasted text #1 +30 lines] ");
            }
        }
        let mut area = area();
        area.paste(&body, 100);
        assert_eq!(send(&mut area, "count<enter>"), Act::Send("[Pasted text #1 +30 lines] count".into()));
        area.start("");
        send(&mut area, "<up>");
        assert_eq!(area.buffer.text(), format!("{body} count"));
    }

    #[test]
    fn enter_sends_and_its_variants_start_a_line() {
        let mut area = area();
        send(&mut area, "a~<enter>b^jc");
        area.key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        send(&mut area, "ab\\cd<left><left><enter>");
        assert_eq!(area.buffer.text(), "a\nb\nc\nab\ncd");
        assert_eq!(send(&mut area, "<enter>"), Act::Send("a\nb\nc\nab\ncd".into()));
        // a letter from AltGr is text, a shortcut with both keys is not
        area.start("");
        let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
        area.key(&KeyEvent::new(KeyCode::Char('@'), both));
        area.key(&KeyEvent::new(KeyCode::Char('q'), both));
        assert_eq!(area.buffer.text(), "@");
    }

    #[test]
    fn escape_closes_stops_clears_and_rewinds() {
        let mut area = area();
        send(&mut area, "half a thought<esc><esc>");
        assert_eq!(area.buffer.text(), "");
        send(&mut area, "<up>");
        assert_eq!(area.buffer.text(), "half a thought");
        send(&mut area, "<esc><esc>");
        assert_eq!(send(&mut area, "<esc>"), Act::Nothing);
        assert_eq!(send(&mut area, "<esc>"), Act::Rewind);
        area.busy = true;
        assert_eq!(send(&mut area, "?<esc>"), Act::Nothing); // the shortcuts close first
        assert_eq!(send(&mut area, "<esc>"), Act::Interrupt);
        assert_eq!(send(&mut area, "^c"), Act::Interrupt);
    }

    #[test]
    fn quitting_is_asked_for_twice() {
        let mut area = area();
        assert_eq!((send(&mut area, "^c"), send(&mut area, "^c")), (Act::Nothing, Act::Quit));
        assert_eq!(send(&mut area, "x^c^d"), Act::Quit); // nothing typed any more
        area.busy = true;
        assert_eq!(send(&mut area, "^d"), Act::Nothing);
        assert!(area.flashing().unwrap().starts_with("The model is working"));
        assert_eq!(send(&mut area, "^d"), Act::Quit);
    }

    #[test]
    fn a_queued_message_comes_back_before_what_is_typed() {
        let mut area = area();
        (area.busy, area.queued) = (true, true);
        assert_eq!(send(&mut area, "<up>"), Act::TakeBack);
        send(&mut area, "typed meanwhile");
        assert_eq!(send(&mut area, "<up>"), Act::Nothing);
        area.give_back("and then this");
        assert_eq!(area.buffer.text(), "and then this\n\ntyped meanwhile");
        assert_eq!(area.buffer.before(), "and then this");
    }

    #[test]
    fn the_keys_of_a_shell() {
        for (keys, text) in [
            ("one two^a^k^y^y", "one twoone two"),
            ("one two~b~u", "one TWO"),
            ("one two~b~<back>", "two"),
            ("one.two^<left>^w", "two"),
            ("ab^t", "ba"),
            ("one two^w^x^u", "one two"),
            ("one two^_", ""),
            ("one two<home>^ ~f^w^e^y", " twoone"),
            ("one TWO<home>~c~c", "One Two"),
        ] {
            let mut area = area();
            send(&mut area, keys);
            assert_eq!(area.buffer.text(), text, "{keys}");
        }
        let mut area = area();
        assert_eq!(send(&mut area, "x^x^e"), Act::Edit);
        assert_eq!(send(&mut area, "~p"), Act::PickModel);
        assert_eq!(send(&mut area, "^r"), Act::SearchSent);
        assert_eq!(send(&mut area, "~v"), Act::PasteImage);
        area.paste_image(None, 10);
        assert_eq!(area.flashing(), Some("No image on the clipboard"));
    }

    #[test]
    fn vim_keys() {
        let mut area = Area::new(Path::new("/nowhere"), None, true);
        send(&mut area, "hello world<esc>0xx");
        assert_eq!(area.buffer.text(), "llo world");
        assert!(plain(&area.hints(&DARK)).starts_with("-- NORMAL --"));
        send(&mut area, "A!");
        assert_eq!(area.buffer.text(), "llo world!");
        send(&mut area, "<esc>?");
        assert!(area.help.is_none());
        send(&mut area, "<esc><esc>");
        assert_eq!(area.buffer.text(), "");
        assert_eq!(send(&mut area, "i/vim<enter>"), Act::Send("/vim".into()));
    }

    #[test]
    fn a_search_types_then_moves() {
        let mut area = area();
        send(&mut area, "draft^f");
        let find = |query: &str, step| Act::Find { query: query.into(), step };
        assert_eq!(send(&mut area, "ne"), find("ne", 0));
        area.found = (3, 3);
        assert!(footer(&mut area, 80).contains("3 of 3"));
        assert_eq!(send(&mut area, "<enter>"), find("ne", -1));
        assert_eq!((send(&mut area, "n"), send(&mut area, "N")), (find("ne", -1), find("ne", 1)));
        assert_eq!(send(&mut area, "<back>"), find("n", 0));
        assert_eq!(send(&mut area, "n"), find("nn", 0)); // typing again
        assert_eq!(send(&mut area, "<esc>"), Act::EndFind);
        assert_eq!(area.buffer.text(), "draft");
    }

    #[test]
    fn the_input_wraps_scrolls_and_shows_one_shell_mark() {
        let mut area = area();
        let drawn = |area: &mut Area, columns| {
            let (rows, cursor) = area.input(columns, &DARK);
            assert!(rows.iter().all(|row| line_width(row) <= columns));
            (plain_lines(&rows), cursor)
        };
        assert_eq!(drawn(&mut area, 80), ("› Ask anything · / commands · @ files".into(), (0, 2)));
        send(&mut area, "abcdefgh");
        assert_eq!(drawn(&mut area, 10), ("› abcdefgh\n  ".into(), (1, 2)));
        send(&mut area, "ij<left>");
        assert_eq!(drawn(&mut area, 10), ("› abcdefgh\n  ij".into(), (1, 3)));
        area.start("!ls 中");
        assert_eq!(drawn(&mut area, 80), ("! ls 中".into(), (0, 7)));
        area.start("!!ls");
        assert_eq!(drawn(&mut area, 80), ("!! ls".into(), (0, 5)));
        area.start(&(1..=20).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n"));
        let (text, cursor) = drawn(&mut area, 80);
        assert!(text.starts_with("  row 9\n") && text.ends_with("row 20") && cursor == (11, 8), "{text}");
        area.buffer.move_to(0);
        assert!(drawn(&mut area, 80).0.starts_with("› row 1\n"));
    }

    #[test]
    fn the_whole_area() {
        let mut area = area();
        send(&mut area, "hi");
        let view = area.draw(40, 24, &scene("m", None, ""));
        let rule = "─".repeat(40);
        let text = plain_lines(&view.rows);
        assert!(text.starts_with(&format!("\n{rule}\n› hi\n{rule}\n  m   ? for shortcuts")), "{text}");
        assert_eq!(view.cursor, (2, 4));
        area.busy = true;
        let doing = [vec![span(DARK.dim(), " ● Thinking…")]];
        let view = area.draw(40, 24, &Scene { activity: &doing, ..scene("m", None, "") });
        assert!(plain_lines(&view.rows).starts_with(&format!(" ┆\n ● Thinking…\n\n{rule}\n› hi")));
        area.slam = Some(Slam::new(0.8, 0.2, "", true));
        let view = area.draw(100, 24, &scene("m", Some(0.8), ""));
        assert_eq!((view.rows.len(), view.cursor), (1 + meter::STAGE_ROWS + 4, (6, 4)));
    }
}
