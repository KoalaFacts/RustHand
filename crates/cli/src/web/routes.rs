//! Who may ask, and what is answered.

use super::http::{quote, same_secret, Exchange, NoBody, PLAIN};
use super::hub::{scope_session, Hub};
use super::listing::Wanted;
use crate::connections::Refusal;
use crate::control::files::{Rewound, What};
use crate::control::{history, ControlError, Controller, Mode, Picture, Sent, IMAGES_MAX};
use crate::export;
use crate::modelicons;
use crate::session::{info, set_title};
use crate::settings::{Config, SettingsError};
use crate::snapshots::{Change, Diff, FileDiff};
use crate::usercommands::Kind;
use base64::Engine;
use regex::Regex;
use rusthand_runtime::pyjson::{dumps_unicode, loads};
use rusthand_runtime::util::{clip, py_str, truthy};
use serde_json::{json, Value};
use std::error::Error;
use std::io::{self, Write};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// A comment this often keeps an event stream open, and tells when nobody reads it any more.
const PING: Duration = Duration::from_secs(15);
/// What the terminal takes for one image, too.
const IMAGE_MAX: usize = 4_000_000;
/// An image kept with a session.
static PICTURE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}\.(png|jpg|gif|webp)$").expect("a valid pattern"));
static COMMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[0-9a-f]{7,64}$").expect("a valid pattern"));

/// Why a request is not answered: `{"error": what the person reads, "code": what the page goes by}`.
#[derive(Clone, Debug, PartialEq)]
pub struct Refused {
    pub status: u16,
    pub body: Value,
}

impl Refused {
    pub fn new(status: u16, why: impl Into<String>) -> Refused {
        Refused { status, body: json!({"error": why.into(), "code": "error"}) }
    }

    fn by_control(why: String) -> Refused {
        Refused { status: 409, body: json!({"error": why, "code": "refused"}) }
    }

    /// A failure nobody planned for: what to do first, and the detail kept apart for a report.
    fn unexpected(detail: &str) -> Refused {
        let said = "Something went wrong in RustHand's local service. Try again.";
        Refused { status: 500, body: json!({"error": said, "code": "error", "detail": clip(detail, 2000)}) }
    }
}

impl From<ControlError> for Refused {
    fn from(why: ControlError) -> Refused {
        Refused::by_control(why.0)
    }
}

impl From<SettingsError> for Refused {
    fn from(why: SettingsError) -> Refused {
        Refused::by_control(why.0)
    }
}

impl From<Refusal> for Refused {
    fn from(why: Refusal) -> Refused {
        Refused::new(why.status, why.message)
    }
}

impl From<io::Error> for Refused {
    fn from(why: io::Error) -> Refused {
        Refused::unexpected(&why.to_string())
    }
}

impl From<Box<dyn Error + Send + Sync>> for Refused {
    fn from(why: Box<dyn Error + Send + Sync>) -> Refused {
        match (why.downcast_ref::<ControlError>(), why.downcast_ref::<SettingsError>()) {
            (Some(why), _) => why.clone().into(),
            (_, Some(why)) => Refused::by_control(why.0.clone()),
            _ => Refused::unexpected(&why.to_string()),
        }
    }
}

enum Answer {
    Json(Value),
    File { body: Vec<u8>, kind: &'static str, headers: Vec<(&'static str, String)> },
    Events(Arc<Controller>, Option<u64>),
}

type Answered = Result<Answer, Refused>;

/// Whether this is a request of the page we gave out. A page of another site can make a browser send requests here,
/// but not with our token, not with our Origin, and not as JSON.
fn allowed(hub: &Hub, exchange: &Exchange, changing: bool, port: u16) -> bool {
    let request = &exchange.request;
    let own = |host: &str| [format!("127.0.0.1:{port}"), format!("localhost:{port}")].iter().any(|own| own == host);
    if request.header("origin").is_some_and(|from| !from.strip_prefix("http://").is_some_and(own)) {
        return false;
    }
    if changing {
        let kind = request.header("content-type").unwrap_or_default().split(';').next().unwrap_or_default();
        if kind.trim() != "application/json" {
            return false;
        }
    } else if request.asked("ticket").is_some_and(|ticket| hub.ticket_allows(ticket, &request.path)) {
        return true;
    }
    let given = request.header("authorization").and_then(|value| value.strip_prefix("Bearer "));
    given.is_some_and(|given| same_secret(given, &hub.token))
}

/// Answer one request. An error is the connection's.
pub fn answer(hub: &Arc<Hub>, exchange: &mut Exchange, port: u16) -> io::Result<()> {
    hub.touch();
    let host = exchange.request.header("host").unwrap_or_default();
    if host != format!("127.0.0.1:{port}") && host != format!("localhost:{port}") {
        return exchange.reply(403, b"Not this server's host.\n", PLAIN, &[]);
    }
    let changing = match exchange.request.method.as_str() {
        "GET" => false,
        "POST" => true,
        _ => return exchange.reply(405, b"Only GET and POST.\n", PLAIN, &[("Allow", "GET, POST")]),
    };
    let path = exchange.request.path.clone();
    let icon = path.strip_prefix("/api/model-icons/").and_then(|name| name.strip_suffix(".svg"));
    if let (Some(name), false) = (icon, changing) {
        // brands anyone may see; behind the check of the host, so that a rebound name cannot read them
        let policy = "sandbox; default-src 'none'; style-src 'unsafe-inline'";
        let headers = [("Cache-Control", "max-age=604800"), ("Content-Security-Policy", policy)];
        return match modelicons::svg(name) {
            Some(svg) => exchange.reply(200, svg.as_bytes(), "image/svg+xml", &headers),
            None => exchange.reply(404, b"No such icon.\n", PLAIN, &[]),
        };
    }
    if !allowed(hub, exchange, changing, port) {
        let said = "This request did not come from RustHand's own page. Open the address that `rusthand web` printed.";
        return exchange.json(403, &json!({"error": said, "code": "forbidden"}));
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let answered = match changing {
        true => body(exchange).and_then(|data| post(hub, &parts, &data)).map(Answer::Json),
        false => get(hub, &parts, exchange),
    };
    match answered {
        Ok(Answer::Json(value)) => exchange.json(200, &value),
        Ok(Answer::File { body, kind, headers }) => {
            let headers: Vec<(&str, &str)> = headers.iter().map(|(name, value)| (*name, value.as_str())).collect();
            exchange.reply(200, &body, kind, &headers)
        }
        Ok(Answer::Events(ctl, after)) => stream(exchange, &ctl, after),
        Err(refused) => exchange.json(refused.status, &refused.body),
    }
}

fn body(exchange: &mut Exchange) -> Result<Value, Refused> {
    let raw = exchange.body().map_err(|why| match why {
        NoBody::Length => Refused::new(400, "Invalid Content-Length header."),
        NoBody::TooLarge => Refused::new(413, "The request is too large."),
        NoBody::Broken => Refused::new(400, "The request ended early."),
    })?;
    let text = String::from_utf8(raw).map_err(|_| Refused::new(400, "The request body is not JSON."))?;
    let text = if text.is_empty() { "{}" } else { &text };
    let data = loads(text).map_err(|_| Refused::new(400, "The request body is not JSON."))?;
    match data.is_object() {
        true => Ok(data),
        false => Err(Refused::new(400, "The request body must be a JSON object.")),
    }
}

fn none() -> Refused {
    Refused::new(404, "Not found.")
}

fn get(hub: &Hub, parts: &[&str], exchange: &Exchange) -> Answered {
    let request = &exchange.request;
    let asked = |name: &str| request.asked(name);
    let place = || hub.location(&json!({"cwd": asked("cwd"), "no_project": asked("no_project")}));
    let found = match parts {
        ["api", "ticket"] => {
            let scope = asked("scope").filter(|scope| scope_session(scope).is_some());
            let scope = scope.ok_or(Refused::new(400, "That scope cannot receive a ticket."))?;
            let ticket = hub.issue_ticket(scope, asked("held").unwrap_or_default());
            json!({"ticket": ticket, "expires_in": hub.ticket_life.as_secs()})
        }
        ["api", "ping"] => {
            json!({"version": env!("CARGO_PKG_VERSION"), "busy": hub.busy(), "pid": std::process::id()})
        }
        ["api", "state"] => {
            let mut wanted = Wanted::default();
            if let Some(projects) = asked("projects").and_then(|n| n.parse().ok()) {
                wanted.projects = projects;
            }
            wanted.every = asked("all").unwrap_or_default().lines().map(String::from).collect();
            wanted.every_loose = asked("all_no_project") == Some("1");
            hub.overview(place()?.as_deref(), &wanted)?
        }
        ["api", "archived"] => {
            let project = if asked("no_project") == Some("1") { None } else { Some(asked("path").unwrap_or_default()) };
            json!({"hits": hub.archived(project)})
        }
        ["api", "search"] => {
            let words = clip(asked("q").unwrap_or_default(), 200);
            json!({"hits": hub.search(words), "projects": hub.found_projects(words, place()?.as_deref())})
        }
        ["api", "settings"] => hub.panel(place()?.as_deref())?,
        ["api", "mcp", name, "tools"] => hub.mcp_tools(name)?,
        ["api", "files"] => {
            let files = place()?.map(|folder| hub.files(&folder, asked("q").unwrap_or_default()));
            json!({"files": files.unwrap_or_default()})
        }
        ["api", "models"] => {
            // before there is a session: what one started here could use, or one with another connection
            let folder = place()?.unwrap_or_else(|| hub.cwd.clone());
            let config = match asked("connection") {
                Some(id) => hub.home.picker_config(id, &folder)?,
                None => hub.home.new_config(&folder, true, &Config::new()).map_err(|why| Refused::new(409, why))?,
            };
            hub.models(&config)?
        }
        ["api", "sessions", id, "models"] => hub.models(&hub.controller(id)?.config())?,
        ["api", "commands"] => {
            let ctl = asked("session").map(|id| hub.controller(id)).transpose()?;
            let commands = hub.commands(place()?.as_deref(), ctl.as_deref());
            let shown = commands.iter().map(|command| {
                let kind = match command.kind {
                    Kind::Builtin(_) => "builtin",
                    Kind::Skill(_) => "skill",
                    Kind::File(_) => "command",
                };
                json!({"name": command.name, "description": command.description, "kind": kind})
            });
            json!({"commands": shown.collect::<Vec<_>>()})
        }
        ["api", "sessions", id] => {
            let ctl = hub.controller(id)?;
            json!({"state": ctl.state(), "history": history(ctl.dir()),
                "asset_ticket": hub.issue_ticket(&format!("/api/sessions/{id}/"), ""),
                "asset_ticket_expires_in": hub.ticket_life.as_secs()})
        }
        ["api", "sessions", id, "images", name] => {
            let ctl = hub.controller(id)?;
            let body = PICTURE.is_match(name).then(|| ctl.picture(name)).flatten();
            let kind = match name.rsplit('.').next() {
                Some("jpg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            let headers = vec![("Cache-Control", "private, max-age=86400".to_string())];
            return Ok(Answer::File { body: body.ok_or(Refused::new(404, "No such image."))?, kind, headers });
        }
        ["api", "sessions", id, "changes"] => {
            let ctl = hub.controller(id)?;
            if ["commit", "to"].iter().filter_map(|name| asked(name)).any(|commit| !COMMIT.is_match(commit)) {
                return Err(Refused::new(400, "That is not a checkpoint."));
            }
            ctl.changes(asked("commit"), asked("to"))?
                .map_or(json!({"files": [], "patch": ""}), |diff| shown_diff(&diff))
        }
        ["api", "sessions", id, "rewind-preview"] => {
            let ctl = hub.controller(id)?;
            let n = asked("n").and_then(|n| n.parse().ok()).unwrap_or(usize::MAX);
            let off = |why: &str| json!({"files": [], "off": why});
            match ctl.rewind_preview(n)? {
                _ if hub.idle_folder(&ctl.workdir()).is_err() => {
                    off("Another conversation is working in this folder. Only the conversation will be undone.")
                }
                Err(why) => off(&why),
                Ok(files) => {
                    let shown = files.iter().map(|preview| {
                        let mut file = shown_file(&preview.file);
                        file["kept"] = preview.kept.into();
                        file["conflict"] = preview.conflict.into();
                        file
                    });
                    json!({"files": shown.collect::<Vec<_>>()})
                }
            }
        }
        ["api", "sessions", id, "context"] => hub.controller(id)?.context(),
        ["api", "sessions", id, "export"] => {
            let ctl = hub.controller(id)?;
            return Ok(exported(&ctl, asked("format") == Some("md")));
        }
        ["api", "sessions", id, "events"] => {
            let after = request.header("last-event-id").or(asked("after")).and_then(|seq| seq.parse().ok());
            return Ok(Answer::Events(hub.controller(id)?, after));
        }
        _ => return Err(none()),
    };
    Ok(Answer::Json(found))
}

fn shown_file(file: &FileDiff) -> Value {
    json!({"path": file.path, "status": file.status.to_string(), "binary": file.binary, "added": file.added,
        "deleted": file.deleted})
}

fn shown_diff(diff: &Diff) -> Value {
    let files: Vec<Value> = diff.files.iter().map(shown_file).collect();
    json!({"commit": diff.commit, "to": diff.to, "files": files, "patch": diff.patch, "cut": diff.cut})
}

fn shown_changes(changes: &[Change]) -> Value {
    changes.iter().map(|(status, path)| json!({"status": status.to_string(), "path": path})).collect()
}

/// A session as a file to keep, named after its title.
fn exported(ctl: &Controller, markdown: bool) -> Answer {
    static UNFIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[\\/:*?"<>|\x00-\x1f]+"#).expect("a valid pattern"));
    static GAPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s.]+").expect("a valid pattern"));
    let title = info(ctl.dir()).map(|about| about.title).unwrap_or_default();
    let title = GAPS.replace_all(&UNFIT.replace_all(&title, ""), "-").into_owned();
    let title = clip(title.trim_matches(['-', '_']), 80);
    let plain: String = title.chars().filter(|c| c.is_ascii_alphanumeric() || "_-".contains(*c)).collect();
    let id = ctl.id();
    let or_id = |name: &str| if name.is_empty() { id.clone() } else { name.to_string() };
    let (body, ending, kind) = match markdown {
        true => (export::markdown(ctl.dir()), "md", "text/markdown; charset=utf-8"),
        false => (export::html(ctl.dir()), "html", "text/html; charset=utf-8"),
    };
    let wide = quote(&format!("rusthand-{}.{ending}", or_id(title)));
    let plain = or_id(plain.trim_matches(['-', '_'])); // for a browser that does not know the other form
    let named = format!("attachment; filename=\"rusthand-{plain}.{ending}\"; filename*=UTF-8''{wide}");
    let headers = vec![("Content-Disposition", named), ("Content-Security-Policy", "sandbox".into())];
    Answer::File { body: body.into_bytes(), kind, headers }
}

/// The session's state first, then the events the page has missed, then the ones that happen.
fn stream(exchange: &mut Exchange, ctl: &Controller, after: Option<u64>) -> io::Result<()> {
    let following = ctl.follow(after);
    let to = exchange.events()?;
    let hello =
        json!({"type": "hello", "state": ctl.state(), "resumed": following.missed.is_some(), "seq": following.seq});
    for event in std::iter::once(&hello).chain(following.missed.iter().flatten()) {
        to.write_all(framed(event).as_bytes())?;
    }
    loop {
        match following.next(PING) {
            Ok(event) => to.write_all(framed(&event).as_bytes())?,
            Err(RecvTimeoutError::Timeout) => to.write_all(b": ping\n\n")?,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn framed(event: &Value) -> String {
    let id = event["seq"].as_u64().map(|seq| format!("id: {seq}\n")).unwrap_or_default();
    format!("{id}data: {}\n\n", dumps_unicode(event))
}

fn post(hub: &Hub, parts: &[&str], data: &Value) -> Result<Value, Refused> {
    let said = |key: &str| data[key].as_str().unwrap_or_default();
    // what changes the settings is answered with all of them, as they are now
    let panel = |done: Result<(), Refused>| done.and_then(|()| hub.panel(hub.location(data)?.as_deref()));
    match parts {
        ["api", "model-icons"] => {
            let names: Vec<String> =
                data["models"].as_array().into_iter().flatten().filter(|n| truthy(n)).take(1000).map(py_str).collect();
            let names: Vec<&str> = names.iter().map(|name| clip(name, 200)).collect();
            Ok(json!({"icons": modelicons::icons_for(&names)}))
        }
        ["api", "trust"] => {
            hub.home.set_trust(&hub.folder(&data["cwd"])?, data["trusted"] == true)?;
            Ok(json!({"ok": true}))
        }
        ["api", "settings"] => panel(hub.set(said("key"), &data["value"])),
        ["api", "login"] if said("service") == "chatgpt" => Ok(json!({"signin": hub.sign_in()})),
        ["api", "login"] => panel(hub.save_key(said("service"), said("key"), data["default"] == true)),
        ["api", "provider"] => panel(hub.use_service(said("service"))),
        ["api", "logout"] => panel(hub.sign_out(said("service"))),
        ["api", "mcp"] => panel(hub.change_mcp(data)),
        ["api", "projects"] => Ok(json!({"path": hub.list_project(&data["path"], !truthy(&data["remove"]))?})),
        ["api", "sessions"] => Ok(json!({"id": hub.create(data)?.id()})),
        ["api", "sessions", id, "delete"] => {
            hub.remove(id)?;
            Ok(json!({"ok": true}))
        }
        ["api", "sessions", id, action] => act(hub, &hub.controller(id)?, action, data),
        _ => Err(none()),
    }
}

fn number(value: &Value) -> usize {
    value.as_u64().map_or(usize::MAX, |n| n as usize)
}

/// Something done in a session.
fn act(hub: &Hub, ctl: &Arc<Controller>, action: &str, data: &Value) -> Result<Value, Refused> {
    let said = |key: &str| data[key].as_str().unwrap_or_default();
    let state = || json!({"state": ctl.state()});
    Ok(match action {
        "message" => {
            let mode = match data.get("mode").map_or(Some("steer"), Value::as_str) {
                Some("steer") => Mode::Steer,
                Some("queue") => Mode::Queue,
                _ => return Err(Refused::new(400, "Message mode must be steer or queue.")),
            };
            let sent = ctl.send(&hub.expand(ctl, said("text")), images(ctl, data)?, mode)?;
            json!({"result": if sent == Sent::Started { "started" } else { "queued" }})
        }
        "shell" => ctl.shell(said("command"), data["share"] != false)?,
        "interrupt" => {
            ctl.interrupt();
            json!({"ok": true})
        }
        "unqueue" => {
            ctl.unqueue(said("queue_id"))?;
            state()
        }
        "suggestion" => ctl.suggest(said("turn"), data["cancel"] == true),
        "config" => {
            ctl.configure(said("key"), data["value"].clone())?;
            state()
        }
        "title" => {
            let title = said("title").split_whitespace().collect::<Vec<_>>().join(" ");
            set_title(ctl.dir(), clip(&title, 200))?;
            let state = ctl.state();
            ctl.tell(&json!({"type": "title", "title": state["title"]})); // the other tabs
            json!({ "state": state })
        }
        "flag" => {
            let name = said("name");
            if !["pinned", "archived"].contains(&name) {
                return Err(Refused::new(400, "A session is pinned or archived."));
            }
            hub.flag(ctl, name, truthy(&data["on"]))?;
            state()
        }
        "branch" => {
            let dir = ctl.branch(number(&data["n"]))?;
            json!({"id": dir.file_name().unwrap_or_default().to_string_lossy()})
        }
        "revert-files" => {
            let files = data["paths"].as_array().map(Vec::as_slice).unwrap_or_default();
            let names: Vec<&str> = files.iter().filter_map(Value::as_str).collect();
            if names.is_empty() || names.len() < files.len() {
                return Err(Refused::new(400, "Choose the files to put back."));
            }
            hub.idle_folder(&ctl.workdir())?;
            let (label, done) = ctl.revert_files(&names)?;
            json!({"label": label, "files": shown_changes(&done)})
        }
        "undo" => {
            hub.idle_folder(&ctl.workdir())?;
            let (label, done) = ctl.undo()?;
            json!({"label": label, "files": shown_changes(&done), "state": ctl.state()})
        }
        "put-back" => {
            hub.idle_folder(&ctl.workdir())?;
            json!({"files": shown_changes(&ctl.put_back()?), "state": ctl.state()})
        }
        "rewind" => rewind(hub, ctl, data)?,
        _ => return Err(none()),
    })
}

/// The images that come with a message, and the ones of an earlier message to be sent again.
fn images(ctl: &Controller, data: &Value) -> Result<Vec<Picture>, Refused> {
    let list = |key: &str| data[key].as_array().map(Vec::as_slice).unwrap_or_default().iter().take(IMAGES_MAX);
    let mut found = Vec::new();
    for image in list("images") {
        let raw = base64::engine::general_purpose::STANDARD.decode(image["data"].as_str().unwrap_or_default());
        let raw = raw.map_err(|_| Refused::new(400, "An image could not be read."))?;
        let name = image["name"].as_str().filter(|name| !name.is_empty());
        if raw.len() > IMAGE_MAX {
            return Err(Refused::new(413, format!("{} is larger than 4 MB.", name.unwrap_or("An image"))));
        }
        found.push((name.unwrap_or("image").into(), raw));
    }
    for name in list("pictures") {
        let name = name.as_str().filter(|name| PICTURE.is_match(name));
        let kept = name.and_then(|name| Some((name.to_string(), ctl.picture(name)?)));
        found.push(kept.ok_or(Refused::new(404, "An image of that message is no longer there."))?);
    }
    found.truncate(IMAGES_MAX);
    Ok(found)
}

fn rewind(hub: &Hub, ctl: &Controller, data: &Value) -> Result<Value, Refused> {
    let what = match data["what"].as_str() {
        Some("conversation") => What::Conversation,
        Some("code") => What::Code,
        Some("both") => What::Both,
        _ => return Err(Refused::new(400, "What goes back: the conversation, the code, or both?")),
    };
    if ctl.busy() {
        return Err(Refused::by_control("This waits until the model is done.".into()));
    }
    if what != What::Conversation && hub.idle_folder(&ctl.workdir()).is_err() {
        let why =
            "Another conversation is working in this folder. Undo the conversation only, or stop that conversation \
                   first.";
        let mut refused = Refused::new(409, why);
        refused.body["code"] = "folder_busy".into();
        return Err(refused);
    }
    let n = number(&data["n"]);
    let asked = history(ctl.dir()).into_iter().find(|event| event["type"] == "user" && event["n"] == n);
    let Rewound { text, files, overwritten } = ctl.rewind(n, what, data["force"] == true)?;
    let talk = what != What::Code;
    // the message's images, for the input: they stay in the session's folder
    let pictures = asked.filter(|_| talk).map_or(json!([]), |event| event["pictures"].clone());
    Ok(json!({"text": text, "files": files, "overwritten": overwritten, "conversation": talk, "pictures": pictures,
        "state": ctl.state(), "history": history(ctl.dir())}))
}
