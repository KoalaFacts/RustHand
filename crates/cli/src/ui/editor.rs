//! Ctrl-G: the message in the person's own editor.

use rusthand_runtime::shell::find_program;
use rusthand_runtime::util::uuid4_hex;
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Command;

/// The words of a command line a person set. A backslash is a letter like any other on Windows, where paths have them;
/// there, a setting that is the whole path of a program is one word.
fn words(line: &str) -> Vec<String> {
    if cfg!(windows) && Path::new(line.trim()).is_file() {
        return vec![line.trim().into()];
    }
    let (mut out, mut word, mut quote): (Vec<String>, Option<String>, Option<char>) = (Vec::new(), None, None);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, quote) {
            (c, Some(q)) if c == q => quote = None,
            ('\\', None | Some('"')) if cfg!(unix) => {
                let next = chars.next();
                let word = word.get_or_insert_default();
                // in double quotes a backslash stays, except before what it can escape
                if quote.is_some() && !matches!(next, Some('"' | '\\')) {
                    word.push('\\');
                }
                word.extend(next);
            }
            (c, Some(_)) => word.get_or_insert_default().push(c),
            ('"' | '\'', None) => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (c, None) if c.is_whitespace() => out.extend(word.take()),
            (c, None) => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    out
}

/// $VISUAL or $EDITOR, else what the system has: its name and arguments.
pub fn chosen() -> Vec<String> {
    let set = ["VISUAL", "EDITOR"].iter().filter_map(|name| std::env::var(name).ok());
    let set = set.map(|line| words(&line)).find(|words| !words.is_empty());
    set.unwrap_or_else(|| {
        let name = match cfg!(windows) {
            true => "notepad",
            false if find_program("nano").is_some() => "nano",
            false => "vi",
        };
        vec![name.into()]
    })
}

/// How `program` (by its real name) is told to start at the end of `text`: going on from where the input left off.
fn at_the_end(program: &str, text: &str) -> Option<String> {
    let line = text.split('\n').count();
    let column = text.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
    match program {
        "vim" | "nvim" | "gvim" | "mvim" => Some("+normal! G$".into()),
        "vi" | "nvi" | "pico" => Some(format!("+{line}")),
        "nano" | "rnano" => Some(format!("+{line},{column}")),
        "emacs" | "emacsclient" | "micro" => Some(format!("+{line}:{column}")),
        _ => None,
    }
}

/// Open `path`, whose text is `text`, and wait for the editor to close. The error names the editor.
fn open(path: &Path, text: Option<&str>) -> Result<bool, String> {
    let mut argv = chosen();
    let name = argv.remove(0);
    let said = |e: io::Error| format!("Could not start the editor {name} ({e}): set $VISUAL or $EDITOR");
    let program = find_program(&name).ok_or_else(|| said(io::ErrorKind::NotFound.into()))?;
    // by what it is: macOS's nano is pico under another name, and takes a line but no column; vim.basic is vim
    let real = program.canonicalize().unwrap_or_else(|_| program.clone());
    let real = real.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let place = text.and_then(|text| at_the_end(real.split('.').next().unwrap_or_default(), text));
    let mut args: Vec<OsString> = argv.into_iter().chain(place).map(OsString::from).collect();
    args.push(path.into());
    Command::new(program).args(args).status().map(|status| status.success()).map_err(said)
}

/// A file of the person's own in their editor, on this terminal.
pub fn edit_file(path: &Path) -> Result<bool, String> {
    open(path, None)
}

/// `text` as the person leaves it in their editor; `None` when the editor says it failed (`:cq`).
pub fn edit(text: &str) -> Result<Option<String>, String> {
    let path = std::env::temp_dir().join(format!("rusthand-{}.md", uuid4_hex()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&path).and_then(|mut file| io::Write::write_all(&mut file, text.as_bytes()));
    let edited = written.map_err(|e| e.to_string()).and_then(|()| open(&path, Some(text))).and_then(|saved| {
        let saved = saved.then(|| std::fs::read(&path)).transpose().map_err(|e| e.to_string())?;
        Ok(saved.map(|bytes| {
            let new = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
            let new = new.trim_start_matches('\u{feff}');
            new.strip_suffix('\n').unwrap_or(new).to_string()
        }))
    });
    let _ = std::fs::remove_file(&path);
    edited
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_split_as_a_shell_would() {
        assert_eq!(words("code --wait"), ["code", "--wait"]);
        assert_eq!(words(r#""my editor" -x 'a b'  """#), ["my editor", "-x", "a b", ""]);
        if cfg!(windows) {
            assert_eq!(words(r#""C:\Program Files\x\e.exe" -n"#), [r"C:\Program Files\x\e.exe", "-n"]);
        } else {
            assert_eq!(words(r#"my\ editor "a\"b\c""#), ["my editor", r#"a"b\c"#]);
        }
    }

    #[test]
    fn the_editor_opens_at_the_end_of_what_is_typed() {
        for (name, place) in [("nano", "+2,6"), ("vim", "+normal! G$"), ("emacs", "+2:6"), ("vi", "+2")] {
            assert_eq!(at_the_end(name, "first\nabcde").as_deref(), Some(place));
        }
        assert_eq!(at_the_end("code", "a"), None);
    }
}
