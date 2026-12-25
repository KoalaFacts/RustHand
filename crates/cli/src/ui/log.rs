//! Everything the session shows above the input. What was printed is kept as what it is, not as rows, so that all of
//! it can be drawn again at another width or in other colours, and one part when it changes.

use super::palette::Palette;
use super::rich::Ink;
use super::text::{cells, char_width, plain, restyle, span, width, Line, Style};
use regex::Regex;
use std::sync::LazyLock;
use std::time::Instant;

/// What decides how a print looks.
#[derive(Clone, Copy)]
pub struct Look<'a> {
    pub columns: usize,
    pub p: &'a Palette,
    /// Ctrl-O: every command with its whole output.
    pub expanded: bool,
}

pub trait Print {
    fn rows(&self, look: &Look) -> Vec<Line>;

    /// A message of the person's, which Alt-↑ and Alt-↓ move between.
    fn message(&self) -> bool {
        false
    }
}

impl<F: Fn(&Look) -> Vec<Line>> Print for F {
    fn rows(&self, look: &Look) -> Vec<Line> {
        self(look)
    }
}

/// A place in the log: a row, and a cell in it.
type Place = (usize, usize);

pub struct Log<B> {
    prints: Vec<B>,
    /// The row each print starts on.
    starts: Vec<usize>,
    rows: Vec<Line>,
    columns: usize,
    palette: &'static Palette,
    expanded: bool,
    /// Rows scrolled back from the newest.
    offset: usize,
    /// The first row shown and how many, as last drawn.
    top: usize,
    height: usize,
    /// Where a drag started, and where it is.
    selection: Option<(Place, Place)>,
    pressed: Option<(Instant, Place)>,
    /// Ctrl-F: what is marked wherever it is shown, and the match moved to last.
    query: String,
    found: Option<Place>,
}

impl<B: Print> Log<B> {
    pub fn new(columns: usize, palette: &'static Palette) -> Log<B> {
        Log {
            prints: Vec::new(),
            starts: Vec::new(),
            rows: Vec::new(),
            columns,
            palette,
            expanded: false,
            offset: 0,
            top: 0,
            height: 20,
            selection: None,
            pressed: None,
            query: String::new(),
            found: None,
        }
    }

    pub fn columns(&self) -> usize {
        self.columns
    }

    pub fn palette(&self) -> &'static Palette {
        self.palette
    }

    pub fn expanded(&self) -> bool {
        self.expanded
    }

    pub fn rows(&self) -> &[Line] {
        &self.rows
    }

    pub fn scrolled(&self) -> bool {
        self.offset > 0
    }

    fn look(&self) -> Look<'static> {
        Look { columns: self.columns, p: self.palette, expanded: self.expanded }
    }

    // ---- printing --------------------------------------------------------------------------------------------------- //
    /// The place of the next print, for `drop_from`.
    pub fn next(&self) -> usize {
        self.prints.len()
    }

    /// Returns the print's place, for `change`.
    pub fn print(&mut self, print: B) -> usize {
        let rows = print.rows(&self.look());
        if self.offset > 0 {
            self.offset += rows.len(); // reading earlier output: keep it where it is
        }
        self.starts.push(self.rows.len());
        self.rows.extend(rows);
        self.prints.push(print);
        self.prints.len() - 1
    }

    fn end(&self, print: usize) -> usize {
        self.starts.get(print + 1).copied().unwrap_or(self.rows.len())
    }

    /// Change a print and draw it again where it is.
    pub fn change(&mut self, print: usize, change: impl FnOnce(&mut B)) {
        let Some(changed) = self.prints.get_mut(print) else { return };
        change(changed);
        let rows = self.prints[print].rows(&self.look());
        let (from, to) = (self.starts[print], self.end(print));
        let (before, after) = (to - from, rows.len());
        if self.rows[from..to] == rows[..] {
            return;
        }
        if self.offset > 0 {
            self.offset = (self.offset + after).saturating_sub(before);
        }
        self.rows.splice(from..to, rows);
        for start in &mut self.starts[print + 1..] {
            *start = *start + after - before;
        }
    }

    /// Take every print from this one on off the screen: the part of a reply a cut connection left, before the retry
    /// writes the reply again.
    pub fn drop_from(&mut self, print: usize) {
        if let Some(row) = self.starts.get(print).copied() {
            self.offset = self.offset.saturating_sub(self.rows.len() - row);
            self.rows.truncate(row);
            self.starts.truncate(print);
            self.prints.truncate(print);
        }
    }

    pub fn clear(&mut self) {
        self.drop_from(0);
        (self.offset, self.selection) = (0, None);
    }

    fn draw_all(&mut self) {
        // while scrolled back, the print at the top of the pane stays there
        let anchor = self.starts.iter().rposition(|start| *start <= self.top).filter(|_| self.offset > 0);
        let within = anchor.map(|print| self.top - self.starts[print]);
        let look = self.look();
        self.rows.clear();
        self.starts.clear();
        for print in &self.prints {
            self.starts.push(self.rows.len());
            self.rows.extend(print.rows(&look));
        }
        if let (Some(print), Some(within)) = (anchor, within) {
            let last = self.end(print).saturating_sub(1).max(self.starts[print]);
            self.show((self.starts[print] + within).min(last), 0);
        }
    }

    pub fn set_columns(&mut self, columns: usize) {
        if columns != self.columns {
            self.columns = columns;
            self.selection = None;
            self.draw_all();
        }
    }

    pub fn set_palette(&mut self, palette: &'static Palette) {
        if *palette != *self.palette {
            self.palette = palette;
            self.draw_all();
        }
    }

    /// Ctrl-O, which shows the newest rows.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.newest();
        self.selection = None;
        self.draw_all();
    }

    // ---- showing ---------------------------------------------------------------------------------------------------- //
    /// The rows a pane this high shows.
    pub fn view(&mut self, height: usize) -> Vec<Line> {
        self.height = height;
        self.offset = self.offset.min(self.rows.len().saturating_sub(height));
        let end = self.rows.len() - self.offset;
        self.top = end.saturating_sub(height);
        let selected = self.ordered();
        let mut out: Vec<Line> = (self.top..end)
            .map(|n| {
                let mut row = self.rows[n].clone();
                for start in matches(&plain(&row), &self.query) {
                    let current = self.found == Some((n, start));
                    let p = self.palette;
                    let mark = match current {
                        true => Style::fg(p.band).on(p.accent).bold(),
                        false => p.warn().on(p.band).underline(),
                    };
                    row = restyle(&row, start, start + width(&self.query), |_| mark);
                }
                if let Some((from, to)) = selected.filter(|(from, to)| from.0 <= n && n <= to.0) {
                    let start = if n == from.0 { from.1 } else { 0 };
                    row = restyle(&row, start, if n == to.0 { to.1 } else { usize::MAX }, Style::reverse);
                }
                row
            })
            .collect();
        if let Some(last) = out.last_mut().filter(|_| self.offset > 0) {
            let note = format!("  ↓ {} newer lines · scroll down, PgDn or End", self.offset);
            *last = vec![span(Ink::Dim.style(self.palette), super::text::fit(&note, self.columns))];
        }
        out
    }

    /// Up above zero.
    pub fn scroll(&mut self, rows: isize) {
        self.offset = self.offset.saturating_add_signed(rows).min(self.rows.len());
    }

    /// By pages, up below zero as `Act::Scroll` says it.
    pub fn page(&mut self, pages: isize) {
        self.scroll(-pages * self.height.saturating_sub(2).max(1) as isize);
    }

    pub fn newest(&mut self) {
        self.offset = 0;
    }

    /// Scroll so that log row `row` is on the pane's row `at`, as far as the log goes.
    fn show(&mut self, row: usize, at: usize) {
        self.offset = (self.rows.len() + at).saturating_sub(row + self.height);
    }

    /// Scroll to the start of the person's message before (`step` below zero) or after the one at the top of the pane;
    /// past the last one, to the newest rows. False when there is none that way.
    pub fn to_message(&mut self, step: isize) -> bool {
        let top = self.rows.len().saturating_sub(self.offset + self.height);
        let mut starts = self.prints.iter().zip(&self.starts).filter(|(print, _)| print.message()).map(|(_, row)| *row);
        let next = if step < 0 { starts.rfind(|row| *row < top) } else { starts.find(|row| *row > top) };
        match next {
            Some(row) => self.show(row, 0),
            None if step > 0 && self.offset > 0 => self.newest(),
            None => return false,
        }
        true
    }

    // ---- Ctrl-F ----------------------------------------------------------------------------------------------------- //
    /// Mark `query` everywhere and scroll to a match: the one moved to last while it still matches (as more is typed),
    /// else the nearest above it (`step` -1, as `less` searches up a log read from its end) or below it (+1). From the
    /// newest rows at first; at either end it goes round. Returns which match, and how many there are.
    pub fn search(&mut self, query: &str, step: isize) -> (usize, usize) {
        self.query = query.into();
        let hits: Vec<Place> = (self.rows.iter().enumerate())
            .flat_map(|(n, row)| matches(&plain(row), query).into_iter().map(move |at| (n, at)))
            .collect();
        let here = self.found.unwrap_or((usize::MAX, 0));
        let pick = match hits.binary_search(&here) {
            _ if hits.is_empty() => {
                self.found = None;
                return (0, 0);
            }
            Ok(same) if step == 0 => same,
            Ok(i) | Err(i) if step <= 0 => i.checked_sub(1).unwrap_or(hits.len() - 1),
            Ok(i) => (i + 1) % hits.len(),
            Err(i) => i % hits.len(),
        };
        self.found = Some(hits[pick]);
        self.show(hits[pick].0, (self.height / 2).saturating_sub(1));
        (pick + 1, hits.len())
    }

    pub fn end_search(&mut self) {
        self.query.clear();
        self.found = None;
    }

    // ---- selecting with the mouse ------------------------------------------------------------------------------------- //
    fn ordered(&self) -> Option<(Place, Place)> {
        self.selection.filter(|(a, b)| a != b).map(|(a, b)| (a.min(b), a.max(b)))
    }

    /// The button went down on a row and column of the pane; the second time, on a word.
    pub fn press(&mut self, row: usize, column: usize) {
        static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w./~:@%+=-]+").expect("a valid pattern"));
        let at = (self.top + row, column);
        let double = self.pressed.is_some_and(|(when, place)| place == at && when.elapsed().as_secs_f64() < 0.4);
        self.pressed = Some((Instant::now(), at));
        self.selection = Some((at, at));
        if let Some(text) = self.rows.get(at.0).filter(|_| double).map(|row| plain(row)) {
            let place = |i: usize| width(&text[..i]);
            let word = WORD.find_iter(&text).map(|m| (place(m.start()), place(m.end())));
            if let Some((from, to)) = word.into_iter().find(|(from, to)| (*from..*to).contains(&column)) {
                self.selection = Some(((at.0, from), (at.0, to)));
            }
        }
    }

    pub fn drag(&mut self, row: usize, column: usize) {
        let Some((from, _)) = self.selection else { return };
        // at an edge, the log scrolls under the drag
        if row == 0 && self.top > 0 {
            self.offset += 1;
        } else if row + 1 >= self.height && self.offset > 0 {
            self.offset -= 1;
        }
        self.selection = Some((from, (self.top + row.min(self.height.saturating_sub(1)), column)));
    }

    /// The button is up: what was selected, to copy.
    pub fn release(&mut self) -> Option<String> {
        let text = self.selected();
        if text.is_none() {
            self.selection = None;
        }
        text
    }

    fn selected(&self) -> Option<String> {
        // the thread beside the text is not part of it
        static GUTTER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^ (?:[├╰]─ |│ {0,2}| › )").expect("a valid pattern"));
        let (from, to) = self.ordered()?;
        let last = to.0.min(self.rows.len().checked_sub(1)?);
        let lines: Vec<String> = (from.0..=last)
            .map(|n| {
                let text = plain(&self.rows[n]);
                let gutter = GUTTER.find(&text).map_or(0, |m| width(m.as_str()));
                let start = if n == from.0 { from.1 } else { 0 };
                let end = if n == to.0 { to.1 } else { usize::MAX };
                cells(&text, start.max(gutter), end).trim_end().to_string()
            })
            .collect();
        let indent = |line: &&String| line.len() - line.trim_start_matches(' ').len();
        let shared = lines.iter().filter(|line| !line.is_empty()).map(|line| indent(&line)).min().unwrap_or(0);
        let shared = if lines.len() > 1 { shared } else { 0 };
        let text = lines.iter().map(|line| line.get(shared..).unwrap_or_default()).collect::<Vec<_>>().join("\n");
        Some(text).filter(|text| !text.is_empty())
    }
}

/// The cells where `query` starts in `text`, whatever its case.
fn matches(text: &str, query: &str) -> Vec<usize> {
    let low = |c: char| c.to_lowercase().next().unwrap_or(c);
    let query: Vec<char> = query.chars().map(low).collect();
    let text: Vec<char> = text.chars().collect();
    let (mut out, mut at, mut column) = (Vec::new(), 0, 0);
    while !query.is_empty() && at + query.len() <= text.len() {
        let found = text[at..at + query.len()].iter().zip(&query).all(|(a, b)| low(*a) == *b);
        if found {
            out.push(column);
        }
        for c in &text[at..at + if found { query.len() } else { 1 }] {
            column += char_width(*c);
            at += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::palette::{DARK, LIGHT};
    use super::super::rich::{gutter, rich};
    use super::super::text::plain_lines;
    use super::*;

    /// Text, and whether it is a message of the person's.
    struct Said(String, bool);

    impl Print for Said {
        fn rows(&self, look: &Look) -> Vec<Line> {
            let mark = rich(Ink::Rule, if self.1 { " › " } else { " │  " });
            gutter(&mark, &rich(Ink::Rule, " │  "), &rich(Ink::Plain, self.0.as_str()), look.columns, look.p)
        }

        fn message(&self) -> bool {
            self.1
        }
    }

    fn log(rows: impl IntoIterator<Item = (String, bool)>) -> Log<Said> {
        let mut log = Log::new(80, &DARK);
        for (text, message) in rows {
            log.print(Said(text, message));
        }
        log
    }

    fn top(log: &mut Log<Said>) -> String {
        plain(&log.view(10)[0])
    }

    #[test]
    fn scrolling_back_stays_in_place_while_more_is_printed() {
        let mut log = log((0..50).map(|i| (format!("row {i}"), false)));
        assert_eq!(top(&mut log), " │  row 40");
        log.page(-1);
        assert_eq!(top(&mut log), " │  row 32");
        assert!(plain_lines(&log.view(10)).ends_with("↓ 8 newer lines · scroll down, PgDn or End"));
        log.print(Said("more\nand more".into(), false));
        log.change(49, |said| said.0 += "\nchanged");
        assert_eq!(top(&mut log), " │  row 32");
        log.set_columns(20);
        log.set_palette(&LIGHT);
        assert_eq!(top(&mut log), " │  row 32");
        log.drop_from(50);
        assert!(top(&mut log) == " │  row 32" && log.rows().len() == 51);
        log.scroll(-100);
        assert!(!log.scrolled());
        log.scroll(1000);
        assert_eq!(top(&mut log), " │  row 0");
        log.clear();
        assert!(log.view(10).is_empty());
    }

    #[test]
    fn a_resize_keeps_the_print_at_the_top() {
        let long = "word ".repeat(30);
        let mut log = log((0..20).map(|i| (format!("{i}: {long}"), false)));
        log.scroll(17);
        log.view(10);
        let start = log.starts.iter().rposition(|s| *s <= log.top).unwrap();
        log.set_columns(40);
        log.view(10);
        assert_eq!(log.starts.iter().rposition(|s| *s <= log.top).unwrap(), start);
    }

    #[test]
    fn a_search_goes_up_from_the_newest_and_round() {
        let text = |i: usize| format!("row {i}{}", if [3, 12, 25].contains(&i) { " 中Needle" } else { "" });
        let mut log = log((0..30).map(|i| (text(i), false)));
        log.view(10);
        assert_eq!(log.search("n", 0), (3, 3));
        assert_eq!(log.search("needle", 0), (3, 3));
        assert_eq!(log.found, Some((25, 13)));
        assert_eq!([-1, -1, -1, 1].map(|step| log.search("needle", step).0), [2, 1, 3, 1]);
        let shown = log.view(10);
        assert!(shown.iter().flatten().any(|s| s.text == "Needle" && s.style.bg == Some(DARK.accent)));
        log.end_search();
        assert_eq!(log.search("nothing here", 0), (0, 0));
        assert!(log.view(10).iter().flatten().all(|s| s.style.bg.is_none()));
    }

    #[test]
    fn alt_up_and_down_move_between_messages() {
        let mut log = log((0..4).flat_map(|i| {
            std::iter::once((format!("question {i}"), true)).chain((0..12).map(move |j| (format!("{i}.{j}"), false)))
        }));
        log.view(10);
        assert!(log.to_message(-1) && top(&mut log) == " › question 3");
        assert!(log.to_message(-1) && top(&mut log) == " › question 2");
        assert!(log.to_message(1) && top(&mut log) == " › question 3");
        assert!(log.to_message(1) && !log.scrolled() && !log.to_message(1));
        while log.to_message(-1) {}
        assert_eq!(top(&mut log), " › question 0");
    }

    #[test]
    fn a_drag_copies_the_text_not_the_thread_and_a_double_click_takes_a_word() {
        let mut log = log([("fn main() {\n    run src/a.rs now\n}".into(), false), ("last".into(), false)]);
        log.view(10);
        log.press(0, 0);
        log.drag(2, 5);
        assert_eq!(log.release().unwrap(), "fn main() {\n    run src/a.rs now\n}");
        assert!(log.view(10)[1].iter().all(|s| s.style.reverse));
        log.press(3, 6);
        assert_eq!(log.release(), None);
        log.press(1, 14);
        log.release();
        log.press(1, 14);
        assert_eq!(log.release().unwrap(), "src/a.rs");
        log.press(3, 5);
        log.drag(3, 99);
        assert_eq!(log.release().unwrap(), "ast");
    }
}
