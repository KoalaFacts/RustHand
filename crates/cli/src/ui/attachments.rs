//! Pasted text and images: a placeholder each in the input, and what it stands for when the message is sent.

use crate::context::short_path;
use crate::inputs;
use regex::{Captures, Regex};
use rusthand_runtime::images::image_mime;
use std::path::Path;
use std::sync::LazyLock;

static IMAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[Image #(\d+)\]").expect("a valid pattern"));
/// A paste longer than this, in characters or in lines, stands in the input as one placeholder.
const LONG: usize = 1500;
const MANY_LINES: usize = 20;

struct Image {
    label: String,
    data: Vec<u8>,
    /// Where it is, for the history: from there it can be attached again.
    path: Option<String>,
}

/// Numbered from 1, for as long as the session is open.
#[derive(Default)]
pub struct Attachments {
    images: Vec<Image>,
    pastes: Vec<String>,
}

/// What the model receives of a message.
#[derive(Debug, Default)]
pub struct Composed {
    pub text: String,
    pub images: Vec<Vec<u8>>,
    /// A line for each image, to show under the message.
    pub labels: Vec<String>,
    pub problems: Vec<String>,
}

/// Lines in pasted text as an editor counts them: a newline at the end starts no line of its own.
pub fn paste_lines(data: &str) -> usize {
    data.trim_end_matches('\n').matches('\n').count() + 1
}

/// "512 bytes", "12 KB", "3.4 MB".
pub fn size_text(n: usize) -> String {
    match n {
        0..1024 => format!("{n} bytes"),
        1024..1_048_576 => format!("{} KB", n / 1024),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// `path` in quotes where a message needs them for it to be found again.
fn quoted(path: &str) -> String {
    let safe = |c: char| c.is_alphanumeric() || "/\\:._-~+@%=,".contains(c);
    match path {
        path if path.chars().all(|c| safe(c) && !(c == '\\' && cfg!(unix))) => path.into(),
        path if path.contains('\'') => format!("\"{path}\""),
        path => format!("'{path}'"),
    }
}

impl Attachments {
    /// The placeholder for an image, or why it cannot be sent.
    pub fn add_image(
        &mut self,
        data: Vec<u8>,
        label: &str,
        path: Option<&Path>,
        most: usize,
    ) -> Result<String, String> {
        if image_mime(&data).is_none() {
            return Err(format!("{label} is not a png, jpeg, gif or webp image"));
        }
        if data.len() > most {
            return Err(format!("{label} is {}, above the {} limit", size_text(data.len()), size_text(most)));
        }
        let path = path.map(|path| path.to_string_lossy().into_owned());
        self.images.push(Image { label: label.into(), data, path });
        Ok(format!("[Image #{}] ", self.images.len()))
    }

    /// What goes into the input for pasted `data`, and what to say about it.
    pub fn paste(&mut self, data: &str, cwd: &Path, most: usize) -> (String, Option<String>) {
        let mut problem = None;
        if let Some(path) = inputs::image_path(data, cwd) {
            let label = path.file_name().unwrap_or_default().to_string_lossy();
            let added = std::fs::read(&path).map_err(|e| format!("{label}: {e}"));
            match added.and_then(|image| self.add_image(image, &label, Some(&path), most)) {
                Ok(token) => return (token, None),
                Err(why) => problem = Some(why),
            }
        }
        let lines = paste_lines(data);
        if lines <= MANY_LINES && data.chars().count() <= LONG {
            return (data.into(), problem);
        }
        self.pastes.push(data.into());
        (format!("{} ", self.token(self.pastes.len())), problem)
    }

    fn token(&self, paste: usize) -> String {
        format!("[Pasted text #{paste} +{} lines]", paste_lines(&self.pastes[paste - 1]))
    }

    pub fn expand_pastes(&self, text: &str) -> String {
        static PASTE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\[Pasted text #(\d+) \+\d+ lines\]").expect("a valid pattern"));
        let body = |found: &Captures| {
            let paste = found[1].parse().ok().filter(|n| (1..=self.pastes.len()).contains(n));
            let body = paste.filter(|n| self.token(*n) == found[0]).map(|n| self.pastes[n - 1].clone());
            body.unwrap_or_else(|| found[0].to_string())
        };
        PASTE.replace_all(text, body).into_owned()
    }

    fn image(&self, number: &str) -> Option<&Image> {
        self.images.get(number.parse::<usize>().ok()?.checked_sub(1)?)
    }

    /// What ↑ brings back of a sent message: pasted text whole, an image file by its path (it is attached again); a
    /// clipboard image, which nothing can bring back, is left out.
    pub fn for_history(&self, text: &str) -> String {
        static IMAGE_AND_SPACE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\[Image #(\d+)\]( ?)").expect("a valid pattern"));
        let text = self.expand_pastes(text);
        let named = |found: &Captures| match self.image(&found[1]).and_then(|image| image.path.as_ref()) {
            Some(path) => format!("{}{}", quoted(path), &found[2]),
            None => String::new(),
        };
        IMAGE_AND_SPACE.replace_all(&text, named).into_owned()
    }

    /// The message for a program that reads files by itself: pasted text whole and each image by its path. `None` when one
    /// is from the clipboard and has no path.
    pub fn by_path(&self, text: &str) -> Option<String> {
        let mut named = IMAGE.captures_iter(text).filter_map(|found| self.image(&found[1]));
        named.all(|image| image.path.is_some()).then(|| self.for_history(text))
    }

    /// Pasted text expanded, `[Image #n]` and image files named in the text attached. What is in a paste names nothing:
    /// a log or a web page is full of paths the person never meant.
    pub fn compose(&self, text: &str, cwd: &Path, most: usize) -> Composed {
        let mut out = Composed { text: self.expand_pastes(text), ..Composed::default() };
        let mut seen = Vec::new();
        for found in IMAGE.captures_iter(text) {
            let number = found[1].to_string();
            if let Some(image) = self.image(&number).filter(|_| !seen.contains(&number)) {
                out.images.push(image.data.clone());
                out.labels.push(format!("[Image #{number}] {} · {}", image.label, size_text(image.data.len())));
                seen.push(number);
            }
        }
        let (found, problems) = inputs::find_images(text, cwd, most);
        out.problems = problems;
        for (path, _) in found {
            match std::fs::read(&path) {
                Ok(data) => {
                    out.labels.push(format!("{} · {}", short_path(&path), size_text(data.len())));
                    out.images.push(data);
                }
                Err(e) => out.problems.push(format!("{} was not attached ({e})", path.display())),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    const MOST: usize = 4_000_000;

    #[test]
    fn pastes_and_images_are_placeholders_that_expand_when_sent() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("my shot.png");
        std::fs::write(&shot, PNG).unwrap();
        let mut attached = Attachments::default();
        let long: String = (0..30).map(|i| format!("line {i}\n")).collect();
        let (token, _) = attached.paste(&long, dir.path(), MOST);
        assert_eq!(token, "[Pasted text #1 +30 lines] ");
        assert_eq!(attached.paste("short paste", dir.path(), MOST), ("short paste".into(), None));
        let dragged = format!("'{}'", shot.display());
        assert_eq!(attached.paste(&dragged, dir.path(), MOST), ("[Image #1] ".into(), None));
        assert_eq!(attached.add_image(PNG.into(), "clipboard", None, MOST).unwrap(), "[Image #2] ");
        let message = format!("look {token}and [Image #1] [Image #2] [Image #1] [Image #9] [Pasted text #1 +3 lines]");
        let sent = attached.compose(&message, dir.path(), MOST);
        assert!(sent.text.starts_with("look line 0\n") && sent.text.contains("line 29\n and [Image #1]"));
        assert!(sent.text.ends_with("[Image #9] [Pasted text #1 +3 lines]"));
        assert_eq!((sent.images.len(), sent.problems.len()), (2, 0));
        assert_eq!(sent.labels, ["[Image #1] my shot.png · 36 bytes", "[Image #2] clipboard · 36 bytes"]);
        let kept = attached.for_history(&message);
        assert!(kept.contains(&format!("line 29\n and {dragged} {dragged} [Pasted")), "{kept}");
        assert_eq!(attached.compose(&kept, dir.path(), MOST).images.len(), 1);
    }

    #[test]
    fn only_typed_text_names_images() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), PNG).unwrap();
        let mut attached = Attachments::default();
        let (token, _) = attached.paste(&"see shot.png [Image #1]\n".repeat(30), dir.path(), MOST);
        attached.add_image(PNG.into(), "clipboard", None, MOST).unwrap();
        let sent = attached.compose(&token, dir.path(), MOST);
        assert!(sent.images.is_empty() && sent.problems.is_empty() && sent.text.contains("shot.png"));
        assert_eq!(attached.compose(&format!("{token} shot.png"), dir.path(), MOST).images.len(), 1);
    }

    #[test]
    fn what_cannot_be_sent_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let mut attached = Attachments::default();
        assert!(attached.add_image(b"text".into(), "clipboard", None, MOST).unwrap_err().contains("not a png"));
        let big = attached.add_image(PNG.into(), "clipboard", None, 10).unwrap_err();
        assert_eq!(big, "clipboard is 36 bytes, above the 10 bytes limit");
        std::fs::write(dir.path().join("fake.png"), "text").unwrap();
        let (text, problem) = attached.paste("fake.png", dir.path(), MOST);
        assert!(text == "fake.png" && problem.unwrap().starts_with("fake.png is not"));
    }

    #[test]
    fn lines_and_sizes_as_people_count_them() {
        assert_eq!(["a\nb\n", "a\nb", "one"].map(paste_lines), [2, 2, 1]);
        assert_eq!([512, 2048, 3 << 20].map(size_text), ["512 bytes", "2 KB", "3.0 MB"]);
    }
}
