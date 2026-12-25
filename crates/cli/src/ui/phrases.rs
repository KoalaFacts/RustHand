//! What the model did, in words: a reasoning step in the past tense, a run of commands summed up by kind.

use super::rich::{Ink, Rich};
use regex::Regex;
use std::sync::LazyLock;

const IRREGULAR: &[(&str, &str)] = &[
    ("being", "was"),
    ("beginning", "began"),
    ("breaking", "broke"),
    ("bringing", "brought"),
    ("building", "built"),
    ("buying", "bought"),
    ("catching", "caught"),
    ("choosing", "chose"),
    ("coming", "came"),
    ("cutting", "cut"),
    ("dealing", "dealt"),
    ("digging", "dug"),
    ("doing", "did"),
    ("drawing", "drew"),
    ("feeling", "felt"),
    ("finding", "found"),
    ("getting", "got"),
    ("giving", "gave"),
    ("going", "went"),
    ("having", "had"),
    ("hitting", "hit"),
    ("holding", "held"),
    ("keeping", "kept"),
    ("knowing", "knew"),
    ("laying", "laid"),
    ("leading", "led"),
    ("leaving", "left"),
    ("letting", "let"),
    ("losing", "lost"),
    ("making", "made"),
    ("meaning", "meant"),
    ("meeting", "met"),
    ("paying", "paid"),
    ("putting", "put"),
    ("reading", "read"),
    ("running", "ran"),
    ("saying", "said"),
    ("seeing", "saw"),
    ("seeking", "sought"),
    ("selling", "sold"),
    ("sending", "sent"),
    ("setting", "set"),
    ("shooting", "shot"),
    ("showing", "showed"),
    ("sitting", "sat"),
    ("speaking", "spoke"),
    ("spending", "spent"),
    ("splitting", "split"),
    ("standing", "stood"),
    ("sticking", "stuck"),
    ("taking", "took"),
    ("teaching", "taught"),
    ("telling", "told"),
    ("thinking", "thought"),
    ("understanding", "understood"),
    ("winning", "won"),
    ("writing", "wrote"),
];
const NOT_VERBS: &[&str] = &[
    "anything",
    "billing",
    "ceiling",
    "evening",
    "everything",
    "morning",
    "nothing",
    "pricing",
    "something",
    "spring",
    "string",
    "thing",
    "things",
];

fn past(word: &str) -> Option<String> {
    let low = word.to_lowercase();
    if !low.ends_with("ing") || low.len() < 5 || !low.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    if NOT_VERBS.contains(&low.as_str()) {
        return None;
    }
    let irregular = ["", "re", "un", "over", "out", "mis", "under"].iter().find_map(|prefix| {
        let verb = low.strip_prefix(prefix)?;
        IRREGULAR.iter().find(|(ing, _)| *ing == verb).map(|(_, done)| format!("{prefix}{done}"))
    });
    let done = irregular.unwrap_or_else(|| {
        let stem = &low[..low.len() - 3];
        match stem.strip_suffix('y') {
            Some(short) if !short.ends_with(['a', 'e', 'i', 'o', 'u']) => format!("{short}ied"),
            _ if stem.ends_with('e') => format!("{stem}d"),
            _ => format!("{stem}ed"),
        }
    });
    Some(match word.starts_with(char::is_uppercase) {
        true => done[..1].to_uppercase() + &done[1..],
        false => done,
    })
}

/// "Clarifying the task" as "Clarified the task": a reasoning step's title once the step is over. Only a leading -ing
/// word changes, and one joined to it by "and" or "or".
pub fn past_tense(title: &str) -> String {
    let mut words: Vec<String> = title.split(' ').map(String::from).collect();
    let Some(first) = past(&words[0]) else { return title.into() };
    words[0] = first;
    for i in 1..words.len().saturating_sub(1) {
        if let (true, Some(joined)) = (matches!(words[i].as_str(), "and" | "or"), past(&words[i + 1])) {
            words[i + 1] = joined;
        }
    }
    words.join(" ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Search,
    Read,
    List,
    Run,
}

impl Kind {
    /// While it runs, once it has, and what one and several of them are called.
    fn words(self) -> [&'static str; 4] {
        match self {
            Kind::Search => ["Searching for", "Searched for", "pattern", "patterns"],
            Kind::Read => ["Reading", "Read", "file", "files"],
            Kind::List => ["Listing", "Listed", "directory", "directories"],
            Kind::Run => ["Running", "Ran", "shell command", "shell commands"],
        }
    }
}

/// What a command does, from the first in it that is not a cd or an export. What writes a file is run: `cat > f << EOF`
/// writes, it does not read.
pub fn command_kind(command: &str) -> Kind {
    static WRITES: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[^0-9&>])>>?\s*([^\s>][^\s]*)|\btee\b|\bsed\s+(?:-\w+\s+)*-i|\s-(?:delete|exec)\b")
            .expect("a valid pattern")
    });
    static NEXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&&|\|\||[;|\n]").expect("a valid pattern"));
    // a redirection to /dev/null, or of one descriptor into another, writes no file
    let harmless = |to: &str| to.starts_with('&') || to == "/dev/null" || to.starts_with("/dev/null;");
    if WRITES.captures_iter(command).any(|found| !found.get(1).is_some_and(|to| harmless(to.as_str()))) {
        return Kind::Run;
    }
    for part in NEXT.split(command) {
        let mut words = part.split_whitespace();
        return match words.next() {
            None | Some("cd" | "export" | "set" | "source" | "." | "pushd" | "popd") => continue,
            Some("grep" | "rg" | "ag" | "ack" | "find" | "fd") => Kind::Search,
            Some("git") if words.next() == Some("grep") => Kind::Search,
            Some("cat" | "head" | "tail" | "less" | "more" | "nl" | "wc" | "bat") => Kind::Read,
            Some("ls" | "tree" | "du" | "exa" | "eza") => Kind::List,
            Some(_) => Kind::Run,
        };
    }
    Kind::Run
}

/// "Read 2 files, ran 1 shell command", or while one runs "Reading 2 files, running 1 shell command…".
pub fn summary<'a>(commands: impl Iterator<Item = &'a str>, active: bool, ink: Ink) -> Rich {
    let kinds: Vec<Kind> = commands.map(command_kind).collect();
    let mut out = Rich::new();
    for kind in [Kind::Search, Kind::Read, Kind::List, Kind::Run] {
        let count = kinds.iter().filter(|k| **k == kind).count();
        if count == 0 {
            continue;
        }
        let [doing, did, one, many] = kind.words();
        let verb = if active { doing } else { did };
        let verb = match out.is_empty() {
            true => verb.to_string(),
            false => format!(", {}{}", verb[..1].to_lowercase(), &verb[1..]),
        };
        out.push((ink, format!("{verb} ")));
        out.push((if ink == Ink::Dim { Ink::DimBold } else { Ink::Bold }, count.to_string()));
        out.push((ink, format!(" {}", if count == 1 { one } else { many })));
    }
    if active {
        out.push((ink, "…".into()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_that_is_over_is_told_in_the_past() {
        for (now, then) in [
            ("Clarifying the task", "Clarified the task"),
            ("Reading and rewriting the parser", "Read and rewrote the parser"),
            ("Using the cache", "Used the cache"),
            ("Playing it safe", "Played it safe"),
            ("String handling", "String handling"),
            ("Plan for today", "Plan for today"),
            ("", ""),
        ] {
            // "Using" loses its e as every such verb does upstream: "Us" + "ed"
            assert_eq!(past_tense(now), then);
        }
    }

    #[test]
    fn commands_are_summed_up_by_what_they_do() {
        for (command, kind) in [
            ("cd src && rg -n one", Kind::Search),
            ("git grep x", Kind::Search),
            ("git status", Kind::Run),
            ("cat a.txt | wc -l", Kind::Read),
            ("cat a.txt 2>/dev/null", Kind::Read),
            ("cat a.txt 2>&1 > /dev/null", Kind::Read),
            ("cat > notes.md << 'EOF'\nx\nEOF", Kind::Run),
            ("head x >> y", Kind::Run),
            ("find . -name x -delete", Kind::Run),
            ("ls -la", Kind::List),
            ("cat x | tee y", Kind::Run),
            ("", Kind::Run),
        ] {
            assert_eq!(command_kind(command), kind, "{command}");
        }
        let said = |active| {
            let rich = summary(["cat a", "make", "cat b"].into_iter(), active, Ink::Plain);
            rich.into_iter().map(|(_, part)| part).collect::<String>()
        };
        assert_eq!(said(false), "Read 2 files, ran 1 shell command");
        assert_eq!(said(true), "Reading 2 files, running 1 shell command…");
    }
}
