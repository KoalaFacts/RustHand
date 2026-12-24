//! Styled text in terminal cells: every width here is counted in cells, so that rows with CJK or emoji line up.

use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn hex(value: u32) -> Rgb {
        Rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    pub const PLAIN: Style = Style { fg: None, bg: None, bold: false, italic: false, underline: false, reverse: false };

    pub const fn fg(color: Rgb) -> Style {
        Style { fg: Some(color), ..Style::PLAIN }
    }

    pub const fn on(self, color: Rgb) -> Style {
        Style { bg: Some(color), ..self }
    }

    pub const fn bold(self) -> Style {
        Style { bold: true, ..self }
    }

    pub const fn italic(self) -> Style {
        Style { italic: true, ..self }
    }

    pub const fn underline(self) -> Style {
        Style { underline: true, ..self }
    }

    pub const fn reverse(self) -> Style {
        Style { reverse: true, ..self }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub style: Style,
    pub text: String,
}

/// One row of the screen, or of the log.
pub type Line = Vec<Span>;

/// Every text that is shown becomes a span here, wherever it comes from, so it holds nothing a terminal would act on.
pub fn span(style: Style, text: impl Into<String>) -> Span {
    Span { style, text: visible(text.into()) }
}

/// `text` with its control characters as characters that can be seen: hidden, they could hide what is around them or
/// steer the terminal. A tab becomes spaces; a line break stays, for whoever lays the text out.
pub fn visible(text: String) -> String {
    if !text.chars().any(|c| c.is_control() && c != '\n') {
        return text;
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\n' => out.push(c),
            '\t' => out.push_str("    "),
            '\0'..='\x1f' => out.push(char::from_u32(0x2400 + u32::from(c)).unwrap_or(char::REPLACEMENT_CHARACTER)),
            '\x7f' => out.push('␡'),
            '\u{80}'..='\u{9f}' => out.push(char::REPLACEMENT_CHARACTER),
            _ => out.push(c),
        }
    }
    out
}

pub fn char_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

pub fn width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

pub fn line_width(line: &[Span]) -> usize {
    line.iter().map(|s| width(&s.text)).sum()
}

pub fn plain(line: &[Span]) -> String {
    line.iter().map(|s| s.text.as_str()).collect()
}

pub fn plain_lines(lines: &[Line]) -> String {
    lines.iter().map(|line| plain(line)).collect::<Vec<_>>().join("\n")
}

/// `text` with spaces after it up to `cells`.
pub fn pad(text: &str, cells: usize) -> String {
    format!("{text}{}", " ".repeat(cells.saturating_sub(width(text))))
}

/// `text` cut to `cells`, ending with … when cut.
pub fn fit(text: &str, cells: usize) -> String {
    if width(text) <= cells {
        return text.into();
    }
    let (mut out, mut used) = (String::new(), 0);
    for c in text.chars() {
        used += char_width(c);
        if used + 1 > cells {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

/// The characters of `text` that sit in cells `start..end`.
pub fn cells(text: &str, start: usize, end: usize) -> String {
    let mut col = 0;
    let mut inside = |c: &char| {
        let at = col;
        col += char_width(*c);
        start <= at && at < end
    };
    text.chars().filter(|c| inside(c)).collect()
}

/// `text` in lines of at most `most` cells, broken at spaces where there are some: what a person is asked about has to
/// be readable to its end, however narrow the window.
pub fn wrap(text: &str, most: usize) -> Vec<String> {
    let most = most.max(2); // a wide character has to fit
    let (mut lines, mut line) = (Vec::new(), String::new());
    for word in text.split(' ') {
        let mut word = word;
        while width(word) > most {
            let room = most.saturating_sub(width(&line) + usize::from(!line.is_empty()));
            let head = cells(word, 0, if room > 0 { room } else { 0 });
            // a wide character may straddle the end of the room
            let head = if width(&head) > room { head.chars().take(head.chars().count() - 1).collect() } else { head };
            if !line.is_empty() && !head.is_empty() {
                line.push(' ');
            }
            line.push_str(&head);
            lines.push(std::mem::take(&mut line));
            word = &word[head.len()..];
        }
        if !line.is_empty() && width(&line) + 1 + width(word) > most {
            lines.push(std::mem::replace(&mut line, word.into()));
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

/// `line` with the style of cells `start..end` changed: a selection, or a match.
pub fn restyle(line: &[Span], start: usize, end: usize, change: impl Fn(Style) -> Style) -> Line {
    let (mut out, mut col): (Line, usize) = (Vec::new(), 0);
    for part in line {
        for c in part.text.chars() {
            let style = if start <= col && col < end { change(part.style) } else { part.style };
            col += char_width(c);
            match out.last_mut() {
                Some(last) if last.style == style => last.text.push(c),
                _ => out.push(span(style, c)),
            }
        }
    }
    out
}

/// "8s", "1m 15s", "2h 05m".
pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_are_counted_in_cells() {
        assert_eq!((width("中文 a"), width("🎉"), width("e\u{301}")), (6, 2, 1));
        assert_eq!(pad("中", 4), "中  ");
        assert_eq!((fit("中文字", 5), fit("abc", 3), fit("abcd", 3)), ("中文…".into(), "abc".into(), "ab…".into()));
        assert_eq!(cells("a中b", 1, 3), "中");
    }

    #[test]
    fn text_wraps_at_spaces_and_long_words_where_the_line_ends() {
        assert_eq!(wrap(&format!("{} bb", "a".repeat(25)), 10), ["a".repeat(10), "a".repeat(10), "aaaaa bb".into()]);
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("", 7), [""]);
        let lines = wrap(&format!("x {}", "中".repeat(9)), 7);
        assert!(lines.iter().all(|l| width(l) <= 7), "{lines:?}");
        assert_eq!(lines.concat().matches('中').count(), 9);
    }

    #[test]
    fn a_part_of_a_line_is_restyled() {
        let line = vec![span(Style::PLAIN, "a中b"), span(Style::PLAIN.bold(), "cd")];
        let marked = restyle(&line, 1, 5, Style::reverse);
        assert_eq!(marked.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(), ["a", "中b", "c", "d"]);
        assert!(marked[1].style.reverse && marked[2].style.reverse && marked[2].style.bold && !marked[3].style.reverse);
    }

    #[test]
    fn times_are_short() {
        assert_eq!([8.9, 75.0, 7500.0].map(duration), ["8s", "1m 15s", "2h 05m"]);
    }
}
