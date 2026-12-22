//! Small helpers shared by the whole runtime.

use crate::pyjson::{self, Style};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Seconds since the Unix epoch.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).as_secs_f64()
}

/// A time (seconds since the epoch) in UTC, in `strftime` format.
pub fn utc_time(at: f64, format: &str) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0).unwrap_or_default().format(format).to_string()
}

/// The time now where the person is, in `strftime` format.
pub fn local_time(format: &str) -> String {
    chrono::Local::now().format(format).to_string()
}

/// A time (seconds since the epoch) where the person is, in `strftime` format.
pub fn local_time_at(at: f64, format: &str) -> String {
    let utc = chrono::DateTime::from_timestamp(at as i64, 0).unwrap_or_default();
    utc.with_timezone(&chrono::Local).format(format).to_string()
}

/// The SHA-256 of `data` in lowercase hex.
pub fn sha(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// The JSON in `path`, or `None` when there is no such file.
pub fn read_json(path: &Path) -> io::Result<Option<Value>> {
    match std::fs::read(path) {
        Ok(raw) => pyjson::loads_bytes(&raw).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write `data` as upstream does (one-space indent, UTF-8, trailing newline), atomically. Returns the bytes written.
pub fn write_json(path: &Path, data: &Value) -> io::Result<Vec<u8>> {
    let style = Style { ensure_ascii: false, indent: Some(1), ..Style::default() };
    let raw = (pyjson::dumps_with(data, style) + "\n").into_bytes();
    let tmp = with_added_suffix(path, ".tmp");
    std::fs::write(&tmp, &raw)?;
    replace(&tmp, path)?;
    Ok(raw)
}

/// `path` with `suffix` added after its whole name.
pub fn with_added_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Move `from` over `to` in one step. On Windows a reader (an editor, a virus scanner) can hold the target open for a
/// moment, which makes the move fail with "access denied"; it is tried again for up to about a second.
pub fn replace(from: &Path, to: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            done => return done,
        }
    }
}

/// A file held against other processes. It is let go explicitly: a program that another thread is just starting has a
/// copy of the handle for a moment, which would otherwise keep the lock past the end of this one.
#[derive(Debug)]
pub struct FileLock(File);

impl FileLock {
    fn open(path: &Path) -> io::Result<File> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Windows locks only a file opened to read or write; opened to append, the lock is refused.
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
    }

    /// Wait until the file is free.
    pub fn wait(path: &Path) -> io::Result<FileLock> {
        let file = FileLock::open(path)?;
        file.lock()?;
        Ok(FileLock(file))
    }

    /// `None` when someone else has it.
    pub fn take(path: &Path) -> io::Result<Option<FileLock>> {
        let file = FileLock::open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(FileLock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Keep the first and last halves of a text longer than `limit` characters, saying what was cut and where the whole
/// text is. A `limit` of 0 keeps everything.
pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&str>) -> String {
    let len = if limit == 0 { 0 } else { text.chars().count() };
    if len <= limit {
        return text.to_string();
    }
    let head = limit / 2;
    let tail = limit - head;
    let removed = len - limit;
    let place = full_path.map(|p| format!("; full output: {p}")).unwrap_or_default();
    let at = |n: usize| text.char_indices().nth(n).map_or(text.len(), |(i, _)| i);
    format!("{}\n…[{removed} chars truncated{place}]…\n{}", &text[..at(head)], &text[at(len - tail)..])
}

/// The first `n` characters of `text` (Python's `text[:n]`).
pub fn clip(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(i, _)| &text[..i])
}

/// A number with thousands separators (Python's `{n:,}`).
pub fn commas(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::from(if n < 0 { "-" } else { "" });
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn dev_message(text: &str) -> Value {
    json!({"type": "message", "role": "developer", "content": [{"type": "input_text", "text": text}]})
}

pub fn user_message(parts: Vec<Value>) -> Value {
    json!({"type": "message", "role": "user", "content": parts})
}

/// An `input_text` part.
pub fn text_part(text: &str) -> Value {
    json!({"type": "input_text", "text": text})
}

/// Whether Python would treat `v` as true: not null, false, zero or empty.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `v` as Python's `str()` shows it: a string as it is, the other values in Python's words.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        other => pyjson::dumps_unicode(other),
    }
}

/// A path as bash and every other program can read it: on Windows with forward slashes (a backslash is an escape in
/// bash) and without the `\\\\?\\` prefix; elsewhere as it is.
pub fn shell_path(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        windows_shell_path(&text)
    } else {
        text.into_owned()
    }
}

fn windows_shell_path(text: &str) -> String {
    let plain = match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_string(),
    };
    plain.replace('\\', "/")
}

/// Python's `{x:g}`: six significant digits, no trailing zeros.
pub fn general(x: f64) -> String {
    let sci = format!("{x:.5e}");
    let exp: i32 = sci.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0);
    let trimmed = |s: &str| match s.contains('.') {
        true => s.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => s.to_string(),
    };
    if (-4..6).contains(&exp) {
        return trimmed(&format!("{x:.*}", (5 - exp) as usize));
    }
    let mantissa = trimmed(sci.split_once('e').map_or("", |(m, _)| m));
    format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// Bytes from the system's random source.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    getrandom::fill(&mut out).expect("the system's random source");
    out
}

/// A random number in `low..high`.
pub fn random_between(low: f64, high: f64) -> f64 {
    low + (high - low) * (u64::from_le_bytes(random_bytes()) as f64 / (u64::MAX as f64 + 1.0))
}

/// A random (version 4) UUID, as 32 hex digits.
pub fn uuid4_hex() -> String {
    let mut b: [u8; 16] = random_bytes();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    hex(&b)
}

/// A UUID with its dashes, from its 32 hex digits; `None` when it is not one.
pub fn uuid_text(id: &str) -> Option<String> {
    let digits: String = id.trim().chars().filter(|c| *c != '-').collect::<String>().to_lowercase();
    if digits.len() != 32 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let parts = [&digits[..8], &digits[8..12], &digits[12..16], &digits[16..20], &digits[20..]];
    Some(parts.join("-"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_middle_keeps_head_and_tail() {
        let s = truncate_middle(&("a".repeat(100) + &"b".repeat(100)), 50, Some("/x/out.txt"));
        assert!(s.starts_with(&"a".repeat(25)) && s.ends_with(&"b".repeat(25)));
        assert!(s.contains("150 chars truncated; full output: /x/out.txt"));
        assert_eq!(truncate_middle("short", 50, None), "short");
        assert_eq!(truncate_middle("很长的文字", 3, None), "很\n…[2 chars truncated]…\n文字");
        assert_eq!(truncate_middle("anything", 0, None), "anything");
    }

    #[test]
    fn json_files_are_written_whole_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        assert!(read_json(&path).unwrap().is_none());
        for value in [json!({"é": 1}), json!({"b": [true], "a": null})] {
            let raw = write_json(&path, &value).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), raw);
            assert_eq!(read_json(&path).unwrap(), Some(value));
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\n \"b\": [\n  true\n ],\n \"a\": null\n}\n");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1); // no temporary file left behind
        std::fs::write(&path, "{").unwrap();
        assert_eq!(read_json(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn small_formats() {
        assert_eq!(sha(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!([0, 999, 1000, 1234567, -1234].map(commas), ["0", "999", "1,000", "1,234,567", "-1,234"]);
        assert_eq!(utc_time(1_797_908_572.9, "%Y-%m-%dT%H:%M:%SZ"), "2026-12-22T03:02:52Z");
        assert_eq!(local_time("%H:%M:%S").len(), 8);
        let shown = [0.2, 0.193_456_78, 600.0, 5.0, 1e-5, 1_234_567.0].map(general);
        assert_eq!(shown, ["0.2", "0.193457", "600", "5", "1e-05", "1.23457e+06"]);
        assert_eq!(windows_shell_path(r"\\?\C:\Users\a b\x.json"), "C:/Users/a b/x.json");
        assert_eq!(windows_shell_path(r"\\?\UNC\host\share\x"), "//host/share/x");
        let id = uuid4_hex();
        assert_eq!((id.len(), &id[12..13]), (32, "4"));
        assert_eq!(uuid_text(&id).unwrap().replace('-', ""), id);
        assert_eq!(uuid_text("nope"), None);
        assert!((0..100).all(|_| (0.9..1.1).contains(&random_between(0.9, 1.1))));
        assert_eq!((clip("héllo", 2), clip("ab", 5)), ("hé", "ab"));
        assert_eq!(with_added_suffix(Path::new("d/meta.json"), ".tmp"), Path::new("d/meta.json.tmp"));
    }
}
