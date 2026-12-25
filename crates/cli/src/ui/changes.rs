//! The answer to /diff: a line of totals, a row per file, then the diff with added and removed lines shaded.

use super::log::Look;
use super::rich::{Ink, Rich};
use super::text::{fit, line_width, span, visible, width, Line, Style};
use crate::snapshots::FileDiff;

/// Lines of a diff before it says how to narrow it.
const MOST_LINES: usize = 400;

pub fn view(files: &[FileDiff], patch: &str, since: &str, look: &Look) -> Vec<Line> {
    let p = look.p;
    let total = |count: fn(&FileDiff) -> u64| files.iter().filter(|f| !f.binary).map(count).sum::<u64>();
    let plural = if files.len() == 1 { "" } else { "s" };
    let head: Rich = vec![
        (Ink::Dim, format!("{} file{plural} changed {since} · ", files.len())),
        (Ink::Ok, format!("+{}", total(|f| f.added))),
        (Ink::Plain, " ".into()),
        (Ink::Err, format!("−{}", total(|f| f.deleted))),
    ];
    let mut rows = super::rich::wrap_lines(&super::rich::paint(&head, p), look.columns);
    let most = look.columns.saturating_sub(22).max(20);
    let names: Vec<String> = files.iter().map(|f| fit(&f.path, most)).collect();
    let name = names.iter().map(|n| width(n)).max().unwrap_or(0);
    let count = |sign: &str, n: u64| if n == 0 { String::new() } else { format!("{sign}{n}") };
    let counts: Vec<(String, String)> = (files.iter())
        .map(|f| if f.binary { ("binary".into(), String::new()) } else { (count("+", f.added), count("−", f.deleted)) })
        .collect();
    let added = counts.iter().map(|(a, _)| width(a)).max().unwrap_or(0);
    let removed = counts.iter().map(|(_, r)| width(r)).max().unwrap_or(0);
    for ((file, label), (plus, minus)) in files.iter().zip(&names).zip(&counts) {
        let mark = match file.status {
            'A' => p.ok(),
            'D' => p.err(),
            _ => p.warn(),
        };
        let right = |text: &str, cells: usize| format!("{}{text}", " ".repeat(cells - width(text)));
        rows.push(vec![
            span(mark, format!("{}  ", file.status)),
            span(Style::PLAIN, format!("{}  ", super::text::pad(label, name))),
            span(p.ok(), format!("{}  ", right(plus, added))),
            span(p.err(), right(minus, removed)),
        ]);
    }
    rows.extend(patch_rows(patch, look));
    rows
}

/// Whether every line of the files' own ends in `\r\n`. Where only some do, that is what may have changed.
fn ends_in_crlf(patch: &str) -> bool {
    let (mut in_hunk, mut found) = (false, false);
    for line in patch.split_terminator('\n') {
        in_hunk = !line.starts_with("diff --git ") && (in_hunk || line.starts_with("@@"));
        if in_hunk && line.starts_with(['+', '-', ' ']) {
            if !line.ends_with('\r') {
                return false;
            }
            found = true;
        }
    }
    found
}

fn patch_rows(patch: &str, look: &Look) -> Vec<Line> {
    const NOISE: [&str; 8] =
        ["index ", "--- ", "+++ ", "new file mode", "deleted file mode", "old mode", "new mode", "similarity index"];
    let p = look.p;
    let columns = look.columns.max(20);
    let mut rows: Vec<Line> = Vec::new();
    let mut shown = 0;
    let mut in_hunk = false;
    let crlf = ends_in_crlf(patch);
    for line in patch.split_terminator('\n') {
        if let Some(names) = line.strip_prefix("diff --git ") {
            in_hunk = false;
            let name = names.split_once(" b/").map_or(names, |(_, name)| name);
            rows.push(Vec::new());
            rows.push(vec![span(Style::PLAIN.bold(), fit(name, columns))]);
            continue;
        }
        in_hunk |= line.starts_with("@@");
        if !in_hunk && NOISE.iter().any(|noise| line.starts_with(noise)) {
            continue;
        }
        shown += 1;
        if shown > MOST_LINES {
            let all = patch.lines().filter(|line| line.starts_with(['+', '-', ' ', '@'])).count();
            let left = all.saturating_sub(MOST_LINES).max(1);
            rows.push(vec![span(p.dim(), format!("… about {left} more lines · /diff PATH shows one file or folder"))]);
            break;
        }
        let line = if crlf { line.strip_suffix('\r').unwrap_or(line) } else { line };
        // a character that hides others must not hide a change
        let cut = fit(&visible(line.into()), columns);
        let shaded = |sign: Style, body: Style| {
            // the shading runs to the edge, as one block
            let mut row = vec![span(sign, &cut[..1]), span(body, &cut[1..])];
            row.push(span(body, " ".repeat(columns - line_width(&row))));
            row
        };
        rows.push(match line.as_bytes().first() {
            Some(b'@') => vec![span(p.accent(), cut)],
            Some(b'+') => shaded(Style::fg(p.add).on(p.add_bg), Style::PLAIN.on(p.add_bg)),
            Some(b'-') => shaded(Style::fg(p.del).on(p.del_bg), Style::PLAIN.on(p.del_bg)),
            Some(b'\\') => vec![span(p.dim(), cut)],
            _ if line.starts_with("Binary") => vec![span(p.dim(), cut)],
            _ => vec![span(Style::PLAIN, cut)],
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::super::palette::DARK;
    use super::super::text::{plain, plain_lines};
    use super::*;

    #[test]
    fn a_diff_has_totals_a_row_per_file_and_shaded_lines() {
        let file =
            |path: &str, status, binary, added, deleted| FileDiff { path: path.into(), status, binary, added, deleted };
        let files = [file("src/中文.rs", 'M', false, 12, 1), file("new.png", 'A', true, 0, 0)];
        let patch =
            "diff --git a/src/x.rs b/src/x.rs\nindex 1..2 100644\n--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,2 +1,2 @@\n \
                     same\n--- gone\n+\tnew\n\\ No newline at end of file\n";
        let look = Look { columns: 40, p: &DARK, expanded: false };
        let rows = view(&files, patch, "since your last message", &look);
        let lines: Vec<String> = plain_lines(&rows).lines().map(|l| l.trim_end().to_string()).collect();
        assert_eq!(lines[0], "2 files changed since your last message");
        assert_eq!(lines[1], "· +12 −1");
        assert_eq!(lines[2..4], ["M  src/中文.rs     +12  −1", "A  new.png      binary"]);
        assert_eq!(lines[4..7], ["", "src/x.rs", "@@ -1,2 +1,2 @@"]);
        assert_eq!(lines[7..], [" same", "--- gone", "+    new", "\\ No newline at end of file"]);
        assert!(line_width(&rows[9]) == 40 && rows[9][0].style == Style::fg(DARK.add).on(DARK.add_bg));
        let odd = "diff --git a/x b/x\n@@ -1,2 +1,4 @@\n+x\r中\n+safe\x1b[8m; rm -rf /\r+safe\n-\u{9b}31m\n+\x07\n";
        let rows = view(&files, odd, "", &look);
        let lines: Vec<String> = plain_lines(&rows).lines().map(|l| l.trim_end().to_string()).collect();
        assert_eq!(lines[lines.len() - 4..], ["+x␍中", "+safe␛[8m; rm -rf /␍+safe", "-\u{fffd}31m", "+␇"]);
        // line endings are told apart only where they differ
        let ends = |patch: &str| plain_lines(&view(&files, patch, "", &look)).matches('␍').count();
        assert_eq!(ends("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\r\n+b\r\n"), 0);
        assert_eq!(ends("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\r\n+a\n"), 1);
        let long = format!("diff --git a/x b/x\n@@ -0,0 +1,900 @@\n{}", "+x\n".repeat(900));
        let rows = view(&files, &long, "", &look);
        assert!(plain(rows.last().unwrap()).starts_with("… about 501 more lines"));
    }
}
