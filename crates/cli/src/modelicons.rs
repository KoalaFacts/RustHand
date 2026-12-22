//! Brand icons for model names in the browser interface: Claude's spark before claude-opus-5-5, OpenAI's mark before
//! gpt-6.1, without a table of models kept here.
//!
//! The index and the icons are in the binary (assets/model-icons.json, made by upstream from the models.dev catalog and
//! the LobeHub icon set), so nothing is fetched while RustHand runs. A name neither source knows gets no icon.

use crate::assets::MODEL_ICONS;
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Index {
    icons: BTreeSet<String>,
    /// Model -> maker.
    models: HashMap<String, String>,
    /// Family -> maker.
    families: HashMap<String, String>,
    /// Model -> family.
    family_of: HashMap<String, String>,
    /// The first words of the families.
    heads: HashSet<String>,
    svg: HashMap<String, String>,
}

static INDEX: LazyLock<Index> = LazyLock::new(|| serde_json::from_str(MODEL_ICONS).unwrap_or_default());

/// "Claude-Opus-4.5" and "claude_opus_4_5" are one name: lower case, words joined by "-".
fn normal(name: &str) -> String {
    let low = name.to_lowercase();
    let words = low.split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit()).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join("-")
}

/// A model's own name, without the date, a "latest" or the ":free" a service adds.
fn own_name(name: &str) -> String {
    static DATED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"-([0-9]{8}|[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4}|latest|preview|free|thinking|exp)$")
            .expect("a valid pattern")
    });
    let last = name.rsplit('/').next().unwrap_or_default().split(':').next().unwrap_or_default();
    let mut name = normal(last.trim_start_matches('~'));
    while let Some(at) = DATED.find(&name).map(|found| found.start()) {
        name.truncate(at);
    }
    name
}

/// Whether `word` has `n` letters in a row.
fn letters(word: &str, n: usize) -> bool {
    word.split(|c: char| !c.is_ascii_lowercase()).any(|run| run.len() >= n)
}

fn undated(word: &str) -> &str {
    word.trim_end_matches(|c: char| c.is_ascii_digit())
}

/// The icon of a family or maker word: "qwen3" is qwen, "x-ai" xai, "mistralai" mistral, "meta-llama" meta; `loose`,
/// for a maker, also an icon named after it ("xiaomi" is xiaomimimo).
fn brand(index: &Index, word: &str, loose: bool) -> Option<String> {
    let word = normal(word);
    let joined = word.replace('-', "");
    let mut tries = vec![word.as_str(), undated(&word), &joined, word.split('-').next().unwrap_or_default()];
    let without_ai: Vec<&str> = tries.iter().filter(|t| t.len() > 4).filter_map(|t| t.strip_suffix("ai")).collect();
    tries.extend(without_ai);
    for t in tries.into_iter().filter(|t| !t.is_empty()) {
        for name in [format!("{t}-color"), t.to_string()] {
            if index.icons.contains(&name) {
                return Some(name);
            }
        }
    }
    let mut named = index.icons.iter().filter(|icon| loose && word.len() >= 4 && icon.starts_with(&joined));
    named.clone().find(|icon| icon.ends_with("-color")).or(named.next()).cloned()
}

/// The icon's name for a model's name, or `None` when neither source knows it.
///
/// "acme-dev-anthropic-claude-opus-5-5-20260101": the longest end of the name the catalog knows (or a family it knows,
/// for a model newer than the catalog) is the model, and what comes before it a gateway's words.
pub fn icon_for(model: &str) -> Option<String> {
    let index = &*INDEX;
    let mut parts: Vec<&str> = model.split('/').collect();
    parts.pop();
    let hints: Vec<String> = parts.into_iter().map(normal).collect();
    let name = own_name(model);
    let words: Vec<&str> = name.split('-').collect();
    let named: Vec<&str> = words.iter().copied().filter(|w| index.heads.contains(undated(w))).collect();
    let found = (0..words.len()).find_map(|i| {
        let rest = words[i..].join("-");
        if let Some(maker) = index.models.get(&rest) {
            return Some((i, maker.clone(), index.family_of.get(&rest).cloned().unwrap_or_default()));
        }
        let family = (i + 1..=words.len().min(i + 3)).rev().map(|j| words[i..j].join("-"));
        let family = family.into_iter().find(|f| index.families.contains_key(f))?;
        Some((i, index.families[&family].clone(), family))
    });
    let Some((at, maker, family)) = found else {
        // neither knows it: a word of the name that is a brand, a family's first
        let mut own = named.iter().chain(&words).filter(|w| letters(w, 3));
        return own.find_map(|w| brand(index, w, false)).or_else(|| hints.iter().find_map(|h| brand(index, h, false)));
    };
    // A family's own icon (Claude's spark, Gemini's) before its maker's (Anthropic's, Google's); a host that serves a
    // model under its own name (groq's llama-3.3-70b-versatile) is not its maker, the family's maker is.
    let head = family.split('-').next().unwrap_or_default();
    let familys_maker = index.families.get(&family).map_or("", String::as_str);
    let words = std::iter::once(words[at]).chain(named).chain([head]).map(|w| (w, false));
    let makers = [familys_maker, &maker].into_iter().chain(hints.iter().map(String::as_str)).map(|w| (w, true));
    let mut tries = words.chain(makers).filter(|(w, _)| letters(w, 2));
    tries.find_map(|(w, loose)| brand(index, w, loose))
}

pub fn icons_for(names: &[&str]) -> BTreeMap<String, Option<String>> {
    names.iter().map(|name| (name.to_string(), icon_for(name))).collect()
}

/// An icon's SVG.
pub fn svg(icon: &str) -> Option<&'static str> {
    INDEX.svg.get(icon).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::SERVICES;

    #[test]
    fn a_name_gets_the_icon_of_its_family_or_maker() {
        for (name, icon) in [
            ("claude-opus-9-1", "claude-color"), // newer than the catalog: its family is known
            ("acme-dev-anthropic-claude-opus-4-5-20260101", "claude-color"),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", "claude-color"),
            ("gpt-6.1-codex", "openai"),
            ("llama-3.3-70b-versatile", "meta-color"),
            ("openrouter/anthropic/claude-opus-4.5", "claude-color"),
            ("totally-unknown-model", ""),
            ("", ""),
        ] {
            assert_eq!(icon_for(name).unwrap_or_default(), icon, "{name}");
        }
    }

    #[test]
    fn every_service_has_a_bundled_brand() {
        let services =
            SERVICES.iter().map(|s| s.id.trim_end_matches("-cn")).filter(|id| !["kimi", "vertex"].contains(id));
        for word in services.chain(["openai", "claude", "moonshot", "ollama", "lmstudio", "vertexai"]) {
            assert!(svg(&icon_for(word).unwrap_or_else(|| panic!("{word}"))).unwrap().starts_with("<svg"), "{word}");
        }
    }

    #[test]
    fn icons_draw_nothing_but_shapes() {
        let unsafe_parts = Regex::new(r"(?i)<script|\son[a-z]+=|javascript:|<foreignObject").unwrap();
        assert!(!INDEX.icons.is_empty() && INDEX.icons.len() == INDEX.svg.len());
        for icon in &INDEX.icons {
            let body = svg(icon).unwrap();
            assert!(body.starts_with("<svg") && !unsafe_parts.is_match(body), "{icon}");
        }
        assert_eq!(svg("../auth"), None);
    }
}
