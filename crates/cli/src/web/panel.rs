//! What the settings panel shows and changes: credentials, the defaults of new sessions, MCP servers, skills.

use super::hub::Hub;
use super::routes::Refused;
use crate::mcp;
use crate::services::{self, service, SERVICES};
use crate::settings::{address, provider_of, text, Config};
use regex::Regex;
use rusthand_runtime::auth::{self, api_key, LoginOptions};
use rusthand_runtime::google;
use rusthand_runtime::providers::RESPONSES;
use rusthand_runtime::util::{clip, py_str, truthy};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::mpsc::channel;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

const CHATGPT: &str = "chatgpt";
/// The services shown before the others.
const PRIMARY: [&str; 2] = ["openai", "anthropic"];

/// The ChatGPT sign-in that is under way, or how the last one ended.
#[derive(Clone, Debug, Default)]
pub struct SignIn {
    url: Option<String>,
    error: Option<String>,
    done: bool,
}

impl SignIn {
    fn shown(&self) -> Value {
        json!({"url": self.url, "error": self.error, "done": self.done})
    }
}

fn locked(sign_in: &Mutex<SignIn>) -> MutexGuard<'_, SignIn> {
    sign_in.lock().unwrap_or_else(|e| e.into_inner())
}

/// The values the page may set for `key` in config.json; `null` goes back to the default. Nothing that says where
/// requests go or what they are signed with is among them.
fn may_be(key: &str, value: &Value) -> bool {
    let named: &[&str] = match key {
        "show_thinking" => &["titles", "full", "off"],
        "web_theme" => &["system", "light", "dark"],
        "notify" => &["bell", "system", "off"],
        "progress_updates" | "next_question" => return value.is_null() || value.is_boolean(),
        _ => return false,
    };
    value.is_null() || value.as_str().is_some_and(|value| named.contains(&value))
}

const SETTINGS: [&str; 5] = ["show_thinking", "web_theme", "notify", "progress_updates", "next_question"];

/// The settings that choose a service among those of its provider. The sign-in and an OpenAI key share one, and "auth"
/// says which of the two signs: without it the sign-in always would.
fn preset(id: &str) -> Result<(&'static str, Config), Refused> {
    let auth = |mode: &str| Config::from_iter([("auth".to_string(), mode.into())]);
    if id == CHATGPT {
        return Ok((RESPONSES, auth("auto")));
    }
    let known = service(id).ok_or(Refused::new(400, format!("Unknown service '{id}'.")))?;
    if id == "openai" {
        return Ok((RESPONSES, auth("api_key")));
    }
    // a place left open (an Azure resource's name) is asked for where a connection is added
    let extra = services::settings(known, &[], None)
        .map_err(|why| Refused::new(400, format!("{why} Add it in Settings → Models.")))?;
    Ok((known.provider, extra))
}

/// Which credential new sessions use; `None` for a gateway or an address of the person's own.
fn current(hub: &Hub, settings: &Config) -> Option<&'static str> {
    if settings.get("gateway").is_some_and(truthy) {
        return None;
    }
    let provider = provider_of(settings);
    let own = address(provider).ok()?.0.trim_end_matches('/');
    let base = text(settings, "api_base").filter(|base| !base.is_empty()).unwrap_or(own).trim_end_matches('/');
    if provider == RESPONSES && base == own {
        return Some(if hub.home.uses_plan(settings) { CHATGPT } else { "openai" });
    }
    services::of_address(provider, base).map(|service| service.id)
}

impl Hub {
    /// Every credential RustHand could use; never the credentials themselves.
    fn credentials(&self) -> Vec<Value> {
        let store = self.home.store();
        let account = store.active().ok().flatten().filter(|account| truthy(&account["refresh_token"]));
        let detail = account.as_ref().and_then(|account| account["email"].as_str());
        let mut rows = vec![json!({"id": CHATGPT, "label": "ChatGPT", "name": "ChatGPT", "present": account.is_some(),
            "source": if account.is_some() { "sign-in" } else { "" }, "detail": detail.unwrap_or_default(),
            "primary": true})];
        let saved = store.api_keys();
        rows.extend(SERVICES.iter().map(|service| {
            let env = service.api_key_env;
            let (source, detail) = match service.google() {
                true => (if google::problem().is_none() { "sign-in" } else { "" }, "Google Cloud sign-in"),
                false if std::env::var_os(env).is_some_and(|key| !key.is_empty()) => ("environment", env),
                false => (if saved.contains_key(env) { "saved" } else { "" }, env),
            };
            let label = if service.google() { service.label.into() } else { format!("{} API key", service.label) };
            json!({"id": service.id, "label": label, "name": service.label, "present": !source.is_empty(),
                "source": source, "detail": detail, "provider": service.provider,
                "primary": PRIMARY.contains(&service.id)})
        }));
        rows
    }

    pub fn panel(&self, cwd: Option<&Path>) -> Result<Value, Refused> {
        let settings = self.home.read_settings()?;
        let fresh = self.home.new_config(cwd.unwrap_or(&self.cwd), true, &Config::new());
        let values: Map<String, Value> =
            SETTINGS.iter().map(|key| (key.to_string(), settings.get(*key).cloned().unwrap_or_default())).collect();
        let servers = mcp::servers(&settings);
        let servers = servers.iter().map(|(name, spec)| {
            let kind = if truthy(&spec["url"]) { "url" } else { "command" };
            json!({"name": name, "target": mcp::describe(spec), "kind": kind})
        });
        let trusted = cwd.is_some_and(|cwd| self.home.trust(cwd) == Some(true));
        let skills = self.home.skills(cwd.unwrap_or(&self.home.0), trusted);
        let skills = skills.iter().map(
            |skill| json!({"name": skill.name, "description": skill.description, "path": skill.path.to_string_lossy()}),
        );
        let active = text(&settings, "active_connection").unwrap_or_default();
        Ok(json!({"credentials": self.credentials(), "signin": locked(&self.sign_in).shown(),
            "provider": provider_of(&settings), "current": current(self, &settings),
            "model": fresh.ok().and_then(|config| config.get("model").cloned()),
            "gateway": settings.get("gateway").is_some_and(truthy), "api_base": settings.get("api_base"),
            "connection_name": settings.get("connections").map(|all| all[active]["name"].clone()),
            "connection_credential": self.home.credential(&settings), "values": values,
            "mcp": servers.collect::<Vec<_>>(), "skills": skills.collect::<Vec<_>>(),
            "instructions": self.home.user_file(), "home": self.home.0, "version": env!("CARGO_PKG_VERSION"),
            "paths": {"config": self.home.settings_path(), "sessions": self.home.sessions_dir()}}))
    }

    /// Set what the page may set ([`may_be`]).
    pub fn set(&self, key: &str, value: &Value) -> Result<(), Refused> {
        if !may_be(key, value) {
            return Err(Refused::new(400, format!("{key} cannot be set to that here.")));
        }
        match value.is_null() {
            false => self.home.save_setting(key, value.clone())?,
            true => self.home.change_settings(|settings| {
                settings.shift_remove(key);
                Ok(())
            })?,
        }
        Ok(())
    }

    /// Keep an API key typed into the page, as `rusthand login` keeps it. The only credential there is becomes what new
    /// sessions use, as one does that is made the default.
    pub fn save_key(&self, id: &str, key: &str, default: bool) -> Result<(), Refused> {
        let known = service(id).filter(|service| !service.google());
        let (Some(known), false) = (known, key.trim().is_empty()) else {
            return Err(Refused::new(400, "No key was given."));
        };
        let store = self.home.store();
        let others = store.has_login() || SERVICES.iter().any(|s| api_key(&store, Some(s.api_key_env)).is_some());
        let chosen = if default || !others { Some(preset(id)?) } else { None };
        store.set_api_key(known.api_key_env, Some(key.trim())).map_err(unsaid)?;
        if let Some((provider, extra)) = chosen {
            self.home.set_default_provider(provider, &extra)?;
        }
        Ok(())
    }

    /// Make a service whose credential is there the one of new sessions.
    pub fn use_service(&self, id: &str) -> Result<(), Refused> {
        let (provider, extra) = preset(id)?;
        self.home.set_default_provider(provider, &extra)?;
        Ok(())
    }

    pub fn sign_out(&self, id: &str) -> Result<(), Refused> {
        let store = self.home.store();
        match service(id).filter(|service| !service.google()) {
            Some(service) => drop(store.set_api_key(service.api_key_env, None).map_err(unsaid)?),
            None if id == CHATGPT => drop(auth::logout(&store).map_err(unsaid)?),
            None => return Err(Refused::new(400, "There is no such credential.")),
        }
        Ok(())
    }

    /// Start the ChatGPT sign-in. The browser's part of it happens at the address returned; [`Hub::panel`] tells when it
    /// is done.
    pub fn sign_in(&self) -> Value {
        let (store, state) = (self.home.store(), self.sign_in.clone());
        *locked(&state) = SignIn::default();
        let (told, begun) = channel();
        std::thread::spawn(move || {
            let open = |url: &str| {
                locked(&state).url = Some(url.into());
                let _ = told.send(());
            };
            let done =
                auth::login(&store, &LoginOptions { open_browser: &open, notify: &|_| {}, ..Default::default() });
            let mut state = locked(&state);
            match done {
                Ok(_) => state.done = true,
                Err(why) => state.error = Some(why.to_string()),
            }
        });
        let _ = begun.recv_timeout(Duration::from_secs(20)); // the address, or the end of the thread
        locked(&self.sign_in).shown()
    }

    /// Add an MCP server, or take one away.
    pub fn change_mcp(&self, data: &Value) -> Result<(), Refused> {
        static NAME: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("^[A-Za-z0-9][A-Za-z0-9_.-]*$").expect("a valid pattern"));
        let name = data["name"].as_str().unwrap_or_default().to_string();
        let mut spec = None;
        if !truthy(&data["remove"]) {
            if !NAME.is_match(&name) {
                return Err(Refused::new(400, "A server's name is letters, digits, `_`, `.` and `-`."));
            }
            spec = Some(server_spec(data)?);
        }
        self.home.change_settings(|settings| {
            let mut servers = settings.get("mcp_servers").and_then(Value::as_object).cloned().unwrap_or_default();
            match spec {
                Some(spec) => drop(servers.insert(name, spec)),
                None => drop(servers.shift_remove(&name)),
            }
            settings.insert("mcp_servers".into(), servers.into());
            Ok(())
        })?;
        Ok(())
    }

    /// The tools of an MCP server that is set up, asked now.
    pub fn mcp_tools(&self, name: &str) -> Result<Value, Refused> {
        let servers = mcp::servers(&self.home.load_settings());
        let spec = servers.get(name).ok_or(Refused::new(404, "No such MCP server."))?;
        let tools = mcp::open(&self.home, name, spec, Duration::from_secs(30)).and_then(|mut client| client.tools());
        let tools = tools.map_err(|why| Refused::new(502, format!("{name}: {why}")))?;
        let shown = tools.iter().map(|tool| {
            let about = tool["description"].as_str().unwrap_or_default().trim();
            json!({"name": py_str(&tool["name"]), "description": clip(about, 400)})
        });
        Ok(json!({"tools": shown.collect::<Vec<_>>()}))
    }
}

fn unsaid(why: auth::AuthError) -> Refused {
    Refused::new(400, why.to_string())
}

/// A server as config.json has it: an address, or a command with its arguments.
fn server_spec(data: &Value) -> Result<Value, Refused> {
    let pairs = data["pairs"].as_object().into_iter().flatten().filter(|(_, value)| value.is_string());
    let pairs: Map<String, Value> = pairs.map(|(name, value)| (name.clone(), value.clone())).collect();
    let with = |mut spec: Value, key: &str| {
        if !pairs.is_empty() {
            spec[key] = pairs.clone().into();
        }
        spec
    };
    let url = data["url"].as_str().filter(|url| url.starts_with("http://") || url.starts_with("https://"));
    if let Some(url) = url {
        return Ok(with(json!({ "url": url }), "headers"));
    }
    let words = data["argv"].as_array().map(Vec::as_slice).unwrap_or_default();
    match words {
        [Value::String(command), args @ ..] if !command.is_empty() && args.iter().all(Value::is_string) => {
            Ok(with(json!({"command": command, "args": args}), "env"))
        }
        _ => Err(Refused::new(400, "Give the command that starts the server, or its http(s) address.")),
    }
}

/// What the hub keeps of a sign-in.
pub type SharedSignIn = Arc<Mutex<SignIn>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_sets_only_what_is_the_pages() {
        for (key, value, good) in [
            ("web_theme", json!("light"), true),
            ("web_theme", json!(null), true),
            ("web_theme", json!("pink"), false),
            ("next_question", json!(false), true),
            ("next_question", json!(0), false),
            ("api_base", json!("http://elsewhere.example"), false),
            ("model", json!(null), false),
        ] {
            assert_eq!(may_be(key, &value), good, "{key} {value}");
        }
        assert!(SETTINGS.iter().all(|key| may_be(key, &Value::Null)));
    }
}
