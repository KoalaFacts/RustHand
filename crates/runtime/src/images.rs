//! Image parts of a transcript, in whichever of the three wire formats, and how an edit changed them.

use crate::pyjson::{self, Style};
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use base64::engine::DecodePaddingMode;
use base64::{alphabet, Engine};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// A rough per-image figure for the display's estimate (not billed, not sent).
pub const IMAGE_TOKENS_EST: i64 = 1500;
/// Text a model may add beside the images it views ("[screenshot of ...]"), in characters.
pub const VIEW_LABEL_CHARS: usize = 400;

/// Accepts what is left when base64 text is cut: no padding, stray trailing bits.
const LENIENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// The media type of an image the APIs accept, from its first bytes.
pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => Some("image/png"),
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// An `input_image` part for `data`, or `None` when it is not a png, jpeg, gif or webp image.
pub fn image_part(data: &[u8]) -> Option<Value> {
    let url = format!("data:{};base64,{}", image_mime(data)?, STANDARD.encode(data));
    Some(json!({"type": "input_image", "image_url": url, "detail": "auto"}))
}

/// Responses, Messages and Chat Completions names of an image part.
fn is_image_type(kind: &Value) -> bool {
    matches!(kind.as_str(), Some("input_image" | "image" | "image_url"))
}

/// (JSON characters without image data, number of images) of transcript items. An image is hundreds of KB of base64
/// but only a thousand or two tokens, so a context estimate scaled by bytes must leave images out.
pub fn text_size(items: &[Value]) -> (usize, i64) {
    fn strip(v: &Value, images: &mut i64) -> Value {
        match v {
            Value::Object(map) if is_image_type(&v["type"]) => {
                *images += 1;
                json!({"type": map["type"]})
            }
            Value::Object(map) => map.iter().map(|(k, x)| (k.clone(), strip(x, images))).collect::<Map<_, _>>().into(),
            Value::Array(items) => items.iter().map(|x| strip(x, images)).collect(),
            other => other.clone(),
        }
    }
    let mut images = 0;
    let stripped = Value::Array(items.iter().map(|x| strip(x, &mut images)).collect());
    (pyjson::dumps_unicode(&stripped).chars().count(), images)
}

/// The context after an edit, from the context before it (`before_tokens`): text scaled by its size, images counted.
/// Returns (estimate, images before, images after).
pub fn estimate_tokens(before_tokens: i64, before: &[Value], after: &[Value]) -> (Option<i64>, i64, i64) {
    let ((b, bi), (a, ai)) = (text_size(before), text_size(after));
    if before_tokens == 0 || b == 0 {
        return (None, bi, ai);
    }
    let text = (before_tokens - bi * IMAGE_TOKENS_EST).max(0);
    let est = text as f64 * a as f64 / b as f64 + (ai * IMAGE_TOKENS_EST) as f64;
    (Some(est.round_ties_even() as i64), bi, ai)
}

/// An image part's data: a data: URL, base64, or a URL.
pub fn image_payload(part: &Value) -> &str {
    let candidates = if part["type"] == "image" {
        [&part["source"]["data"], &part["source"]["url"]]
    } else {
        [&part["image_url"]["url"], &part["image_url"]]
    };
    candidates.into_iter().filter_map(Value::as_str).find(|s| !s.is_empty()).unwrap_or_default()
}

/// `{"kb": size, "w": width, "h": height}` of a base64 image (width and height when the header gives them).
pub fn image_size(payload: &str) -> Value {
    let b64 = match payload.split_once("base64,") {
        Some((_, data)) if payload.starts_with("data:") => data,
        _ => payload,
    };
    let mut out = json!({"kb": b64.len() * 3 / 4 / 1024});
    let head = LENIENT.decode(&b64.as_bytes()[..b64.len().min(87_384)]).unwrap_or_default();
    if let Some((w, h)) = pixel_size(&head) {
        out["w"] = w.into();
        out["h"] = h.into();
    }
    out
}

fn pixel_size(head: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| Some(u32::from(u16::from_be_bytes(head.get(i..i + 2)?.try_into().ok()?)));
    let le16 = |i: usize| Some(u32::from(u16::from_le_bytes(head.get(i..i + 2)?.try_into().ok()?)));
    let be32 = |i: usize| Some(u32::from_be_bytes(head.get(i..i + 4)?.try_into().ok()?));
    match image_mime(head)? {
        "image/png" => Some((be32(16)?, be32(20)?)),
        "image/gif" => Some((le16(6)?, le16(8)?)),
        "image/jpeg" => {
            let mut i = 2;
            while i + 9 < head.len() && head[i] == 0xff {
                let marker = head[i + 1];
                if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                    return Some((be16(i + 7)?, be16(i + 5)?));
                }
                i += 2 + be16(i + 2)? as usize;
            }
            None
        }
        _ => None,
    }
}

/// One piece of a transcript flattened for comparing two versions of it.
#[derive(Debug, PartialEq)]
enum Piece {
    Text(String),
    Image(String),
    /// A user message's own fields.
    User(String),
    /// Anything else's own fields.
    Other(String),
}

/// A string content and a list of one text block are the same text, so turning one into the other is not a change.
fn flatten(value: &Value, out: &mut Vec<Piece>) {
    match value {
        Value::Null => {}
        Value::String(s) => out.push(Piece::Text(s.clone())),
        Value::Array(items) => items.iter().for_each(|v| flatten(v, out)),
        Value::Object(map) if is_image_type(&value["type"]) => {
            debug_assert!(!map.is_empty());
            out.push(Piece::Image(image_payload(value).to_string()));
        }
        Value::Object(map) => {
            let textual = matches!(value["type"].as_str(), Some("text" | "input_text" | "output_text"))
                || value["type"].is_null();
            if let (true, Some(text), false) = (textual, value["text"].as_str(), map.contains_key("content")) {
                return out.push(Piece::Text(text.to_string()));
            }
            let own: Map<String, Value> =
                map.iter().filter(|(k, _)| *k != "content").map(|(k, v)| (k.clone(), v.clone())).collect();
            let own = Value::Object(own);
            let text = pyjson::dumps_with(&own, Style { ensure_ascii: false, sort_keys: true, ..Style::default() });
            let user = own["role"] == "user" && (own["type"].is_null() || own["type"] == "message");
            out.push(if user { Piece::User(text) } else { Piece::Other(text) });
            flatten(&value["content"], out);
        }
        other => out.push(Piece::Other(pyjson::dumps(other))),
    }
}

/// When an edit only puts images into the transcript, the way the prompt tells the model to view one, the new images'
/// sizes; `None` when it changed anything else. Short labels beside the images, a user message holding them, and
/// images taken out at the same time (swapping a screenshot for a newer one) still count as viewing.
pub fn viewed_images(before: &[Value], after: &[Value]) -> Option<Vec<Value>> {
    let pieces = |items: &[Value]| {
        let mut out = Vec::new();
        items.iter().for_each(|v| flatten(v, &mut out));
        out.into_iter().partition::<Vec<_>, _>(|p| matches!(p, Piece::Image(_)))
    };
    let (old_images, old) = pieces(before);
    let (new_images, new) = pieces(after);
    let data = |p: &Piece| match p {
        Piece::Image(d) => d.clone(),
        _ => String::new(),
    };
    let had: HashSet<String> = old_images.iter().map(data).collect();
    let added: Vec<String> = new_images.iter().map(data).filter(|d| !had.contains(d)).collect();
    if added.is_empty() {
        return None;
    }
    let (mut matched, mut label) = (0, 0);
    for piece in &new {
        if old.get(matched) == Some(piece) {
            matched += 1;
            continue;
        }
        match piece {
            Piece::Text(t) => label += t.chars().count(),
            Piece::User(_) => {}
            _ => return None,
        }
    }
    (matched == old.len() && label <= VIEW_LABEL_CHARS).then(|| added.iter().map(|d| image_size(d)).collect())
}

/// Replace every `input_image` part in `items` with a short text stand-in. Returns how many were removed.
pub fn strip_image_parts(items: &mut [Value]) -> usize {
    let mut removed = 0;
    for part in items.iter_mut().filter_map(|it| it.get_mut("content")?.as_array_mut()).flatten() {
        if part["type"] == "input_image" {
            removed += 1;
            *part = crate::util::text_part(
                "[harness] an attached image was removed because the API rejected it as invalid image data]",
            );
        }
    }
    removed
}

/// Remove every reasoning item. Returns how many were removed.
pub fn strip_reasoning_items(items: &mut Vec<Value>) -> usize {
    let before = items.len();
    items.retain(|it| it["type"] != "reasoning");
    before - items.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32, fill: u8) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(w.to_be_bytes());
        data.extend(h.to_be_bytes());
        data.extend([fill; 64]);
        data
    }

    #[test]
    fn images_are_told_by_their_bytes() {
        assert_eq!(image_mime(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(image_mime(b"GIF89a"), Some("image/gif"));
        assert_eq!(image_part(b"<html>error page</html>"), None);
        let part = image_part(&png(3, 2, 0)).unwrap();
        assert!(part["image_url"].as_str().unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert_eq!(image_size(image_payload(&part)), json!({"kb": 0, "w": 3, "h": 2}));
    }

    #[test]
    fn sizes_come_from_gif_and_jpeg_headers_and_cut_data_is_no_error() {
        let size = |raw: &[u8]| image_size(&STANDARD.encode(raw));
        assert_eq!(size(b"GIF89a\x40\x01\xf0\x00rest"), json!({"kb": 0, "w": 320, "h": 240}));
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xc0, 0, 17, 8, 0, 100, 0, 200];
        jpeg.extend([0; 12]);
        assert_eq!(size(&jpeg), json!({"kb": 0, "w": 200, "h": 100}));
        assert_eq!(image_size("https://example.com/a.png"), json!({"kb": 0}));
        assert_eq!(image_size(&"A".repeat(4097))["kb"], 3);
    }

    #[test]
    fn the_context_estimate_after_an_edit_counts_images_not_their_bytes() {
        let text = vec![crate::util::user_message(vec![crate::util::text_part(&"x".repeat(4000))])];
        let url = "data:image/png;base64,".to_string() + &"A".repeat(1_000_000);
        let image = crate::util::user_message(vec![json!({"type": "input_image", "image_url": url})]);
        let both = [text.clone(), vec![image]].concat();
        let (size, images) = text_size(&both);
        assert!(size < 5000 && images == 1);
        let (est, i0, i1) = estimate_tokens(10_000, &text, &both);
        assert!((est.unwrap() - 11_500).abs() < 575 && (i0, i1) == (0, 1));
        let (est, _, _) = estimate_tokens(11_500, &both, &text);
        assert!((est.unwrap() - 10_000).abs() < 500);
        assert_eq!(estimate_tokens(0, &text, &both), (None, 0, 1));
    }

    #[test]
    fn an_edit_counts_as_viewing_images_only_when_it_adds_images_and_nothing_else() {
        let new = STANDARD.encode(png(1400, 954, 0));
        let old = STANDARD.encode([b"\x89PNG\r\n\x1a\n".as_slice(), &[1; 64]].concat());
        let part = |data: &str| json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}});
        let (image, shown) = (part(&new), part(&old));
        let text = |t: &str| json!({"type": "text", "text": t});
        let user = |content: Value| json!({"role": "user", "content": content});
        let before = vec![
            user(json!("look at my screenshots")),
            json!({"role": "assistant", "content": [text("ok")]}),
            user(json!([text("earlier"), shown])),
        ];
        let labelled_first =
            user(json!([text("look at my screenshots"), text("[screenshots attached]"), image, image]));
        let labelled = [vec![labelled_first], before[1..].to_vec()].concat();
        let size = json!({"kb": 0, "w": 1400, "h": 954});
        assert_eq!(viewed_images(&before, &labelled), Some(vec![size.clone(), size.clone()]));
        let swapped = [before[..2].to_vec(), vec![user(json!([text("earlier"), image]))]].concat();
        assert_eq!(viewed_images(&before, &swapped), Some(vec![size.clone()]));
        let url = format!("data:image/png;base64,{new}");
        let extra = crate::util::user_message(vec![json!({"type": "input_image", "image_url": url})]);
        let appended = [before.clone(), vec![extra.clone()]].concat();
        assert_eq!(viewed_images(&before, &appended), Some(vec![size]));
        assert_eq!(viewed_images(&labelled, &before), None); // images taken out: an edit
        let rewritten = [vec![user(json!("rewritten"))], before[1..].to_vec(), vec![extra.clone()]].concat();
        assert_eq!(viewed_images(&before, &rewritten), None);
        let dropped = [before[1..].to_vec(), vec![extra]].concat();
        assert_eq!(viewed_images(&before, &dropped), None); // an item dropped as well
    }

    #[test]
    fn rejected_images_and_reasoning_are_taken_out() {
        let mut items = vec![
            json!({"type": "reasoning", "id": "r"}),
            crate::util::user_message(vec![crate::util::text_part("a"), json!({"type": "input_image"})]),
            json!({"role": "user", "content": "plain"}),
        ];
        assert_eq!(strip_image_parts(&mut items), 1);
        assert_eq!(items[1]["content"][1]["type"], "input_text");
        assert_eq!((strip_reasoning_items(&mut items), items.len()), (1, 2));
    }
}
