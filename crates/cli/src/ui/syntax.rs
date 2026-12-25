//! Code in a reply, in the palette's own few colours: comments, strings, numbers, keywords and the names being
//! defined. A small reader for each family of languages, not a parser: what it does not know stays plain.

use super::palette::Palette;
use super::text::{span, Line, Rgb, Style};

struct Language {
    names: &'static [&'static str],
    keywords: &'static str,
    /// Words that give a value: true, null.
    constants: &'static str,
    /// The word after one of these is being defined.
    defines: &'static [&'static str],
    comment: &'static [&'static str],
    block: Option<(&'static str, &'static str)>,
    quotes: &'static [&'static str],
    ignore_case: bool,
}

const PLAIN: Language = Language {
    names: &[],
    keywords: "",
    constants: "",
    defines: &[],
    comment: &[],
    block: None,
    quotes: &["\"", "'"],
    ignore_case: false,
};
const C: Language = Language { comment: &["//"], block: Some(("/*", "*/")), ..PLAIN };

const LANGUAGES: &[Language] = &[
    Language {
        names: &["python", "py", "python3", "pyi"],
        keywords: "and as assert async await break class continue def del elif else except finally for from global if \
                   import in is lambda match nonlocal not or pass raise return try while with yield case",
        constants: "True False None",
        defines: &["def", "class"],
        comment: &["#"],
        quotes: &["\"\"\"", "'''", "\"", "'"],
        ..PLAIN
    },
    Language {
        names: &["rust", "rs"],
        keywords: "as async await break const continue crate dyn else enum extern fn for if impl in let loop match mod \
                   move mut pub ref return self Self static struct super trait type unsafe use where while",
        constants: "true false None",
        defines: &["fn", "struct", "enum", "trait", "mod", "type"],
        quotes: &["\""],
        ..C
    },
    Language {
        names: &["javascript", "js", "jsx", "typescript", "ts", "tsx", "mjs"],
        keywords: "abstract as async await break case catch class const continue debugger declare default delete do else \
                   enum export extends finally for from function get if implements import in instanceof interface keyof \
                   let namespace new of private protected public readonly return satisfies set static super switch this \
                   throw try type typeof var void while yield",
        constants: "true false null undefined NaN",
        defines: &["function", "class", "interface", "enum", "type", "namespace"],
        quotes: &["\"", "'", "`"],
        ..C
    },
    Language {
        names: &["csharp", "cs", "c#"],
        keywords: "abstract as async await base bool break byte case catch char checked class const continue decimal \
                   default delegate do double else enum event explicit extern finally fixed float for foreach get goto \
                   if implicit in init int interface internal is lock long namespace new object operator out override \
                   params partial private protected public readonly record ref required return sealed set short static \
                   string struct switch this throw try typeof uint ulong unsafe using var virtual void volatile when \
                   where while with yield",
        constants: "true false null",
        defines: &["class", "struct", "interface", "enum", "record", "namespace"],
        ..C
    },
    Language {
        names: &["c", "cpp", "c++", "h", "hpp", "cc", "java", "kotlin", "kt", "swift", "scala", "dart", "php"],
        keywords: "abstract auto bool boolean break case catch char class const constexpr continue default delete do \
                   double else enum explicit extends extern final finally float for friend fun func function goto guard \
                   if implements import in inline instanceof int interface internal is let long namespace new noexcept \
                   object open operator override package private protected protocol public register return short signed \
                   sizeof static struct super switch template this throw throws try typedef typename union unsigned \
                   using val var virtual void volatile when where while",
        constants: "true false null nullptr nil NULL",
        defines: &["class", "struct", "enum", "interface", "namespace", "fun", "func", "function", "protocol"],
        ..C
    },
    Language {
        names: &["go", "golang"],
        keywords: "break case chan const continue default defer else fallthrough for func go goto if import interface \
                   map package range return select struct switch type var",
        constants: "true false nil iota",
        defines: &["func", "type"],
        quotes: &["\"", "'", "`"],
        ..C
    },
    Language {
        names: &["bash", "sh", "shell", "zsh", "console", "fish", "powershell", "ps1", "dockerfile", "makefile", "make"],
        keywords: "if then else elif fi for while until do done case esac in function select return break continue \
                   export local readonly declare unset source alias set FROM RUN COPY CMD ENTRYPOINT ENV WORKDIR ARG",
        defines: &["function"],
        comment: &["#"],
        ..PLAIN
    },
    Language {
        names: &["json", "jsonc", "json5"],
        constants: "true false null",
        quotes: &["\""],
        ..C
    },
    Language {
        names: &["yaml", "yml", "toml", "ini", "cfg", "conf", "properties"],
        constants: "true false null yes no on off",
        comment: &["#", ";"],
        ..PLAIN
    },
    Language {
        names: &["sql", "postgres", "mysql", "sqlite"],
        keywords: "select from where and or not in is as join left right inner outer full on group by order having limit \
                   offset insert into values update set delete create table view index drop alter add primary key \
                   foreign references unique default union all distinct case when then else end exists between like with \
                   returning begin commit rollback asc desc",
        constants: "null true false",
        comment: &["--"],
        block: Some(("/*", "*/")),
        ignore_case: true,
        ..PLAIN
    },
    Language {
        names: &["html", "xml", "svg", "xaml", "vue", "svelte"],
        block: Some(("<!--", "-->")),
        ..PLAIN
    },
    Language { names: &["css", "scss", "less"], block: Some(("/*", "*/")), ..PLAIN },
    Language {
        names: &["ruby", "rb", "lua", "perl", "r", "elixir", "ex"],
        keywords: "and begin break case class def do else elsif elseif end ensure for function if in local module next \
                   not or redo repeat require rescue retry return self super then unless until when while yield my sub \
                   use",
        constants: "true false nil TRUE FALSE NULL",
        defines: &["def", "class", "module", "function", "sub"],
        comment: &["#", "--"],
        ..PLAIN
    },
];

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `code` as rows, its colours those of `name`d language.
pub fn highlight(code: &str, name: &str, p: &Palette) -> Vec<Line> {
    let code = code.replace('\t', "    ");
    let name = name.to_lowercase();
    if matches!(name.as_str(), "diff" | "patch") {
        return code.split('\n').map(|line| vec![span(diff_style(line, p), line)]).collect();
    }
    let Some(language) = LANGUAGES.iter().find(|l| l.names.contains(&name.as_str())) else {
        return code.split('\n').map(|line| vec![span(Style::PLAIN, line)]).collect();
    };
    let mut rows: Vec<Line> = vec![Vec::new()];
    for (style, text) in pieces(&code, language, p) {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                rows.push(Vec::new());
            }
            let row = rows.last_mut().expect("there is a row");
            match row.last_mut() {
                _ if part.is_empty() => {}
                Some(last) if last.style == style => last.text.push_str(part),
                _ => row.push(span(style, part)),
            }
        }
    }
    rows
}

fn diff_style(line: &str, p: &Palette) -> Style {
    match line.as_bytes().first() {
        _ if line.starts_with("+++") || line.starts_with("---") => Style::PLAIN.bold(),
        Some(b'+') => Style::fg(p.add),
        Some(b'-') => Style::fg(p.del),
        Some(b'@') => p.accent(),
        _ => Style::PLAIN,
    }
}

fn pieces<'a>(code: &'a str, language: &Language, p: &Palette) -> Vec<(Style, &'a str)> {
    let markup = language.block.is_some_and(|(open, _)| open == "<!--");
    let has = |list: &str, word: &str| {
        list.split_whitespace().any(|w| if language.ignore_case { w.eq_ignore_ascii_case(word) } else { w == word })
    };
    let color = |c: Rgb| Style::fg(c);
    let mut out: Vec<(Style, &str)> = Vec::new();
    let (mut at, mut defining, mut in_tag) = (0, false, false);
    while let Some(c) = code[at..].chars().next() {
        let rest = &code[at..];
        let before = code[..at].chars().next_back();
        let starts_line_comment = language.comment.iter().any(|mark| {
            // in a shell, `$#` and `a#b` are no comments, nor is a `;` in the middle of a setting
            rest.starts_with(mark) && (*mark == "//" || *mark == "--" || before.is_none_or(char::is_whitespace))
        });
        let line = rest.find('\n').unwrap_or(rest.len());
        let block = language.block.filter(|(open, _)| rest.starts_with(open));
        let quote = language.quotes.iter().find(|q| rest.starts_with(**q) && (!markup || in_tag));
        let (style, length) = if starts_line_comment {
            (p.dim().italic(), line)
        } else if let Some((open, close)) = block {
            (p.dim().italic(), rest[open.len()..].find(close).map_or(rest.len(), |i| open.len() + i + close.len()))
        } else if let Some(quote) = quote {
            (color(p.string), string(rest, quote))
        } else if markup && (c == '<' || in_tag && matches!(c, '>' | '/')) {
            let name = rest[1..].trim_start_matches('/');
            let slash = rest.len() - 1 - name.len();
            in_tag = c == '<' || c == '/' && !rest.starts_with("/>");
            let name = if c == '<' { name.find(|c| !word(c) && !"-:".contains(c)).unwrap_or(name.len()) } else { 0 };
            (p.accent(), 1 + if c == '<' { slash + name } else { 0 })
        } else if c.is_ascii_digit() && !before.is_some_and(word) {
            let end = rest.find(|c| !word(c) && c != '.').unwrap_or(rest.len());
            (color(p.number), rest[..end].trim_end_matches('.').len())
        } else if word(c) {
            let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
            let found = &rest[..end];
            let style = if has(language.keywords, found) {
                p.accent()
            } else if has(language.constants, found) {
                color(p.number)
            } else if defining || markup && in_tag {
                color(p.code)
            } else {
                Style::PLAIN
            };
            defining = language.defines.contains(&found);
            (style, end)
        } else {
            if !c.is_whitespace() {
                defining = false;
            }
            (Style::PLAIN, c.len_utf8())
        };
        out.push((style, &rest[..length]));
        at += length;
    }
    out
}

/// How long the string is that `text` starts with. One that is not closed ends with its line, except those that may go
/// over several.
fn string(text: &str, quote: &str) -> usize {
    let long = quote.len() == 3 || quote == "`";
    let mut chars = text.char_indices().skip(quote.len());
    while let Some((i, c)) = chars.next() {
        if text[i..].starts_with(quote) {
            return i + quote.len();
        }
        if c == '\n' && !long {
            return i;
        }
        if c == '\\' {
            chars.next();
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::super::palette::{DARK, LIGHT};
    use super::super::text::plain_lines;
    use super::*;

    fn style_of(rows: &[Line], text: &str) -> Style {
        rows.iter().flatten().find(|s| s.text.contains(text)).unwrap_or_else(|| panic!("no {text:?} in {rows:?}")).style
    }

    #[test]
    fn code_is_in_the_palettes_colours() {
        for p in [&DARK, &LIGHT] {
            let rows = highlight("def f(n):\n    return 'x' * 12  # why\n", "python", p);
            assert_eq!(rows.len(), 3);
            assert_eq!((style_of(&rows, "def"), style_of(&rows, "f")), (p.accent(), p.accent()));
            assert_eq!(rows[0][2], span(Style::fg(p.code), "f"));
            assert_eq!((style_of(&rows, "'x'"), style_of(&rows, "12")), (Style::fg(p.string), Style::fg(p.number)));
            assert_eq!(style_of(&rows, "# why"), p.dim().italic());
            assert!(rows.iter().flatten().all(|s| s.style.bg.is_none())); // on the terminal's own ground
        }
    }

    #[test]
    fn languages_have_their_own_rules() {
        let of = |code: &str, name: &str, part: &str| style_of(&highlight(code, name, &DARK), part);
        assert_eq!(of("let s: &'a str = \"a\\\"b\"; // x", "rust", "a\\\"b"), Style::fg(DARK.string));
        assert_eq!(of("public record Point(int X);", "csharp", "Point"), Style::fg(DARK.code));
        assert_eq!(of("echo $# # count", "sh", "count"), DARK.dim().italic());
        assert_eq!(of("echo $# done", "sh", "done"), DARK.accent());
        assert_eq!(of("SELECT 1 -- x", "sql", "SELECT"), DARK.accent());
        assert_eq!(of("<a href=\"x\">it's</a>", "html", "it"), Style::PLAIN);
        assert_eq!(of("<a href=\"x\">it's</a>", "html", "\"x\""), Style::fg(DARK.string));
        assert_eq!(of("+new\n-old", "diff", "-old"), Style::fg(DARK.del));
        assert_eq!(of("def f", "unknown", "def f"), Style::PLAIN);
    }

    #[test]
    fn nothing_is_lost_or_added() {
        let texts =
            ["'open\nnext \"\"\"a\nb", "/* never closed 中文", "<", "</", "<a b", "`x\ny", "\\", "1.2.", "#", "a'"];
        for language in LANGUAGES {
            for text in texts {
                assert_eq!(plain_lines(&highlight(text, language.names[0], &DARK)), text);
            }
        }
    }
}
