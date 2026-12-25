//! What a terminal sends, read into keys, pastes, mouse events and reports about its colours.
//!
//! `crossterm` reads these on Windows, where they come as console events. On Unix this parser reads the bytes instead:
//! it knows the reports, which `crossterm` takes for typing, and Shift-Enter as `xterm` writes it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Key(KeyEvent),
    Paste(String),
    Mouse(Mouse),
    Report(Report),
    /// The terminal is gone.
    Closed,
}

/// The left button and the wheel, by row and column from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mouse {
    Press(usize, usize),
    Drag(usize, usize),
    Release,
    /// Three rows: up above zero.
    Wheel(isize),
}

/// What a terminal says about its appearance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// It follows the system's: dark is 1, light 2.
    Scheme(u32),
    /// Whether it tells of a change by itself (mode 2031).
    Mode(u32),
    /// Its background, as `rgb:ffff/ffff/ffff`.
    Background(String),
}

const PASTE: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// How reports start: one that is on its way is waited for, however slow the line.
const REPORTS: [&[u8]; 3] = [b"\x1b[?997;", b"\x1b[?2031;", b"\x1b]11;"];
const LONGEST: usize = 256;

#[derive(Default)]
pub struct Parser {
    pending: Vec<u8>,
    /// Inside a paste, where nothing is a key.
    pasting: bool,
}

enum Step {
    /// So many bytes were this.
    Took(usize, Option<Input>),
    /// More has to come first.
    Wait,
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Option<Input> {
    Some(Input::Key(KeyEvent::new(code, modifiers)))
}

/// As CSI sequences write them: 1 and Shift, Alt, Ctrl, Meta.
fn modifiers(number: u32) -> KeyModifiers {
    let bits = number.saturating_sub(1);
    let mut out = KeyModifiers::NONE;
    for (bit, modifier) in
        [(1, KeyModifiers::SHIFT), (2, KeyModifiers::ALT), (4, KeyModifiers::CONTROL), (8, KeyModifiers::ALT)]
    {
        if bits & bit != 0 {
            out |= modifier;
        }
    }
    out
}

/// The key a control byte stands for.
fn control(byte: u8) -> (KeyCode, KeyModifiers) {
    match byte {
        b'\r' => (KeyCode::Enter, KeyModifiers::NONE),
        b'\t' => (KeyCode::Tab, KeyModifiers::NONE),
        0x7f | 0x08 => (KeyCode::Backspace, KeyModifiers::NONE),
        0 => (KeyCode::Char(' '), KeyModifiers::CONTROL),
        1..=26 => (KeyCode::Char((byte - 1 + b'a') as char), KeyModifiers::CONTROL),
        _ => (KeyCode::Char((byte + b'@') as char), KeyModifiers::CONTROL),
    }
}

/// The key a number stands for in `CSI number u` and in xterm's `CSI 27 ; modifiers ; number ~`.
fn numbered(number: u32, held: KeyModifiers) -> Option<Input> {
    let code = match number {
        13 => KeyCode::Enter,
        9 => KeyCode::Tab,
        27 => KeyCode::Esc,
        8 | 127 => KeyCode::Backspace,
        number => KeyCode::Char(char::from_u32(number).filter(|c| !c.is_control())?),
    };
    key(code, held)
}

impl Parser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Input> {
        self.pending.extend_from_slice(bytes);
        self.read(false)
    }

    /// Nothing more came for a moment: an Esc on its own is the key.
    pub fn flush(&mut self) -> Vec<Input> {
        let report = REPORTS.iter().any(|start| {
            self.pending.starts_with(start) || self.pending.len() >= 3 && start.starts_with(&self.pending)
        });
        if self.pasting || report {
            return Vec::new();
        }
        let out = self.read(true);
        self.pending.clear();
        out
    }

    pub fn waiting(&self) -> bool {
        !self.pending.is_empty() && !self.pasting
    }

    fn read(&mut self, last: bool) -> Vec<Input> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < self.pending.len() {
            let rest = &self.pending[at..];
            if self.pasting {
                let Some(end) = rest.windows(PASTE_END.len()).position(|w| w == PASTE_END) else { break };
                out.push(Input::Paste(String::from_utf8_lossy(&rest[..end]).into_owned()));
                self.pasting = false;
                at += end + PASTE_END.len();
            } else if rest.starts_with(PASTE) {
                self.pasting = true;
                at += PASTE.len();
            } else {
                match step(rest, last) {
                    Step::Took(taken, input) => {
                        out.extend(input);
                        at += taken;
                    }
                    Step::Wait => break,
                }
            }
        }
        self.pending.drain(..at);
        out
    }
}

/// `last`: nothing more will come.
fn step(bytes: &[u8], last: bool) -> Step {
    let wait = |otherwise: Step| if last { otherwise } else { Step::Wait };
    match bytes {
        [0x1b] => wait(Step::Took(1, key(KeyCode::Esc, KeyModifiers::NONE))),
        [0x1b, b'[', ..] => match csi(bytes) {
            // Alt-[ on its own, or something cut off
            Step::Wait if bytes.len() == 2 => wait(Step::Took(2, key(KeyCode::Char('['), KeyModifiers::ALT))),
            Step::Wait if bytes.len() <= LONGEST => wait(Step::Took(bytes.len(), None)),
            Step::Wait => Step::Took(bytes.len(), None),
            took => took,
        },
        [0x1b, b'O'] => wait(Step::Took(2, key(KeyCode::Char('O'), KeyModifiers::ALT))),
        [0x1b, b'O', byte, ..] => Step::Took(3, letter(*byte, KeyModifiers::NONE)),
        [0x1b, b']', ..] => osc(bytes, last),
        [0x1b, 0x1b, ..] => match step(&bytes[1..], last) {
            // Alt with an arrow, as some terminals write it; else Esc, and then whatever follows
            Step::Took(taken, Some(Input::Key(k))) if taken > 2 => {
                Step::Took(taken + 1, key(k.code, k.modifiers | KeyModifiers::ALT))
            }
            Step::Wait if bytes.len() > 2 => Step::Wait,
            _ => Step::Took(1, key(KeyCode::Esc, KeyModifiers::NONE)),
        },
        [0x1b, ..] => match step(&bytes[1..], last) {
            Step::Took(taken, Some(Input::Key(k))) => {
                Step::Took(taken + 1, key(k.code, k.modifiers | KeyModifiers::ALT))
            }
            Step::Took(taken, other) => Step::Took(taken + 1, other),
            Step::Wait => Step::Wait,
        },
        [byte, ..] if byte.is_ascii_control() => {
            let (code, held) = control(*byte);
            Step::Took(1, key(code, held))
        }
        [byte, ..] => {
            let length = match byte {
                0xc0..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf7 => 4,
                _ => 1,
            };
            match bytes.get(..length).map(std::str::from_utf8) {
                None => wait(Step::Took(bytes.len(), None)),
                Some(Ok(text)) => {
                    Step::Took(length, text.chars().next().and_then(|c| key(KeyCode::Char(c), KeyModifiers::NONE)))
                }
                Some(Err(_)) => Step::Took(1, None),
            }
        }
        [] => Step::Wait,
    }
}

/// The key a letter ends its sequence with.
fn letter(byte: u8, held: KeyModifiers) -> Option<Input> {
    let code = match byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'M' => KeyCode::Enter,
        b'Z' => return key(KeyCode::BackTab, held | KeyModifiers::SHIFT),
        b'P'..=b'S' => KeyCode::F(byte - b'P' + 1),
        _ => return None,
    };
    key(code, held)
}

fn csi(bytes: &[u8]) -> Step {
    let Some(end) = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|i| i + 2) else {
        return Step::Wait;
    };
    let took = |input| Step::Took(end + 1, input);
    let inside = std::str::from_utf8(&bytes[2..end]).unwrap_or_default();
    let numbers = |text: &str| -> Vec<u32> {
        // 1:3 is a number with a detail to it (the kind of event), which is not needed
        text.split(';').map(|n| n.split(':').next().unwrap_or_default().parse().unwrap_or(0)).collect()
    };
    if let Some(mouse) = inside.strip_prefix('<') {
        return took(match (&numbers(mouse)[..], bytes[end]) {
            (&[button, column, row], last) => {
                let (row, column) = (row.saturating_sub(1) as usize, column.saturating_sub(1) as usize);
                // Shift, Alt and Ctrl are 4, 8 and 16
                match (button & !0b11100, last) {
                    (0, b'M') => Some(Mouse::Press(row, column)),
                    (32, b'M') => Some(Mouse::Drag(row, column)),
                    (0 | 32, b'm') => Some(Mouse::Release),
                    (64, _) => Some(Mouse::Wheel(1)),
                    (65, _) => Some(Mouse::Wheel(-1)),
                    _ => None,
                }
                .map(Input::Mouse)
            }
            _ => None,
        });
    }
    if let Some(private) = inside.strip_prefix('?') {
        let report = match (&numbers(private.trim_end_matches('$'))[..], bytes[end]) {
            ([997, scheme], b'n') => Some(Report::Scheme(*scheme)),
            ([2031, mode], b'y') => Some(Report::Mode(*mode)),
            _ => None,
        };
        return took(report.map(Input::Report));
    }
    let numbers = numbers(inside);
    let held = modifiers(numbers.get(1).copied().unwrap_or(1));
    took(match bytes[end] {
        b'~' => match numbers[0] {
            27 => numbers.get(2).and_then(|number| numbered(*number, held)),
            number => {
                let code = match number {
                    1 | 7 => KeyCode::Home,
                    2 => KeyCode::Insert,
                    3 => KeyCode::Delete,
                    4 | 8 => KeyCode::End,
                    5 => KeyCode::PageUp,
                    6 => KeyCode::PageDown,
                    11..=15 => KeyCode::F(number as u8 - 10),
                    17..=21 => KeyCode::F(number as u8 - 11),
                    23 | 24 => KeyCode::F(number as u8 - 12),
                    _ => return took(None),
                };
                key(code, held)
            }
        },
        b'u' => numbered(numbers[0], held),
        byte => letter(byte, held),
    })
}

fn osc(bytes: &[u8], last: bool) -> Step {
    let end = bytes.iter().enumerate().skip(2).find_map(|(i, b)| match b {
        0x07 => Some((i, i + 1)),
        0x1b if bytes.get(i + 1) == Some(&b'\\') => Some((i, i + 2)),
        _ => None,
    });
    match end {
        Some((text, all)) => {
            let text = String::from_utf8_lossy(&bytes[2..text]);
            Step::Took(all, text.strip_prefix("11;").map(|color| Input::Report(Report::Background(color.into()))))
        }
        // Alt-] and typing
        None if last && bytes.len() == 2 => Step::Took(2, key(KeyCode::Char(']'), KeyModifiers::ALT)),
        None if last || bytes.len() > LONGEST => Step::Took(bytes.len(), None),
        None => Step::Wait,
    }
}

/// Keys that came at once and have line breaks among them are a paste, on a console that does not mark one (Windows
/// types it). A line break at the end alone is a person who was quicker than the screen.
pub fn burst(keys: &[KeyEvent]) -> Option<String> {
    let text: Option<String> = (keys.iter())
        .map(|key| match key.code {
            KeyCode::Enter if key.modifiers.is_empty() => Some('\n'),
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => Some('\n'),
            KeyCode::Tab => Some('\t'),
            _ => super::area::typed(key),
        })
        .collect();
    text.filter(|text| text.trim_end_matches('\n').contains('\n') && text.chars().count() > 3)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(input: &Input) -> String {
        let Input::Key(k) = input else { return format!("{input:?}") };
        let held = [(KeyModifiers::CONTROL, "^"), (KeyModifiers::ALT, "~"), (KeyModifiers::SHIFT, "+")];
        let held: String = held.iter().filter(|(m, _)| k.modifiers.contains(*m)).map(|(_, name)| *name).collect();
        match k.code {
            KeyCode::Char(c) => format!("{held}{c}"),
            code => format!("{held}{code:?}"),
        }
    }

    fn read(bytes: &str) -> String {
        let mut parser = Parser::default();
        let mut inputs = parser.feed(bytes.as_bytes());
        inputs.extend(parser.flush());
        assert!(!parser.waiting());
        inputs.iter().map(named).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn keys_as_terminals_send_them() {
        for (bytes, keys) in [
            ("a中\r\n\t\x7f", "a 中 Enter ^j Tab Backspace"),
            ("\x01\x1a\x00\x1f", "^a ^z ^  ^_"),
            ("\x1b", "Esc"),
            ("\x1b\x1b", "Esc Esc"),
            ("\x1bp\x1bP\x1b中", "~p ~P ~中"),
            ("\x1b\r\x1b\x7f", "~Enter ~Backspace"),
            ("\x1b[A\x1bOB\x1b[1;5C\x1b[1;3D", "Up Down ^Right ~Left"),
            ("\x1b\x1b[A", "~Up"),
            ("\x1b[H\x1bOF\x1b[1~\x1b[4~\x1b[1;5F", "Home End Home End ^End"),
            ("\x1b[3~\x1b[3;5~\x1b[5~\x1b[6~", "Delete ^Delete PageUp PageDown"),
            ("\x1b[13;2u\x1b[27;2;13~\x1b[27;5;13~\x1b[13;3u", "+Enter +Enter ^Enter ~Enter"),
            ("\x1b[99;5u\x1b[97;1:1u", "^c a"),
            ("\x1bOP\x1b[15~\x1b[24~\x1b[Z", "F(1) F(5) F(12) +BackTab"),
            ("\x1b[I\x1b[O\x1b[?1;2cx", "x"), // focus, and an answer to a question nobody asked
            ("\x1b[", "~["),
        ] {
            assert_eq!(read(bytes), keys, "{bytes:?}");
        }
    }

    #[test]
    fn the_mouse() {
        let mut parser = Parser::default();
        let bytes = b"\x1b[<0;5;3M\x1b[<32;6;3M\x1b[<0;6;3m\x1b[<64;1;1M\x1b[<65;1;1M\x1b[<2;1;1M\x1b[<35;1;1M";
        let expected = [Mouse::Press(2, 4), Mouse::Drag(2, 5), Mouse::Release, Mouse::Wheel(1), Mouse::Wheel(-1)];
        assert_eq!(parser.feed(bytes), expected.map(Input::Mouse));
    }

    #[test]
    fn reports_can_split_at_every_byte_without_becoming_keys() {
        for (bytes, report) in [
            ("\x1b[?997;2n", Report::Scheme(2)),
            ("\x1b[?2031;2$y", Report::Mode(2)),
            ("\x1b]11;rgb:ffff/ffff/ffff\x1b\\", Report::Background("rgb:ffff/ffff/ffff".into())),
            ("\x1b]11;rgb:0/0/0\x07", Report::Background("rgb:0/0/0".into())),
        ] {
            for split in 0..=bytes.len() {
                let mut parser = Parser::default();
                let mut inputs = parser.feed(format!("before{}", &bytes[..split]).as_bytes());
                if split >= 3 {
                    inputs.extend(parser.flush()); // slower than an Esc is waited for
                }
                inputs.extend(parser.feed(format!("{}after\x1b[D", &bytes[split..]).as_bytes()));
                let keys: Vec<String> = inputs.iter().filter(|i| matches!(i, Input::Key(_))).map(named).collect();
                assert_eq!(keys.join(""), "beforeafterLeft");
                let reports: Vec<&Input> = inputs.iter().filter(|i| !matches!(i, Input::Key(_))).collect();
                assert_eq!(reports, [&Input::Report(report.clone())]);
            }
        }
    }

    #[test]
    fn everything_in_a_paste_is_text() {
        let pasted = "hello\x1b[?997;2n\x1b]11;rgb:f/f/f\x07\n中\x1b[A";
        let bytes = format!("\x1b[200~{pasted}\x1b[201~\x1b[?997;1n!");
        for size in [1, 3, 1000] {
            let mut parser = Parser::default();
            let mut inputs = Vec::new();
            for chunk in bytes.as_bytes().chunks(size) {
                inputs.extend(parser.feed(chunk));
            }
            let expected = [Input::Paste(pasted.into()), Input::Report(Report::Scheme(1))];
            assert!(inputs[..2] == expected && named(&inputs[2]) == "!");
        }
    }

    #[test]
    fn typed_faster_than_a_person_is_a_paste() {
        let keys = |text: &str| -> Vec<KeyEvent> {
            let code = |c| match c {
                '\n' => KeyCode::Enter,
                '\t' => KeyCode::Tab,
                c => KeyCode::Char(c),
            };
            text.chars().map(|c| KeyEvent::new(code(c), KeyModifiers::NONE)).collect()
        };
        assert_eq!(burst(&keys("fn a() {\n\tb\n}\n")).as_deref(), Some("fn a() {\n\tb\n}\n"));
        assert_eq!(burst(&keys("hello\n")), None);
        assert_eq!(burst(&keys("one line")), None);
        let mut with_arrow = keys("a\nb\nc");
        with_arrow.push(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(burst(&with_arrow), None);
    }
}
