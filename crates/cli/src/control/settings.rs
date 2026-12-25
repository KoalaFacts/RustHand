//! The session's settings: the model, its effort, and a few more.

use super::{locked, refused, ControlError, Controller, State};
use crate::settings::{fit_effort, gateway_route, provider_of, text, Config};
use crate::ui::actions::efforts_text;
use rusthand_runtime::compaction;
use rusthand_runtime::util::{read_json, truthy, write_json};
use serde_json::Value;

impl Controller {
    /// Change a setting of this session (and, as in the terminal, of new ones). What is chosen while the model works is
    /// set when the turn is over: a turn does not change its model halfway.
    pub fn configure(&self, key: &str, value: Value) -> Result<(), ControlError> {
        let mut state = locked(&self.state);
        match key {
            "reasoning_effort" => {
                let chosen = state.pending.get("model").and_then(Value::as_str);
                let model = chosen.or(text(&state.cfg, "model")).unwrap_or_default();
                let offered = self.home.model_efforts(&state.cfg, model);
                if offered.is_empty() {
                    return refused(&format!("The reasoning effort of {model} cannot be set."));
                }
                if !offered.iter().any(|effort| value == effort.as_str()) {
                    return refused(&format!("{model} takes the effort {}.", efforts_text(&offered)));
                }
            }
            "model" if value.as_str().is_some_and(|model| !model.is_empty()) => {}
            "progress_updates" | "next_question" if !value.is_boolean() => {
                return refused(&format!("{key} must be true or false."));
            }
            "progress_updates" | "next_question" => {}
            "compaction" => compaction::validate(&value).map_err(ControlError)?,
            _ => return refused(&format!("{key} cannot be set here.")),
        }
        if state.agent.is_none() {
            state.pending.insert(key.into(), value);
            return Ok(());
        }
        self.set(&mut state, key, value)
    }

    /// What was chosen while the turn ran.
    pub(super) fn apply_pending(&self, state: &mut State) -> Result<(), ControlError> {
        let mut pending: Vec<(String, Value)> = std::mem::take(&mut state.pending).into_iter().collect();
        pending.sort_by_key(|(key, _)| key != "model"); // the effort is the model's
        for (key, mut value) in pending {
            if key == "reasoning_effort" {
                let model = text(&state.cfg, "model").unwrap_or_default();
                value = fit_effort(&value, &self.home.model_efforts(&state.cfg, model));
            }
            self.set(state, &key, value)?;
        }
        Ok(())
    }

    fn set(&self, state: &mut State, key: &str, value: Value) -> Result<(), ControlError> {
        let wrong = |e: &dyn std::fmt::Display| ControlError(e.to_string());
        let State { agent: Some(agent), cfg, .. } = state else { return refused(super::WAITS) };
        self.suggestions.cancel(None);
        let mut changes = Config::from_iter([(key.to_string(), value.clone())]);
        if let ("model", Some(model)) = (key, value.as_str()) {
            let gateway = cfg.get("gateway").filter(|gateway| truthy(gateway));
            // another API may serve the model, e.g. Claude after GPT: the transcript changes its format
            if let Some(route) = gateway.map(|gateway| gateway_route(model, gateway)) {
                let provider = provider_of(&route).to_string();
                if provider != agent.provider.name() {
                    agent.switch_api(model, &provider, &route.clone().into()).map_err(ControlError)?;
                    changes.extend(route);
                }
            }
            changes.extend(self.home.model_changes(cfg, model));
        }
        let path = self.dir.join("config.json");
        let mut kept = match read_json(&path).map_err(|e| wrong(&e))? {
            Some(Value::Object(kept)) => kept,
            _ => cfg.clone(),
        };
        kept.extend(changes.clone());
        write_json(&path, &kept.into()).map_err(|e| wrong(&e))?;
        cfg.extend(changes.clone());
        if let Some(own) = agent.cfg.as_object_mut() {
            own.extend(changes);
        }
        if key == "progress_updates" {
            agent.load_prompt().map_err(|e| wrong(&e))?;
        }
        state.journal_size = super::watch::journal_size(&self.dir); // a switch of API is journaled
        let cfg = &state.cfg;
        match key {
            "model" | "reasoning_effort" => self.home.save_session_setting(cfg, key, value),
            _ => self.home.save_setting(key, value),
        }
        .map_err(|e| wrong(&e))
    }

    /// The session's configuration as it now is.
    pub fn config(&self) -> Config {
        locked(&self.state).cfg.clone()
    }
}
