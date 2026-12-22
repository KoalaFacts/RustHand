//! Naming a session after its first exchange.

use crate::export::timeline;
use crate::session::set_title;
use crate::settings::Home;
use rusthand_runtime::agent::Agent;
use rusthand_runtime::brand::make_private;
use rusthand_runtime::util::{clip, read_json, text_part, truthy, uuid4_hex, write_json};
use serde_json::Value;
use std::path::Path;

const PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing else: at \
most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";

/// Name a session after its first exchange, with one small call to its own model, and keep the name. Nothing is done
/// when the person named it already, or when the call fails: the first line of their message stays the name. The
/// session's model never sees this call, and its tokens are not in the session's cost.
pub fn auto_title(home: &Home, dir: &Path) -> Option<String> {
    let named = || read_json(&dir.join("session.json")).ok().flatten().is_none_or(|s| truthy(&s["title"]));
    if !enabled(home) || named() {
        return None;
    }
    let entries = timeline(dir);
    let first = |kind: &str| entries.iter().find(|e| e["kind"] == kind && e["queued"] != true);
    let words = |kind: &str| first(kind).and_then(|e| e["text"].as_str()).unwrap_or_default().trim();
    let (asked, said) = (words("user"), words("assistant"));
    if asked.is_empty() {
        return None;
    }
    let mut text = format!("The person wrote:\n{}", clip(asked, 2000));
    if !said.is_empty() {
        text += &format!("\n\nThe reply began:\n{}", clip(said, 1000));
    }
    let scratch = std::env::temp_dir().join(format!("rusthand-title-{}", uuid4_hex()));
    let reply = ask(dir, &scratch, &text);
    let _ = std::fs::remove_dir_all(&scratch);
    // a name is a nicety: any failure leaves the session as it was, and a name the person gave meanwhile stays
    let title = clean_title(&reply?);
    if title.is_empty() || named() {
        return None;
    }
    set_title(dir, &title).ok().map(|()| title)
}

fn ask(dir: &Path, scratch: &Path, text: &str) -> Option<String> {
    let session = scratch.join("title");
    std::fs::create_dir_all(&session).ok()?;
    make_private(scratch);
    let mut cfg = read_json(&dir.join("config.json")).ok()??;
    for (key, value) in [
        ("workdir", scratch.to_string_lossy().into()),
        ("reasoning_effort", "low".into()),
        ("max_turns", 1.into()),
        ("status_line", false.into()),
        ("progress_updates", false.into()),
    ] {
        cfg.as_object_mut()?.insert(key.into(), value);
    }
    write_json(&session.join("config.json"), &cfg).ok()?;
    std::fs::write(session.join("prompt.md"), PROMPT).ok()?;
    let mut agent = Agent::new(&session).ok()?;
    agent.link.log_to_stderr = false;
    agent.start().ok()?;
    agent.items = vec![agent.provider.user(&[text_part(text)])];
    let reply = agent.ask().ok()?;
    let digest = agent.provider.digest(&reply, false);
    digest.calls.is_empty().then_some(digest.text)
}

/// The title in a reply: without quotes, Markdown, a label or a full stop around it.
pub fn clean_title(reply: &str) -> String {
    let mut line = reply.lines().find(|line| !line.trim().is_empty()).unwrap_or_default();
    let quotes: &[char] = &['*', '_', '`', '"', '\'', '“', '”', '‘', '’', '「', '」', '『', '』'];
    // **Title: "x"**: the wrapping, the label, the wrapping again
    for _ in 0..2 {
        line = line.trim().trim_start_matches('#').trim().trim_matches(quotes).trim();
        let label = |name: &str| {
            let (head, rest) = line.split_once([':', '：'])?;
            (head.trim_end().to_lowercase() == name).then_some(rest.trim_start())
        };
        line = label("title").or_else(|| label("标题")).unwrap_or(line);
    }
    let line = line.trim_end_matches(['.', '。', '!', '！']).trim().trim_matches(quotes);
    clip(line.trim(), 80).to_string()
}

/// Whether sessions are named automatically.
pub fn enabled(home: &Home) -> bool {
    home.load_settings().get("session_titles").unwrap_or(&Value::Null) != "off"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_loses_its_wrapping() {
        for (reply, want) in [
            ("Fix the build", "Fix the build"),
            ("\n**Title: \"Fix the build.\"**\nmore", "Fix the build"),
            ("## 标题：「修复构建」。", "修复构建"),
            ("TITLE : `x`!", "x"),
            ("Refactor: the parser", "Refactor: the parser"),
            ("", ""),
        ] {
            assert_eq!(clean_title(reply), want, "{reply}");
        }
    }
}
