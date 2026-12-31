//! The person's settings (config.json), the cached model lists (models.json), and the configuration a new session gets.

use crate::agentcli;
use crate::budget;
use crate::connections;
use crate::modelmetadata::{self, clean, clean_efforts, DEFAULT_EFFORTS, LEVELS};
use crate::services::known_window;
use rusthand_runtime::agent::{default_config, plan_signs};
use rusthand_runtime::auth::{self, FormError, Store};
use rusthand_runtime::pricing::base_model;
use rusthand_runtime::providers::{self, ANTHROPIC, CHAT, COPILOT, RESPONSES};
use rusthand_runtime::util::{now, read_json, truthy, write_json, FileLock};
use rusthand_runtime::{brand, compaction, google};
use serde_json::{json, Map, Value};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const DEFAULT_CATALOG_URL: &str = "https://models.dev/api.json";
const MODELS_TTL_S: f64 = 24.0 * 3600.0;

/// Settings of config.json that a session's own configuration takes over.
const USER_SETTINGS: [&str; 20] = [
    "model",
    "reasoning_effort",
    "api_base",
    "auth",
    "api_key_env",
    "bash_timeout_s",
    "request_extra",
    "shell_environment_policy",
    "retry_budget_s",
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "stream_idle_timeout_ms",
    "compaction",
    "progress_updates",
    "next_question",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
];
/// Those that belong to one provider and mean nothing to another.
pub const PROVIDER_SETTINGS: [&str; 9] = [
    "model",
    "api_base",
    "auth",
    "api_key_env",
    "request_extra",
    "context_window",
    "max_output_tokens",
    "model_options",
    "service_tier",
];
/// What a saved connection holds.
pub fn connection_settings() -> impl Iterator<Item = &'static str> {
    ["provider", "gateway", "reasoning_effort"].into_iter().chain(PROVIDER_SETTINGS)
}

pub fn default_model(provider: &str) -> Option<&'static str> {
    match provider {
        RESPONSES => Some(DEFAULT_MODEL),
        ANTHROPIC => Some("claude-opus-5-5"),
        COPILOT => Some("auto"),
        _ => None,
    }
}

/// config.json is there but cannot be used; the text says where and why.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsError(pub String);

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingsError {}

pub type Config = Map<String, Value>;

/// The text at `key`, when there is some.
pub fn text<'a>(map: &'a Config, key: &str) -> Option<&'a str> {
    map.get(key)?.as_str().filter(|s| !s.is_empty())
}

pub fn provider_of(config: &Config) -> &str {
    text(config, "provider").unwrap_or(RESPONSES)
}

/// RustHand's data directory, with its settings.
#[derive(Clone, Debug)]
pub struct Home(pub PathBuf);

impl Default for Home {
    fn default() -> Self {
        Home(brand::home())
    }
}

impl Home {
    pub fn sessions_dir(&self) -> PathBuf {
        self.0.join("sessions")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.0.join("config.json")
    }

    fn models_path(&self) -> PathBuf {
        self.0.join("models.json")
    }

    pub fn store(&self) -> Store {
        Store::new(&self.0)
    }

    // ---- config.json ---------------------------------------------------------------------------------------------- //
    /// The person's settings; empty when there is no file. A file that is no JSON object is an error, so that nothing
    /// goes on as if the settings were the defaults (and nothing writes over what is in the file).
    pub fn read_settings(&self) -> Result<Config, SettingsError> {
        let path = self.settings_path();
        let at = path.display();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::new()),
            Err(e) => return Err(SettingsError(format!("{at} cannot be read ({e})."))),
        };
        // some Windows editors put a byte order mark before UTF-8 text
        let data: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).map_err(|e| {
            SettingsError(format!(
                "{at} is not valid JSON ({e}). Fix it, or move the file away to start from the defaults."
            ))
        })?;
        let Value::Object(data) = data else {
            return Err(SettingsError(format!(
                "{at} must hold a JSON object ({{...}}). Fix it, or move the file away to start from the defaults."
            )));
        };
        let checked = compaction::validate(data.get("compaction").unwrap_or(&Value::Null));
        let checked = checked.and_then(|_| budget::defaults(&data).map(drop));
        checked.map_err(|why| SettingsError(format!("{at}: {why}")))?;
        Ok(data)
    }

    /// The settings, or none when the file cannot be used: the command line refuses to start with such a file, so
    /// this only happens when it breaks while a session is open.
    pub fn load_settings(&self) -> Config {
        self.read_settings().unwrap_or_default()
    }

    /// Held while config.json or models.json is read, changed and written, against other processes doing the same.
    fn lock(&self) -> io::Result<FileLock> {
        FileLock::wait(&self.0.join("config.lock"))
    }

    /// Change the settings. Fails rather than replace a file that could not be read.
    pub fn change_settings<T>(
        &self,
        change: impl FnOnce(&mut Config) -> Result<T, SettingsError>,
    ) -> Result<T, SettingsError> {
        let failed =
            |e: io::Error| SettingsError(format!("{} cannot be written ({e}).", self.settings_path().display()));
        let _lock = self.lock().map_err(failed)?;
        let mut data = self.read_settings()?;
        let out = change(&mut data)?;
        write_json(&self.settings_path(), &Value::Object(data)).map_err(failed)?;
        Ok(out)
    }

    pub fn save_setting(&self, key: &str, value: Value) -> Result<(), SettingsError> {
        self.change_settings(|data| {
            data.insert(key.into(), value);
            connections::sync(data);
            Ok(())
        })
    }

    /// Save a choice made in a session. One made in an older connection must not overwrite a different default.
    pub fn save_session_setting(&self, config: &Config, key: &str, value: Value) -> Result<(), SettingsError> {
        self.change_settings(|data| {
            let null = &Value::Null;
            let same = |k: &str, of: &str| config.get(k).unwrap_or(null) == data.get(of).unwrap_or(null);
            let foreign =
                data.get("active_connection").is_some_and(truthy) && !same("connection_id", "active_connection");
            let gateway = config.get("gateway").is_some_and(truthy);
            let elsewhere = !gateway && connections::identity(config) != connections::identity(data);
            if !foreign && same("gateway", "gateway") && !elsewhere {
                data.insert(key.into(), value);
                connections::sync(data);
            }
            Ok(())
        })
    }

    /// Make `provider` the one of new sessions, with a preset's settings. Prior connections are kept as profiles; the
    /// active settings this removed are returned, to tell the person.
    pub fn set_default_provider(&self, provider: &str, extra: &Config) -> Result<Vec<String>, SettingsError> {
        self.change_settings(|data| connections::switch_provider(data, provider, extra))
    }

    /// The "gateway" setting: one service that serves GPT through the Responses API and Claude through the Messages
    /// API with one key (such as LiteLLM), e.g. `{"api_base": "http://127.0.0.1:4000/v1", "api_key_env": "..."}`.
    /// With it, the model's name picks the API, for new sessions and for /model.
    pub fn gateway(&self) -> Option<Value> {
        gateway_in(&self.load_settings())
    }

    // ---- models.json ---------------------------------------------------------------------------------------------- //
    pub fn models_cache(&self) -> Config {
        match read_json(&self.models_path()) {
            Ok(Some(Value::Object(data))) => data,
            _ => Config::new(),
        }
    }

    pub fn models_stale(&self) -> bool {
        now() - self.models_cache().get("fetched").and_then(Value::as_f64).unwrap_or(0.0) > MODELS_TTL_S
    }

    /// Fetch a service's model list and keep what it says about each (context windows).
    pub fn refresh_models(
        &self,
        token: &str,
        api_base: &str,
        provider: &str,
        timeout: Duration,
    ) -> Result<Vec<Value>, FormError> {
        let base = api_base.trim_end_matches('/');
        let models: Vec<Value> = if provider == ANTHROPIC {
            let headers = vec![
                ("x-api-key".to_string(), token.to_string()),
                ("anthropic-version".into(), "2023-06-01".into()),
                ("User-Agent".into(), brand::user_agent()),
            ];
            // one page is enough for discovery
            let data = auth::get_json(&format!("{base}/v1/models?limit=1000"), headers, timeout)?;
            let kept = |m: &Value| {
                json!({"slug": m["id"], "display_name": m["display_name"], "context_window": m["max_input_tokens"],
                    "visibility": "list"})
            };
            data["data"].as_array().into_iter().flatten().map(kept).collect()
        } else {
            let headers = vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                ("User-Agent".into(), brand::user_agent()),
            ];
            let data = auth::get_json(&format!("{base}/models"), headers, timeout)?;
            match data["models"].as_array().filter(|m| !m.is_empty()) {
                Some(models) => models.clone(),
                None => data["data"].as_array().into_iter().flatten().filter(|m| m.is_object()).map(listed).collect(),
            }
        };
        self.keep_models(&models).map_err(|e| FormError::Unreadable(format!("models.json: {e}")))?;
        Ok(models)
    }

    fn keep_models(&self, models: &[Value]) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut previous = self.models_cache();
        // one cache for every provider: the others' entries stay
        let mut known = object(previous.shift_remove("models"));
        for m in models {
            let Some(slug) = m["slug"].as_str().filter(|s| !s.is_empty()) else { continue };
            let mut entry = object(known.get(slug).cloned());
            for key in ["display_name", "context_window", "visibility", "input_modalities"] {
                if !m[key].is_null() {
                    entry.insert(key.into(), m[key].clone());
                }
            }
            known.insert(slug.into(), entry.into());
        }
        let mut cache = json!({"fetched": now(), "models": known});
        // synced from the catalog, which a service's own list does not carry
        if let Some(efforts) = previous.shift_remove("efforts").filter(truthy) {
            cache["efforts"] = efforts;
        }
        write_json(&self.models_path(), &cache).map(drop)
    }

    /// Take context windows, output limits, capabilities and prices from a catalog (default: models.dev) into
    /// models.json. Returns the number of models updated; 0 when the sync is turned off.
    pub fn sync_catalog(&self, url: Option<&str>, timeout: Duration) -> Result<usize, FormError> {
        let settings = self.load_settings();
        let set = settings.get("model_catalog_url").map(|v| v.as_str().unwrap_or_default());
        let target = url.or(set).unwrap_or(DEFAULT_CATALOG_URL);
        if target.is_empty() {
            return Ok(0);
        }
        let catalog = auth::get_json(target, vec![("User-Agent".into(), brand::user_agent())], timeout)?;
        self.keep_catalog(&catalog).map_err(|e| FormError::Unreadable(format!("models.json: {e}")))
    }

    fn keep_catalog(&self, catalog: &Value) -> io::Result<usize> {
        let mut updates = modelmetadata::build(catalog);
        for (slug, info) in modelmetadata::listings(catalog).flat_map(|(_, _, models)| models) {
            let mut entry = Config::new();
            if let Some(name) = info["name"].as_str().filter(|n| !n.is_empty()) {
                entry.insert("display_name".into(), name.into());
            }
            let rate = |key: &str| info["cost"][key].as_f64().map(|dollars| dollars / 1e6);
            if let (Some(input), Some(output)) = (rate("input"), rate("output")) {
                let pricing = json!({"input": input, "cached_input": rate("cache_read").unwrap_or(0.0),
                    "cache_write": rate("cache_write").unwrap_or(input), "output": output});
                entry.insert("pricing".into(), pricing);
            }
            if entry.is_empty() {
                continue;
            }
            let bare = slug.rsplit('/').next().unwrap_or(slug);
            for name in [slug.as_str(), bare].into_iter().take(if bare == slug { 1 } else { 2 }) {
                updates.entry(name.into()).or_default().extend(entry.clone());
            }
        }
        if updates.is_empty() {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let mut cache = self.models_cache();
        let mut known = object(cache.shift_remove("models"));
        let count = updates.len();
        for (slug, entry) in updates {
            let mut merged = object(known.get(&slug).cloned());
            merged.extend(entry);
            known.insert(slug, merged.into());
        }
        let efforts = json!(modelmetadata::build_efforts(catalog));
        let efforts = if truthy(&efforts) { efforts } else { object(cache.shift_remove("efforts")).into() };
        let data = json!({"fetched": now(), "catalog_synced": now(), "models": known, "efforts": efforts});
        write_json(&self.models_path(), &data)?;
        Ok(count)
    }

    /// The context window of `model`: from the cached lists, the built-in table, or the bundled catalog.
    pub fn context_window(&self, model: &str) -> Option<i64> {
        self.window_in(&self.models_cache(), model)
    }

    fn window_in(&self, cache: &Config, model: &str) -> Option<i64> {
        let window = |entry: &Config| entry.get("context_window")?.as_i64();
        let cached = cache.get("models").map(|known| clean(&known[model]));
        let bundled = || window(&modelmetadata::lookup(model));
        let base = || window(&modelmetadata::lookup(&base_model(model)));
        cached.and_then(|c| window(&c)).or_else(|| known_window(model)).or_else(bundled).or_else(base)
    }

    /// All that is known of a model: limits, inputs and whether it reasons.
    pub fn model_metadata(&self, model: &str) -> Config {
        let cache = self.models_cache();
        let mut out = modelmetadata::lookup(model);
        if out.is_empty() {
            out = modelmetadata::lookup(&base_model(model));
        }
        out.extend(cache.get("models").map(|known| clean(&known[model])).unwrap_or_default());
        if let Some(window) = self.window_in(&cache, model) {
            out.insert("context_window".into(), window.into());
        }
        out
    }

    /// The reasoning efforts to offer for `model` at the configuration's service: those the service publishes, none
    /// when it cannot be set, and every level but "none" when nothing is known (a gateway, say).
    pub fn model_efforts(&self, config: &Config, model: &str) -> Vec<String> {
        let cached = clean_efforts(self.models_cache().get("efforts").unwrap_or(&Value::Null));
        let base = text(config, "api_base").unwrap_or_default();
        modelmetadata::efforts(&[&cached, modelmetadata::bundled_efforts()], base, model)
            .unwrap_or_else(|| DEFAULT_EFFORTS.map(String::from).to_vec())
    }

    /// What changes in `config` with a switch to `model`: only options set per model override the connection's
    /// defaults, and an effort the model does not take becomes the nearest one it does.
    pub fn model_changes(&self, config: &Config, model: &str) -> Config {
        let null = &Value::Null;
        let part = |key: &str| config.get(key).unwrap_or(null);
        let defaults = part("model_defaults");
        let mut changed = Config::new();
        if !truthy(part("model_options")) {
            let window = Some(defaults["context_window"].clone()).filter(truthy);
            changed.insert("context_window".into(), window.unwrap_or_else(|| json!(self.context_window(model))));
        } else {
            for key in ["context_window", "max_output_tokens", "request_extra", "service_tier"] {
                changed.insert(key.into(), defaults[key].clone());
            }
            let effort = defaults.get("reasoning_effort").unwrap_or(&default_config()["reasoning_effort"]);
            changed.insert("reasoning_effort".into(), effort.clone());
            let options = part("model_options")[model].as_object().into_iter().flatten();
            changed.extend(options.filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
            if !changed.get("context_window").is_some_and(truthy) {
                changed.insert("context_window".into(), json!(self.context_window(model)));
            }
        }
        let effort = changed.get("reasoning_effort").unwrap_or(part("reasoning_effort")).clone();
        let mut then = config.clone();
        then.extend(changed.clone());
        let fitted = fit_effort(&effort, &self.model_efforts(&then, model));
        if fitted != effort {
            changed.insert("reasoning_effort".into(), fitted);
        }
        changed
    }

    // ---- new sessions --------------------------------------------------------------------------------------------- //
    /// The config.json a session started in `cwd` now would get: the settings, the gateway's route, the overrides.
    pub fn new_config(&self, cwd: &Path, interactive: bool, overrides: &Config) -> Result<Config, String> {
        let settings = self.load_settings();
        let gateway = gateway_in(&settings).filter(|_| text(overrides, "provider").is_none());
        let route = gateway.as_ref().map(|gw| {
            let model = text(overrides, "model").or(text(&settings, "model")).unwrap_or(DEFAULT_MODEL);
            let mut route = object(Some(json!({ "model": model })));
            route.extend(gateway_route(model, gw));
            route
        });
        let own = provider_of(&settings);
        let wanted = text(overrides, "provider").unwrap_or(own);
        if let Some(cli) = agentcli::by_id(wanted).filter(|_| route.is_none()) {
            let none = Config::new();
            let mut config = cli.config(cwd, if own == wanted { &settings } else { &none }, overrides);
            let connection = text(&settings, "active_connection").unwrap_or("current");
            config.insert("connection_id".into(), connection.into());
            return Ok(config);
        }
        let name = match &route {
            Some(route) => provider_of(route).to_string(),
            None => text(overrides, "provider").unwrap_or(own).to_string(),
        };
        let same = route.is_some() || own == name;
        let (api_base, api_key_env) = address(&name)?;
        let mut config = object(Some(json!({
            "provider": name, "model": default_model(&name), "reasoning_effort": default_config()["reasoning_effort"],
            "workdir": cwd.to_string_lossy(), "auth": "auto", "api_key_env": api_key_env, "retry_budget_s": null,
        })));
        if !api_base.is_empty() {
            config.insert("api_base".into(), api_base.into());
        }
        let taken = |k: &str| USER_SETTINGS.contains(&k) && (same || !PROVIDER_SETTINGS.contains(&k));
        config.extend(settings.iter().filter(|(k, _)| taken(k)).map(|(k, v)| (k.clone(), v.clone())));
        config.extend(route.unwrap_or_default());
        if interactive {
            // no turn cap: the person can interrupt at any time
            config.insert("max_turns".into(), Value::Null);
            config.insert("reasoning_summary".into(), "auto".into());
            // someone is watching: they are told what is happening unless they said no
            config.entry("progress_updates").or_insert(true.into());
        }
        config.insert("gateway".into(), gateway.into());
        let connection = text(&settings, "active_connection").unwrap_or("current");
        config.insert("connection_id".into(), connection.into());
        let defaults = ["reasoning_effort", "context_window", "max_output_tokens", "request_extra", "service_tier"];
        let value = |k: &str| overrides.get(k).or(config.get(k)).cloned().unwrap_or_default();
        let defaults: Config = defaults.into_iter().map(|k| (k.to_string(), value(k))).collect();
        config.insert("model_defaults".into(), defaults.into());
        let model = text(overrides, "model").or(text(&config, "model")).unwrap_or_default().to_string();
        config.extend(self.model_changes(&config, &model));
        config.extend(overrides.clone());
        let model = text(&config, "model").unwrap_or_default().to_string();
        let effort = config.get("reasoning_effort").cloned().unwrap_or_default();
        config.insert("reasoning_effort".into(), fit_effort(&effort, &self.model_efforts(&config, &model)));
        Ok(config)
    }

    /// Why a session with this configuration has nothing to sign its requests with, in words for the person. `None`
    /// when it has, and for any service but the two public ones: a gateway or a local server may need no key at all.
    pub fn credentials_problem(&self, config: &Config) -> Option<String> {
        let command = brand::COMMAND;
        let name = provider_of(config);
        if let Some(cli) = agentcli::by_id(name) {
            // whether it is signed in, only the program itself can say
            return cli.find().is_none().then(|| cli.missing());
        }
        let provider = match providers::get(Some(name)) {
            Ok(provider) => provider,
            Err(why) => return Some(why),
        };
        let mode = text(config, "auth").unwrap_or("auto");
        let env = text(config, "api_key_env").unwrap_or(provider.api_key_env());
        if mode == "google" {
            return google::problem();
        }
        let base = text(config, "api_base").unwrap_or(provider.api_base()).trim_end_matches('/');
        if mode == "none" || name == CHAT || base != provider.api_base().trim_end_matches('/') {
            return None;
        }
        let store = self.store();
        let signed_in = name == RESPONSES && matches!(mode, "auto" | "chatgpt") && store.has_login();
        let keyed = matches!(mode, "auto" | "api_key") && auth::api_key(&store, Some(env)).is_some();
        if signed_in || keyed {
            return None;
        }
        Some(if name == ANTHROPIC {
            format!(
                "No Anthropic API key. Save one with `{command} login anthropic`, or set {env}.\n(Claude subscriptions \
                 cannot be used; Claude models need an API key.)"
            )
        } else if mode == "chatgpt" {
            format!("Not signed in with ChatGPT. Run `{command} login`.")
        } else {
            format!(
                "Not signed in. One of these sets RustHand up:\n  \
                 {command} login             sign in with ChatGPT (uses your Plus or Pro plan)\n  \
                 {command} login openai      save an OpenAI API key (or set {env})\n  \
                 {command} login anthropic   save an Anthropic API key and use Claude models"
            )
        })
    }

    /// Whether the ChatGPT sign-in signs a session's calls.
    pub fn uses_plan(&self, config: &Config) -> bool {
        plan_signs(&Value::Object(config.clone()), &self.store())
    }
}

/// An entry of a standard model list, whose services name the window differently.
fn listed(m: &Value) -> Value {
    let names = ["context_window", "context_length", "max_model_len", "input_token_limit"];
    let window = names.iter().map(|k| &m[*k]).find(|v| truthy(v)).unwrap_or(&m["top_provider"]["context_length"]);
    let name = if truthy(&m["name"]) { &m["name"] } else { &m["display_name"] };
    json!({"slug": m["id"], "display_name": name, "context_window": window})
}

fn object(value: Option<Value>) -> Config {
    match value {
        Some(Value::Object(map)) => map,
        _ => Config::new(),
    }
}

/// A provider's own address and key variable.
pub fn address(provider: &str) -> Result<(&'static str, &'static str), String> {
    if agentcli::by_id(provider).is_some() {
        return Ok(("", "")); // the program knows its own
    }
    let provider = providers::get(Some(provider))?;
    Ok((provider.api_base(), provider.api_key_env()))
}

fn gateway_in(settings: &Config) -> Option<Value> {
    settings.get("gateway").filter(|gw| gw["api_base"].as_str().is_some_and(|base| !base.is_empty())).cloned()
}

/// Provider settings for `model` through the gateway: Claude models (a name containing "claude-") take the Messages
/// API at the base without /v1 (the provider adds it), or at `anthropic_api_base`; Gemini models (a name containing
/// "gemini-") Chat Completions at the base, since some gateways serve them only there; the rest the Responses API.
/// `accounts` (prefix -> account) goes along: the runtime pins those models to that account.
pub fn gateway_route(model: &str, gateway: &Value) -> Config {
    let base = gateway["api_base"].as_str().unwrap_or_default().trim_end_matches('/');
    let (provider, base) = if model.contains("claude-") {
        let own = gateway["anthropic_api_base"].as_str().filter(|b| !b.is_empty());
        (ANTHROPIC, own.unwrap_or(base.strip_suffix("/v1").unwrap_or(base)))
    } else if model.contains("gemini-") {
        (CHAT, base)
    } else {
        (RESPONSES, base)
    };
    object(Some(json!({"provider": provider, "api_base": base, "api_key_env": gateway["api_key_env"],
        "auth": "api_key", "accounts": gateway["accounts"]})))
}

/// The offered level nearest to `effort`, a higher one on a tie; thinking is never turned off in its place.
pub fn fit_effort(effort: &Value, offered: &[String]) -> Value {
    if offered.is_empty() || offered.iter().any(|e| effort == e) {
        return effort.clone();
    }
    let index = |level: &str| LEVELS.iter().position(|l| *l == level);
    let default = default_config()["reasoning_effort"].as_str().and_then(index);
    let at = effort.as_str().and_then(index).or(default).unwrap_or(0);
    let on: Vec<&String> = offered.iter().filter(|e| *e != "none").collect();
    let choices = if on.is_empty() { offered.iter().collect() } else { on };
    let nearest = choices.into_iter().min_by_key(|e| {
        let i = index(e).unwrap_or(0);
        (i.abs_diff(at), std::cmp::Reverse(i))
    });
    json!(nearest)
}
