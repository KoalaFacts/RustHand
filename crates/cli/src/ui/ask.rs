//! Questions that take the input's place: a list to pick from, a line to type, and waiting for something.

use super::area::{typed, View};
use super::buffer::Buffer;
use super::palette::Palette;
use super::render::plain_line;
use super::text::{duration, fit, line_width, pad, span, width, wrap, Line, Style};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Instant;

const ROWS: usize = 10;
/// A list this short is shown whole, wrapped if need be.
const SHORT: usize = 6;
/// Beside labels longer than this, details drift too far.
const LABEL: usize = 36;
/// Of a running command's output.
const TAIL_LINES: usize = 5;
/// A pen going round, for something being waited for.
const SPIN: [char; 6] = ['◜', '◠', '◝', '◞', '◡', '◟'];

/// What a key did to a question.
pub enum Answer<T> {
    /// It is still open.
    Open,
    /// Esc.
    Cancelled,
    Given(T),
}

/// A choice: its label, and a detail beside it.
pub type Row = (String, String);

pub fn row(label: impl Into<String>, detail: impl Into<String>) -> Row {
    (label.into(), detail.into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    Row(usize),
    /// What was typed, taken as it is.
    Typed(String),
    /// One of the picker's own keys, and the row it was on.
    Action(char, Option<usize>),
}

/// An arrow-key list: ↑ and ↓ move, Enter picks, Esc cancels, typing filters.
#[derive(Default)]
pub struct Picker {
    pub title: String,
    pub subtitle: String,
    pub rows: Vec<Row>,
    pub at: usize,
    pub filterable: bool,
    /// Offers what was typed as a row of its own when no label is exactly it: its label, with {} for the text, and its
    /// detail.
    pub typed: Option<(&'static str, &'static str)>,
    /// Letters that with Ctrl end the question, and what to say about them.
    pub actions: &'static str,
    pub keys: String,
    pub(super) filter: String,
}

impl Picker {
    pub fn new(title: &str, rows: Vec<Row>) -> Picker {
        Picker { title: title.into(), rows, filterable: true, ..Picker::default() }
    }

    fn offered(&self) -> Option<Row> {
        let text = self.filter.trim();
        let (label, detail) = self.typed.filter(|_| !text.is_empty())?;
        let known = self.rows.iter().any(|(label, _)| label == text);
        (!known).then(|| (label.replace("{}", text), detail.into()))
    }

    /// The rows that fit the filter; one past the last is what was typed.
    fn shown(&self) -> Vec<usize> {
        let filter = self.filter.to_lowercase();
        let fits =
            |(label, detail): &Row| label.to_lowercase().contains(&filter) || detail.to_lowercase().contains(&filter);
        let mut shown: Vec<usize> = (0..self.rows.len()).filter(|i| fits(&self.rows[*i])).collect();
        shown.extend(self.offered().map(|_| self.rows.len()));
        shown
    }

    pub fn key(&mut self, key: &KeyEvent) -> Answer<Pick> {
        let shown = self.shown();
        let ctrl = match key.code {
            KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) && typed(key).is_none() => Some(c),
            _ => None,
        };
        let on = shown.iter().position(|i| *i == self.at);
        if let Some(c) = ctrl.filter(|c| self.actions.contains(*c)) {
            let row = on.map(|_| self.at).filter(|at| *at < self.rows.len());
            return Answer::Given(Pick::Action(c, row));
        }
        let step: isize = match key.code {
            KeyCode::Up => -1,
            KeyCode::Down => 1,
            KeyCode::PageUp => -(ROWS as isize),
            KeyCode::PageDown => ROWS as isize,
            _ => match ctrl {
                Some('p') => -1,
                Some('n') => 1,
                Some('c' | 'd') => return Answer::Cancelled,
                _ => 0,
            },
        };
        if step != 0 && !shown.is_empty() {
            self.at = shown[on.unwrap_or(0).saturating_add_signed(step).min(shown.len() - 1)];
            return Answer::Open;
        }
        match key.code {
            KeyCode::Esc => return Answer::Cancelled,
            KeyCode::Enter => {
                let Some(at) = on.map(|_| self.at).or(shown.first().copied()) else { return Answer::Cancelled };
                return Answer::Given(match at < self.rows.len() {
                    true => Pick::Row(at),
                    false => Pick::Typed(self.filter.trim().into()),
                });
            }
            KeyCode::Backspace => drop(self.filter.pop()),
            _ => {
                if let Some(c) = typed(key).filter(|_| self.filterable) {
                    self.filter.push(c);
                }
            }
        }
        if let Some(first) = self.shown().first().filter(|_| !self.shown().contains(&self.at)) {
            self.at = *first;
        }
        Answer::Open
    }

    pub fn paste(&mut self, text: &str) {
        if self.filterable {
            let line = text.lines().next().unwrap_or_default();
            line.chars().filter(|c| !c.is_control()).for_each(|c| self.filter.push(c));
        }
    }

    /// The question, what it is about, the rows (the chosen one marked, in the accent, on a band) and the keys. A short
    /// list is read whole: its labels wrap, and details that do not fit beside them (or would sit far from a short
    /// label) go under them. A long list keeps a row each and cuts what does not fit.
    pub fn draw(&self, columns: usize, height: usize, p: &Palette) -> View {
        let mut all = self.rows.clone();
        all.extend(self.offered());
        let shown = self.shown();
        let mut hint = "↑↓ move · enter select · esc cancel".to_string();
        if !self.keys.is_empty() {
            hint += &format!(" · {}", self.keys);
        }
        match (self.filterable, self.filter.is_empty()) {
            (true, true) => hint += " · type to filter",
            (true, false) => hint += &format!(" · filter: {}", self.filter),
            _ => {}
        }
        let mut rows = self.whole(&all, &shown, columns, p);
        rows.push(Vec::new());
        rows.push(vec![span(p.dim(), format!(" {}", fit(&hint, columns.saturating_sub(2).max(8))))]);
        if rows.len() > height {
            rows = self.compact(&all, &shown, columns, height, p);
            rows.push(vec![span(p.dim(), format!(" {}", fit(&hint, columns.saturating_sub(2).max(1))))]);
        }
        View { cursor: (rows.len(), 0), rows }
    }

    fn whole(&self, all: &[Row], shown: &[usize], columns: usize, p: &Palette) -> Vec<Line> {
        let room = columns.saturating_sub(2).max(8);
        let mut out = vec![vec![span(Style::PLAIN.bold(), format!(" {}", fit(&self.title, room)))]];
        let about = self.subtitle.lines().flat_map(|line| wrap(line.trim(), room));
        out.extend(about.map(|line| vec![span(p.dim(), format!(" {line}"))]));
        out.push(Vec::new());
        if shown.is_empty() {
            out.push(vec![span(p.dim(), "   nothing matches")]);
        }
        let at = shown.iter().position(|i| *i == self.at).unwrap_or(0);
        let start = at.saturating_sub(ROWS / 2).min(shown.len().saturating_sub(ROWS));
        let room = columns.saturating_sub(4).max(12); // after the mark, and a cell free at the right edge
        let widest = |part: fn(&Row) -> &str| shown.iter().map(|i| width(part(&all[*i]))).max().unwrap_or(0);
        let (longest, details) = (widest(|row| &row.0), widest(|row| &row.1));
        let short = all.len() <= SHORT;
        let stacked = details > 0 && short && (longest + 2 + details > room || longest > LABEL);
        let label_width = longest.min(if stacked || details == 0 { room } else { room.saturating_sub(14).max(10) });
        let detail_width = if stacked { 0 } else { details.min(room.saturating_sub(label_width + 2)) };
        for &i in shown.iter().skip(start).take(ROWS) {
            let on = i == self.at;
            let (label, detail) = &all[i];
            let band = |style: Style| if on { style.on(p.band) } else { style };
            let name = band(if on { p.accent().bold() } else { Style::PLAIN });
            let about = band(if on { p.accent() } else { p.dim() });
            let fill = |mut line: Line| {
                if on {
                    line.push(span(band(Style::PLAIN), " ".repeat(columns.saturating_sub(line_width(&line)))));
                }
                line
            };
            let labels = if short { wrap(label, label_width) } else { vec![fit(label, label_width)] };
            for (n, part) in labels.iter().enumerate() {
                let mark = if on && n == 0 { " ❯ " } else { "   " };
                let mut line = vec![span(band(p.accent()), mark), span(name, pad(part, label_width))];
                if n == 0 && detail_width > 0 {
                    line.push(span(about, format!("  {}", pad(&fit(detail, detail_width), detail_width))));
                }
                out.push(fill(line));
            }
            if stacked && !detail.is_empty() {
                let parts = wrap(detail, room - 2);
                out.extend(parts.iter().map(|part| fill(vec![span(about, format!("     {part}"))])));
            }
        }
        if shown.len() > ROWS {
            out.push(vec![span(p.dim(), format!("   {} of {}", at + 1, shown.len()))]);
        }
        out
    }

    /// For a terminal too low for all of it: the selected choice and the keys stay visible.
    fn compact(&self, all: &[Row], shown: &[usize], columns: usize, height: usize, p: &Palette) -> Vec<Line> {
        let room = columns.saturating_sub(2).max(1);
        let mut out = vec![vec![span(Style::PLAIN.bold(), format!(" {}", fit(&self.title, room)))]];
        if !self.subtitle.is_empty() && height >= 6 {
            let about = self.subtitle.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push(vec![span(p.dim(), format!(" {}", fit(&about, room)))]);
        }
        let count = height.saturating_sub(out.len() + 2).max(1);
        let at = shown.iter().position(|i| *i == self.at).unwrap_or(0);
        let start = at.saturating_sub(count / 2).min(shown.len().saturating_sub(count));
        for &i in shown.iter().skip(start).take(count) {
            let (mark, style) = if i == self.at { (" ❯ ", p.accent().bold()) } else { ("   ", Style::PLAIN) };
            out.push(vec![span(p.accent(), mark), span(style, fit(&all[i].0, columns.saturating_sub(4).max(1)))]);
        }
        let on = if shown.is_empty() { 0 } else { at + 1 };
        out.push(vec![span(p.dim(), format!(" {on} of {}", shown.len()))]);
        out
    }
}

/// A line to type. A hidden one is shown as dots, its spaces dropped, as a key's are; it is held here only.
pub struct Entry {
    title: String,
    subtitle: String,
    hidden: bool,
    text: Buffer,
}

impl Entry {
    pub fn new(title: &str, subtitle: &str, offered: &str, hidden: bool) -> Entry {
        let mut text = Buffer::new(None);
        text.reset(offered);
        Entry { title: title.into(), subtitle: subtitle.into(), hidden, text }
    }

    pub fn key(&mut self, key: &KeyEvent) -> Answer<String> {
        let ctrl = key.modifiers == KeyModifiers::CONTROL;
        match key.code {
            KeyCode::Esc => return Answer::Cancelled,
            KeyCode::Char('c' | 'd') if ctrl => return Answer::Cancelled,
            KeyCode::Enter => {
                let text = match self.hidden {
                    true => self.text.text().split_whitespace().collect(),
                    false => self.text.text().trim().to_string(),
                };
                return if text.is_empty() { Answer::Cancelled } else { Answer::Given(text) };
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Tab => {}
            _ => _ = super::area::edit(&mut self.text, key),
        }
        Answer::Open
    }

    pub fn paste(&mut self, text: &str) {
        // a copied key often brings a line break along
        let words: Vec<&str> = text.split_whitespace().collect();
        self.text.insert(&words.join(if self.hidden { "" } else { " " }));
    }

    pub fn draw(&self, columns: usize, p: &Palette) -> View {
        let room = columns.saturating_sub(2).max(8);
        let mut rows = vec![vec![span(Style::PLAIN.bold(), format!(" {}", fit(&self.title, room)))]];
        let about = self.subtitle.lines().flat_map(|line| wrap(line.trim(), room));
        rows.extend(about.map(|line| vec![span(p.dim(), format!(" {line}"))]));
        let shown = |text: &str| if self.hidden { "•".repeat(text.chars().count()) } else { text.to_string() };
        let room = columns.saturating_sub(5).max(1);
        let before = super::area::fit_end(&shown(self.text.before()), room);
        let cursor = (rows.len(), 3 + width(&before));
        let line = fit(&format!("{before}{}", shown(self.text.after())), room + 1);
        rows.push(vec![span(p.accent().bold(), " › "), span(Style::PLAIN, line)]);
        rows.push(Vec::new());
        let count = self.text.text().chars().count();
        let typed = if self.hidden && count > 0 { format!("{count} characters · ") } else { String::new() };
        let done = if self.hidden { "save" } else { "done" };
        rows.push(vec![span(p.dim(), format!(" {typed}enter {done} · esc cancel"))]);
        View { rows, cursor }
    }
}

/// Something being waited for, with the end of what it says meanwhile.
pub struct Wait {
    pub label: String,
    pub started: Instant,
    /// Everything it said, not only the end (Ctrl-O).
    pub whole: bool,
}

impl Wait {
    pub fn new(label: &str) -> Wait {
        Wait { label: label.into(), started: Instant::now(), whole: false }
    }

    /// `said`: `None` when it says nothing meanwhile.
    pub fn draw(&self, said: Option<&str>, columns: usize, height: usize, p: &Palette) -> View {
        let secs = self.started.elapsed().as_secs_f64();
        let keys =
            if said.is_some() { " · esc to stop waiting · ctrl+o all of it" } else { " · esc to stop waiting" };
        let tail = format!("  {}{keys}", duration(secs));
        let label = fit(&self.label, columns.saturating_sub(width(&tail) + 4).max(12));
        let mut rows = vec![vec![
            span(p.accent(), format!(" {} ", SPIN[(secs * 8.0) as usize % SPIN.len()])),
            span(Style::PLAIN, label),
            span(p.dim(), tail),
        ]];
        let mut lines: Vec<String> = said.unwrap_or_default().trim_end().lines().map(plain_line).collect();
        let keep = if self.whole { height.saturating_sub(6).max(3) } else { TAIL_LINES };
        if lines.len() > keep {
            let left = lines.len() - keep + 1;
            lines.splice(..left, [format!("… +{left} lines")]);
        }
        let room = columns.saturating_sub(6).max(10);
        rows.extend(lines.iter().map(|l| vec![span(p.rule(), "   │ "), span(p.dim(), fit(l, room))]));
        View { cursor: (rows.len(), 0), rows }
    }
}

/// "5m ago", "yesterday"; a date after a month.
pub fn ago(at: f64) -> String {
    let s = (rusthand_runtime::util::now() - at).max(0.0) as u64;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86_400 => format!("{}h ago", s / 3600),
        86_400..172_800 => "yesterday".into(),
        172_800..2_592_000 => format!("{}d ago", s / 86_400),
        _ => rusthand_runtime::util::local_time_at(at, "%Y-%m-%d"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::plain_lines;
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn pick(picker: &mut Picker, keys: &[KeyCode]) -> Option<Pick> {
        for key in keys {
            match picker.key(&press(*key)) {
                Answer::Open => {}
                Answer::Cancelled => return None,
                Answer::Given(pick) => return Some(pick),
            }
        }
        panic!("still open")
    }

    fn list(rows: &[(&str, &str)]) -> Picker {
        Picker::new("Pick", rows.iter().map(|(label, detail)| row(*label, *detail)).collect())
    }

    fn text(picker: &Picker, columns: usize) -> String {
        plain_lines(&picker.draw(columns, 40, &DARK).rows)
    }

    #[test]
    fn a_list_moves_with_arrows_filters_by_typing_and_cancels() {
        use KeyCode::{Backspace, Char, Down, Enter, Esc, Up};
        let three = || list(&[("one", "a"), ("two", "b"), ("three", "c")]);
        assert_eq!(pick(&mut three(), &[Down, Enter]), Some(Pick::Row(1)));
        assert_eq!(pick(&mut three(), &[Down, Down, Down, Up, Enter]), Some(Pick::Row(1)));
        assert_eq!(pick(&mut three(), &[Char('t'), Char('h'), Char('r'), Enter]), Some(Pick::Row(2)));
        assert_eq!(pick(&mut three(), &[Char('x'), Backspace, Enter]), Some(Pick::Row(0)));
        assert_eq!(pick(&mut three(), &[Esc]), None);
        assert_eq!(pick(&mut Picker { at: 2, ..three() }, &[Enter]), Some(Pick::Row(2)));
        let mut named = Picker { typed: Some(("Use “{}”", "not listed")), ..three() };
        assert_eq!(pick(&mut named, &[Char('o'), Char('w'), Char('n'), Enter]), Some(Pick::Typed("own".into())));
        assert!(text(&named, 60).contains(" ❯ Use “own”"));
        let mut acting = Picker { actions: "ar", ..three() };
        acting.key(&press(Down));
        let given = acting.key(&KeyEvent::new(Char('r'), KeyModifiers::CONTROL));
        assert!(matches!(given, Answer::Given(Pick::Action('r', Some(1)))));
    }

    #[test]
    fn labels_stay_whole_and_what_is_asked_about_wraps() {
        let command = "$ uv sync --extra dev && uv run pytest -q tests/test_runtime.py -k 'not slow' --maxfail=3";
        let mut picker = list(&[
            ("Yes, proceed", "install them in this project"),
            ("Yes, and don't ask again for this command in this session", ""),
            ("No, and tell the model what to do differently", "type it after this closes"),
        ]);
        (picker.at, picker.subtitle, picker.filterable) = (1, command.into(), false);
        for columns in [60, 80, 120] {
            let shown = text(&picker, columns);
            assert!(shown.lines().all(|line| width(line) <= columns), "{shown}");
            let flat = shown.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(picker.rows.iter().all(|(label, _)| flat.contains(label.as_str())) && flat.contains(command));
            assert!(!flat.contains('…') && shown.contains(" ❯ Yes, and") && shown.ends_with("esc cancel"));
        }
        let stacked =
            text(&list(&[("Continue with ChatGPT", "your Plus or Pro plan; opens the browser"), ("b", "")]), 50);
        let lines: Vec<&str> = stacked.lines().map(str::trim_end).collect();
        assert_eq!(lines[2..4], [" ❯ Continue with ChatGPT", "     your Plus or Pro plan; opens the browser"]);
    }

    #[test]
    fn long_lists_scroll_and_wide_rows_line_up() {
        let rows = (0..30).map(|i| row(format!("model-{i}"), if i == 3 { "current" } else { "" })).collect();
        let shown = text(&Picker { at: 20, ..Picker::new("Model", rows) }, 60);
        assert!(shown.matches("model-").count() == ROWS && shown.contains("   21 of 30"));
        let mut rows = vec![row("中文名字的会话", "5m ago"), row("plain title", "1h ago"), row("emoji 🎉", "2d ago")];
        rows.extend((0..5).map(|i| row(i.to_string(), "")));
        let shown = text(&Picker::new("Resume", rows), 80);
        let starts: Vec<usize> = shown.lines().filter_map(|l| l.find(" ago").map(|i| width(&l[..i - 2]))).collect();
        assert!(starts.len() == 3 && starts.iter().all(|s| *s == starts[0]), "{shown}");
    }

    #[test]
    fn a_low_terminal_keeps_the_choice_and_the_keys() {
        let rows = [
            ("Continue with ChatGPT", "Open a browser and finish signing in"),
            ("Paste an OpenAI API key", "Kept locally, never shown"),
            ("Paste an Anthropic API key", "Use Claude models"),
            ("Another service or gateway", "Configure the URL and credential"),
        ];
        for at in 0..4 {
            let subtitle = "Choose how to reach a model service from this terminal.".into();
            let picker = Picker { at, subtitle, filterable: false, ..list(&rows) };
            for height in [4, 7, 10] {
                let shown = plain_lines(&picker.draw(40, height, &DARK).rows);
                assert!(shown.lines().count() <= height, "{shown}");
                assert!(shown.contains(&format!("❯ {}", rows[at].0)) && shown.contains("esc cancel"));
            }
        }
    }

    #[test]
    fn a_secret_is_typed_unseen() {
        let mut line = Entry::new("OpenAI API key", "It is not shown.", "", true);
        "sk-1".chars().for_each(|c| _ = line.key(&press(KeyCode::Char(c))));
        line.paste(" 234\n");
        let view = line.draw(60, &DARK);
        let shown = plain_lines(&view.rows);
        assert!(shown.contains(" › •••••••\n") && shown.contains("7 characters") && !shown.contains("sk"), "{shown}");
        assert_eq!(view.cursor, (2, 10));
        assert!(matches!(line.key(&press(KeyCode::Enter)), Answer::Given(key) if key == "sk-1234"));
        assert!(matches!(line.key(&press(KeyCode::Esc)), Answer::Cancelled));
        let mut empty = Entry::new("Name", "", "", false);
        assert!(matches!(empty.key(&press(KeyCode::Enter)), Answer::Cancelled));
        let mut offered = Entry::new("Region", "", "us-east-1", false);
        assert!(matches!(offered.key(&press(KeyCode::Enter)), Answer::Given(text) if text == "us-east-1"));
    }

    #[test]
    fn waiting_shows_the_end_of_what_is_said() {
        let mut wait = Wait::new("Running x");
        let said: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let shown = plain_lines(&wait.draw(Some(&said), 80, 24, &DARK).rows);
        assert!(shown.contains("Running x  0s · esc to stop waiting · ctrl+o all of it"));
        assert!(shown.contains("   │ … +16 lines\n   │ line 17\n") && shown.ends_with("line 20"), "{shown}");
        wait.whole = true;
        assert!(plain_lines(&wait.draw(Some(&said), 80, 30, &DARK).rows).contains("line 1\n"));
        assert_eq!(wait.draw(None, 20, 24, &DARK).rows.len(), 1);
    }

    #[test]
    fn times_ago() {
        let now = rusthand_runtime::util::now();
        assert_eq!(
            [5.0, 300.0, 7300.0, 90_000.0, 300_000.0].map(|s| ago(now - s)),
            ["just now", "5m ago", "2h ago", "yesterday", "3d ago"]
        );
        assert_eq!(ago(0.0).len(), 10);
    }
}
