//! The text being typed. A collapsed paste or an attached image stands in it as one placeholder, which every edit
//! takes whole or not at all: cut in part, its text would go to the model as it stood.

use crate::inputs::History;
use reedline::LineBuffer;
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[Pasted text #\d+ \+\d+ lines\]|\[Image #\d+\]").expect("a valid pattern"));
const MOST_KILLS: usize = 60;
const MOST_UNDOS: usize = 500;

/// What a cut or a copy took.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cut {
    pub text: String,
    /// Whole lines (vi): put back above or below a line, not inside one.
    pub lines: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Change {
    Typing,
    Killing,
    Yanking,
    Other,
}

/// What a letter is to a motion over words.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Space,
    Word,
    Mark,
}

pub fn class(c: char, big: bool) -> Class {
    match c {
        c if c.is_whitespace() => Class::Space,
        c if big || c.is_alphanumeric() || c == '_' => Class::Word,
        _ => Class::Mark,
    }
}

pub struct Buffer {
    line: LineBuffer,
    /// Where a selection starts; it ends at the cursor.
    pub mark: Option<usize>,
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
    last: Change,
    kills: Vec<Cut>,
    yanked: Range<usize>,
    /// What was sent, oldest first, and the file it is kept in.
    sent: Vec<String>,
    file: Option<History>,
    /// The entries as edited while moving through them; the last is the message being written.
    entries: Vec<String>,
    at: usize,
    /// The column a run of ups and downs aims for.
    column: Option<usize>,
}

impl Buffer {
    pub fn new(file: Option<History>) -> Buffer {
        let mut sent = file.as_ref().map(History::load).unwrap_or_default();
        sent.reverse();
        let mut buffer = Buffer {
            line: LineBuffer::new(),
            mark: None,
            undo: Vec::new(),
            redo: Vec::new(),
            last: Change::Other,
            kills: Vec::new(),
            yanked: 0..0,
            sent,
            file,
            entries: Vec::new(),
            at: 0,
            column: None,
        };
        buffer.reset("");
        buffer
    }

    pub fn text(&self) -> &str {
        self.line.get_buffer()
    }

    pub fn is_empty(&self) -> bool {
        self.line.is_empty()
    }

    pub fn cursor(&self) -> usize {
        self.line.insertion_point()
    }

    pub fn before(&self) -> &str {
        &self.text()[..self.cursor()]
    }

    pub fn after(&self) -> &str {
        &self.text()[self.cursor()..]
    }

    /// Start a message with `text`, the cursor at its end.
    pub fn reset(&mut self, text: &str) {
        self.entries = self.sent.clone();
        self.entries.push(String::new());
        self.at = self.entries.len() - 1;
        self.put(text.into(), text.len());
        self.undo.clear();
        self.redo.clear();
        self.last = Change::Other;
    }

    /// Replace everything with a complete text (from the history, an editor, or a message that came back).
    pub fn restore(&mut self, text: &str, cursor: usize) {
        self.checkpoint(Change::Other);
        self.put(text.into(), cursor);
    }

    fn put(&mut self, text: String, cursor: usize) {
        self.line.set_buffer(text);
        self.line.set_insertion_point(cursor);
        self.mark = None;
        self.column = None;
    }

    pub fn move_to(&mut self, cursor: usize) {
        self.line.set_insertion_point(cursor);
        self.last = Change::Other;
        self.column = None;
    }

    // ---- placeholders --------------------------------------------------------------------------------------------- //
    /// `range` grown to hold whole placeholders; a place inside one moves to its end.
    pub fn whole(&self, range: Range<usize>) -> Range<usize> {
        let mut out = range.clone();
        for token in PLACEHOLDER.find_iter(self.text()) {
            if range.is_empty() {
                if token.start() < range.start && range.start < token.end() {
                    return token.end()..token.end();
                }
            } else if out.start < token.end() && out.end > token.start() {
                out = out.start.min(token.start())..out.end.max(token.end());
            }
        }
        out
    }

    pub fn holds_placeholder(&self, range: Range<usize>) -> bool {
        PLACEHOLDER.is_match(&self.text()[range])
    }

    // ---- changes -------------------------------------------------------------------------------------------------- //
    /// Remember the text as it is, for undo; a run of typing is undone as one.
    fn checkpoint(&mut self, change: Change) {
        if change != Change::Typing || self.last != Change::Typing {
            let now = (self.text().to_string(), self.cursor());
            if self.undo.last().is_none_or(|last| last.0 != now.0) {
                self.undo.push(now);
            }
            if self.undo.len() > MOST_UNDOS {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        self.last = change;
    }

    fn edit(&mut self, range: Range<usize>, new: &str, change: Change) -> String {
        self.checkpoint(change);
        let range = self.whole(range);
        let removed = self.text()[range.clone()].to_string();
        self.line.replace_range(range.clone(), new);
        self.line.set_insertion_point(range.start + new.len());
        self.mark = None;
        self.column = None;
        removed
    }

    /// Returns what was there.
    pub fn replace(&mut self, range: Range<usize>, new: &str) -> String {
        self.edit(range, new, Change::Other)
    }

    pub fn insert(&mut self, text: &str) {
        let change = if text.chars().nth(1).is_none() { Change::Typing } else { Change::Other };
        self.edit(self.cursor()..self.cursor(), text, change);
    }

    pub fn backspace(&mut self) {
        let end = self.cursor();
        if end > 0 {
            self.edit(self.left(end)..end, "", Change::Other);
        }
    }

    pub fn delete(&mut self) {
        let start = self.cursor();
        if start < self.text().len() {
            self.edit(start..self.right(start), "", Change::Other);
        }
    }

    pub fn undo(&mut self) {
        while let Some((text, cursor)) = self.undo.pop() {
            if text != self.text() {
                self.redo.push((self.text().into(), self.cursor()));
                self.put(text, cursor);
                break;
            }
        }
        self.last = Change::Other;
    }

    pub fn redo(&mut self) {
        if let Some((text, cursor)) = self.redo.pop() {
            self.undo.push((self.text().into(), self.cursor()));
            self.put(text, cursor);
        }
        self.last = Change::Other;
    }

    // ---- cut and put back ------------------------------------------------------------------------------------------- //
    /// Cut `range` for a yank; cuts one after another are put back as one.
    pub fn kill(&mut self, range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        let run = self.last == Change::Killing;
        let backward = range.end <= self.cursor();
        let text = self.edit(range, "", Change::Killing);
        match self.kills.last_mut().filter(|_| run) {
            Some(last) if backward => last.text.insert_str(0, &text),
            Some(last) => last.text.push_str(&text),
            None => self.keep(Cut { text, lines: false }),
        }
    }

    pub fn keep(&mut self, cut: Cut) {
        if self.kills.len() == MOST_KILLS {
            self.kills.remove(0);
        }
        self.kills.push(cut);
    }

    pub fn kept(&self) -> Option<&Cut> {
        self.kills.last()
    }

    pub fn yank(&mut self) {
        let Some(cut) = self.kills.last().cloned() else { return };
        let at = self.whole(self.cursor()..self.cursor()).start;
        self.edit(at..at, &cut.text, Change::Yanking);
        self.yanked = at..at + cut.text.len();
    }

    /// Right after a yank: the cut before that one in its place.
    pub fn yank_earlier(&mut self) {
        if self.last != Change::Yanking || self.kills.len() < 2 {
            return;
        }
        self.kills.rotate_right(1);
        let text = self.kills.last().cloned().unwrap_or_default().text;
        let start = self.yanked.start;
        self.edit(self.yanked.clone(), &text, Change::Yanking);
        self.yanked = start..start + text.len();
    }

    /// The selection, whole placeholders in it.
    pub fn selected(&self) -> Option<Range<usize>> {
        let mark = self.mark?.min(self.text().len());
        Some(self.whole(mark.min(self.cursor())..mark.max(self.cursor()))).filter(|range| !range.is_empty())
    }

    // ---- places ----------------------------------------------------------------------------------------------------- //
    /// The place one character (as a person sees them) before `at`.
    pub fn left(&self, at: usize) -> usize {
        let mut line = self.line.clone();
        line.set_insertion_point(at);
        line.grapheme_left_index()
    }

    pub fn right(&self, at: usize) -> usize {
        self.line.grapheme_right_index_from_pos(at)
    }

    pub fn line_start(&self, at: usize) -> usize {
        self.text()[..at].rfind('\n').map_or(0, |i| i + 1)
    }

    pub fn line_end(&self, at: usize) -> usize {
        self.text()[at..].find('\n').map_or(self.text().len(), |i| at + i)
    }

    /// The start of the word before `at`.
    pub fn word_left(&self, at: usize, big: bool) -> usize {
        let before = self.text()[..at].trim_end();
        let Some(last) = before.chars().next_back() else { return 0 };
        before.trim_end_matches(|c| class(c, big) == class(last, big)).len()
    }

    /// The end of the word at or after `at`.
    pub fn word_right(&self, at: usize, big: bool) -> usize {
        let after = self.text()[at..].trim_start();
        let Some(first) = after.chars().next() else { return self.text().len() };
        self.text().len() - after.trim_start_matches(|c| class(c, big) == class(first, big)).len()
    }

    /// Move `lines` up (below zero) or down, keeping the column. False when there is no line that way.
    pub fn vertical(&mut self, lines: isize) -> bool {
        let start = self.line_start(self.cursor());
        let column = self.column.unwrap_or_else(|| self.text()[start..self.cursor()].chars().count());
        let mut to = start;
        for _ in 0..lines.unsigned_abs() {
            let next = if lines < 0 {
                (to > 0).then(|| self.line_start(to - 1))
            } else {
                Some(self.line_end(to) + 1).filter(|next| *next <= self.text().len())
            };
            let Some(next) = next else { break };
            to = next;
        }
        if to == start {
            return false;
        }
        let row = &self.text()[to..self.line_end(to)];
        let within = row.char_indices().nth(column).map_or(row.len(), |(i, _)| i);
        self.move_to(to + within);
        self.column = Some(column);
        true
    }

    // ---- history ---------------------------------------------------------------------------------------------------- //
    pub fn set_folder(&mut self, cwd: &std::path::Path) {
        if let Some(file) = &mut self.file {
            file.set_folder(cwd);
        }
    }

    pub fn sent(&self) -> &[String] {
        &self.sent
    }

    /// Keep a message for later: ↑ brings it back, here and in the next session.
    pub fn remember(&mut self, message: &str) {
        if message.trim().is_empty() || self.sent.last().is_some_and(|last| last == message) {
            return;
        }
        self.sent.push(message.into());
        // just before the message being written
        let last = self.entries.len() - 1;
        self.entries.insert(last, message.into());
        self.at += usize::from(self.at == last);
        // nothing depends on the file: without it ↑ still has this session's messages
        let _ = self.file.as_ref().map(|file| file.add(message));
    }

    /// Up a line, and on the first line to the message before.
    pub fn up(&mut self, count: usize) {
        if !self.vertical(-(count as isize)) {
            self.visit(self.at.saturating_sub(count));
            self.line.move_to_end();
        }
    }

    /// Down a line, and on the last line to the message after.
    pub fn down(&mut self, count: usize) {
        if !self.vertical(count as isize) && self.at + 1 < self.entries.len() {
            self.visit((self.at + count).min(self.entries.len() - 1));
            self.line.set_insertion_point(self.line_end(0));
        }
    }

    /// The oldest message, or the one being written.
    pub fn first_or_last(&mut self, last: bool) {
        self.visit(if last { self.entries.len() - 1 } else { 0 });
        self.line.move_to_end();
    }

    fn visit(&mut self, entry: usize) {
        if entry != self.at {
            self.checkpoint(Change::Other);
            self.entries[self.at] = self.text().into();
            self.at = entry;
            let text = self.entries[entry].clone();
            self.put(text, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str, cursor: usize) -> Buffer {
        let mut buffer = Buffer::new(None);
        buffer.reset(text);
        buffer.move_to(cursor);
        buffer
    }

    #[test]
    fn placeholders_stay_whole_under_every_edit() {
        let text = "[Pasted text #1 +30 lines] [Image #1] [Pasted text #2 +40 lines]";
        let mut buffer = typed(text, text.len());
        buffer.backspace();
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines] [Image #1] ");
        let inside = buffer.text().find("mage").unwrap();
        assert_eq!(buffer.replace(inside..inside + 1, ""), "[Image #1]");
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines]  ");
        buffer.move_to(10);
        for c in "more".chars() {
            buffer.insert(&c.to_string());
        }
        assert_eq!(buffer.text(), "[Pasted text #1 +30 lines]more  ");
        buffer.move_to(10);
        buffer.delete();
        assert_eq!((buffer.text(), buffer.cursor()), ("more  ", 0));
    }

    #[test]
    fn removing_the_first_token_keeps_the_next_and_undo_and_redo_restore_both() {
        let mut buffer = typed("[Image #1] [Image #2]", 0);
        buffer.delete();
        assert_eq!(buffer.text(), " [Image #2]");
        buffer.undo();
        assert_eq!(buffer.text(), "[Image #1] [Image #2]");
        buffer.redo();
        assert_eq!(buffer.text(), " [Image #2]");
    }

    #[test]
    fn a_run_of_typing_is_undone_as_one() {
        let mut buffer = typed("", 0);
        for word in ["one", " two"] {
            word.chars().for_each(|c| buffer.insert(&c.to_string()));
            buffer.move_to(buffer.text().len());
        }
        buffer.undo();
        assert_eq!(buffer.text(), "one");
        buffer.undo();
        assert_eq!(buffer.text(), "");
        buffer.undo();
        buffer.redo();
        buffer.redo();
        assert_eq!(buffer.text(), "one two");
        buffer.insert("!");
        buffer.redo();
        assert_eq!(buffer.text(), "one two!");
    }

    #[test]
    fn cuts_one_after_another_are_put_back_as_one() {
        let mut buffer = typed("keep one two", 12);
        for _ in 0..2 {
            buffer.kill(buffer.word_left(buffer.cursor(), true)..buffer.cursor());
        }
        assert_eq!(buffer.text(), "keep ");
        buffer.yank();
        assert_eq!(buffer.text(), "keep one two");
        buffer.move_to(4);
        buffer.kill(4..12);
        buffer.yank();
        buffer.yank_earlier();
        assert_eq!(buffer.text(), "keepone two");
        buffer.yank_earlier();
        assert_eq!(buffer.text(), "keep one two");
    }

    #[test]
    fn a_selection_takes_whole_placeholders() {
        let mut buffer = typed("[Image #1] [Image #2]", 5);
        buffer.mark = Some(1);
        assert_eq!(buffer.selected(), Some(0..10));
        buffer.mark = Some(5);
        assert_eq!(buffer.selected(), None);
    }

    #[test]
    fn words_and_characters_as_people_see_them() {
        let text = "fix src/main.rs 中文 e\u{301}!";
        let buffer = typed(text, 0);
        assert_eq!(&text[buffer.word_left(15, false)..15], "rs");
        assert_eq!(&text[buffer.word_left(15, true)..15], "src/main.rs");
        assert_eq!(&text[3..buffer.word_right(3, false)], " src");
        assert_eq!((buffer.word_left(0, false), buffer.word_right(text.len(), true)), (0, text.len()));
        let end = text.len() - 1;
        assert_eq!(buffer.left(end), end - 3); // the letter with its accent
        assert_eq!(buffer.right(end - 3), end);
    }

    #[test]
    fn up_and_down_move_in_the_message_and_then_through_what_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let file = || Some(History::new(&dir.path().join("history"), dir.path()));
        let mut buffer = Buffer::new(file());
        for message in ["first", "second\nmessage", "second\nmessage", "  "] {
            buffer.remember(message);
        }
        let mut buffer = Buffer::new(file());
        assert_eq!(buffer.sent(), ["first", "second\nmessage"]);
        buffer.insert("a longer line\nab\nabcdef");
        buffer.up(1);
        assert_eq!(buffer.before(), "a longer line\nab");
        buffer.up(1);
        assert_eq!(buffer.before(), "a long"); // back to the column it came from
        buffer.up(1);
        assert_eq!((buffer.text(), buffer.after()), ("second\nmessage", ""));
        buffer.up(1);
        buffer.up(1);
        assert_eq!((buffer.text(), buffer.cursor()), ("first", 5));
        buffer.insert("!");
        buffer.up(1);
        assert_eq!(buffer.text(), "first!");
        buffer.down(1);
        assert_eq!((buffer.text(), buffer.before()), ("second\nmessage", "second"));
        buffer.down(1);
        buffer.down(1);
        assert_eq!(buffer.text(), "a longer line\nab\nabcdef"); // what was being written
        buffer.first_or_last(false);
        assert_eq!(buffer.text(), "first!"); // edited in passing, until the next message
        buffer.reset("");
        buffer.up(9);
        assert_eq!(buffer.text(), "first");
    }
}
