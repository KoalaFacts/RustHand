//! vi's keys for the input: normal, insert and visual mode, counts, registers, operators with motions and text objects.

use super::buffer::{class, Buffer, Class, Cut};
use std::collections::HashMap;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Insert,
    Normal,
    Visual { lines: bool },
}

pub struct Vi {
    pub mode: Mode,
    /// The keys of a command not complete yet.
    keys: String,
    registers: HashMap<char, Cut>,
    /// The last f, F, t or T, for ; and ,
    found: Option<(char, char)>,
}

enum Parsed {
    Incomplete,
    Nothing,
    Command(Command),
}

struct Command {
    register: Option<char>,
    count: Option<usize>,
    /// d, c, y, <, >, or g with ~, u or U as that letter alone.
    operator: Option<char>,
    /// What it acts on, or the command itself.
    key: Key,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Plain(char),
    /// After g.
    G(char),
    /// f, F, t, T and r take a letter.
    With(char, char),
    Object {
        around: bool,
        kind: char,
    },
}

/// How a motion's range counts for an operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Span {
    Exclusive,
    Inclusive,
    Lines,
}

fn parse(keys: &str, visual: bool) -> Parsed {
    let mut rest = keys.chars().peekable();
    let mut register = None;
    if rest.next_if_eq(&'"').is_some() {
        register = rest.next();
        if register.is_none() {
            return Parsed::Incomplete;
        }
    }
    let mut count: Option<usize> = None;
    let mut operator = None;
    loop {
        let mut digits: Option<usize> = None;
        while let Some(d) = rest.next_if(|c| c.is_ascii_digit() && (digits.is_some() || *c != '0')) {
            digits = Some((digits.unwrap_or(0) * 10 + d as usize - '0' as usize).min(9999));
        }
        if let Some(digits) = digits {
            count = Some((count.unwrap_or(1) * digits).min(9999));
        }
        let Some(c) = rest.next() else { return Parsed::Incomplete };
        let key = match c {
            'g' => match rest.next() {
                None => return Parsed::Incomplete,
                Some(c @ ('~' | 'u' | 'U')) if operator.is_none() && !visual => {
                    operator = Some(c);
                    continue;
                }
                Some(c) => Key::G(c),
            },
            'd' | 'c' | 'y' | '<' | '>' if operator.is_none() && !visual => {
                operator = Some(c);
                continue;
            }
            'f' | 'F' | 't' | 'T' | 'r' => match rest.next() {
                None => return Parsed::Incomplete,
                Some(with) => Key::With(c, with),
            },
            'i' | 'a' if operator.is_some() || visual => match rest.next() {
                None => return Parsed::Incomplete,
                Some(kind) => Key::Object { around: c == 'a', kind },
            },
            c if c.is_control() => return Parsed::Nothing,
            c => Key::Plain(c),
        };
        return Parsed::Command(Command { register, count, operator, key });
    }
}

impl Default for Vi {
    fn default() -> Vi {
        Vi { mode: Mode::Insert, keys: String::new(), registers: HashMap::new(), found: None }
    }
}

impl Vi {
    /// Esc: a half-typed command is dropped, else back to normal mode. False when it was in normal mode already.
    pub fn escape(&mut self, b: &mut Buffer) -> bool {
        let pending = !std::mem::take(&mut self.keys).is_empty();
        let mode = std::mem::replace(&mut self.mode, Mode::Normal);
        b.mark = None;
        if mode == Mode::Insert && b.cursor() > b.line_start(b.cursor()) {
            b.move_to(b.left(b.cursor()));
        }
        pending || mode != Mode::Normal
    }

    /// A letter in normal or visual mode.
    pub fn key(&mut self, c: char, b: &mut Buffer) {
        self.keys.push(c);
        let visual = matches!(self.mode, Mode::Visual { .. });
        match parse(&self.keys, visual) {
            Parsed::Incomplete => return,
            Parsed::Nothing => {}
            Parsed::Command(command) if visual => self.visual(command, b),
            Parsed::Command(command) => self.normal(command, b),
        }
        self.keys.clear();
        self.rest(b);
    }

    /// In normal mode the cursor is on a letter, not after the last one.
    pub fn rest(&self, b: &mut Buffer) {
        let at = b.cursor();
        if self.mode == Mode::Normal && at == b.line_end(at) && at > b.line_start(at) {
            b.move_to(b.left(at));
        }
    }

    fn insert(&mut self, b: &mut Buffer, at: usize) {
        b.move_to(at);
        self.mode = Mode::Insert;
    }

    fn keep(&mut self, b: &mut Buffer, register: Option<char>, cut: Cut) {
        match register {
            _ if cut.text.is_empty() => {}
            Some(name) => drop(self.registers.insert(name.to_ascii_lowercase(), cut)),
            None => b.keep(cut),
        }
    }

    fn normal(&mut self, command: Command, b: &mut Buffer) {
        let Command { register, count, operator, key } = command;
        let n = count.unwrap_or(1);
        let at = b.cursor();
        if let Some(operator) = operator {
            let doubled = key == Key::Plain(operator) || key == Key::G(operator);
            // cw changes to the end of the word, not up to the next one
            let on_word = b.after().chars().next().is_some_and(|c| !c.is_whitespace());
            let key = match key {
                Key::Plain('w') if operator == 'c' && on_word => Key::Plain('e'),
                Key::Plain('W') if operator == 'c' && on_word => Key::Plain('E'),
                key => key,
            };
            let range = if doubled {
                Some((lines_from(b, at, n - 1), Span::Lines))
            } else if let Key::Object { around, kind } = key {
                object(b, around, kind).map(|range| (range, Span::Exclusive))
            } else {
                self.motion(b, key, count, true).map(|(to, span)| (reach(b, at, to, span), span))
            };
            if let Some((range, span)) = range {
                self.operate(b, operator, range, span == Span::Lines, register);
            }
            return;
        }
        let here = |b: &Buffer| b.line_end(b.cursor());
        match key {
            Key::Plain('i') => self.insert(b, at),
            Key::Plain('I') => self.insert(b, first_letter(b, at)),
            Key::Plain('a') => self.insert(b, if at < here(b) { b.right(at) } else { at }),
            Key::Plain('A') => self.insert(b, here(b)),
            Key::Plain('o') => {
                b.move_to(here(b));
                b.insert("\n");
                self.mode = Mode::Insert;
            }
            Key::Plain('O') => {
                let start = b.line_start(at);
                b.replace(start..start, "\n");
                self.insert(b, start);
            }
            Key::Plain('v') => self.select(b, false),
            Key::Plain('V') => self.select(b, true),
            Key::Plain('x') => {
                let to = steps(at, n, |p| if p < b.line_end(at) { b.right(p) } else { p });
                self.operate(b, 'd', at..to, false, register);
            }
            Key::Plain('X') => {
                let from = steps(at, n, |p| if p > b.line_start(at) { b.left(p) } else { p });
                self.operate(b, 'd', from..at, false, register);
            }
            Key::Plain('s') => {
                let to = steps(at, n, |p| if p < b.line_end(at) { b.right(p) } else { p });
                self.operate(b, 'c', at..to, false, register);
            }
            Key::Plain('D') => self.operate(b, 'd', at..here(b), false, register),
            Key::Plain('C') => self.operate(b, 'c', at..here(b), false, register),
            Key::Plain('S') => self.operate(b, 'c', lines_from(b, at, n - 1), true, register),
            Key::Plain('Y') => self.operate(b, 'y', lines_from(b, at, n - 1), true, register),
            Key::Plain('~') => {
                let to = steps(at, n, |p| if p < b.line_end(at) { b.right(p) } else { p });
                self.operate(b, '~', at..to, false, None);
                b.move_to(to.min(b.text().len()));
            }
            Key::With('r', c) => {
                let to = steps(at, n, |p| if p < b.line_end(at) { b.right(p) } else { p });
                let letters = b.text()[at..to].chars().count();
                if letters >= n && !b.holds_placeholder(b.whole(at..to)) {
                    b.replace(at..to, &c.to_string().repeat(letters));
                    b.move_to(b.left(b.cursor()));
                }
            }
            Key::Plain('J') => {
                for _ in 0..n.max(2) - 1 {
                    let end = here(b);
                    if end < b.text().len() {
                        let next = first_letter(b, end + 1);
                        b.replace(end..next, " ");
                        b.move_to(end);
                    }
                }
            }
            Key::Plain('p') => self.put(b, register, n, true),
            Key::Plain('P') => self.put(b, register, n, false),
            Key::Plain('u') => (0..n).for_each(|_| b.undo()),
            Key::Plain('j') => b.down(n),
            Key::Plain('k') => b.up(n),
            key => {
                if let Some((to, _)) = self.motion(b, key, count, false) {
                    b.move_to(to);
                }
            }
        }
    }

    fn select(&mut self, b: &mut Buffer, lines: bool) {
        b.mark = Some(b.cursor());
        self.mode = Mode::Visual { lines };
    }

    /// What visual mode has selected: up to and with the letter under the cursor.
    pub fn selection(&self, b: &Buffer) -> Option<Range<usize>> {
        let Mode::Visual { lines } = self.mode else { return None };
        let mark = b.mark?.min(b.text().len());
        let (from, to) = (mark.min(b.cursor()), mark.max(b.cursor()));
        Some(if lines { b.line_start(from)..b.line_end(to) } else { b.whole(from..b.right(to)) })
    }

    fn visual(&mut self, command: Command, b: &mut Buffer) {
        let Mode::Visual { lines } = self.mode else { return };
        let action = match command.key {
            Key::Plain(c @ ('v' | 'V')) if lines == (c == 'V') => {
                self.escape(b);
                return;
            }
            Key::Plain('v') => return self.mode = Mode::Visual { lines: false },
            Key::Plain('V') => return self.mode = Mode::Visual { lines: true },
            Key::Plain('o') => {
                let mark = b.mark.replace(b.cursor());
                return b.move_to(mark.unwrap_or(0));
            }
            Key::Plain('x' | 'd') => 'd',
            Key::Plain('s') => 'c',
            Key::Plain(c @ ('c' | 'y' | '<' | '>' | '~' | 'u' | 'U')) => c,
            Key::Object { around, kind } => {
                if let Some(range) = object(b, around, kind) {
                    b.move_to(b.left(range.end));
                    b.mark = Some(range.start);
                }
                return;
            }
            key => {
                if let Some((to, _)) = self.motion(b, key, command.count, false) {
                    b.move_to(to);
                }
                return;
            }
        };
        let range = self.selection(b);
        self.mode = Mode::Normal;
        b.mark = None;
        if let Some(range) = range {
            self.operate(b, action, range, lines, command.register);
        }
    }

    /// `range` is of whole lines, without the line break after them, when `lines`.
    fn operate(&mut self, b: &mut Buffer, operator: char, range: Range<usize>, lines: bool, register: Option<char>) {
        let range = b.whole(range);
        match operator {
            'y' => {
                self.keep(b, register, Cut { text: b.text()[range.clone()].into(), lines });
                b.move_to(range.start);
            }
            'c' => {
                let text = b.replace(range, "");
                self.keep(b, register, Cut { text, lines });
                self.mode = Mode::Insert;
            }
            'd' => {
                let text = b.text()[range.clone()].to_string();
                let mut gone = range.clone();
                if lines && range.end < b.text().len() {
                    gone.end += 1;
                } else if lines && range.start > 0 {
                    gone.start -= 1;
                }
                if !gone.is_empty() {
                    b.replace(gone, "");
                }
                self.keep(b, register, Cut { text, lines });
                if lines {
                    b.move_to(first_letter(b, b.cursor()));
                }
            }
            '<' | '>' => {
                let range = b.line_start(range.start)..b.line_end(range.end);
                let shifted = |line: &str| match operator {
                    '>' if !line.is_empty() => format!("    {line}"),
                    '>' => String::new(),
                    _ => {
                        line[line.len() - line.trim_start_matches(' ').len().max(line.len().saturating_sub(4))..].into()
                    }
                };
                let text = b.text()[range.clone()].split('\n').map(shifted).collect::<Vec<String>>().join("\n");
                b.replace(range.clone(), &text);
                b.move_to(first_letter(b, range.start));
            }
            _ if range.is_empty() || b.holds_placeholder(range.clone()) => {}
            _ => {
                let turned = |c: char| -> String {
                    match operator {
                        'u' => c.to_lowercase().collect(),
                        '~' if c.is_uppercase() => c.to_lowercase().collect(),
                        _ => c.to_uppercase().collect(),
                    }
                };
                let text: String = b.text()[range.clone()].chars().map(turned).collect();
                b.replace(range.clone(), &text);
                b.move_to(range.start);
            }
        }
    }

    fn put(&mut self, b: &mut Buffer, register: Option<char>, count: usize, after: bool) {
        let cut = match register {
            Some(name) => self.registers.get(&name.to_ascii_lowercase()),
            None => b.kept(),
        };
        let Some(cut) = cut.cloned().filter(|cut| !cut.text.is_empty()) else { return };
        let at = b.cursor();
        if cut.lines {
            let text = vec![cut.text.as_str(); count].join("\n");
            let (place, text, first) = match after {
                true => (b.line_end(at), format!("\n{text}"), 1),
                false => (b.line_start(at), format!("{text}\n"), 0),
            };
            b.replace(place..place, &text);
            b.move_to(first_letter(b, place + first));
        } else {
            let at = if after && at < b.line_end(at) { b.right(at) } else { at };
            b.replace(at..at, &cut.text.repeat(count));
            b.move_to(b.left(b.cursor()));
        }
    }

    /// Where a motion ends.
    fn motion(&mut self, b: &Buffer, key: Key, count: Option<usize>, operator: bool) -> Option<(usize, Span)> {
        let (at, n, text) = (b.cursor(), count.unwrap_or(1), b.text());
        let (start, end) = (b.line_start(at), b.line_end(at));
        let to = |to: usize| Some((to, Span::Exclusive));
        match key {
            Key::Plain('h' | '\u{8}') => to(steps(at, n, |p| if p > start { b.left(p) } else { p })),
            Key::Plain('l' | ' ') => to(steps(at, n, |p| if p < end { b.right(p) } else { p })),
            Key::Plain('0') => to(start),
            Key::Plain('^') => to(first_letter(b, at)),
            Key::Plain('|') => to(steps(start, n - 1, |p| if p < end { b.right(p) } else { p })),
            Key::Plain('$') => to(b.line_end(lines_from(b, at, n - 1).end)),
            Key::Plain(c @ ('w' | 'W')) => {
                let next = steps(at, n, |p| next_word(text, p, c == 'W'));
                // the last word of a line is not joined with the next line
                let line_break = text[at..next].rfind('\n').map(|i| at + i);
                match line_break.filter(|i| operator && text[*i..next].trim().is_empty()) {
                    Some(i) if i > at => to(i),
                    _ => to(next),
                }
            }
            Key::Plain(c @ ('b' | 'B')) => to(steps(at, n, |p| b.word_left(p, c == 'B'))),
            Key::Plain(c @ ('e' | 'E')) => {
                let last = steps(at, n, |p| match b.right(p) {
                    next if next >= text.len() => p,
                    next => b.left(b.word_right(next, c == 'E')),
                });
                // the end of a one-letter word is where the cursor is
                let one = operator && n == 1 && b.word_right(at, c == 'E') == b.right(at);
                Some((if one { at } else { last }, Span::Inclusive))
            }
            Key::G('e' | 'E') => {
                let big = key == Key::G('E');
                let back = |p: usize| match text[..p].chars().next_back() {
                    None => 0,
                    Some(_) => {
                        let start = b.word_left(b.right(p).min(text.len()), big).min(p);
                        text[..start].trim_end().char_indices().next_back().map_or(0, |(i, _)| i)
                    }
                };
                Some((steps(at, n, back), Span::Inclusive))
            }
            Key::Plain('j') | Key::Plain('k') => {
                let mut moved = Buffer::new(None);
                moved.reset(text);
                moved.move_to(at);
                let down = key == Key::Plain('j');
                moved.vertical(if down { n as isize } else { -(n as isize) }).then(|| (moved.cursor(), Span::Lines))
            }
            Key::Plain('G') | Key::G('g') => {
                let line = count.unwrap_or(if key == Key::G('g') { 1 } else { usize::MAX });
                let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1));
                let start = starts.take(line).last().unwrap_or(0);
                Some((first_letter(b, start), Span::Lines))
            }
            Key::Plain('{') => {
                to(steps(at, n, |p| text[..p].trim_end_matches('\n').rfind("\n\n").map_or(0, |i| i + 1)))
            }
            Key::Plain('}') => to(steps(at, n, |p| {
                let from = p + text[p..].len() - text[p..].trim_start_matches('\n').len();
                text[from..].find("\n\n").map_or(text.len(), |i| from + i + 1)
            })),
            Key::Plain('%') => pair(text, at).map(|to| (to, Span::Inclusive)),
            Key::With(how @ ('f' | 'F' | 't' | 'T'), c) => {
                self.found = Some((how, c));
                find(b, how, c, n, false)
            }
            Key::Plain(again @ (';' | ',')) => {
                let (how, c) = self.found?;
                let turned = if how.is_uppercase() { how.to_ascii_lowercase() } else { how.to_ascii_uppercase() };
                find(b, if again == ';' { how } else { turned }, c, n, true)
            }
            _ => None,
        }
    }
}

fn steps(from: usize, count: usize, step: impl Fn(usize) -> usize) -> usize {
    let mut at = from;
    for _ in 0..count {
        match step(at) {
            next if next == at => break,
            next => at = next,
        }
    }
    at
}

/// The first letter of the line that is not a space.
fn first_letter(b: &Buffer, at: usize) -> usize {
    let at = at.min(b.text().len());
    let (start, end) = (b.line_start(at), b.line_end(at));
    let line = &b.text()[start..end];
    start + line.len() - line.trim_start().len()
}

/// This line and `more` after it.
fn lines_from(b: &Buffer, at: usize, more: usize) -> Range<usize> {
    let last = steps(at, more, |p| match b.line_end(p) {
        end if end < b.text().len() => end + 1,
        _ => p,
    });
    b.line_start(at)..b.line_end(last)
}

/// What lies between the cursor and where a motion ends.
fn reach(b: &Buffer, at: usize, to: usize, span: Span) -> Range<usize> {
    let (from, to) = (at.min(to), at.max(to));
    match span {
        Span::Exclusive => from..to,
        Span::Inclusive => from..if to < b.text().len() { b.right(to) } else { to },
        Span::Lines => b.line_start(from)..b.line_end(to),
    }
}

fn next_word(text: &str, at: usize, big: bool) -> usize {
    let Some(first) = text[at..].chars().next() else { return at };
    let kind = class(first, big);
    let rest = match kind {
        Class::Space => &text[at..],
        kind => text[at..].trim_start_matches(|c| class(c, big) == kind),
    };
    text.len() - rest.trim_start().len()
}

/// `again`: a repeated t or T passes the letter it stands before.
fn find(b: &Buffer, how: char, c: char, count: usize, again: bool) -> Option<(usize, Span)> {
    let (at, text) = (b.cursor(), b.text());
    let skip = usize::from(again && matches!(how, 't' | 'T'));
    if how.is_ascii_lowercase() {
        let from = steps(b.right(at), skip, |p| b.right(p)).min(b.line_end(at));
        let (i, _) = text[from..b.line_end(at)].match_indices(c).nth(count - 1)?;
        Some((if how == 't' { b.left(from + i) } else { from + i }, Span::Inclusive))
    } else {
        let to = steps(at, skip, |p| b.left(p)).max(b.line_start(at));
        let start = b.line_start(at);
        let (i, _) = text[start..to].rmatch_indices(c).nth(count - 1)?;
        Some((if how == 'T' { b.right(start + i) } else { start + i }, Span::Exclusive))
    }
}

const PAIRS: [(char, char); 4] = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')];

/// The bracket that belongs to the first one at or after `at` on its line.
fn pair(text: &str, at: usize) -> Option<usize> {
    let line = text[at..].split('\n').next()?;
    let (i, c) = line.char_indices().find(|(_, c)| PAIRS[..3].iter().any(|(open, close)| c == open || c == close))?;
    let (open, close) = PAIRS.into_iter().find(|(open, close)| c == *open || c == *close)?;
    let from = at + i;
    if c == open {
        closing(text, from + 1, open, close)
    } else {
        opening(text, from, open, close)
    }
}

fn closing(text: &str, from: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 1;
    text[from..].char_indices().find_map(|(i, c)| {
        depth += i32::from(c == open) - i32::from(c == close);
        (depth == 0).then_some(from + i)
    })
}

fn opening(text: &str, to: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 1;
    text[..to].char_indices().rev().find_map(|(i, c)| {
        depth += i32::from(c == close) - i32::from(c == open);
        (depth == 0).then_some(i)
    })
}

/// iw, a", i( and the like.
fn object(b: &Buffer, around: bool, kind: char) -> Option<Range<usize>> {
    let (text, at) = (b.text(), b.cursor());
    let (start, end) = (b.line_start(at), b.line_end(at));
    match kind {
        'w' | 'W' => {
            let big = kind == 'W';
            let on = class(text[at..end].chars().next()?, big);
            let run = |s: &str| s.len() - s.trim_start_matches(|c| c != '\n' && class(c, big) == on).len();
            let from = start + text[start..at].trim_end_matches(|c| class(c, big) == on).len();
            let to = at + run(&text[at..end]);
            if !around {
                return Some(from..to);
            }
            let after = text[to..end].len() - text[to..end].trim_start().len();
            let before = text[start..from].len() - text[start..from].trim_end().len();
            Some(if after > 0 { from..to + after } else { from - before..to })
        }
        '"' | '\'' | '`' => {
            let quotes: Vec<usize> = text[start..end].match_indices(kind).map(|(i, _)| start + i).collect();
            let (from, to) = quotes.as_chunks().0.iter().map(|[from, to]| (*from, *to)).find(|(_, to)| *to >= at)?;
            Some(if around { from..to + 1 } else { from + 1..to })
        }
        'p' => {
            let from = text[..start].rfind("\n\n").map_or(0, |i| i + 2);
            let to = text[at..].find("\n\n").map_or(text.len(), |i| at + i);
            Some(from.min(at)..if around { (to + 2).min(text.len()) } else { to })
        }
        _ => {
            let (open, close) = match kind {
                'b' => PAIRS[0],
                'B' => PAIRS[2],
                c => PAIRS.into_iter().find(|(open, close)| c == *open || c == *close)?,
            };
            let on_open = text[at..].starts_with(open);
            let from = if on_open { at } else { opening(text, at, open, close)? };
            let to = closing(text, from + 1, open, close)?;
            Some(if around { from..to + 1 } else { from + 1..to })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` with | where the cursor is, after `keys` in normal mode.
    fn after(text: &str, keys: &str) -> String {
        let mut b = Buffer::new(None);
        let at = text.find('|').unwrap();
        b.reset(&text.replacen('|', "", 1));
        b.move_to(at);
        let mut vi = Vi { mode: Mode::Normal, ..Vi::default() };
        for c in keys.chars() {
            match (c, vi.mode) {
                ('\x1b', _) => _ = vi.escape(&mut b),
                (c, Mode::Insert) => b.insert(&c.to_string()),
                (c, _) => vi.key(c, &mut b),
            }
        }
        format!("{}|{}", b.before(), b.after())
    }

    #[test]
    fn motions_operators_counts_and_objects() {
        for (from, keys, to) in [
            ("|hello world", "xx", "|llo world"),
            ("|llo world", "A!\x1b", "llo world|!"),
            ("|one two three", "wdw", "one |three"),
            ("|one two three", "2dw", "|three"),
            ("|one two three", "d2w", "|three"),
            ("one two thr|ee", "bdb", "one |three"),
            ("|one two", "cwONE\x1b", "ON|E two"),
            ("|one two", "ea,\x1b", "one|, two"),
            ("|a, b", "de", "|, b"),
            ("|one two", "$x", "one t|w"),
            ("one\n|two\nthree", "dd", "one\n|three"),
            ("one\ntwo|", "dd", "|one"),
            ("|one\ntwo", "ddp", "two\n|one"),
            ("|one\ntwo", "yyP", "|one\none\ntwo"),
            ("|one\ntwo", "jccx\x1b", "one\n|x"),
            ("|one\ntwo\nthree", "dG", "|"),
            ("one\ntwo\nth|ree", "ggx", "|ne\ntwo\nthree"),
            ("|one\ntwo", "dw", "|\ntwo"),
            ("|one two\nx", "wdw", "one| \nx"),
            ("|f(a, b)", "f,x", "f(a| b)"),
            ("|a.b.c.d", "f.;x", "a.b|c.d"),
            ("|a.b.c.d", "t.;rX", "a.|X.c.d"),
            ("a.b.c.|d", "dF.", "a.b.c|d"),
            ("call(on|e, (two))", "di(", "call(|)"),
            ("call(on|e, (two))", "da)", "cal|l"),
            ("say \"he|llo\" now", "ci\"bye\x1b", "say \"by|e\" now"),
            ("one t|wo three", "diw", "one | three"),
            ("one t|wo three", "daw", "one |three"),
            ("|(a (b) c) d", "d%", "| d"),
            ("|abc def", "3~", "ABC| def"),
            ("|abc def", "gUiw", "|ABC def"),
            ("|abc def", "rx", "|xbc def"),
            ("|one\n  two", "J", "one| two"),
            ("|one\ntwo", ">>", "    |one\ntwo"),
            ("      |one", "<<", "  |one"),
            ("|one", "Otop\x1b", "to|p\none"),
            ("|one", "onext\x1b", "one\nnex|t"),
            ("|one two three", "vee\"ay$\"ap", "one two threeone tw|o"),
            ("|one\ntwo\nthree", "Vjd", "|three"),
            ("|one two", "xu", "|one two"),
            ("|one two", "zq", "|one two"),
            ("中|文字", "x", "中|字"),
        ] {
            assert_eq!(after(from, keys), to, "{keys:?} on {from:?}");
        }
    }

    #[test]
    fn a_word_delete_and_a_put_keep_a_paste_and_the_next_one_whole() {
        let (token, other) = ("[Pasted text #1 +30 lines]", "[Pasted text #2 +30 lines]");
        for (cut, put) in [("0dw", "p"), ("0\"adw", "\"ap")] {
            let gone = after(&format!("{token} {other}|"), cut);
            assert_eq!(gone, format!("| {other}"));
            let back = after(&format!("{token} {other}|"), &format!("{cut}{put}"));
            assert_eq!(back.replace('|', ""), format!(" {token}{other}"));
        }
    }

    #[test]
    fn no_command_breaks_on_any_text() {
        let texts = ["|", "|\n", "a|\n\nb", "中|文 [Image #1] x", "|((", "e\u{301}|e\u{301}"];
        let keys = "hjkl0^$wWbBeE|{}%;,GpPuxXsSDCYJ~vVoOaAiI";
        for text in texts {
            for operator in ["", "3", "d", "c", "y", ">", "<", "gu", "v", "Vj"] {
                let singles = keys.chars().map(|c| c.to_string());
                let more = ["ge", "gg", "fe", "Fe", "te", "Te", "iw", "aw", "i(", "a\"", "ip", "ap", "rz"];
                for key in singles.chain(more.map(String::from)) {
                    after(text, &format!("{operator}{key}{operator}{key}"));
                }
            }
        }
    }
}
