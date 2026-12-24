//! What one server holds: its token, the folder it was started in, and the sessions it has open.

use super::http::{same_secret, secret};
use super::panel::SharedSignIn;
use super::routes::Refused;
use crate::context::{project_key, resolve};
use crate::control::watch::is_locked;
use crate::control::Controller;
use crate::gitflow;
use crate::session::{info, New, Worktree};
use crate::settings::{Config, Home};
use crate::usercommands::{self, UserCommand};
use rusthand_runtime::util::{read_json, truthy, write_json};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a ticket is good for.
pub const TICKET_LIFE: Duration = Duration::from_secs(1800);
/// What a ticket for a session opens: what a browser loads by itself.
const TICKET_ROUTES: [&str; 5] = ["images", "file", "pdf", "events", "queued-images"];
/// The page's own slash commands: a command file or skill of the same name does not take their place.
const PAGE_COMMANDS: &[&str] = &[
    "new", "model", "effort", "diff", "undo", "rewind", "context", "rename", "export", "copy", "mcp", "skills",
    "login", "settings", "help", "pin", "archive",
];

struct Ticket {
    scope: String,
    ends: Instant,
}

pub struct Hub {
    pub home: Home,
    pub cwd: PathBuf,
    pub token: String,
    pub ticket_life: Duration,
    tickets: Mutex<HashMap<String, Ticket>>,
    controllers: Mutex<HashMap<String, Arc<Controller>>>,
    /// The last request: a server in the background ends once it is idle.
    active: Mutex<Instant>,
    pub(super) sign_in: SharedSignIn,
}

fn locked<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `id` can be a session's: a name in the sessions folder and nothing else.
fn is_id(id: &str) -> bool {
    !id.starts_with('.') && !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// The session a ticket's scope (`/api/sessions/ID/`) is for.
pub fn scope_session(scope: &str) -> Option<&str> {
    scope.strip_prefix("/api/sessions/")?.strip_suffix('/').filter(|id| is_id(id))
}

impl Hub {
    pub fn new(home: Home, cwd: &Path) -> Hub {
        Hub {
            home,
            cwd: resolve(cwd),
            token: secret(),
            ticket_life: TICKET_LIFE,
            tickets: Mutex::default(),
            controllers: Mutex::default(),
            active: Mutex::new(Instant::now()),
            sign_in: SharedSignIn::default(),
        }
    }

    /// A value for the addresses under `scope`, so that an image or the event stream need not carry the token.
    ///
    /// `held` is the ticket the page has for it already. While that is good it is given more time rather than
    /// replaced: the addresses the page made with it (an image not loaded yet, the event stream when it connects
    /// again) stay good for as long as the page is open, and end once it stops asking.
    pub fn issue_ticket(&self, scope: &str, held: &str) -> String {
        let (mut tickets, now) = (locked(&self.tickets), Instant::now());
        tickets.retain(|_, ticket| ticket.ends > now);
        let kept = tickets.get(held).is_some_and(|ticket| ticket.scope == scope);
        let value = if kept { held.to_string() } else { secret() };
        tickets.insert(value.clone(), Ticket { scope: scope.into(), ends: now + self.ticket_life });
        value
    }

    /// Whether `ticket` opens `path`. One that ends up in a copied image's address must not open the whole session.
    pub fn ticket_allows(&self, ticket: &str, path: &str) -> bool {
        let tickets = locked(&self.tickets);
        let good = tickets.iter().find(|(value, _)| same_secret(value, ticket)).map(|(_, about)| about);
        let rest = good.filter(|t| t.ends > Instant::now()).and_then(|t| path.strip_prefix(t.scope.as_str()));
        rest.is_some_and(|rest| TICKET_ROUTES.contains(&rest.split('/').next().unwrap_or_default()))
    }

    pub fn touch(&self) {
        *locked(&self.active) = Instant::now();
    }

    pub(super) fn open(&self) -> Vec<Arc<Controller>> {
        locked(&self.controllers).values().cloned().collect()
    }

    /// A session that is open already.
    pub(super) fn opened(&self, id: &str) -> Option<Arc<Controller>> {
        locked(&self.controllers).get(id).cloned()
    }

    pub fn busy(&self) -> bool {
        self.open().iter().any(|ctl| ctl.busy())
    }

    /// How long nothing has run and no page has been open.
    pub fn idle_for(&self) -> Duration {
        if self.open().iter().any(|ctl| ctl.busy() || ctl.watched()) {
            self.touch();
        }
        locked(&self.active).elapsed()
    }

    pub fn close(&self) {
        locked(&self.controllers).drain().for_each(|(_, ctl)| ctl.close());
    }

    /// The folder a request names; the one the server was started in when it names none.
    pub fn folder(&self, raw: &Value) -> Result<PathBuf, Refused> {
        let raw = raw.as_str().filter(|raw| !raw.is_empty());
        let path = match raw.map(|raw| (raw, raw.strip_prefix('~'))) {
            None => self.cwd.clone(),
            Some((_, Some(rest))) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
                let own = std::env::home_dir().unwrap_or_default();
                own.join(rest.trim_start_matches(['/', '\\']))
            }
            Some((raw, _)) => self.cwd.join(raw),
        };
        match std::fs::metadata(&path) {
            Err(_) => Err(Refused::new(400, format!("{} does not exist.", path.display()))),
            Ok(about) if !about.is_dir() => Err(Refused::new(400, format!("{} is not a folder.", path.display()))),
            Ok(_) => Ok(resolve(&path)),
        }
    }

    /// [`Hub::folder`], or `None` where no project was chosen: something else than leaving the folder out.
    pub fn location(&self, data: &Value) -> Result<Option<PathBuf>, Refused> {
        let without = data["no_project"] == true || data["no_project"] == "1";
        if without || data.get("project").is_some_and(Value::is_null) {
            return Ok(None);
        }
        self.folder(&data["cwd"]).map(Some)
    }

    pub fn controller(&self, id: &str) -> Result<Arc<Controller>, Refused> {
        let mut open = locked(&self.controllers);
        if let Some(ctl) = open.get(id) {
            return Ok(ctl.clone());
        }
        let dir = self.home.sessions_dir().join(id);
        let about = is_id(id).then(|| info(&dir)).flatten().ok_or(Refused::new(404, "No such session."))?;
        let cwd = Some(about.cwd()).filter(|cwd| !cwd.is_empty()).map_or(self.cwd.clone(), PathBuf::from);
        let ctl = Controller::open(&self.home, &dir, &cwd, None)?;
        open.insert(id.into(), ctl.clone());
        Ok(ctl)
    }

    /// A new session, started as the terminal starts one. Whether the folder's AGENTS.md and skills are loaded follows
    /// from whether it is trusted; about a folder nobody has decided on, the page is told to ask first ("needs_trust").
    pub fn create(&self, data: &Value) -> Result<Arc<Controller>, Refused> {
        let cwd = self.location(data)?;
        self.home.read_settings()?; // a broken config.json would be passed over in silence
        if let Some(cwd) = cwd.as_ref().filter(|cwd| self.home.trust(cwd).is_none()) {
            let mut refused = Refused::new(409, "Do you trust the files in this folder?");
            refused.body["code"] = "needs_trust".into();
            refused.body["project"] = project_key(cwd).into();
            return Err(refused);
        }
        let mut folder = cwd.clone();
        let mut worktree = None;
        if let (Some(project), true) = (&cwd, truthy(&data["worktree"])) {
            // a branch and a folder of its own, then the session in it
            let Some(branch) = data["worktree"]["branch"].as_str() else {
                return Err(Refused::new(400, "Invalid worktree."));
            };
            let base = data["worktree"]["base"].as_str().unwrap_or_default();
            let made = gitflow::new_worktree(&self.home, project, branch, base);
            folder = Some(made.map_err(|e| Refused::new(400, e.to_string()))?);
            worktree = Some(Worktree { project: project.clone(), branch: branch.into(), base: base.into() });
        }
        let new = New {
            cwd: folder.as_deref(),
            interactive: true,
            web: true,
            overrides: Config::new(),
            no_project: false,
            worktree,
        };
        let dir = self.home.create(new)?;
        if let Some(project) = &cwd {
            self.show_project(project)?;
        }
        self.controller(&dir.file_name().unwrap_or_default().to_string_lossy())
    }

    /// Refused while a session works in `folder`: its files must not change under it.
    pub fn idle_folder(&self, folder: &Path) -> Result<(), Refused> {
        let folder = resolve(folder);
        let here = |path: &Path| resolve(path) == folder;
        let own = self.open().iter().any(|ctl| ctl.busy() && here(&ctl.workdir()));
        let elsewhere = || {
            let all = self.home.all_sessions();
            all.iter().any(|s| !s.cwd().is_empty() && here(Path::new(s.cwd())) && is_locked(&s.path))
        };
        match own || elsewhere() {
            true => Err(Refused::new(409, "A session is working in this folder.")),
            false => Ok(()),
        }
    }

    /// Pin a session to the top of its project, or archive it out of the list. Kept in its session.json, as its title is.
    pub fn flag(&self, ctl: &Controller, name: &str, on: bool) -> Result<(), Refused> {
        let path = ctl.dir().join("session.json");
        let Some(Value::Object(mut data)) = read_json(&path)? else {
            return Err(Refused::new(404, "No such session."));
        };
        data.shift_remove(name);
        if on {
            data.insert(name.into(), true.into());
        }
        if name == "archived" && on {
            data.shift_remove("pinned"); // out of the list, and out of the pinned ones too
        }
        write_json(&path, &data.into())?;
        ctl.tell(&json!({"type": "flags", "state": ctl.state()})); // the other tabs
        Ok(())
    }

    /// Take a session out of every list: its folder is moved to trash/, not deleted.
    pub fn remove(&self, id: &str) -> Result<(), Refused> {
        let ctl = self.controller(id)?;
        if ctl.busy() {
            return Err(Refused::new(409, "This waits until the model is done."));
        }
        if ctl.locked_elsewhere() {
            let why = "This session is working in another process. Stop it before deleting it.";
            return Err(Refused::new(409, why));
        }
        self.home.trash(ctl.dir())?;
        locked(&self.controllers).remove(id);
        ctl.tell(&json!({"type": "deleted"})); // a page open on it elsewhere moves on, and says why
        ctl.close();
        Ok(())
    }

    /// The slash commands that are messages: a project's own only where it is trusted.
    pub fn commands(&self, cwd: Option<&Path>, ctl: Option<&Controller>) -> Vec<UserCommand> {
        let (folder, project) = match (ctl, cwd) {
            (Some(ctl), _) => (ctl.cwd(), trusted(ctl)),
            (None, Some(cwd)) => (cwd, self.home.trust(cwd) == Some(true)),
            (None, None) => (self.home.0.as_path(), false),
        };
        usercommands::available(&self.home, folder, project, PAGE_COMMANDS)
    }

    /// The text a message like `/review this` stands for; any other as it was written.
    pub fn expand(&self, ctl: &Controller, text: &str) -> String {
        let meant = || usercommands::expand(&self.home, ctl.cwd(), text, trusted(ctl), PAGE_COMMANDS);
        text.trim_start().starts_with('/').then(meant).flatten().unwrap_or_else(|| text.into())
    }
}

fn trusted(ctl: &Controller) -> bool {
    ctl.config().get("project_instructions") != Some(&Value::Bool(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_opens_what_a_browser_loads_by_itself_and_ends() {
        let mut hub = Hub::new(Home("nowhere".into()), Path::new("."));
        let ticket = hub.issue_ticket("/api/sessions/s1/", "");
        for (path, opens) in [
            ("/api/sessions/s1/events", true),
            ("/api/sessions/s1/images/0001.png", true),
            ("/api/sessions/s1", false),
            ("/api/sessions/s1/context", false),
            ("/api/sessions/s1/eventsx", false),
            ("/api/sessions/s2/events", false),
            ("/api/state", false),
        ] {
            assert_eq!(hub.ticket_allows(&ticket, path), opens, "{path}");
        }
        assert!(!hub.ticket_allows("", "/api/sessions/s1/events"));
        // more time while it is good, for the same session only
        assert_eq!(hub.issue_ticket("/api/sessions/s1/", &ticket), ticket);
        assert_ne!(hub.issue_ticket("/api/sessions/s2/", &ticket), ticket);
        hub.ticket_life = Duration::ZERO;
        assert_eq!(hub.issue_ticket("/api/sessions/s1/", &ticket), ticket);
        assert!(!hub.ticket_allows(&ticket, "/api/sessions/s1/events"));
        assert_ne!(hub.issue_ticket("/api/sessions/s1/", &ticket), ticket);
    }

    #[test]
    fn a_sessions_id_names_no_other_place() {
        assert_eq!(scope_session("/api/sessions/20261224-1.a_b/"), Some("20261224-1.a_b"));
        for bad in ["/api/sessions//", "/api/sessions/a/b/", "/api/sessions/../", "/api/sessions/C:x/", "/api/state"] {
            assert_eq!(scope_session(bad), None, "{bad}");
        }
    }
}
