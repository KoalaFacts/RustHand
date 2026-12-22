//! Named model connections. The flat settings remain the active connection; the others are kept as profiles under
//! `connections`.

use crate::agentcli;
use crate::services;
use crate::settings::{
    address, connection_settings, default_model, gateway_route, provider_of, text, Config, Home, SettingsError,
    DEFAULT_MODEL, PROVIDER_SETTINGS,
};
use rusthand_runtime::errors::url_host;
use rusthand_runtime::providers::anthropic::vertex_parts;
use rusthand_runtime::providers::{ANTHROPIC, CHAT, COPILOT, NAMES, RESPONSES};
use rusthand_runtime::pyjson::dumps;
use rusthand_runtime::util::{truthy, uuid4_hex};
use rusthand_runtime::{compaction, google};
use serde_json::{json, Value};
use std::path::Path;

const MOST: usize = 100;

/// The connection the flat settings describe.
pub fn config_of(settings: &Config) -> Config {
    connection_settings().filter_map(|k| Some((k.to_string(), settings.get(k)?.clone()))).collect()
}

/// What makes two configurations the same connection: provider, address, key variable, kind of sign-in, gateway.
pub fn identity(config: &Config) -> (String, String, String, String, Value) {
    let name = provider_of(config);
    let (own_base, own_env) = address(name).unwrap_or_default();
    let base = text(config, "api_base").unwrap_or(own_base).trim_end_matches('/');
    let mut mode = text(config, "auth").unwrap_or("auto");
    if mode == "auto" && (name != RESPONSES || base != own_base.trim_end_matches('/')) {
        mode = "api_key";
    }
    let env = text(config, "api_key_env").unwrap_or(own_env);
    let gateway = config.get("gateway").cloned().unwrap_or_default();
    (name.into(), base.into(), env.into(), mode.into(), gateway)
}

pub fn label(config: &Config) -> String {
    if let Some(cli) = agentcli::of(config) {
        return cli.label.into();
    }
    if provider_of(config) == COPILOT {
        return "GitHub Copilot".into();
    }
    if config.get("gateway").is_some_and(truthy) {
        return "Gateway".into();
    }
    let (name, base, env, ..) = identity(config);
    let own_env = address(&name).unwrap_or_default().1;
    let same_key = |s: &&services::Service| env == if s.google() { own_env } else { s.api_key_env };
    services::of_address(&name, &base).filter(same_key).map_or("Current connection", |s| s.label).into()
}

/// Bring the active profile in step with the flat settings, which other commands write.
pub fn sync(settings: &mut Config) {
    let Some(id) = text(settings, "active_connection").map(String::from) else { return };
    let config = config_of(settings);
    if let Some(profile) = settings.get_mut("connections").and_then(|all| all.get_mut(&id)) {
        if profile.is_object() {
            profile["config"] = config.into();
        }
    }
}

fn refuse<T>(why: &str) -> Result<T, SettingsError> {
    Err(SettingsError(why.into()))
}

/// Make sure the active connection has a profile. Done only before an explicit change: looking changes no files.
pub fn materialize(settings: &mut Config) -> Result<(), SettingsError> {
    let current = json!({"name": label(settings), "config": config_of(settings)});
    let active = text(settings, "active_connection").map(String::from);
    let profiles = settings.entry("connections").or_insert_with(|| json!({}));
    let Some(profiles) = profiles.as_object_mut().filter(|p| p.len() <= MOST) else {
        return refuse("Invalid connection profiles.");
    };
    if !profiles.values().all(|p| p["name"].is_string() && p["config"].is_object()) {
        return refuse("Each saved connection needs an ID, a name and a configuration object.");
    }
    if !active.is_some_and(|id| profiles.contains_key(&id)) {
        if profiles.len() >= MOST {
            return refuse("Choose an active connection in config.json before adding another.");
        }
        let id = if profiles.contains_key("current") { new_id() } else { "current".into() };
        profiles.insert(id.clone(), current);
        settings.insert("active_connection".into(), id.into());
    }
    sync(settings);
    Ok(())
}

fn new_id() -> String {
    uuid4_hex()[..12].to_string()
}

/// Make a saved connection the one of new sessions.
pub fn activate(settings: &mut Config, id: &str) -> Result<(), SettingsError> {
    let Some(config) = settings.get("connections").and_then(|all| all.get(id)?.get("config")?.as_object()).cloned()
    else {
        return refuse("Connection not found.");
    };
    // Only the outgoing connection's profile is brought in step with the flat settings: copying them over the
    // incoming one would drop what was just written to it.
    if text(settings, "active_connection") != Some(id) {
        sync(settings);
    }
    for key in connection_settings() {
        settings.shift_remove(key);
    }
    settings.extend(config);
    settings.entry("provider").or_insert_with(|| RESPONSES.into());
    settings.insert("active_connection".into(), id.into());
    Ok(())
}

/// Switch to the connection with this provider and these settings, making a profile for it when there is none.
/// Returns the active settings that went with the old one.
pub fn switch_provider(settings: &mut Config, name: &str, extra: &Config) -> Result<Vec<String>, SettingsError> {
    materialize(settings)?;
    let mut config = Config::new();
    config.insert("provider".into(), name.into());
    config.extend(extra.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
    let wanted = identity(&config);
    let mut dropped = Vec::new();
    if wanted != identity(&config_of(settings)) {
        let gone = PROVIDER_SETTINGS.into_iter().filter(|k| settings.contains_key(*k) && !extra.contains_key(*k));
        dropped = gone.map(String::from).collect();
    }
    let profiles = settings.get_mut("connections").and_then(Value::as_object_mut);
    let profiles = profiles.expect("materialize made them");
    let same = |p: &Value| p["config"].as_object().is_some_and(|c| identity(c) == wanted);
    let id = match profiles.iter().find(|(_, p)| same(p)) {
        Some((id, _)) => id.clone(),
        None => {
            let id = new_id();
            profiles.insert(id.clone(), json!({"name": label(&config), "config": config}));
            id
        }
    };
    activate(settings, &id)?;
    Ok(dropped)
}

/// Make the connection a person names the one of new sessions: an agent program, a saved connection by ID or name, or a
/// provider that needs no address. Returns its label.
pub fn choose(settings: &mut Config, wanted: &str) -> Result<String, SettingsError> {
    let named = |(id, p): (&String, &Value)| {
        let name = p["name"].as_str().unwrap_or_default();
        (id == wanted || name.eq_ignore_ascii_case(wanted)).then(|| id.clone())
    };
    let saved = settings.get("connections").and_then(Value::as_object).and_then(|all| all.iter().find_map(named));
    if let Some(id) = saved {
        activate(settings, &id)?;
    } else if agentcli::by_id(wanted).is_some() || [RESPONSES, ANTHROPIC].contains(&wanted) {
        switch_provider(settings, wanted, &Config::new())?;
    } else {
        return refuse(&format!("There is no connection '{wanted}'."));
    }
    Ok(label(&config_of(settings)))
}

// ---- changes a person makes --------------------------------------------------------------------------------------- //
/// Why a request of the person's was refused, in words for them, with the HTTP status the web interface answers.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub status: u16,
    pub message: String,
}

impl Refusal {
    pub fn new(status: u16, message: impl Into<String>) -> Refusal {
        Refusal { status, message: message.into() }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

impl From<SettingsError> for Refusal {
    fn from(e: SettingsError) -> Refusal {
        Refusal::new(400, e.0)
    }
}

/// `Err` with `message` unless `condition` holds.
pub fn require(condition: bool, message: &str) -> Result<(), Refusal> {
    condition.then_some(()).ok_or_else(|| Refusal::new(400, message))
}

/// An API address: HTTPS, or HTTP on this machine, and nothing in it but host and path.
pub fn endpoint(value: &Value) -> Result<String, Refusal> {
    let text = value.as_str().ok_or_else(|| Refusal::new(400, "An endpoint must be a URL."))?;
    let (scheme, rest) = text.split_once("://").unwrap_or(("", ""));
    let authority = rest.split('/').next().unwrap_or_default();
    let host = url_host(text);
    let plain = !text.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\');
    let known = matches!(scheme, "http" | "https") && !host.is_empty() && plain;
    require(
        known && !authority.contains('@') && !text.contains(['?', '#']),
        "Use an http(s) endpoint without credentials, query parameters or fragments.",
    )?;
    require(
        scheme == "https" || matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1"),
        "Remote endpoints must use HTTPS. HTTP is allowed only on loopback.",
    )?;
    Ok(text.trim_end_matches('/').to_string())
}

fn variable(value: &Value) -> bool {
    let name = value.as_str().unwrap_or_default();
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    name.chars().all(word) && name.starts_with(|c: char| word(c) && !c.is_ascii_digit())
}

/// Check settings a person typed; the error says what is wrong.
pub fn validate_advanced(values: &Config) -> Result<(), Refusal> {
    let within = |v: &Value, least: i64, most: i64| v.as_i64().is_some_and(|n| (least..=most).contains(&n));
    for (key, value) in values.iter().filter(|(_, v)| !v.is_null()) {
        match key.as_str() {
            "compaction" => compaction::validate(value).map_err(|why| Refusal::new(400, why))?,
            "api_base" => drop(endpoint(value)?),
            "gateway" => {
                let known = ["api_base", "api_key_env", "accounts", "anthropic_api_base"];
                require(
                    value.as_object().is_some_and(|gw| gw.keys().all(|k| known.contains(&k.as_str()))),
                    "Gateway uses api_base, api_key_env, accounts and optional anthropic_api_base.",
                )?;
                endpoint(&value["api_base"])?;
                if value.get("anthropic_api_base").is_some() {
                    endpoint(&value["anthropic_api_base"])?;
                }
                let accounts =
                    |v: &Value| v.as_object().is_some_and(|a| a.len() <= 100 && a.values().all(Value::is_string));
                require(
                    value.get("accounts").is_none_or(accounts),
                    "Gateway accounts must map model prefixes to account names.",
                )?;
                require(
                    value.get("api_key_env").is_none_or(variable),
                    "Choose the environment variable containing the gateway key.",
                )?;
            }
            "provider" => require(value.as_str().is_some_and(|v| NAMES.contains(&v)), "Unknown provider.")?,
            "auth" => {
                let known = ["auto", "chatgpt", "api_key", "google", "none"];
                require(value.as_str().is_some_and(|v| known.contains(&v)), "Unknown authentication method.")?;
            }
            "api_key_env" => require(variable(value), "Choose the environment variable containing the API key.")?,
            "service_tier" => {
                let named = |v: &str| (1..=100).contains(&v.chars().count()) && !v.contains(char::is_whitespace);
                require(
                    value.as_str().is_some_and(named),
                    "Service tier must be a nonempty name, or null to leave it unspecified.",
                )?;
            }
            "context_window" | "max_output_tokens" => {
                require(within(value, 1, 100_000_000), &format!("Invalid {key} token limit."))?;
            }
            "model_options" => {
                let options = value.as_object().filter(|o| o.len() <= 200);
                let options =
                    options.ok_or_else(|| Refusal::new(400, "Model options must be an object of model IDs."))?;
                let known =
                    ["context_window", "max_output_tokens", "reasoning_effort", "request_extra", "service_tier"];
                for (model, set) in options {
                    let set = set.as_object().filter(|set| set.keys().all(|k| known.contains(&k.as_str())));
                    let set = set.filter(|_| (1..=1000).contains(&model.chars().count()));
                    validate_advanced(set.ok_or_else(|| Refusal::new(400, "Invalid model options."))?)?;
                }
            }
            "request_extra" | "shell_environment_policy" => {
                require(value.is_object(), &format!("{key} must be a JSON object."))?;
            }
            "bash_timeout_s" | "retry_budget_s" => {
                let fits = value.as_f64().is_some_and(|n| (1.0..=86400.0).contains(&n));
                require(fits, &format!("{key} must be 1–86400 seconds."))?;
            }
            "request_max_retries" | "stream_max_retries" => {
                require(within(value, 0, 100), &format!("{key} must be 0–100 retries."))?;
            }
            "stream_idle_timeout_ms" => {
                require(within(value, 1, 86_400_000), &format!("{key} must be 1–86400000 milliseconds."))?;
            }
            "unbounded_connection_retries" => require(value.is_boolean(), &format!("{key} must be true or false."))?,
            _ => {
                let short = value.as_str().is_some_and(|v| v.chars().count() <= 1000);
                require(short, &format!("Invalid {key}."))?;
            }
        }
    }
    Ok(())
}

/// A connection's configuration as it is saved, or what is wrong with it.
pub fn validate(config: &Value) -> Result<Config, Refusal> {
    let known = |config: &&Config| config.keys().all(|k| connection_settings().any(|known| known == k));
    let config = config.as_object().filter(known).ok_or_else(|| Refusal::new(400, "Unknown connection setting."))?;
    require(dumps(&config.clone().into()).len() <= 100_000, "Connection is too large.")?;
    validate_advanced(config)?;
    let mut config = config.clone();
    config.retain(|_, v| !v.is_null());
    config.entry("provider").or_insert_with(|| RESPONSES.into());
    let provider = provider_of(&config).to_string();
    let mode = text(&config, "auth").unwrap_or("auto").to_string();
    let base = text(&config, "api_base").unwrap_or_default().to_string();
    let gateway = config.get("gateway").is_some_and(truthy);
    require(
        mode != "none" || provider != ANTHROPIC,
        "Anthropic Messages currently requires an API key; use an API-key connection.",
    )?;
    if provider == COPILOT {
        return Err(Refusal::new(400, "The GitHub Copilot provider is not ported yet."));
    }
    if mode == "google" {
        require(
            matches!(provider.as_str(), CHAT | ANTHROPIC) && !gateway,
            "The Google Cloud sign-in is for Vertex AI's Chat Completions or Claude.",
        )?;
        require(
            provider != ANTHROPIC || vertex_parts(&base).is_some(),
            "Claude on Vertex AI is reached at https://aiplatform.googleapis.com/v1/projects/<project>/locations/\
             <location>.",
        )?;
    }
    if mode == "chatgpt" {
        let own = address(RESPONSES).unwrap_or_default().0;
        require(
            provider == RESPONSES && !gateway && (base.is_empty() || base.trim_end_matches('/') == own),
            "ChatGPT sign-in requires the official OpenAI Responses endpoint.",
        )?;
    }
    if !base.is_empty() {
        require(!base.contains('{'), "Fill in the region, resource or project in the service's address.")?;
        config.insert("api_base".into(), endpoint(&base.into())?.into());
    }
    Ok(config)
}

/// The model list a connection saves: IDs without control characters, each once, in order.
pub fn clean_models(models: &[&str]) -> Result<Vec<String>, Refusal> {
    let mut clean: Vec<String> = Vec::new();
    for name in models.iter().map(|name| name.trim()).filter(|name| !name.is_empty()) {
        let length = name.chars().count();
        require(length <= 1000, &format!("Each model ID is 1-1000 characters (got {length})."))?;
        require(
            !name.contains(|c: char| c.is_ascii_control()),
            "Each model ID must be a single line without control characters.",
        )?;
        if !clean.iter().any(|kept| kept == name) {
            clean.push(name.into());
        }
    }
    require(clean.len() <= 1000, &format!("models is a list of up to 1000 model IDs (got {}).", clean.len()))?;
    let size = dumps(&json!(clean)).len();
    require(size <= 100_000, &format!("models is a list whose JSON is up to 100000 characters (got {size})."))?;
    Ok(clean)
}

/// A connection as the person fills it in.
#[derive(Clone, Debug, Default)]
pub struct Save<'a> {
    /// The one to change; `None` adds one.
    pub id: Option<&'a str>,
    pub name: &'a str,
    pub config: Value,
    pub key: Option<&'a str>,
    pub remove_key: bool,
    /// Use it for new sessions.
    pub default: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub id: String,
    /// It is new, or reaches another service or with another key than before: worth trying.
    pub check_required: bool,
}

fn profile_of<'a>(data: &'a mut Config, id: &str) -> Result<&'a mut Value, Refusal> {
    let profiles = data.get_mut("connections").and_then(Value::as_object_mut);
    profiles.and_then(|all| all.get_mut(id)).ok_or_else(|| Refusal::new(404, "Connection not found."))
}

fn has_model(config: &Config) -> Result<(), Refusal> {
    require(
        text(config, "model").is_some() || default_model(provider_of(config)).is_some(),
        "Choose a default model before using this connection for new conversations.",
    )
}

impl Home {
    /// Change the saved connections. The change happens in memory first: a refusal leaves the file as it was.
    fn change_connections<T>(&self, change: impl FnOnce(&mut Config) -> Result<T, Refusal>) -> Result<T, Refusal> {
        let mut refused = None;
        let done = self.change_settings(|data| {
            materialize(data)?;
            change(data).map_err(|refusal| {
                let error = SettingsError(refusal.message.clone());
                refused = Some(refusal);
                error
            })
        });
        done.map_err(|e| refused.unwrap_or_else(|| e.into()))
    }

    /// Add a connection, or change one.
    pub fn save_connection(&self, save: &Save) -> Result<Saved, Refusal> {
        let config = validate(&save.config)?;
        let name = save.name.trim();
        require((1..=80).contains(&name.chars().count()), "Name the connection (1–80 characters).")?;
        let key = save.key.map(str::trim);
        require(key.is_none_or(|k| (1..=20_000).contains(&k.len())), "Invalid API key.")?;
        require(key.is_none() || !save.remove_key, "Choose either replacing or removing the key.")?;
        self.change_connections(|data| {
            let mut config = config;
            let previous = match save.id {
                Some(id) => Some(profile_of(data, id)?.clone()),
                None => None,
            };
            let active = save.id.is_some() && save.id == text(data, "active_connection");
            if active || save.default {
                has_model(&config)?;
            }
            let count = data["connections"].as_object().map_or(0, |all| all.len());
            require(previous.is_some() || count < MOST, "At most 100 connections may be saved.")?;
            let id = save.id.map_or_else(new_id, String::from);
            // A connection gets a key of its own unless the person names a variable to share (one signed by a sign-in
            // takes none).
            let gateway = config.get("gateway").is_some_and(truthy);
            if text(&config, "api_key_env").is_none()
                && !gateway
                && id != "current"
                && config.get("auth") != Some(&json!("google"))
            {
                let own = format!("RUSTHAND_CONNECTION_{}_API_KEY", id.to_uppercase().replace('-', "_"));
                config.insert("api_key_env".into(), own.into());
            }
            let before = previous.as_ref().and_then(|p| p["config"].as_object()).map(identity);
            let check_required = before != Some(identity(&config)) || key.is_some() || save.remove_key;
            if key.is_some() || save.remove_key {
                let through = config.get("gateway").and_then(|gw| gw["api_key_env"].as_str());
                let own = address(provider_of(&config)).unwrap_or_default().1;
                let env = through.or(text(&config, "api_key_env")).unwrap_or(own);
                let kept = self.store().set_api_key(env, key);
                kept.map_err(|e| Refusal::new(500, format!("The key could not be saved ({e}).")))?;
            }
            if active {
                for setting in connection_settings() {
                    data.shift_remove(setting);
                }
                data.extend(config.clone());
            }
            let mut profile = json!({"name": name, "config": config});
            // a rename keeps a saved model list
            if let Some(models) = previous.map(|p| p["models"].clone()).filter(|m| m.is_array() && truthy(m)) {
                profile["models"] = models;
            }
            data["connections"][&id] = profile;
            if save.default {
                activate(data, &id)?;
            }
            Ok(Saved { id, check_required })
        })
    }

    /// Use a connection for new sessions; `model` becomes its default model.
    pub fn activate_connection(&self, id: &str, model: Option<&str>) -> Result<(), Refusal> {
        self.change_connections(|data| {
            let profile = profile_of(data, id)?;
            if let Some(model) = model.map(str::trim) {
                require((1..=200).contains(&model.chars().count()), "Choose a model (1–200 characters).")?;
                profile["config"]["model"] = model.into();
            }
            has_model(profile["config"].as_object().unwrap_or(&Config::new()))?;
            Ok(activate(data, id)?)
        })
    }

    /// Save the models a connection offers; none lets its service say.
    pub fn save_connection_models(&self, id: &str, models: &[&str]) -> Result<(), Refusal> {
        let models = clean_models(models)?;
        self.change_connections(|data| {
            let profile = profile_of(data, id)?;
            match (models.is_empty(), profile.as_object_mut()) {
                (true, Some(profile)) => drop(profile.shift_remove("models")),
                _ => profile["models"] = json!(models),
            }
            Ok(())
        })
    }

    /// Remove a connection that is not the default. Its key, which another may share, and sessions that use it stay.
    pub fn delete_connection(&self, id: &str) -> Result<(), Refusal> {
        self.change_connections(|data| {
            if text(data, "active_connection") == Some(id) {
                return Err(Refusal::new(409, "Choose another default connection before deleting this one."));
            }
            profile_of(data, id)?;
            if let Some(profiles) = data.get_mut("connections").and_then(Value::as_object_mut) {
                profiles.shift_remove(id);
            }
            Ok(())
        })
    }

    /// The model list saved for the connection a session's configuration names, while the profile still describes the
    /// same service.
    pub fn saved_models(&self, config: &Config) -> Option<Vec<String>> {
        let settings = self.load_settings();
        let profile = &settings.get("connections")?[text(config, "connection_id")?];
        let models = profile["models"].as_array().filter(|models| !models.is_empty())?;
        let models: Option<Vec<String>> =
            models.iter().map(|m| m.as_str().filter(|m| !m.is_empty()).map(String::from)).collect();
        let saved = profile["config"].as_object()?;
        let null = &Value::Null;
        let same_gateway = config.get("gateway").unwrap_or(null) == saved.get("gateway").unwrap_or(null);
        let through = config.get("gateway").is_some_and(truthy);
        models.filter(|_| same_gateway && (through || identity(config) == identity(saved)))
    }

    /// What signs a connection's requests: where the key or sign-in comes from ("" when there is none), its variable,
    /// and whether a key is saved.
    pub fn credential(&self, config: &Config) -> Value {
        let mode = text(config, "auth").unwrap_or("auto");
        if mode == "google" {
            let ready = google::problem().is_none();
            return json!({"source": if ready { "sign-in" } else { "" }, "variable": "", "ready": ready, "saved": false});
        }
        let through = config.get("gateway").and_then(|gw| gw["api_key_env"].as_str()).filter(|v| !v.is_empty());
        let own = address(provider_of(config)).unwrap_or_default().1;
        let env = through.or(text(config, "api_key_env")).unwrap_or(own);
        let store = self.store();
        let saved = store.api_keys().contains_key(env);
        let source = if mode == "none" {
            "none"
        } else if self.uses_plan(config) {
            if store.has_login() {
                "sign-in"
            } else {
                ""
            }
        } else if std::env::var_os(env).is_some_and(|v| !v.is_empty()) {
            "environment"
        } else if saved {
            "saved"
        } else {
            ""
        };
        json!({"source": source, "variable": env, "ready": !source.is_empty(), "saved": saved})
    }

    /// Every connection, and the services one can be made for.
    pub fn connections(&self) -> Result<Value, SettingsError> {
        let mut data = self.read_settings()?;
        materialize(&mut data)?;
        let profiles = data["connections"].as_object().cloned().unwrap_or_default();
        let item = |(id, p): (&String, &Value)| {
            let config = p["config"].as_object().cloned().unwrap_or_default();
            json!({"id": id, "name": p["name"], "credential": self.credential(&config),
                "default_model": default_model(provider_of(&config)),
                "models": Some(&p["models"]).filter(|m| m.is_array()), "config": config})
        };
        let items: Vec<Value> = profiles.iter().map(item).collect();
        let mut presets = vec![
            json!({"id": "custom", "name": "Custom compatible service", "config": {"provider": CHAT, "auth": "api_key"}}),
            json!({"id": "chatgpt", "name": "ChatGPT sign-in", "config": {"provider": RESPONSES, "auth": "chatgpt"}}),
            json!({"id": "ollama", "name": "Ollama (local)", "config": {"provider": CHAT,
                "api_base": "http://localhost:11434/v1", "auth": "none"}}),
            json!({"id": "lmstudio", "name": "LM Studio (local)", "config": {"provider": CHAT,
                "api_base": "http://localhost:1234/v1", "auth": "none"}}),
        ];
        presets.extend(services::SERVICES.iter().map(preset));
        Ok(json!({"active": data["active_connection"], "items": items, "presets": presets}))
    }

    /// The configuration a new session would get were connection `id` the active one: what its picker shows without
    /// activating it. Nothing of the active connection may leak into it.
    pub fn picker_config(&self, id: &str, cwd: &Path) -> Result<Config, Refusal> {
        let mut data = self.read_settings()?;
        materialize(&mut data)?;
        let saved = profile_of(&mut data, id)?["config"].as_object().cloned().unwrap_or_default();
        let provider = provider_of(&saved).to_string();
        let mut overrides = Config::new();
        overrides.insert("provider".into(), provider.as_str().into());
        let mut config = self.new_config(cwd, true, &overrides).map_err(|why| Refusal::new(400, why))?;
        for key in connection_settings().chain(["accounts", "model_defaults", "connection_id"]) {
            config.shift_remove(key);
        }
        let (api_base, api_key_env) = address(&provider).map_err(|why| Refusal::new(400, why))?;
        let own = json!({"provider": provider, "api_base": api_base, "api_key_env": api_key_env, "auth": "auto",
            "gateway": null});
        config.extend(own.as_object().cloned().unwrap_or_default());
        config.extend(saved.clone());
        config.entry("model").or_insert_with(|| json!(default_model(&provider)));
        if let Some(gateway) = saved.get("gateway").filter(|gw| truthy(gw)) {
            config.extend(gateway_route(text(&saved, "model").unwrap_or(DEFAULT_MODEL), gateway));
        }
        config.insert("connection_id".into(), id.into());
        Ok(config)
    }
}

/// A built-in service as it is offered. An address that leaves places open comes with them, their patterns and the
/// template, filled in with what is known so far; [`validate`] refuses an address left open.
fn preset(service: &services::Service) -> Value {
    let mut config = json!({"provider": service.provider, "auth": if service.google() { "google" } else { "api_key" }});
    for (key, value) in [("api_key_env", service.api_key_env), ("api_base", service.api_base), ("model", service.model)]
    {
        if !value.is_empty() {
            config[key] = value.into();
        }
    }
    // an Azure resource: only the person knows its name
    for (key, value) in services::settings(service, &[], None).unwrap_or_default() {
        config[key] = value;
    }
    let mut out = json!({"id": service.id, "name": service.label, "config": config});
    let places = services::places(service);
    if !places.is_empty() {
        let of = |p: &&services::Place| {
            (p.name.to_string(), json!({"value": p.offered(), "pattern": p.pattern, "what": p.what}))
        };
        out["places"] = places.iter().map(of).collect::<Config>().into();
        out["address"] = service.api_base.into();
    }
    if service.deployment {
        out["deployment"] = true.into();
    }
    if service.google() {
        out["signin"] = google::problem().unwrap_or_default().into();
    }
    out
}
