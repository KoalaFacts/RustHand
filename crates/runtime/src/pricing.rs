//! USD per token: the prices the model sees in its status line. Unknown models show no cost rather than a wrong one.

use crate::brand;
use crate::util::{py_str, read_json};
use serde_json::Value;

/// A request with more input tokens than this is billed entirely at its "long" rates, unless the model says otherwise.
pub const LONG_CONTEXT_ABOVE: i64 = 272_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rates {
    pub input: f64,
    pub cached_input: f64,
    pub cache_write: f64,
    pub output: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pricing {
    pub base: Rates,
    /// The rates of a long request, and the input tokens above which they apply.
    pub long: Option<(Rates, i64)>,
}

const fn rates(per_million: [f64; 4]) -> Rates {
    let [input, cached, write, output] = per_million;
    Rates { input: input / 1e6, cached_input: cached / 1e6, cache_write: write / 1e6, output: output / 1e6 }
}

const fn flat(input: f64, cached: f64, write: f64, output: f64) -> Pricing {
    Pricing { base: rates([input, cached, write, output]), long: None }
}

const fn tiered(base: [f64; 4], long: [f64; 4], above: i64) -> Pricing {
    Pricing { base: rates(base), long: Some((rates(long), above)) }
}

/// USD per million tokens: input, cached input, cache write, output. Upstream's table at the pinned commit;
/// `pricing_per_token` in a session's config.json overrides it.
#[rustfmt::skip]
pub const PRICING: &[(&str, Pricing)] = &[
    ("gpt-6.2-astra", tiered([8.0, 0.4, 10.0, 40.0], [16.0, 0.8, 20.0, 60.0], LONG_CONTEXT_ABOVE)),
    ("gpt-6.2-sol", tiered([2.0, 0.1, 2.5, 10.0], [4.0, 0.2, 5.0, 15.0], LONG_CONTEXT_ABOVE)),
    ("gpt-6.1-sol", tiered([2.0, 0.1, 2.5, 10.0], [4.0, 0.2, 5.0, 15.0], LONG_CONTEXT_ABOVE)),
    ("gpt-6.1-terra", tiered([1.0, 0.05, 1.25, 5.0], [2.0, 0.1, 2.5, 7.5], LONG_CONTEXT_ABOVE)),
    ("gpt-6-astra", tiered([10.0, 1.0, 12.5, 50.0], [20.0, 2.0, 25.0, 75.0], LONG_CONTEXT_ABOVE)),
    ("gpt-6-sol", tiered([2.0, 0.2, 2.5, 10.0], [4.0, 0.4, 5.0, 15.0], LONG_CONTEXT_ABOVE)),
    ("gpt-6-luna", tiered([0.1, 0.01, 0.125, 0.5], [0.2, 0.02, 0.25, 0.75], LONG_CONTEXT_ABOVE)),
    ("gpt-5.6-sol", tiered([4.0, 0.4, 5.0, 20.0], [8.0, 0.8, 10.0, 30.0], LONG_CONTEXT_ABOVE)),
    ("gpt-5.6-terra", tiered([2.0, 0.2, 2.5, 12.0], [4.0, 0.4, 5.0, 18.0], LONG_CONTEXT_ABOVE)),
    ("gpt-5.6-luna", tiered([0.2, 0.02, 0.25, 1.2], [0.4, 0.04, 0.5, 1.8], LONG_CONTEXT_ABOVE)),
    ("claude-fable-5-2", flat(8.0, 0.2, 10.0, 40.0)),
    ("claude-fable-5-1", flat(10.0, 0.25, 12.5, 50.0)),
    ("claude-fable-5", flat(10.0, 1.0, 12.5, 50.0)),
    ("claude-opus-5-5", flat(4.0, 0.2, 5.0, 20.0)),
    ("claude-opus-5", flat(5.0, 0.5, 6.25, 25.0)),
    ("claude-opus-4-8", flat(5.0, 0.5, 6.25, 25.0)),
    ("claude-opus-4-7", flat(5.0, 0.5, 6.25, 25.0)),
    ("claude-opus-4-6", flat(5.0, 0.5, 6.25, 25.0)),
    ("claude-sonnet-4-6", flat(3.0, 0.3, 3.75, 15.0)),
    ("claude-sonnet-5-5", flat(2.0, 0.2, 2.5, 10.0)),
    ("claude-sonnet-5", flat(2.0, 0.2, 2.5, 10.0)),
    ("claude-haiku-5-5", tiered([0.1, 0.01, 0.125, 0.5], [0.5, 0.05, 0.625, 2.5], 100_000)),
    ("claude-haiku-4-5", flat(1.0, 0.1, 1.25, 5.0)),
    ("claude-sonnet-4-5", flat(3.0, 0.3, 3.75, 15.0)),
    ("claude-opus-4-5", flat(5.0, 0.5, 6.25, 25.0)),
    ("gemini-4-neon", flat(3.0, 0.15, 3.0, 15.0)),
    ("gemini-4-hydrogen", flat(1.5, 0.075, 1.5, 7.5)),
    ("gemini-4-carbon", flat(2.0, 0.1, 2.0, 10.0)),
    ("gemini-4-argon", flat(2.0, 0.1, 2.0, 10.0)),
    ("gemini-2.5-pro", tiered([1.25, 0.125, 1.25, 10.0], [2.5, 0.25, 2.5, 15.0], 200_000)),
    ("gemini-2.5-flash", flat(0.3, 0.03, 0.3, 2.5)),
    ("gemini-2.5-flash-lite", flat(0.1, 0.01, 0.1, 0.4)),
    ("deepseek-v4-pro", flat(0.66, 0.022, 0.66, 1.98)),
    ("deepseek-v4.1-flash", flat(0.15, 0.003, 0.15, 0.6)),
    ("deepseek-v4-flash", flat(0.15, 0.003, 0.15, 0.6)),
    ("deepseek-chat", flat(0.28, 0.028, 0.28, 0.42)),
    ("deepseek-reasoner", flat(0.28, 0.028, 0.28, 0.42)),
    ("kimi-k3.1-pro", flat(2.0, 0.2, 2.0, 10.0)),
    ("kimi-k3", flat(2.0, 0.2, 3.0, 10.0)),
    ("kimi-k2.7-code", flat(0.6, 0.1, 0.6, 3.5)),
    ("kimi-k2.6", flat(0.6, 0.1, 0.6, 3.0)),
    ("qwen3.8-max", flat(2.0, 0.25, 2.5, 6.0)),
    ("qwen3.8-flash", flat(0.15, 0.016, 0.2, 0.47)),
    ("glm-5.3", flat(1.4, 0.26, 1.4, 4.4)),
    ("glm-5", flat(1.0, 0.2, 1.0, 3.2)),
    ("glm-4.7", flat(0.6, 0.11, 0.6, 2.2)),
    ("minimax-m3", tiered([0.3, 0.06, 0.3, 1.2], [0.6, 0.12, 0.6, 2.4], 512_000)),
    ("minimax-m3.1-flash", flat(0.15, 0.015, 0.15, 0.6)),
    ("mistral-large-4", flat(0.7, 0.07, 0.7, 2.1)),
    ("gpt-oss-120b", flat(0.15, 0.075, 0.15, 0.6)),
    ("grok-4.7", tiered([2.0, 0.5, 2.0, 6.0], [4.0, 1.0, 4.0, 12.0], 200_000)),
    ("grok-4", flat(3.0, 0.75, 3.0, 15.0)),
];

/// The built-in price of a model named exactly as in the table.
pub fn built_in(name: &str) -> Option<Pricing> {
    PRICING.iter().find(|(k, _)| *k == name).map(|(_, p)| *p)
}

impl Pricing {
    /// Rates written by a person or a gateway: `{input, cached_input, cache_write, output, long, long_above}`.
    /// `None` when there are none (null, or an empty object).
    pub fn from_value(v: &Value) -> Option<Pricing> {
        let map = v.as_object().filter(|m| !m.is_empty())?;
        let read = |v: &Value| {
            let get = |key: &str| number(&v[key]);
            let input = get("input").unwrap_or(0.0);
            Rates {
                input,
                cached_input: get("cached_input").unwrap_or(0.0),
                cache_write: get("cache_write").unwrap_or(input),
                output: get("output").unwrap_or(0.0),
            }
        };
        let long = map.get("long").filter(|l| l.as_object().is_some_and(|l| !l.is_empty())).map(|l| {
            let above = map.get("long_above").and_then(number).filter(|n| *n != 0.0);
            (read(l), above.map_or(LONG_CONTEXT_ABOVE, |n| n as i64))
        });
        Some(Pricing { base: read(v), long })
    }

    /// What a request cost: `input` counts every input token, of which `cached` were read from the prompt cache and
    /// `written` were written to it.
    pub fn cost(&self, input: i64, cached: i64, written: i64, output: i64) -> f64 {
        let rate = match self.long {
            Some((long, above)) if input > above => long,
            _ => self.base,
        };
        let plain = (input - cached - written).max(0);
        plain as f64 * rate.input
            + cached as f64 * rate.cached_input
            + written as f64 * rate.cache_write
            + output as f64 * rate.output
    }
}

/// A JSON number, or a string holding one (Python's `float(v)`).
fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// The price a session's configuration gives its model, or that of the model.
pub fn of(cfg: &Value) -> Option<Pricing> {
    Pricing::from_value(&cfg["pricing_per_token"]).or_else(|| lookup(&py_str(&cfg["model"])))
}

/// The price of `model`: the built-in table (a gateway prefix is ignored), then models.json.
pub fn lookup(model: &str) -> Option<Pricing> {
    built_in(&base_model(model)).or_else(|| cached_pricing(model))
}

/// Per-token pricing from models.json (written by `rusthand models --sync`), for models not in [`PRICING`].
pub fn cached_pricing(model: &str) -> Option<Pricing> {
    let data = read_json(&brand::home().join("models.json")).ok().flatten()?;
    pricing_in(&data, model)
}

fn pricing_in(data: &Value, model: &str) -> Option<Pricing> {
    let models = data.get("models")?.as_object()?;
    let base = base_model(model);
    let found =
        [model, &base, &base.to_lowercase()].into_iter().find_map(|k| models.get(k)?.get("pricing")?.as_object());
    Pricing::from_value(&Value::Object(found?.clone()))
}

/// The model's own name without a gateway or provider prefix, for the built-in tables: gw-gpt-6-astra ->
/// gpt-6-astra, deepseek/deepseek-reasoner -> deepseek-reasoner, my-gateway-claude-opus-5-5 -> claude-opus-5-5.
pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or_default();
    let slug = name.rsplit('/').next().unwrap_or_default().split(':').next().unwrap_or_default();
    let low = slug.to_lowercase();
    if built_in(&low).is_some() {
        return low;
    }
    for family in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-"] {
        if let Some(i) = low.find(family) {
            return low[i..].to_string();
        }
    }
    let mut best = "";
    for (key, _) in PRICING {
        if key.len() > best.len() && low.strip_suffix(key).is_some_and(|rest| rest.ends_with('-')) {
            best = key;
        }
    }
    if best.is_empty() { slug } else { best }.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The same digest of upstream's PRICING at the pinned commit: any wrong digit changes it.
    #[test]
    fn the_table_is_upstreams() {
        let row = |r: Rates| json!([r.input, r.cached_input, r.cache_write, r.output]);
        let table: Vec<Value> = PRICING
            .iter()
            .map(|(name, p)| json!([name, row(p.base), p.long.map(|l| row(l.0)), p.long.map(|l| l.1)]))
            .collect();
        let text = crate::pyjson::dumps(&Value::Array(table));
        assert_eq!(
            crate::util::sha(text.as_bytes()),
            "dd8363674476933fa2e508b299ac438c58f1c74952b933089ece86cbe05a81e8"
        );
    }

    #[test]
    fn gateway_prefixes_are_ignored() {
        for (name, want) in [
            ("gw-gpt-6-astra", "gpt-6-astra"),
            ("my-gateway-claude-opus-5-5", "claude-opus-5-5"),
            ("gpt-6.1-sol", "gpt-6.1-sol"),
            ("mystery", "mystery"),
            ("deepseek/deepseek-reasoner", "deepseek-reasoner"),
            ("gw/GPT-6-Astra@team-a", "gpt-6-astra"),
            ("openrouter/Some-Model:free", "Some-Model"),
            ("", ""),
        ] {
            assert_eq!(base_model(name), want);
        }
    }

    #[test]
    fn cost_splits_cache_reads_and_writes_and_switches_to_long_rates() {
        let p = built_in("gpt-6-astra").unwrap();
        assert!((p.cost(1_000, 400, 100, 10) - (500.0 * 10.0 + 400.0 + 1250.0 + 500.0) / 1e6).abs() < 1e-12);
        assert!((p.cost(272_000, 0, 0, 0) - 2.72).abs() < 1e-9);
        assert!((p.cost(272_001, 0, 0, 0) - 5.44002).abs() < 1e-9);
        assert_eq!(built_in("claude-haiku-5-5").unwrap().long.unwrap().1, 100_000);
    }

    #[test]
    fn rates_from_config_and_models_json() {
        let p = Pricing::from_value(&json!({"input": 1e-5, "cached_input": 1e-6, "output": 5e-5})).unwrap();
        assert_eq!((p.base.cache_write, p.long), (1e-5, None));
        assert_eq!(Pricing::from_value(&json!({})), None);
        assert_eq!(Pricing::from_value(&Value::Null), None);
        let data = json!({"models": {"my-model": {"pricing": {"input": 2.0, "output": 3.0}}, "bare": {}}});
        assert_eq!(pricing_in(&data, "gw/My-Model").unwrap().base.output, 3.0);
        assert_eq!(pricing_in(&data, "bare"), None);
    }
}
