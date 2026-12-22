//! Named model connections. The flat settings remain the active connection; the others are kept as profiles under
//! `connections`.

use crate::services;
use crate::settings::{address, connection_settings, provider_of, text, Config, SettingsError, PROVIDER_SETTINGS};
use rusthand_runtime::providers::{COPILOT, RESPONSES};
use rusthand_runtime::util::{truthy, uuid4_hex};
use serde_json::{json, Value};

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
