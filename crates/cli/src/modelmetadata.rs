//! Small, offline model capabilities shared by the catalog sync and the connection editor.

use crate::assets::MODEL_METADATA;
use rusthand_runtime::errors::url_host;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

pub const LIMITS: [&str; 2] = ["context_window", "max_output_tokens"];
/// The reasoning effort levels, in order; "none" turns thinking off where a model allows that.
pub const LEVELS: [&str; 6] = ["none", "low", "medium", "high", "xhigh", "max"];
/// What a model without published levels is offered.
pub const DEFAULT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A service decides which levels a model takes, so they are kept per service: by the host of its API address, or by
/// the catalog's provider name where the catalog gives no address. Several names may serve one host, tried in order.
const HOST_PROVIDERS: [(&str, &str); 13] = [
    ("api.openai.com", "openai"),
    ("chatgpt.com", "openai"),
    ("api.anthropic.com", "anthropic"),
    ("generativelanguage.googleapis.com", "google"),
    ("api.x.ai", "xai"),
    ("api.groq.com", "groq"),
    ("api.mistral.ai", "mistral"),
    ("amazonaws.com", "amazon-bedrock"),
    ("openai.azure.com", "azure"),
    ("services.ai.azure.com", "azure-cognitive-services"),
    ("services.ai.azure.com", "azure"),
    ("aiplatform.googleapis.com", "google-vertex"),
    ("aiplatform.googleapis.com", "google-vertex-anthropic"),
];

/// Levels by service and model: `{"api.moonshot.ai": {"kimi-k3": "low high max"}}`.
pub type Efforts = BTreeMap<String, BTreeMap<String, String>>;

/// The public, well-formed capability fields of `value`; nothing else may reach the connection editor.
pub fn clean(value: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for key in LIMITS {
        if let Some(n) = value[key].as_u64().filter(|n| (1..=100_000_000).contains(n)) {
            out.insert(key.into(), n.into());
        }
    }
    let modalities = value["input_modalities"].as_array().filter(|m| !m.is_empty());
    let names = modalities.and_then(|m| m.iter().map(|v| v.as_str().filter(|s| !s.is_empty())).collect());
    if let Some(names) = names {
        let names: BTreeSet<&str> = names;
        out.insert("input_modalities".into(), json!(names));
    }
    if value["reasoning"].is_boolean() {
        out.insert("reasoning".into(), value["reasoning"].clone());
    }
    out
}

fn capabilities(info: &Value) -> Map<String, Value> {
    clean(&json!({
        "context_window": info["limit"]["context"], "max_output_tokens": info["limit"]["output"],
        "input_modalities": info["modalities"]["input"], "reasoning": info["reasoning"],
    }))
}

/// The providers of a catalog that list models.
pub fn listings(catalog: &Value) -> impl Iterator<Item = (&String, &Value, &Map<String, Value>)> {
    let providers = catalog.as_object().into_iter().flatten();
    providers.filter_map(|(name, provider)| Some((name, provider, provider["models"].as_object()?)))
}

/// Capabilities by model ID. Exact IDs are kept; bare aliases are added only when they cannot shadow an exact ID.
///
/// Different hosts publish different limits for the same ID: the smallest one reported is used, rather than whichever
/// the catalog lists last. These remain editable suggestions, not facts about a service.
pub fn build(catalog: &Value) -> BTreeMap<String, Map<String, Value>> {
    let mut groups: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    for (name, info) in listings(catalog).flat_map(|(_, _, models)| models) {
        let entry = capabilities(info);
        if !name.is_empty() && !entry.is_empty() {
            groups.entry(name.clone()).or_default().push(entry);
        }
    }
    let mut aliases: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    for (name, entries) in &groups {
        let bare = name.rsplit('/').next().unwrap_or_default();
        if !bare.is_empty() && !groups.contains_key(bare) {
            aliases.entry(bare.into()).or_default().extend(entries.iter().cloned());
        }
    }
    groups.extend(aliases);
    groups.into_iter().map(|(name, entries)| (name, merge(&entries))).collect()
}

fn merge(entries: &[Map<String, Value>]) -> Map<String, Value> {
    let mut merged = Map::new();
    for key in LIMITS {
        if let Some(least) = entries.iter().filter_map(|e| e.get(key)?.as_u64()).min() {
            merged.insert(key.into(), least.into());
        }
    }
    let inputs = entries.iter().filter_map(|e| e.get("input_modalities")?.as_array());
    let sets = inputs.map(|list| list.iter().filter_map(Value::as_str).collect::<BTreeSet<_>>());
    if let Some(common) = sets.reduce(|a, b| &a & &b) {
        merged.insert("input_modalities".into(), json!(common));
    }
    let reasoning: Vec<bool> = entries.iter().filter_map(|e| e.get("reasoning")?.as_bool()).collect();
    if !reasoning.is_empty() {
        merged.insert("reasoning".into(), reasoning.iter().all(|r| *r).into());
    }
    clean(&Value::Object(merged))
}

/// A model's levels as one string ("low high max"); "" when its reasoning cannot be set, `None` when unknown. A model
/// that can only turn thinking on or off gets "none high": off, and on at the default level.
pub fn effort_levels(options: &Value) -> Option<String> {
    let options = options.as_array()?;
    let mut levels: BTreeSet<&str> = BTreeSet::new();
    let (mut toggle, mut known) = (false, options.is_empty());
    for option in options {
        if option["type"] == "effort" {
            let Some(values) = option["values"].as_array() else { continue };
            known = true;
            levels.extend(values.iter().filter_map(Value::as_str).filter(|v| LEVELS.contains(v)));
        } else if option["type"] == "toggle" {
            (known, toggle) = (true, true);
        }
    }
    if !known {
        return None; // a token budget only: there is no setting for it
    }
    if toggle {
        levels.insert("none");
        if levels.len() == 1 {
            levels.insert("high");
        }
    }
    let in_order: Vec<&str> = LEVELS.into_iter().filter(|level| levels.contains(level)).collect();
    Some(in_order.join(" "))
}

/// The well-formed part of a table of levels read from a file.
pub fn clean_efforts(value: &Value) -> Efforts {
    let services = value.as_object().into_iter().flatten();
    let models = |models: &Map<String, Value>| {
        let kept = models.iter().filter_map(|(name, levels)| Some((name.clone(), levels.as_str()?.to_string())));
        kept.filter(|(_, levels)| levels.split_whitespace().all(|v| LEVELS.contains(&v))).collect()
    };
    services.filter_map(|(service, value)| Some((service.clone(), models(value.as_object()?)))).collect()
}

/// The levels in a catalog; a service is an API host or, without an address, the provider's name.
pub fn build_efforts(catalog: &Value) -> Efforts {
    let mut providers: Vec<_> = listings(catalog).collect();
    providers.sort_by_key(|(name, _, _)| *name);
    let mut result = Efforts::new();
    for (name, provider, models) in providers {
        let host = provider["api"].as_str().map(url_host).filter(|h| !h.is_empty());
        let service = result.entry(host.unwrap_or_else(|| name.clone())).or_default();
        for (model, info) in models {
            let Some(mut levels) = effort_levels(&info["reasoning_options"]) else { continue };
            if let Some(other) = service.get(model) {
                // two providers on one host: only the levels both accept
                let both: Vec<&str> = other.split(' ').filter(|v| levels.split(' ').any(|l| l == *v)).collect();
                levels = both.join(" ");
            }
            service.insert(model.clone(), levels);
        }
    }
    result.retain(|_, models| !models.is_empty());
    result
}

/// The levels the service at `api_base` publishes for `model`: empty when they cannot be set, `None` when unknown.
pub fn efforts(tables: &[&Efforts], api_base: &str, model: &str) -> Option<Vec<String>> {
    let host = url_host(api_base).to_lowercase();
    if host.is_empty() || model.is_empty() {
        return None;
    }
    let serves = |suffix: &str| host.strip_suffix(suffix).is_some_and(|rest| rest.is_empty() || rest.ends_with('.'));
    let named = HOST_PROVIDERS.iter().filter(|(suffix, _)| serves(suffix));
    let services: Vec<&str> = named.map(|(_, name)| *name).chain([host.as_str()]).collect();
    let plain = model.split('@').next().unwrap_or(model);
    let default = format!("{plain}@default");
    let names = [model, plain, plain.rsplit('/').next().unwrap_or(plain), &default];
    let found = tables.iter().find_map(|table| {
        let known = services.iter().filter_map(|service| table.get(*service));
        known.flat_map(|models| names.iter().filter_map(|name| models.get(*name))).next()
    })?;
    Some(found.split_whitespace().map(String::from).collect())
}

struct Bundle {
    models: Map<String, Value>,
    efforts: Efforts,
}

/// The snapshot in the binary. It is never refreshed from here: nothing may depend on the catalog service being up.
static BUNDLE: LazyLock<Bundle> = LazyLock::new(|| {
    let mut data: Value = serde_json::from_str(MODEL_METADATA).unwrap_or_default();
    let efforts = clean_efforts(&data["efforts"]);
    let models = match data["models"].take() {
        Value::Object(models) => models,
        _ => Map::new(),
    };
    Bundle { models, efforts }
});

pub fn bundled_efforts() -> &'static Efforts {
    &BUNDLE.efforts
}

/// The snapshot's capabilities of `model`; empty when it is not in it.
pub fn lookup(model: &str) -> Map<String, Value> {
    BUNDLE.models.get(model).map(clean).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(context: Value, output: Value, inputs: &[&str], reasoning: bool) -> Value {
        json!({"limit": {"context": context, "output": output}, "modalities": {"input": inputs},
            "reasoning": reasoning})
    }

    #[test]
    fn conflicts_take_the_smaller_limit_and_exact_ids_win() {
        let both = ["text", "image"];
        let catalog = json!({
            "a": {"models": {"same": entry(json!(96000), json!(12000), &both, true),
                "maker/same": entry(json!(64000), json!(8000), &both, true),
                "maker/other": entry(json!(72000), json!(9000), &both, true)}},
            "b": {"models": {"same": entry(json!(48000), json!(16000), &["text"], false)}}});
        let got = build(&catalog);
        let want = json!({"context_window": 48000, "max_output_tokens": 12000, "input_modalities": ["text"],
            "reasoning": false});
        assert_eq!(Value::Object(got["same"].clone()), want);
        assert_eq!(got["maker/same"]["context_window"], 64000);
        assert_eq!(got["other"], got["maker/other"]);
        assert_eq!(got["other"]["input_modalities"], json!(["image", "text"]));
    }

    #[test]
    fn invalid_limits_and_other_fields_are_left_out() {
        for bad in [json!(null), json!("unknown"), json!(true), json!(0), json!(-1), json!(1.5), json!(100_000_001)] {
            let limits = json!({"limit": {"context": bad, "output": bad}});
            assert!(build(&json!({"p": {"models": {"m": limits}}})).is_empty(), "{bad}");
            assert!(clean(&json!({"context_window": bad, "max_output_tokens": bad})).is_empty(), "{bad}");
        }
        let mut good = entry(json!(1000), json!(100), &["text"], true);
        good["api_key"] = "not-metadata".into();
        let catalog = json!({"broken": null, "no-models": {"models": []}, "p": {"models": {
            "invalid": "bad", "empty": {"limit": [], "modalities": [], "reasoning": "true"}, "good": good}}});
        let got = build(&catalog);
        assert_eq!(got.keys().collect::<Vec<_>>(), ["good"]);
        assert_eq!(got["good"].len(), 4);
    }

    #[test]
    fn a_catalogs_reasoning_options_become_levels() {
        for (options, want) in [
            (json!([{"type": "effort", "values": ["low", "high", "max"]}]), Some("low high max")),
            (json!([{"type": "toggle"}]), Some("none high")),
            (
                json!([{"type": "toggle"}, {"type": "effort", "values": ["max", "minimal", "high"]}]),
                Some("none high max"),
            ),
            (json!([{"type": "effort", "values": ["max", "none", "low"]}]), Some("none low max")),
            (json!([]), Some("")),
            (json!([{"type": "budget_tokens", "min": 1024}]), None),
            (json!(null), None),
            (json!("toggle"), None),
            (json!([{"type": "effort", "values": "low"}]), None),
        ] {
            assert_eq!(effort_levels(&options).as_deref(), want, "{options}");
        }
    }

    #[test]
    fn levels_are_kept_per_service_and_found_by_its_host() {
        let model = |name: &str, options: Value| json!({ name: {"reasoning_options": options} });
        let effort = |values: &[&str]| json!([{"type": "effort", "values": values}]);
        let toggle = json!([{"type": "toggle"}]);
        let kimi = "https://api.moonshot.ai/v1";
        let table = build_efforts(&json!({
            "moonshotai": {"api": kimi, "models": model("kimi-k3", effort(&["low", "high", "max"]))},
            "resale": {"api": "https://resale.example/v1", "models": model("kimi-k3", toggle)},
            "anthropic": {"models": model("claude-x", effort(&["low", "max"]))},
            "google-vertex": {"models": model("claude-x@default", json!([]))},
            "twins-a": {"api": "https://twins.example/a", "models": model("m", effort(&["low", "high"]))},
            "twins-b": {"api": "https://twins.example/b", "models": model("m", effort(&["high", "max"]))},
            "budget": {"api": "https://budget.example", "models": model("m", json!([{"type": "budget_tokens"}]))},
            "broken": null}));
        let want = json!({"api.moonshot.ai": {"kimi-k3": "low high max"}, "resale.example": {"kimi-k3": "none high"},
            "anthropic": {"claude-x": "low max"}, "google-vertex": {"claude-x@default": ""},
            "twins.example": {"m": "high"}});
        assert_eq!(json!(table), want);
        let look = |base: &str, model: &str| efforts(&[&table], base, model).map(|e| e.join(" "));
        assert_eq!(look(kimi, "kimi-k3").unwrap(), "low high max");
        assert_eq!(look("https://resale.example/v1", "moonshotai/kimi-k3").unwrap(), "none high");
        assert_eq!(look("https://api.anthropic.com", "claude-x").unwrap(), "low max");
        let vertex = "https://aiplatform.googleapis.com/v1/projects/p/locations/global";
        assert_eq!(look(vertex, "claude-x").unwrap(), "");
        assert_eq!(look("http://127.0.0.1:4000/v1", "kimi-k3"), None);
        assert_eq!((look("", "kimi-k3"), look(kimi, "")), (None, None));
        let read = clean_efforts(&json!({"h": {"m": "low max", "bad": "loud", "n": 3}, "x": []}));
        assert_eq!(json!(read), json!({"h": {"m": "low max"}}));
    }

    #[test]
    fn the_bundled_snapshot_is_clean_and_has_the_documented_levels() {
        assert!(BUNDLE.models.len() > 3900);
        for (name, value) in &BUNDLE.models {
            assert_eq!(&Value::Object(clean(value)), value, "{name}");
        }
        assert!(lookup("not-a-real-model-123").is_empty());
        let look = |base: &str, model: &str| efforts(&[bundled_efforts()], base, model).unwrap().join(" ");
        assert_eq!(look("https://api.moonshot.ai/v1", "kimi-k3.1-pro"), "low high max");
        assert_eq!(look("https://open.bigmodel.cn/api/paas/v4", "glm-5.2"), "none high max");
        assert_eq!(look("https://api.minimax.io/v1", "MiniMax-M3"), "none high");
        assert_eq!(look("https://api.minimax.cn/v1", "MiniMax-M4"), "low medium high xhigh max");
    }
}
