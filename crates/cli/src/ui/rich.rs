//! Text whose colours are named by what they mean: it is drawn at the width and in the palette of the moment, again
//! whenever one of them changes.

use super::palette::Palette;
use super::text::{char_width, line_width, span, width, Line, Style};
use regex::Regex;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ink {
    #[default]
    Plain,
    Bold,
    Dim,
    DimItalic,
    DimBold,
    Rule,
    Accent,
    AccentBold,
    Shell,
    ShellBold,
    Ok,
    Err,
    Warn,
}

impl Ink {
    pub fn style(self, p: &Palette) -> Style {
        match self {
            Ink::Plain => Style::PLAIN,
            Ink::Bold => Style::PLAIN.bold(),
            Ink::Dim => p.dim(),
            Ink::DimItalic => p.dim().italic(),
            Ink::DimBold => p.dim().bold(),
            Ink::Rule => p.rule(),
            Ink::Accent => p.accent(),
            Ink::AccentBold => p.accent().bold(),
            Ink::Shell => p.shell(),
            Ink::ShellBold => p.shell().bold(),
            Ink::Ok => p.ok(),
            Ink::Err => p.err(),
            Ink::Warn => p.warn(),
        }
    }
}

/// Pieces of text one after another; a line break is a `\n` in one of them.
pub type Rich = Vec<(Ink, String)>;

pub fn rich(ink: Ink, text: impl Into<String>) -> Rich {
    vec![(ink, text.into())]
}

/// `text` in the colours of `p`, a row for each of its lines.
pub fn paint(text: &Rich, p: &Palette) -> Vec<Line> {
    let mut rows: Vec<Line> = vec![Vec::new()];
    for (ink, part) in text {
        for (i, piece) in part.split('\n').enumerate() {
            if i > 0 {
                rows.push(Vec::new());
            }
            if !piece.is_empty() {
                rows.last_mut().expect("there is a row").push(span(ink.style(p), piece));
            }
        }
    }
    rows
}

/// `text` on one row.
pub fn paint_row(text: &Rich, p: &Palette) -> Line {
    text.iter().filter(|(_, part)| !part.is_empty()).map(|(ink, part)| span(ink.style(p), part.as_str())).collect()
}

/// Where a line may be broken: at spaces, and between any two characters of Chinese or Japanese, which has none. There
/// closing punctuation stays with the character before it and opening punctuation with the one after, so that a line
/// never starts with "，" or ends with "（".
static WORD: LazyLock<Regex> = LazyLock::new(|| {
    let cjk = r"\x{2e80}-\x{2fff}\x{3040}-\x{30ff}\x{3100}-\x{31ff}\x{3400}-\x{4dbf}\x{4e00}-\x{9fff}\x{ac00}-\x{d7af}\x{f900}-\x{faff}";
    let (open, close) = ("（「『【《〈〔［｛“‘", "，。、；：！？）」』】》〉〕］｝”’…—·％");
    let form = format!(r"\s*(?:[{open}]*[{cjk}][{close}]*|[{open}{close}]+|[^\s{cjk}{open}{close}]+[{close}]*)\s*|\s+");
    Regex::new(&form).expect("a valid pattern")
});

/// One line of styled text in rows of at most `most` cells. Spaces at the end of a row are left out.
pub fn wrap_line(line: &[super::text::Span], most: usize) -> Vec<Line> {
    let most = most.max(2);
    if line_width(line) <= most {
        return vec![line.to_vec()];
    }
    let styles: Vec<(Style, char)> = line.iter().flat_map(|s| s.text.chars().map(|c| (s.style, c))).collect();
    let text: String = styles.iter().map(|(_, c)| *c).collect();
    let mut rows: Vec<Vec<(Style, char)>> = vec![Vec::new()];
    let (mut used, mut at) = (0, 0);
    for word in WORD.find_iter(&text) {
        let word = word.as_str();
        let size = width(word.trim_end());
        if used > 0 && used + size > most {
            rows.push(Vec::new());
            used = 0;
        }
        for c in word.chars() {
            let cells = char_width(c);
            if used + cells > most && !c.is_whitespace() {
                rows.push(Vec::new());
                used = 0;
            }
            rows.last_mut().expect("there is a row").push(styles[at]);
            used += cells;
            at += 1;
        }
    }
    let spans = |row: Vec<(Style, char)>| {
        let end = row.iter().rposition(|(style, c)| !c.is_whitespace() || style.bg.is_some()).map_or(0, |i| i + 1);
        let mut out: Line = Vec::new();
        for (style, c) in &row[..end] {
            match out.last_mut() {
                Some(last) if last.style == *style => last.text.push(*c),
                _ => out.push(span(*style, *c)),
            }
        }
        out
    };
    rows.into_iter().map(spans).collect()
}

pub fn wrap_lines(lines: &[Line], most: usize) -> Vec<Line> {
    lines.iter().flat_map(|line| wrap_line(line, most)).collect()
}

fn blank(line: &Line) -> bool {
    line.iter().all(|s| s.text.trim().is_empty() && s.style.bg.is_none())
}

/// `rows` beside `mark` (before the first) and `rest` (before the others), without empty rows at either end.
pub fn beside(mark: &Line, rest: &Line, rows: Vec<Line>) -> Vec<Line> {
    let from = rows.iter().position(|row| !blank(row)).unwrap_or(rows.len());
    let to = rows.iter().rposition(|row| !blank(row)).map_or(from, |i| i + 1);
    let kept: Vec<Line> = if from == to { vec![Vec::new()] } else { rows[from..to].to_vec() };
    let lead = |i: usize| if i == 0 { mark } else { rest };
    kept.into_iter().enumerate().map(|(i, row)| [lead(i).clone(), row].concat()).collect()
}

/// `text` wrapped beside `mark`, with `rest` before its other rows.
pub fn gutter(mark: &Rich, rest: &Rich, text: &Rich, columns: usize, p: &Palette) -> Vec<Line> {
    let mark = paint_row(mark, p);
    let room = columns.saturating_sub(line_width(&mark)).max(10);
    beside(&mark, &paint_row(rest, p), wrap_lines(&paint(text, p), room))
}

/// Rows of two columns: names as wide as they are, and what is said about them, wrapped.
pub fn grid(rows: &[(Rich, Rich)], gap: usize, columns: usize, p: &Palette) -> Vec<Line> {
    let size = |text: &Rich| text.iter().map(|(_, part)| width(part)).sum::<usize>();
    let name = rows.iter().map(|(name, _)| size(name)).max().unwrap_or(0) + gap;
    let mut out = Vec::new();
    for (left, right) in rows {
        let mut mark = paint_row(left, p);
        mark.push(span(Style::PLAIN, " ".repeat(name - size(left))));
        let rest = vec![span(Style::PLAIN, " ".repeat(name))];
        let rows = wrap_lines(&paint(right, p), columns.saturating_sub(name).max(10));
        out.extend(beside(&mark, &rest, rows));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::{plain, plain_lines};
    use super::*;

    fn wrapped(text: &str, most: usize) -> Vec<String> {
        wrap_line(&[span(Style::PLAIN, text)], most).iter().map(|line| plain(line)).collect()
    }

    #[test]
    fn lines_break_at_spaces_and_between_cjk_characters() {
        assert_eq!(wrapped("one two  three", 8), ["one two", "three"]);
        assert_eq!(wrapped("abcdefghij kl", 4), ["abcd", "efgh", "ij", "kl"]);
        assert_eq!(wrapped("fix 这个问题，然后（再）测试", 10), ["fix 这个问", "题，然后", "（再）测试"]);
        assert_eq!(wrapped("  indented text", 12), ["  indented", "text"]);
        assert_eq!(wrapped("    ", 2), [""]);
    }

    #[test]
    fn styles_survive_a_wrap() {
        let line = [span(Style::PLAIN, "one "), span(Style::PLAIN.bold(), "two three")];
        let rows = wrap_line(&line, 7);
        assert!(rows[0][1].style.bold && rows[1] == [span(Style::PLAIN.bold(), "three")]);
    }

    #[test]
    fn text_stands_beside_its_mark() {
        let (mark, rest) = (rich(Ink::Rule, " ├─ "), rich(Ink::Rule, " │  "));
        let rows = gutter(&mark, &rest, &rich(Ink::Dim, "\none two\nthree four\n\n"), 14, &DARK);
        assert_eq!(plain_lines(&rows), " ├─ one two\n │  three four");
        assert_eq!(plain_lines(&gutter(&mark, &rest, &rich(Ink::Dim, ""), 14, &DARK)), " ├─ ");
    }

    #[test]
    fn a_grid_lines_up() {
        let row = |a: &str, b: &str| (rich(Ink::Accent, a), rich(Ink::Dim, b));
        let rows = grid(&[row("a", "one two three"), row("中文", "x")], 2, 16, &DARK);
        assert_eq!(plain_lines(&rows), "a     one two\n      three\n中文  x");
    }
}
