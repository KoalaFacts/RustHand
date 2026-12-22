//! JSON text exactly as Python's `json` module writes it.
//!
//! Requests, transcripts, journals and trace hashes are compared byte for byte with upstream, so the separators,
//! escapes and number formats have to be Python's rather than serde_json's.

use serde_json::{Map, Value};
use std::fmt::Write;

/// Options of Python's `json.dumps`. [`Style::default`] is `json.dumps(value)`.
#[derive(Clone, Copy, Debug)]
pub struct Style {
    pub ensure_ascii: bool,
    /// `separators=(",", ":")`
    pub compact: bool,
    pub indent: Option<usize>,
    pub sort_keys: bool,
}

impl Default for Style {
    fn default() -> Self {
        Style { ensure_ascii: true, compact: false, indent: None, sort_keys: false }
    }
}

/// `json.dumps(value)`
pub fn dumps(value: &Value) -> String {
    dumps_with(value, Style::default())
}

/// `json.dumps(value, ensure_ascii=False)`
pub fn dumps_unicode(value: &Value) -> String {
    dumps_with(value, Style { ensure_ascii: false, ..Style::default() })
}

/// `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`
pub fn dumps_compact(value: &Value) -> String {
    dumps_with(value, Style { ensure_ascii: false, compact: true, ..Style::default() })
}

pub fn dumps_with(value: &Value, style: Style) -> String {
    let mut out = String::new();
    write_value(&mut out, value, style, 0);
    out
}

fn write_value(out: &mut String, value: &Value, style: Style, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => out.push_str(&float_repr(f)),
            _ => {
                let _ = write!(out, "{n}");
            }
        },
        Value::String(s) => write_string(out, s, style.ensure_ascii),
        Value::Array(items) => {
            if items.is_empty() {
                return out.push_str("[]");
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                separate(out, style, depth + 1, i > 0);
                write_value(out, item, style, depth + 1);
            }
            close(out, style, depth, ']');
        }
        Value::Object(map) => write_object(out, map, style, depth),
    }
}

fn write_object(out: &mut String, map: &Map<String, Value>, style: Style, depth: usize) {
    if map.is_empty() {
        return out.push_str("{}");
    }
    let mut entries: Vec<(&String, &Value)> = map.iter().collect();
    if style.sort_keys {
        entries.sort_by(|a, b| a.0.cmp(b.0)); // UTF-8 order is code point order, which is Python's
    }
    out.push('{');
    for (i, (key, value)) in entries.into_iter().enumerate() {
        separate(out, style, depth + 1, i > 0);
        write_string(out, key, style.ensure_ascii);
        out.push_str(if style.compact { ":" } else { ": " });
        write_value(out, value, style, depth + 1);
    }
    close(out, style, depth, '}');
}

fn separate(out: &mut String, style: Style, depth: usize, comma: bool) {
    if comma {
        out.push(',');
    }
    match style.indent {
        Some(width) => newline(out, width * depth),
        None if comma && !style.compact => out.push(' '),
        None => {}
    }
}

fn close(out: &mut String, style: Style, depth: usize, bracket: char) {
    if let Some(width) = style.indent {
        newline(out, width * depth);
    }
    out.push(bracket);
}

fn newline(out: &mut String, spaces: usize) {
    out.push('\n');
    out.extend(std::iter::repeat_n(' ', spaces));
}

fn write_string(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || (ensure_ascii && !(' '..='~').contains(&c)) => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `repr` of a float: the shortest digits that read back the same, in exponent form outside 1e-4..1e16.
pub fn float_repr(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "NaN"
        } else if f > 0.0 {
            "Infinity"
        } else {
            "-Infinity"
        }
        .into();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0.0" } else { "0.0" }.into();
    }
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').expect("exponent form");
    let exp: i32 = exp.parse().expect("exponent");
    if (-4..16).contains(&exp) {
        let plain = format!("{f}");
        return if plain.contains('.') { plain } else { plain + ".0" };
    }
    format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

/// Python's `round(x, digits)`: exact decimal value, ties to even.
pub fn round_to(x: f64, digits: usize) -> f64 {
    format!("{x:.digits$}").parse().unwrap_or(x)
}

/// Parse JSON as leniently as Python does about lone surrogates (`"\ud83d"` cut from its pair by a stream or by a
/// slice of an escaped string): each becomes U+FFFD, since a Rust string cannot hold one.
pub fn loads(text: &str) -> serde_json::Result<Value> {
    match serde_json::from_str(text) {
        Ok(v) => Ok(v),
        Err(err) => match replace_lone_surrogates(text) {
            Some(fixed) => serde_json::from_str(&fixed),
            None => Err(err),
        },
    }
}

/// [`loads`] for bytes, which must be UTF-8.
pub fn loads_bytes(raw: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    loads(text).map_err(|e| e.to_string())
}

fn replace_lone_surrogates(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let unit = |i: usize| -> Option<u32> {
        if bytes.get(i) != Some(&b'\\') || bytes.get(i + 1) != Some(&b'u') {
            return None;
        }
        u32::from_str_radix(text.get(i + 2..i + 6)?, 16).ok()
    };
    let (mut out, mut from, mut i, mut changed) = (String::new(), 0, 0, false);
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        match unit(i) {
            Some(0xD800..=0xDBFF) if matches!(unit(i + 6), Some(0xDC00..=0xDFFF)) => i += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&text[from..i]);
                out.push_str("\\ufffd");
                i += 6;
                from = i;
                changed = true;
            }
            _ => i += 2,
        }
    }
    changed.then(|| out + &text[from..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Expected texts were produced by Python 3.10's json module.
    #[test]
    fn text_matches_python() {
        let v = json!({"b": [1, 2.0, 1e-5, 1e16, 123456789.125], "a": "é😀\u{7f}\u{1}\"\\/\n", "e": [], "o": {}});
        assert_eq!(
            dumps(&v),
            r#"{"b": [1, 2.0, 1e-05, 1e+16, 123456789.125], "a": "\u00e9\ud83d\ude00\u007f\u0001\"\\/\n", "e": [], "o": {}}"#
        );
        assert_eq!(
            dumps_compact(&v),
            "{\"b\":[1,2.0,1e-05,1e+16,123456789.125],\"a\":\"é😀\u{7f}\\u0001\\\"\\\\/\\n\",\"e\":[],\"o\":{}}"
        );
        let indented =
            dumps_with(&json!({"a": [1, {"b": null}], "c": []}), Style { indent: Some(1), ..Style::default() });
        assert_eq!(indented, "{\n \"a\": [\n  1,\n  {\n   \"b\": null\n  }\n ],\n \"c\": []\n}");
        let sorted = dumps_with(&json!({"b": 1, "a": 2}), Style { sort_keys: true, ..Style::default() });
        assert_eq!(sorted, r#"{"a": 2, "b": 1}"#);
    }

    #[test]
    fn floats_match_python_repr() {
        for (f, want) in [
            (0.1, "0.1"),
            (0.0001, "0.0001"),
            (0.00001234, "1.234e-05"),
            (1e15, "1000000000000000.0"),
            (9007199254740993.0, "9007199254740992.0"),
            (1.5e300, "1.5e+300"),
            (-2.5e-7, "-2.5e-07"),
            (-0.0, "-0.0"),
        ] {
            assert_eq!(float_repr(f), want);
        }
        assert_eq!(round_to(2.675, 2), 2.67);
        assert_eq!(round_to(0.125, 2), 0.12);
        assert_eq!(round_to(1234.5678, 1), 1234.6);
    }

    #[test]
    fn lone_surrogates_are_replaced_and_pairs_kept() {
        assert_eq!(loads(r#"["\ud83d\ude00 \ud83d x \\ud83d"]"#).unwrap(), json!(["😀 \u{fffd} x \\ud83d"]));
        assert!(loads("{").is_err());
    }
}
