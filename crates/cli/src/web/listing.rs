//! What the page shows beside a conversation: projects with their sessions, the search, the files a message can name.

use super::hub::Hub;
use super::routes::Refused;
use crate::context::{git_root, project_key};
use crate::control::state::{models_scope, service_text};
use crate::export::timeline;
use crate::inputs::FileIndex;
use crate::modelmetadata::DEFAULT_EFFORTS;
use crate::session::{info, Info};
use crate::settings::{text, Config};
use crate::ui::actions::fetch_models;
use rusthand_runtime::util::truthy;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::Path;

/// Projects in the list, and sessions sent for each, at first.
const MOST_LISTED: usize = 60;
const MOST_HITS: usize = 40;
const NO_PROJECT: &str = "No project";

/// How much of the list the page wants.
pub struct Wanted {
    pub projects: usize,
    /// Folders all of whose sessions are wanted.
    pub every: Vec<String>,
    /// ... and all of those without a project.
    pub every_loose: bool,
}

impl Default for Wanted {
    fn default() -> Wanted {
        Wanted { projects: MOST_LISTED, every: Vec::new(), every_loose: false }
    }
}

/// A folder's sessions, as far as they are listed.
struct Project {
    path: String,
    name: String,
    rows: Vec<Value>,
    archived: usize,
}

fn flagged(session: &Info, flag: &str) -> bool {
    truthy(&session.data[flag])
}

fn folder_name(path: &str) -> String {
    Path::new(path).file_name().map_or(path.into(), |name| name.to_string_lossy().into_owned())
}

fn is_folder(path: &str) -> bool {
    Path::new(path).is_dir()
}

/// The pinned ones first; each part stays in its order.
fn pinned_first(rows: &mut [Value]) {
    rows.sort_by_key(|row| row["pinned"] != true);
}

impl Hub {
    /// The folders put on the list by hand ("added") and taken off it ("hidden").
    fn chosen(&self) -> [Vec<String>; 2] {
        let settings = self.home.load_settings();
        let saved = settings.get("web_projects").unwrap_or(&Value::Null);
        ["added", "hidden"].map(|key| {
            saved[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
        })
    }

    /// Put a folder on the list of projects, or take it off. Its sessions are not touched.
    pub fn list_project(&self, raw: &Value, listed: bool) -> Result<String, Refused> {
        let named = raw.as_str().filter(|path| !path.is_empty()).ok_or(Refused::new(400, "Which folder?"))?;
        let path = match listed {
            true => self.folder(raw)?.to_string_lossy().into_owned(),
            false => named.into(), // it may be gone
        };
        self.home.change_settings(|settings| {
            let saved = settings.get("web_projects").cloned().unwrap_or_default();
            let mut chosen = Map::new();
            for (key, here) in [("added", listed), ("hidden", !listed)] {
                let others = saved[key].as_array().into_iter().flatten().filter(|other| **other != path.as_str());
                let kept = others.cloned().chain(here.then(|| path.as_str().into()));
                chosen.insert(key.into(), kept.collect());
            }
            settings.insert("web_projects".into(), chosen.into());
            Ok(())
        })?;
        Ok(path)
    }

    /// Worked in again: a project of the list again.
    pub(super) fn show_project(&self, folder: &Path) -> Result<(), Refused> {
        let path = folder.to_string_lossy();
        if self.chosen()[1].contains(&path.clone().into_owned()) {
            self.list_project(&Value::from(path), true)?;
        }
        Ok(())
    }

    /// The person's sessions, the one they wrote to last first.
    fn listed_sessions(&self) -> Vec<Info> {
        let mut found = self.home.all_sessions();
        let known: HashSet<String> = found.iter().map(Info::id).collect();
        // one whose first message is being set up is not on disk yet
        for ctl in self.open().iter().filter(|ctl| ctl.busy() && !known.contains(&ctl.id())) {
            if let Some(mut session) = info(ctl.dir()) {
                session.asked = ctl.state()["since"].as_f64().unwrap_or(session.asked);
                found.push(session);
            }
        }
        found.retain(Info::interactive);
        found.sort_by(|a, b| b.asked.total_cmp(&a.asked));
        found
    }

    /// A session as lists show it.
    fn row(&self, session: &Info) -> Value {
        let id = session.id();
        let working = self.opened(&id).is_some_and(|ctl| ctl.working());
        json!({"id": id, "title": session.title, "updated": session.updated, "asked": session.asked,
            "project": session.project().map_or(NO_PROJECT.into(), folder_name),
            "branch": session.data["worktree"]["branch"].as_str().unwrap_or_default(),
            "calls": session.turns, "busy": working,
            "pinned": flagged(session, "pinned"), "archived": flagged(session, "archived")})
    }

    /// Every folder a session was started in and every one added by hand, less those taken off the list; `cwd`, which
    /// is being looked at, always. Those with sessions come first, the one written to last at the top; archived
    /// sessions are only counted.
    fn projects(&self, cwd: Option<&Path>, found: &[Info]) -> Vec<Project> {
        let [added, hidden] = self.chosen();
        let cwd = cwd.map(|cwd| cwd.to_string_lossy().into_owned());
        let mut projects: Vec<Project> = Vec::new();
        for session in found {
            let Some(path) = session.project().filter(|path| !path.is_empty()) else { continue };
            let at = projects.iter().position(|project| project.path == path).unwrap_or_else(|| {
                projects.push(Project { path: path.into(), name: String::new(), rows: Vec::new(), archived: 0 });
                projects.len() - 1
            });
            match flagged(session, "archived") {
                true => projects[at].archived += 1,
                false => projects[at].rows.push(self.row(session)),
            }
        }
        for path in cwd.iter().chain(added.iter().rev()) {
            if !projects.iter().any(|project| project.path == *path) && is_folder(path) {
                projects.push(Project { path: path.clone(), name: String::new(), rows: Vec::new(), archived: 0 });
            }
        }
        projects.retain(|project| cwd.as_ref() == Some(&project.path) || !hidden.contains(&project.path));
        // two folders of one name read as the same: the folder above tells them apart
        let names: Vec<String> = projects.iter().map(|project| folder_name(&project.path)).collect();
        for (project, name) in projects.iter_mut().zip(&names) {
            let above = Path::new(&project.path).parent().and_then(Path::file_name);
            project.name = match above.filter(|_| names.iter().filter(|other| *other == name).count() > 1) {
                Some(above) => format!("{}/{name}", above.to_string_lossy()),
                None => name.clone(),
            };
            pinned_first(&mut project.rows);
        }
        projects
    }

    /// Everything around the conversations, for the page's first view and whenever a list may have changed.
    pub fn overview(&self, cwd: Option<&Path>, wanted: &Wanted) -> Result<Value, Refused> {
        let found = self.listed_sessions();
        let projects = self.projects(cwd, &found);
        let some =
            |rows: &[Value], every: bool| rows[..if every { rows.len() } else { rows.len().min(MOST_LISTED) }].to_vec();
        let (archived, kept): (Vec<&Info>, Vec<&Info>) =
            found.iter().filter(|s| s.project().is_none()).partition(|s| flagged(s, "archived"));
        let mut loose: Vec<Value> = kept.into_iter().map(|session| self.row(session)).collect();
        pinned_first(&mut loose);
        // a project taken off the list takes its pins with it
        let shown = |s: &&Info| s.project().is_none_or(|path| projects.iter().any(|project| project.path == path));
        let pinned = found.iter().filter(|s| flagged(s, "pinned") && !flagged(s, "archived")).filter(shown);
        let pinned: Vec<Value> = pinned.map(|session| self.row(session)).collect();
        let settings = self.home.load_settings();
        let folder = cwd.unwrap_or(&self.cwd);
        let fresh = self.home.new_config(folder, true, &Config::new()).map_err(|why| Refused::new(409, why))?;
        let listed = projects.iter().take(wanted.projects.max(1)).map(|project| {
            json!({"path": project.path, "name": project.name, "missing": !is_folder(&project.path),
                "sessions": some(&project.rows, wanted.every.contains(&project.path)), "count": project.rows.len(),
                "archived": project.archived})
        });
        let model = text(&fresh, "model").unwrap_or_default();
        Ok(json!({"version": env!("CARGO_PKG_VERSION"), "message_modes": ["steer", "queue"],
            "cwd": cwd.map(Path::to_string_lossy), "home": std::env::home_dir().unwrap_or_default().to_string_lossy(),
            "projects": listed.collect::<Vec<_>>(), "projects_total": projects.len(), "pinned": pinned,
            "no_project": {"path": null, "name": NO_PROJECT, "missing": false, "count": loose.len(),
                "sessions": some(&loose, wanted.every_loose), "archived": archived.len()},
            // what a new session would use
            "model": model, "reasoning_effort": fresh.get("reasoning_effort"),
            "efforts": self.home.model_efforts(&fresh, model), "default_efforts": DEFAULT_EFFORTS,
            "models_scope": models_scope(&fresh), "service": service_text(&fresh, "", self.home.uses_plan(&fresh)),
            "connection": text(&fresh, "connection_id").filter(|id| !id.is_empty()).unwrap_or("current"),
            "ready": self.home.credentials_problem(&fresh).is_none(),
            "trust": cwd.and_then(|cwd| self.home.trust(cwd)), "project": cwd.map(project_key),
            "git": cwd.is_some_and(|cwd| git_root(cwd).is_some()),
            "theme": text(&settings, "web_theme").unwrap_or("dark"),
            "show_thinking": text(&settings, "show_thinking").unwrap_or("full")}))
    }

    /// The archived sessions of a project, or of none.
    pub fn archived(&self, project: Option<&str>) -> Vec<Value> {
        let found = self.listed_sessions();
        let there = found.iter().filter(|s| flagged(s, "archived") && s.project() == project);
        there.map(|session| self.row(session)).collect()
    }

    /// The sessions whose name, project or conversation has `words` in it, newest first, with the line it is in; the
    /// archived ones too.
    pub fn search(&self, words: &str) -> Vec<Value> {
        let needle = words.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut hits = Vec::new();
        for session in self.listed_sessions() {
            let mut row = self.row(&session);
            let named = [&row["title"], &row["project"]].iter().any(|name| {
                name.as_str().unwrap_or_default().to_lowercase().contains(&needle)
                //
            });
            let line = if named { Some(String::new()) } else { said_line(&session.path, &needle) };
            let Some(line) = line else { continue };
            row["line"] = line.into();
            hits.push(row);
            if hits.len() == MOST_HITS {
                break;
            }
        }
        hits
    }

    /// The projects of the list with `words` in their name.
    pub fn found_projects(&self, words: &str, cwd: Option<&Path>) -> Vec<Value> {
        let needle = words.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut projects = self.projects(cwd, &self.listed_sessions());
        projects.retain(|project| project.name.to_lowercase().contains(&needle) && is_folder(&project.path));
        let shown =
            |project: &Project| json!({"path": project.path, "name": project.name, "count": project.rows.len()});
        projects.iter().take(10).map(shown).collect()
    }

    /// The files and folders a message can name with an @, the best first.
    pub fn files(&self, folder: &Path, words: &str) -> Vec<String> {
        FileIndex::new(folder).matches(words, 30)
    }

    /// The models a session with `config` can use, with the efforts each takes: the list saved for its connection, else
    /// the service's.
    pub fn models(&self, config: &Config) -> Result<Value, Refused> {
        let saved = self.home.saved_models(config);
        let models =
            saved.map_or_else(|| fetch_models(&self.home, config), Ok).map_err(|why| Refused::new(502, why))?;
        let efforts: Map<String, Value> =
            models.iter().map(|model| (model.clone(), self.home.model_efforts(config, model).into())).collect();
        Ok(json!({"models": models, "current": config.get("model"), "models_scope": models_scope(config),
            "efforts": efforts}))
    }
}

/// The first line that the person or the model has said with `needle` in it, cut around it.
fn said_line(session: &Path, needle: &str) -> Option<String> {
    let raw = std::fs::read(session.join("log").join("journal.jsonl")).ok()?;
    // most sessions are passed over without reading them entry by entry; the journal writes other letters as \u....
    if needle.is_ascii() && !needle.contains(['"', '\\']) {
        let raw = String::from_utf8_lossy(&raw).to_lowercase();
        if !raw.contains(needle) {
            return None;
        }
    }
    let said = timeline(session).into_iter().filter(|entry| entry["kind"] == "user" || entry["kind"] == "assistant");
    said.filter_map(|entry| entry["text"].as_str().and_then(|text| line_with(text, needle))).next()
}

fn line_with(text: &str, needle: &str) -> Option<String> {
    let line = text.lines().find(|line| line.to_lowercase().contains(needle))?.trim();
    // counted in letters: lower case can be longer than the letter it is of
    let before = line.to_lowercase().find(needle).map_or(0, |at| line.to_lowercase()[..at].chars().count());
    let from = before.saturating_sub(40);
    let cut: String = line.chars().skip(from).take(before - from + 80).collect();
    Some(if from > 0 { format!("…{cut}") } else { cut })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_found_line_is_cut_around_the_words() {
        assert_eq!(line_with("one\n  the Zebra  \n", "zebra").as_deref(), Some("the Zebra"));
        assert_eq!(line_with("one", "zebra"), None);
        let long = format!("{} İzebra {}", "é".repeat(100), "x".repeat(100));
        let line = line_with(&long, "zebra").unwrap();
        assert!(line.starts_with('…') && line.contains("zebra") && line.chars().count() == 121, "{line}");
    }
}
