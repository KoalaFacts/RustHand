//! /login and /logout: signing in from inside a session, by picking from a list. A key goes from the hidden field to the
//! store; it is never printed, logged or put in the input's history.

use super::actions::in_environment;
use super::ask::{Pick, Picker};
use super::repl::Repl;
use super::rich::{rich, Ink};
use super::text::fit;
use crate::commands::remote_sign_in;
use crate::context::short_path;
use crate::services::{self, places, Service, SERVICES};
use crate::session::Result;
use crate::settings::{provider_of, Config};
use rusthand_runtime::auth::{self, api_key, LoginOptions, DEFAULT_PORT, USAGE_URL};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::calltrace::trace_dir;
use rusthand_runtime::google;
use rusthand_runtime::util::{py_str, truthy};
use serde_json::Value;
use std::sync::{Arc, Mutex};

const NOTHING_SAVED: &str = "Nothing was saved.";

impl Repl {
    /// The ways to give RustHand something to sign its requests with. Returns whether this session has it afterwards.
    pub(super) fn login(&mut self) -> Result<bool> {
        let missing = self.credentials_problem().is_some();
        let rows = [
            ("Continue with ChatGPT", "your Plus or Pro plan; opens the browser"),
            ("Paste an OpenAI API key", "kept in auth.json, never shown"),
            ("Paste an Anthropic API key", "for Claude models; kept the same way"),
            ("Another service: OpenRouter, DeepSeek, Gemini…", "paste its API key; or a gateway or local server"),
        ];
        let first = if missing { "Nothing to sign requests with yet. " } else { "" };
        let subtitle = format!("{first}Pick how the model is reached; /login brings this list back.");
        let title = if missing { "Set up RustHand" } else { "Sign in" };
        let picked = self.choose(title, &subtitle, &rows);
        match picked {
            None => {}
            Some(0) => self.login_chatgpt()?,
            Some(at @ (1 | 2)) => {
                let id = if at == 1 { "openai" } else { "anthropic" };
                if let Some(service) = services::service(id) {
                    self.login_key(service, false)?;
                }
            }
            Some(_) => match self.pick_service() {
                None => return Ok(!missing),
                Some(service) if service.google() => self.login_google(service)?,
                Some(service) => self.login_key(service, true)?,
            },
        }
        let ready = if picked.is_some() { self.adopt_credentials()? } else { !missing };
        if missing && !ready {
            self.say("Nothing to sign requests with yet: /login brings the choices back.", Ink::Warn);
        }
        Ok(ready)
    }

    fn pick_service(&mut self) -> Option<&'static Service> {
        let others: Vec<&'static Service> =
            SERVICES.iter().filter(|s| !["openai", "anthropic"].contains(&s.id)).collect();
        let mut rows: Vec<(String, String)> =
            others.iter().map(|s| (s.label.to_string(), s.model.to_string())).collect();
        rows.push(("A gateway or a local server".into(), "LiteLLM, Ollama, vLLM: how to set one up".into()));
        let subtitle = "Its API key (for Vertex AI, the project) is asked for next; a key is kept in auth.json.".into();
        let Some(Pick::Row(at)) = self.pick(Picker { subtitle, ..Picker::new("Which service?", rows) }) else {
            return None;
        };
        if at == others.len() {
            let said = format!(
                "A gateway (LiteLLM, OpenRouter) or a local server (Ollama, vLLM) is named in {}: \"api_base\" and \
                 \"provider\", or \"gateway\" for one that serves several model families. `{COMMAND} login --key-env \
                 NAME` saves its key.",
                short_path(&self.home.settings_path())
            );
            self.say(&said, Ink::Plain);
        }
        others.get(at).copied()
    }

    fn login_chatgpt(&mut self) -> Result<()> {
        let store = self.home.store();
        let hint = remote_sign_in(DEFAULT_PORT);
        // the link comes from the thread that waits for the browser
        let told: Arc<Mutex<Vec<u8>>> = Arc::default();
        let (said, far) = (told.clone(), hint.is_some());
        if let Some(hint) = &hint {
            self.say(hint, Ink::Warn);
        }
        let signed_in = self.wait("Waiting for the sign-in in your browser", Some(told), move || {
            let open = |url: &str| {
                if !far {
                    auth::open_browser(url)
                }
            };
            let notify = |text: &str| {
                let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
                said.extend_from_slice(text.as_bytes());
                said.push(b'\n');
            };
            auth::login(&store, &LoginOptions { open_browser: &open, notify: &notify, ..LoginOptions::default() })
        });
        let (account, first) = match signed_in {
            Some(Ok(signed_in)) => signed_in,
            Some(Err(e)) => {
                self.say(&format!("Sign-in failed: {e}"), Ink::Err);
                return Ok(());
            }
            None => {
                self.say("Stopped waiting for the browser; nothing was changed.", Ink::Dim);
                return Ok(());
            }
        };
        if !truthy(&account["plan_usage"]) {
            let said =
                "Plan usage was not granted, so RustHand cannot use your ChatGPT plan with this sign-in. /login \
                        again and allow it, or save an API key.";
            self.say(said, Ink::Warn);
            return Ok(());
        }
        let name = account["email"].as_str().filter(|e| !e.is_empty()).or(account["subject"].as_str());
        self.say(&format!("Signed in with ChatGPT as {}.", name.unwrap_or("unknown")), Ink::Ok);
        if first {
            let said = format!(
                "You're using your ChatGPT plan: RustHand's requests count toward your ChatGPT plan usage. Manage usage: \
                 {USAGE_URL}"
            );
            self.say(&said, Ink::Bold);
        }
        Ok(())
    }

    /// What a service's address leaves open (a region, a resource, a project). `None`: the person stopped, or gave one
    /// that cannot be, and nothing is saved.
    fn ask_places(&mut self, service: &Service) -> Option<Vec<(&'static str, String)>> {
        let mut out = Vec::new();
        for place in places(service) {
            let hint = match place.name {
                "region" => "Where its models are called, like us-east-1 or eu-west-1.",
                "resource" => "Your resource's name, as it appears in its endpoint address.",
                _ => "Your Google Cloud project's ID, as `gcloud config get project` shows it.",
            };
            let value = self.ask(&format!("{} {}", service.label, place.name), hint, &place.offered())?;
            if let Some(problem) = place.problem(&value) {
                self.say(&format!("{problem} {NOTHING_SAVED}"), Ink::Dim);
                return None;
            }
            out.push((place.name, value));
        }
        Some(out)
    }

    fn use_for_new_sessions(&mut self, service: &Service, extra: &Config) -> Result<String> {
        let dropped = self.home.set_default_provider(service.provider, extra)?;
        Ok(match dropped.is_empty() {
            true => String::new(),
            false => format!(" (removed the previous provider's {})", dropped.join(", ")),
        })
    }

    /// Only the project is asked for: requests are signed with the person's Google Cloud sign-in.
    fn login_google(&mut self, service: &Service) -> Result<()> {
        let Some(places) = self.ask_places(service) else { return Ok(()) };
        let gone = self.use_for_new_sessions(service, &services::settings(service, &places, None)?)?;
        let project = places.first().map_or("", |(_, project)| project);
        self.say(&format!("New sessions use {} in the project {project}{gone}.", service.label), Ink::Ok);
        if let Some(problem) = google::problem() {
            self.say(&problem, Ink::Dim);
        }
        Ok(())
    }

    /// `named`: the service was picked by name, so new sessions use it without a second question.
    fn login_key(&mut self, service: &Service, named: bool) -> Result<()> {
        let (label, name) = (service.label, service.api_key_env);
        let Some(places) = self.ask_places(service) else { return Ok(()) };
        let mut model = None;
        if service.deployment {
            let hint = "The name the model was given when it was deployed.";
            model = self.ask(&format!("{label} deployment name"), hint, service.model);
            if model.is_none() {
                return Ok(());
            }
        }
        let extra = services::settings(service, &places, model.as_deref())?;
        let store = self.home.store();
        let path = short_path(&store.path);
        let hint =
            format!("Paste or type it; it is not shown. It is saved in {path}, which only your account can read.");
        let Some(key) = self.secret(&format!("{label} API key"), &hint) else {
            self.say("No key given; nothing was saved.", Ink::Dim);
            return Ok(());
        };
        let others = store.has_login() || SERVICES.iter().any(|s| api_key(&store, Some(s.api_key_env)).is_some());
        store.set_api_key(name, Some(&key))?;
        drop(key);
        self.say(&format!("{label} API key saved in {path}."), Ink::Ok);
        if in_environment(name) {
            let said =
                format!("{name} is set in the environment and comes first; the saved key is used when it is not.");
            self.say(&said, Ink::Dim);
        }
        let settings = self.home.load_settings();
        let set = |(key, value): (&String, &Value)| key == "model" || settings.get(key) == Some(value);
        let current = provider_of(&settings) == service.provider && extra.iter().all(set);
        let mut used = named || !current && !others; // the only credential there is: it is used
        if !used && !current {
            let yes = format!("new sessions use {label} and its models");
            let no = format!("keep the provider you have; `{COMMAND} --provider {}` uses this key", service.provider);
            let rows = [("Yes", yes.as_str()), ("No", no.as_str())];
            used = self.choose(&format!("Use {label} for new sessions?"), "", &rows) == Some(0);
        }
        if used {
            let gone = self.use_for_new_sessions(service, &extra)?;
            self.say(&format!("New sessions use {label}{gone}."), Ink::Dim);
        }
        Ok(())
    }

    /// After a sign-in: can this session use it? One that has not said anything yet and was made for another provider
    /// gives way to a session for the provider new sessions now use.
    fn adopt_credentials(&mut self) -> Result<bool> {
        if self.credentials_problem().is_none() {
            return Ok(true);
        }
        if self.busy() || !self.agent()?.items.is_empty() {
            return Ok(false);
        }
        let old = self.dir.clone();
        // the provider given on the command line is the one that has no credentials
        for key in ["provider", "api_base", "api_key_env"] {
            self.overrides.shift_remove(key);
        }
        let new = self.new_session()?;
        let config = rusthand_runtime::util::read_json(&new.join("config.json"))?.unwrap_or_default();
        let usable = self.home.credentials_problem(&config.as_object().cloned().unwrap_or_default()).is_none();
        if usable {
            let attached = std::mem::take(&mut self.area.attached);
            self.open(&new)?;
            self.area.attached = attached;
        }
        let unused = if usable { old } else { new };
        let _ = std::fs::remove_dir_all(trace_dir(&unused));
        let _ = std::fs::remove_dir_all(&unused);
        if usable {
            let config = self.config();
            let said = format!("This session now uses {} ({}).", py_str(&self.cfg()["model"]), provider_of(&config));
            self.say(&said, Ink::Dim);
        }
        Ok(usable)
    }

    /// Remove a credential: the one there is, or the one picked when there are several.
    pub(super) fn logout(&mut self) -> Result<()> {
        let store = self.home.store();
        // the variable a key is saved under, or none for the ChatGPT sign-in; a label and a detail
        let mut found: Vec<(Option<String>, String, String)> = Vec::new();
        if let Some(account) = store.active()?.filter(|account| truthy(&account["refresh_token"])) {
            let email = account["email"].as_str().unwrap_or_default();
            found.push((None, "ChatGPT sign-in".into(), email.into()));
        }
        for name in store.api_keys().into_keys() {
            let service = SERVICES.iter().find(|s| s.api_key_env == name);
            let label = service.map_or(format!("API key {name}"), |s| format!("{} API key", s.label));
            let detail = format!("saved as {name}");
            found.push((Some(name), label, detail));
        }
        if found.is_empty() {
            let rest = match self.credentials()?.is_empty() {
                true => "",
                false => " A key in the environment is not RustHand's to remove.",
            };
            self.say(&format!("Nothing to remove: no ChatGPT sign-in and no saved API key.{rest}"), Ink::Dim);
            return Ok(());
        }
        if found.len() > 1 {
            let mut rows: Vec<(&str, &str)> =
                found.iter().map(|(_, label, detail)| (&label[..], &detail[..])).collect();
            rows.push(("All of them", "the sign-in and every saved key"));
            let subtitle = "It is removed from auth.json; a key in the environment is not touched.";
            match self.choose("Remove which credential?", subtitle, &rows) {
                None => return Ok(()),
                Some(at) if at < found.len() => found = vec![found.swap_remove(at)],
                Some(_) => {}
            }
        }
        for (name, label, _) in found {
            let said = match name {
                None => {
                    let store = store.clone();
                    match self.wait("Revoking the ChatGPT sign-in", None, move || auth::logout(&store)) {
                        Some(Ok(true)) => "Signed out of ChatGPT.".into(),
                        Some(Ok(false)) => "Signed out of ChatGPT here; revocation was not confirmed.".into(),
                        Some(Err(e)) => format!("Not signed out: {e}"),
                        None => "Still revoking the ChatGPT sign-in in the background.".into(),
                    }
                }
                Some(name) => {
                    store.set_api_key(&name, None)?;
                    let still = match in_environment(&name) {
                        true => format!(" {name} is still set in the environment and stays in use."),
                        false => String::new(),
                    };
                    format!("Removed the saved {label}.{still}")
                }
            };
            self.renderer.info(rich(Ink::Plain, fit(&said, 400)));
        }
        if self.credentials_problem().is_some() {
            self.say("This session has nothing to sign requests with now: /login.", Ink::Warn);
        }
        Ok(())
    }
}
