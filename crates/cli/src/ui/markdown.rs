//! A reply's Markdown in the terminal: headings bold without their #s, code unindented and unboxed, "-" and "1." for
//! list items, tables in full boxes, a rule as "---". A link shows its words and its address.

use super::palette::Palette;
use super::rich::{beside, wrap_line, wrap_lines};
use super::syntax::highlight;
use super::text::{line_width, span, Line, Style};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// `text` in rows of at most `columns` cells.
pub fn render(text: &str, columns: usize, p: &Palette) -> Vec<Line> {
    let mut parser = Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH);
    let rows = blocks(&mut parser, None, columns, Style::PLAIN, p);
    let end = rows.iter().rposition(|row| !row.is_empty()).map_or(0, |i| i + 1);
    rows[..end].to_vec()
}

/// The blocks up to `end`, an empty row between them; in a list item none.
fn blocks<'a>(
    events: &mut dyn Iterator<Item = Event<'a>>,
    end: Option<TagEnd>,
    columns: usize,
    base: Style,
    p: &Palette,
) -> Vec<Line> {
    let tight = end == Some(TagEnd::Item);
    let mut rows: Vec<Line> = Vec::new();
    let mut loose: Vec<Event> = Vec::new(); // a tight item's text has no paragraph around it
    let add = |rows: &mut Vec<Line>, new: Vec<Line>| {
        if !rows.is_empty() && !tight && !new.is_empty() {
            rows.push(Vec::new());
        }
        rows.extend(new);
    };
    while let Some(event) = events.next() {
        let block = match &event {
            Event::End(tag) if Some(*tag) == end => break,
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })
            | Event::Text(_)
            | Event::Code(_)
            | Event::InlineHtml(_)
            | Event::SoftBreak
            | Event::HardBreak
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link | TagEnd::Image) => {
                loose.push(event);
                continue;
            }
            _ => event,
        };
        if !loose.is_empty() {
            let text = inline(&mut std::mem::take(&mut loose).into_iter(), None, base, p);
            add(&mut rows, wrap_lines(&text, columns));
        }
        let new = match block {
            Event::Start(Tag::Paragraph) => wrap_lines(&inline(events, Some(TagEnd::Paragraph), base, p), columns),
            Event::Start(Tag::Heading { level, .. }) => {
                let style = match level {
                    HeadingLevel::H1 => base.bold().italic().underline(),
                    _ => base.bold(),
                };
                wrap_lines(&inline(events, Some(TagEnd::Heading(level)), style, p), columns)
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let mut code = String::new();
                for event in &mut *events {
                    match event {
                        Event::Text(text) => code += &text,
                        Event::End(TagEnd::CodeBlock) => break,
                        _ => {}
                    }
                }
                let name = match &kind {
                    CodeBlockKind::Fenced(about) => about.split([' ', ',', '{']).next().unwrap_or_default(),
                    CodeBlockKind::Indented => "",
                };
                let code = code.trim_end();
                let lines = match name {
                    "" | "text" | "plaintext" | "txt" => {
                        code.split('\n').map(|l| vec![span(Style::fg(p.code), l.replace('\t', "    "))]).collect()
                    }
                    name => highlight(code, name, p),
                };
                wrap_lines(&lines, columns)
            }
            Event::Start(Tag::List(first)) => list(events, first, columns, base, p),
            Event::Start(Tag::BlockQuote(kind)) => {
                let bar = vec![span(p.rule(), "▌ ")];
                let room = columns.saturating_sub(2).max(10);
                beside(&bar, &bar, blocks(events, Some(TagEnd::BlockQuote(kind)), room, p.dim().italic(), p))
            }
            Event::Start(Tag::Table(aligned)) => table(events, &aligned, columns, base, p),
            Event::Rule => vec![vec![span(p.rule(), "---")]],
            Event::Html(html) => {
                // shown as it was written: it means nothing here, and leaving it out would hide what was said
                rows.extend(html.trim_end().split('\n').flat_map(|line| wrap_line(&[span(base, line)], columns)));
                continue;
            }
            _ => continue,
        };
        add(&mut rows, new);
    }
    if !loose.is_empty() {
        let text = inline(&mut loose.into_iter(), None, base, p);
        add(&mut rows, wrap_lines(&text, columns));
    }
    rows
}

fn list<'a>(
    events: &mut dyn Iterator<Item = Event<'a>>,
    first: Option<u64>,
    columns: usize,
    base: Style,
    p: &Palette,
) -> Vec<Line> {
    // the last number decides how wide the numbers are: read the items first
    let mut depth = 0;
    let mut inside: Vec<Event> = Vec::new();
    for event in &mut *events {
        match &event {
            Event::Start(Tag::List(_)) => depth += 1,
            Event::End(TagEnd::List(_)) if depth == 0 => break,
            Event::End(TagEnd::List(_)) => depth -= 1,
            _ => {}
        }
        inside.push(event);
    }
    let mut depth = 0;
    let mut count = 0;
    for event in &inside {
        match event {
            Event::Start(Tag::Item) if depth == 0 => count += 1,
            Event::Start(Tag::List(_)) => depth += 1,
            Event::End(TagEnd::List(_)) => depth -= 1,
            _ => {}
        }
    }
    let wide = first.map_or(2, |first| (first + count).saturating_sub(1).to_string().len() + 2);
    let mut rows = Vec::new();
    let mut number = first;
    let mut inside = inside.into_iter();
    while let Some(event) = inside.next() {
        if event != Event::Start(Tag::Item) {
            continue;
        }
        let mark = match number {
            Some(n) => format!("{:<wide$}", format!("{n}.")),
            None => "- ".into(),
        };
        number = number.map(|n| n + 1);
        let item = blocks(&mut inside, Some(TagEnd::Item), columns.saturating_sub(wide).max(10), base, p);
        rows.extend(beside(&vec![span(base, mark)], &vec![span(base, " ".repeat(wide))], item));
    }
    rows
}

/// Text up to `end`, a row for each hard line break.
fn inline<'a>(events: &mut dyn Iterator<Item = Event<'a>>, end: Option<TagEnd>, base: Style, p: &Palette) -> Vec<Line> {
    let mut rows: Vec<Line> = vec![Vec::new()];
    let mut styles = vec![base];
    let mut links: Vec<String> = Vec::new();
    for event in events {
        let style = *styles.last().unwrap_or(&base);
        let row = rows.last_mut().expect("there is a row");
        match event {
            Event::End(tag) if Some(tag) == end => break,
            Event::Text(text) | Event::InlineHtml(text) | Event::Html(text) => {
                row.push(span(style, text.replace(['\n', '\t'], " ")));
            }
            Event::Code(text) => row.push(span(Style { fg: Some(p.code), ..style }, text.replace('\n', " "))),
            Event::SoftBreak => row.push(span(style, " ")),
            Event::HardBreak => rows.push(Vec::new()),
            Event::Start(Tag::Strong) => styles.push(style.bold()),
            Event::Start(Tag::Emphasis) => styles.push(style.italic()),
            Event::Start(Tag::Strikethrough) => {
                row.push(span(style, "~~"));
                styles.push(style);
            }
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                links.push(dest_url.into_string());
                styles.push(Style { fg: Some(p.accent), ..style }.underline());
            }
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => drop(styles.pop()),
            Event::End(TagEnd::Strikethrough) => {
                styles.pop();
                row.push(span(style, "~~"));
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                styles.pop();
                let address = links.pop().unwrap_or_default();
                let shown = row.last().is_some_and(|last| last.style == style && last.text == address);
                if !address.is_empty() && !shown {
                    row.extend([span(base, " ("), span(p.dim(), address), span(base, ")")]);
                }
            }
            _ => {}
        }
    }
    rows
}

fn table<'a>(
    events: &mut dyn Iterator<Item = Event<'a>>,
    aligned: &[Alignment],
    columns: usize,
    base: Style,
    p: &Palette,
) -> Vec<Line> {
    let mut rows: Vec<Vec<Vec<Line>>> = Vec::new();
    while let Some(event) = events.next() {
        match event {
            Event::Start(Tag::TableHead | Tag::TableRow) => rows.push(Vec::new()),
            Event::Start(Tag::TableCell) => {
                let style = if rows.len() == 1 { base.bold() } else { base };
                let cell = inline(events, Some(TagEnd::TableCell), style, p);
                rows.last_mut().expect("a cell is in a row").push(cell);
            }
            Event::End(TagEnd::Table) => break,
            _ => {}
        }
    }
    let count = aligned.len();
    let size = |cell: &Vec<Line>| cell.iter().map(|line| line_width(line)).max().unwrap_or(0);
    let widest = |i: usize| rows.iter().filter_map(|row| row.get(i)).map(size).max().unwrap_or(0).max(1);
    let mut widths: Vec<usize> = (0..count).map(widest).collect();
    // the widest columns give up room first
    let room = columns.saturating_sub(count * 3 + 1).max(count * 2);
    while widths.iter().sum::<usize>() > room {
        let Some(most) = widths.iter_mut().max_by_key(|w| **w).filter(|w| **w > 2) else { break };
        *most -= 1;
    }
    let edge = |left: &str, middle: &str, right: &str| {
        let bars: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
        vec![span(p.rule(), format!("{left}{}{right}", bars.join(middle)))]
    };
    let mut out = vec![edge("┌", "┬", "┐")];
    for (r, row) in rows.iter().enumerate() {
        if r > 0 {
            out.push(edge("├", "┼", "┤"));
        }
        let empty = Vec::new();
        let cells: Vec<Vec<Line>> = (0..count).map(|i| wrap_lines(row.get(i).unwrap_or(&empty), widths[i])).collect();
        for n in 0..cells.iter().map(Vec::len).max().unwrap_or(0).max(1) {
            let mut line = vec![span(p.rule(), "│")];
            for (i, cell) in cells.iter().enumerate() {
                let text = cell.get(n).cloned().unwrap_or_default();
                let free = widths[i].saturating_sub(line_width(&text));
                let left = match aligned[i] {
                    _ if r == 0 => free / 2,
                    Alignment::Center => free / 2,
                    Alignment::Right => free,
                    _ => 0,
                };
                line.push(span(Style::PLAIN, " ".repeat(left + 1)));
                line.extend(text);
                line.push(span(Style::PLAIN, " ".repeat(free - left + 1)));
                line.push(span(p.rule(), "│"));
            }
            out.push(line);
        }
    }
    out.push(edge("└", "┴", "┘"));
    out
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::{plain_lines, width};
    use super::*;

    fn shown(text: &str, columns: usize) -> String {
        plain_lines(&render(text, columns, &DARK))
    }

    #[test]
    fn paragraphs_headings_lists_and_rules() {
        let text = "# Title\nSome **bold** and `code`\nhere.\n\n- one\n- two\n  - deeper\n\n9. nine\n10. ten\n\n---\nend  \nnow";
        assert_eq!(
            shown(text, 60),
            "Title\n\nSome bold and code here.\n\n- one\n- two\n  - deeper\n\n9.  nine\n10. ten\n\n---\n\nend\nnow"
        );
        let rows = render(text, 60, &DARK);
        assert!(rows[0][0].style.bold && rows[0][0].style.underline);
        assert!(rows[2][1].style.bold && rows[2][3].style.fg == Some(DARK.code));
        assert_eq!(shown("- a long item that wraps\n- b", 14), "- a long item\n  that wraps\n- b");
        assert_eq!(shown("- one\n\n- two\n\n  more", 60), "- one\n- two\n  more");
    }

    #[test]
    fn a_link_reads_as_its_words_and_address() {
        let text = "See [the docs](https://example.com/docs) now, <https://a.b> and ![a cat](cat.png).";
        let said = "See the docs (https://example.com/docs) now, https://a.b and a cat (cat.png).";
        assert_eq!(shown(text, 200), said);
    }

    #[test]
    fn code_keeps_its_lines_and_quotes_have_a_bar() {
        assert_eq!(shown("```\n  a\n\n  b\n```", 20), "  a\n\n  b");
        assert_eq!(shown("```rust\nlet x = 1;\n```\nafter", 20), "let x = 1;\n\nafter");
        assert_eq!(shown("> said\n> so\n>\n> twice", 20), "▌ said so\n▌ \n▌ twice");
        assert_eq!(shown("a <b> c\n\n<div>\nx\n</div>", 20), "a <b> c\n<div>\nx\n</div>");
    }

    #[test]
    fn tables_are_boxed_and_fit() {
        let text = "| x | y |\n|---|--:|\n| 1 | 中文 |\n| long words here | 2 |\n";
        assert_eq!(
            shown(text, 60),
            "┌─────────────────┬──────┐\n│        x        │  y   │\n├─────────────────┼──────┤\n│ 1               │ 中文 │\n\
             ├─────────────────┼──────┤\n│ long words here │    2 │\n└─────────────────┴──────┘"
        );
        for columns in [12, 16, 20] {
            assert!(shown(text, columns).lines().all(|line| width(line) <= columns), "{}", shown(text, columns));
        }
    }

    #[test]
    fn half_a_reply_is_shown_too() {
        for text in ["```python\nx = 1", "| a |", "- ", "**bold", "[a](", "1. a\n   - b\n     ```\n     c", "> ", ""] {
            for columns in [1, 10, 80] {
                shown(text, columns);
            }
        }
    }
}
