//! The interactive session. The input stays at the bottom while the model works in a thread of its own: Enter sends it
//! a message for its next step, Esc stops the turn, Ctrl-D quits.
//!
//! One thread owns everything that is shown. What the keyboard and the agent have to say comes to it as messages, also
//! while a question is open, so the screen never stands still.

use super::area::{Act, Area, Scene, View};
use super::ask::{Answer, Entry, Pick, Picker, Wait};
use super::attachments::Composed;
use super::keys::{Input, Mouse};
use super::meter::{self, Kind, Slam};
use super::palette::Palette;
use super::render::{Renderer, Thinking, Turn};
use super::rich::{rich, Ink, Rich};
use super::screen::{copy, Screen};
use super::text::{fit, line_width, span, Style};
use super::theme::{self, Follow};
use super::turn::{self, Ended, Job, Outcome};
use super::{editor, slash};
use crate::agentcli::{self, AgentCli, Usage};
use crate::clipboard;
use crate::context::short_path;
use crate::export;
use crate::headless::short_count;
use crate::hooks;
use crate::inputs::{self, History};
use crate::session::{New, Result};
use crate::settings::{text, Config, Home};
use crate::snapshots::Snapshots;
use crate::titles;
use crate::usercommands;
use rusthand_runtime::agent::{Agent, Gate};
use rusthand_runtime::brand::{COMMAND, VERSION};
use rusthand_runtime::control::Control;
use rusthand_runtime::proc::Killer;
use rusthand_runtime::util::{py_str, read_json, truthy};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Rows of the conversation written to the terminal on leaving.
const SCROLLBACK: usize = 5000;
/// Steps of a resumed session drawn at first (Ctrl-O: all of them).
const REPLAY_STEPS: usize = 40;
const MOST_IMAGE_BYTES: usize = 4_000_000;

pub enum Msg {
    Input(Input),
    Agent(String, Value),
    Ended(Box<Ended>),
}

/// How the session starts.
#[derive(Default)]
pub struct Start {
    /// `--model`, `--effort` and the rest: another session started from here has them too.
    pub overrides: Config,
    /// A session to go on with; without one a new one is made.
    pub resume: Option<PathBuf>,
    /// The first message.
    pub first: Option<String>,
}

enum Question {
    Pick(Picker),
    Entry(Entry),
    Wait(Wait, Option<Arc<Mutex<Vec<u8>>>>),
}

struct Working {
    since: Instant,
    stopping: bool,
}

pub struct Repl {
    pub(super) home: Home,
    pub(super) cwd: PathBuf,
    pub(super) screen: Box<dyn Screen>,
    messages: Receiver<Msg>,
    sender: Sender<Msg>,
    backlog: VecDeque<Msg>,
    drawn: Option<Instant>,
    pub(super) overrides: Config,
    pub(super) dir: PathBuf,
    /// Away in its thread while the model works.
    agent: Option<Agent>,
    control: Control,
    /// The agent's settings and counters as last known, while it is away.
    cfg: Value,
    meta: Value,
    pub(super) snaps: Option<Arc<Snapshots>>,
    /// The last checkpoint that was started: whether it is made.
    pub(super) checkpoint: Option<Gate>,
    /// One writer of messages.json at a time.
    records: Arc<Mutex<()>>,
    /// What the model has said of the reply being streamed.
    said: Arc<Mutex<String>>,
    pub(super) renderer: Renderer,
    pub(super) area: Area,
    question: Option<Question>,
    working: Option<Working>,
    /// Messages waiting for the model's next step, as they were typed; and what the model gets of each.
    queued: Vec<String>,
    sent_as: HashMap<String, String>,
    /// What an agent program is told with the next message: it cannot be told while it works.
    told_next: Vec<String>,
    /// The agent program did not let its model do something this turn.
    denied: bool,
    /// Goes into the input next.
    pub(super) prefill: String,
    /// Nothing was sent in this session yet: the first message carries the context.
    pub(super) fresh: bool,
    resumed: bool,
    hidden_steps: usize,
    /// The context after an edit, until a request reports usage: its share, and what the usage was.
    pub(super) estimate: Option<(f64, Value)>,
    /// Events that wait for the stage of a context edit to close; the first is the edit.
    held: Option<Vec<(String, Value)>>,
    held_end: Option<Box<Ended>>,
    titled: bool,
    undo_warned: bool,
    pub(super) theme_setting: String,
    follow: Follow,
    mouse: bool,
    pub(super) models: HashMap<String, Vec<String>>,
    gone: bool,
}

impl Repl {
    pub fn new(home: &Home, cwd: &Path, screen: Box<dyn Screen>, sender: Sender<Msg>, messages: Receiver<Msg>) -> Repl {
        let settings = home.load_settings();
        let (columns, rows) = screen.size();
        let theme_setting = text(&settings, "theme").unwrap_or("auto").to_string();
        let palette = theme::named(&theme_setting).unwrap_or_else(theme::from_environment);
        let mut renderer = Renderer::new(columns, rows, palette);
        renderer.thinking = text(&settings, "show_thinking").and_then(Thinking::named).unwrap_or_default();
        let _ = std::fs::create_dir_all(&home.0);
        let history = History::new(&home.0.join("history"), cwd);
        let mut area = Area::new(cwd, Some(history), text(&settings, "editor_mode") == Some("vim"));
        area.bar = Kind::named(text(&settings, "context_bar").unwrap_or_default());
        Repl {
            home: home.clone(),
            cwd: cwd.into(),
            screen,
            messages,
            sender,
            backlog: VecDeque::new(),
            drawn: None,
            overrides: Config::new(),
            dir: PathBuf::new(),
            agent: None,
            control: Control::default(),
            cfg: Value::Null,
            meta: Value::Null,
            snaps: None,
            checkpoint: None,
            records: Arc::default(),
            said: Arc::default(),
            renderer,
            area,
            question: None,
            working: None,
            queued: Vec::new(),
            sent_as: HashMap::new(),
            told_next: Vec::new(),
            denied: false,
            prefill: String::new(),
            fresh: true,
            resumed: false,
            hidden_steps: 0,
            estimate: None,
            held: None,
            held_end: None,
            titled: false,
            undo_warned: false,
            theme_setting,
            follow: Follow::default(),
            mouse: settings.get("mouse") != Some(&json!(false)),
            models: HashMap::new(),
            gone: false,
        }
    }

    // ---- the session ------------------------------------------------------------------------------------------------ //
    pub(super) fn cfg(&self) -> &Value {
        self.agent.as_ref().map_or(&self.cfg, |agent| &agent.cfg)
    }

    pub(super) fn meta(&self) -> &Value {
        self.agent.as_ref().map_or(&self.meta, |agent| &agent.meta)
    }

    /// The agent program this session is with, when it is with one.
    pub(super) fn cli(&self) -> Option<&'static AgentCli> {
        agentcli::by_id(self.cfg()["provider"].as_str()?)
    }

    /// The agent, while it is here. What needs it is not offered while the model works.
    pub(super) fn agent(&mut self) -> Result<&mut Agent> {
        self.agent.as_mut().ok_or_else(|| "the model is working".into())
    }

    pub(super) fn config(&self) -> Config {
        self.cfg().as_object().cloned().unwrap_or_default()
    }

    pub(super) fn busy(&self) -> bool {
        self.working.is_some()
    }

    fn most_image_bytes(&self) -> usize {
        self.cfg()["image_max_bytes"].as_u64().map_or(MOST_IMAGE_BYTES, |most| most as usize)
    }

    /// Work on the session in `dir` from here on.
    pub(super) fn open(&mut self, dir: &Path) -> Result<()> {
        let mut agent = Agent::new(dir)?;
        agent.link.log_to_stderr = false;
        agent.store = self.home.store();
        agent.login_hint = "/login".into(); // a failed sign-in is fixed from here
        agent.link.steerable = true;
        hooks::attach(&self.home, &mut agent, &self.cwd);
        let config = read_json(&dir.join("config.json"))?.unwrap_or_default();
        let cli = config["provider"].as_str().and_then(agentcli::by_id);
        self.resumed = match cli {
            // it is no provider: there is no model here to call
            Some(_) => {
                agent.load_config()?;
                agent.load_state()?
            }
            None => agent.start()?,
        };
        self.fresh = !self.resumed || agent.items.is_empty();
        let (sender, said) = (self.sender.clone(), self.said.clone());
        agent.link.observer = Some(Box::new(move |kind, data| {
            let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
            match kind {
                "stream" if data["event"] == "response.output_text.delta" => {
                    *said += data["data"]["delta"].as_str().unwrap_or_default();
                }
                "stream" | "log" | "cli_progress" => {}
                _ => said.clear(), // another call, or the same one again
            }
            if kind != "log" {
                let _ = sender.send(Msg::Agent(kind.into(), data.clone()));
            }
        }));
        let workdir = agent.cfg["workdir"].as_str().filter(|d| !d.is_empty()).map_or(self.cwd.clone(), PathBuf::from);
        self.snaps = Some(Arc::new(Snapshots::new(&self.home, dir, &workdir)));
        self.renderer.folder = workdir;
        self.renderer.server = cli.map_or_else(|| host_of(&agent.cfg["api_base"]), |cli| cli.label.into());
        self.control = agent.control.clone();
        self.agent = Some(agent);
        self.dir = dir.into();
        (self.checkpoint, self.estimate) = (None, None);
        (self.titled, self.undo_warned, self.denied) = (false, false, false);
        self.told_next.clear();
        Ok(())
    }

    pub(super) fn trusted(&self) -> bool {
        match self.cli() {
            Some(_) => self.home.trust(&self.cwd) == Some(true),
            None => self.cfg()["project_instructions"] != false,
        }
    }

    pub(super) fn credentials_problem(&self) -> Option<String> {
        self.home.credentials_problem(&self.config())
    }

    /// The first time in a folder: whether the person trusts what is in it. False when they backed out.
    fn ask_trust(&mut self) -> Result<bool> {
        if let Some(cli) = agentcli::of(&self.home.new_config(&self.cwd, true, &self.overrides)?) {
            return self.ask_trust_for(cli);
        }
        if self.home.trust(&self.cwd).is_some() {
            return Ok(true);
        }
        let mut picker = Picker::new(
            "Do you trust the files in this folder?",
            vec![
                ("Yes, I trust this folder".into(), "its AGENTS.md and project skills are loaded".into()),
                ("No".into(), "its AGENTS.md and project skills are left out".into()),
            ],
        );
        picker.filterable = false;
        picker.subtitle = format!(
            "{}\nEither way, commands run with your permissions: RustHand has no sandbox. Use a container for code you \
             do not trust.",
            crate::context::project_key(&self.cwd)
        );
        let Some(Pick::Row(pick)) = self.pick(picker) else { return Ok(false) };
        self.home.set_trust(&self.cwd, pick == 0)?;
        Ok(true)
    }

    /// An agent program reads the folder's instructions and settings by itself, and one that is started for a single
    /// message does not ask about the folder: without a yes it is not started there.
    fn ask_trust_for(&mut self, cli: &AgentCli) -> Result<bool> {
        if self.home.trust(&self.cwd) == Some(true) {
            return Ok(true);
        }
        let subtitle = format!(
            "{}\n{} reads this folder's own instructions and settings, and works in it with its own permissions. It is \
             not asked about the folder again.",
            crate::context::project_key(&self.cwd),
            cli.label
        );
        let start = format!("start {} here", cli.label);
        let rows = [("Yes, I trust this folder", start.as_str()), ("No", "leave")];
        if self.choose("Do you trust the files in this folder?", &subtitle, &rows) != Some(0) {
            return Ok(false);
        }
        self.home.set_trust(&self.cwd, true)?;
        Ok(true)
    }

    /// Run the session until the person leaves it. Returns the exit code.
    pub fn run(&mut self, start: Start) -> Result<i32> {
        self.screen.mouse(self.mouse);
        let auto = theme::named(&self.theme_setting).is_none() && self.screen.answers();
        let ask = self.follow.set(auto);
        self.screen.say(&ask);
        if auto {
            self.screen.say(self.follow.ask());
        }
        let ended = self.conversation(start);
        if self.busy() {
            // stopped, so that the transcript is left complete
            self.control.cancel();
            let until = Instant::now() + Duration::from_secs(30);
            while self.busy() && Instant::now() < until {
                self.next_input();
                self.area.slam = None;
            }
        }
        let undo = self.follow.set(false);
        self.screen.say(&undo);
        let mut rows = self.renderer.log.rows().to_vec();
        rows.drain(..rows.len().saturating_sub(SCROLLBACK));
        if self.dir.as_os_str().is_empty() {
            rows.clear();
        } else {
            rows.push(vec![span(Ink::Dim.style(self.palette()), self.goodbye())]);
        }
        self.screen.leave(&rows);
        ended
    }

    fn conversation(&mut self, start: Start) -> Result<i32> {
        self.overrides = start.overrides;
        let resumed = start.resume.is_some();
        let dir = match start.resume {
            Some(dir) => dir,
            None if !self.ask_trust()? => return Ok(0),
            None => self.new_session()?,
        };
        self.open(&dir)?;
        if resumed {
            // the model and the effort apply to it, without becoming its own; it keeps the API it was started with
            let changes = self.overrides.clone();
            let agent = self.agent()?;
            for (key, value) in changes {
                if !["provider", "api_base", "api_key_env"].contains(&key.as_str()) {
                    agent.cfg[key] = value;
                }
            }
        }
        self.page();
        let mut first = start.first.filter(|first| !first.trim().is_empty());
        if let Some((_, why)) = self.cli().zip(self.credentials_problem()) {
            self.say(&why, Ink::Err);
            self.area.start(first.take().as_deref().unwrap_or_default());
        } else if self.credentials_problem().is_some() {
            // the ways to sign in are offered once; a first message waits in the input meanwhile
            self.area.start(first.take().as_deref().unwrap_or_default());
            self.login()?;
        }
        if let Some(first) = first {
            self.send(&first)?;
        }
        while !self.gone {
            let Some(input) = self.next_input() else { continue };
            self.tell_area(); // a key may come before the frame that shows what the last one did
            let act = match input {
                Input::Key(key) => self.area.key(&key),
                Input::Paste(text) => self.area.paste(&text, self.most_image_bytes()),
                _ => continue,
            };
            if self.act(act)? {
                break;
            }
        }
        Ok(0)
    }

    pub(super) fn new_session(&mut self) -> Result<PathBuf> {
        let overrides = self.overrides.clone();
        self.home.create(New { cwd: Some(&self.cwd), interactive: true, overrides, ..New::default() })
    }

    /// The line left in the terminal: what the session used, and how to come back to it.
    fn goodbye(&self) -> String {
        let count = |key: &str| self.meta()[key].as_f64().unwrap_or(0.0);
        let mut parts = vec!["Session saved".to_string()];
        if count("input_tokens") > 0.0 {
            let (sent, got) = (short_count(count("input_tokens")), short_count(count("output_tokens")));
            parts.push(format!("{sent} in · {got} out"));
        }
        parts.extend(Some(self.cost(false)).filter(|cost| !cost.is_empty()));
        let id = self.dir.file_name().unwrap_or_default().to_string_lossy();
        parts.push(format!("{COMMAND} -c resumes it here (or --resume {id})"));
        parts.join(" · ")
    }

    /// "$1.23"; on a ChatGPT plan or with an agent program, what it would have cost, and `long` says so.
    pub(super) fn cost(&self, long: bool) -> String {
        let meta = self.meta();
        if meta["cost_known"] == false || !truthy(&meta["input_tokens"]) {
            return String::new();
        }
        let cost = meta["cost_usd"].as_f64().unwrap_or(0.0);
        match at_api_prices(meta) {
            true => format!("≈${cost:.2}{}", if long { " at API prices" } else { "" }),
            false => format!("${cost:.2}"),
        }
    }

    // ---- the page --------------------------------------------------------------------------------------------------- //
    /// A clean page: the welcome, and the conversation of a resumed session.
    pub(super) fn page(&mut self) {
        self.draw_page(REPLAY_STEPS);
        if !self.resumed || self.agent.as_ref().is_none_or(|agent| agent.items.is_empty()) {
            return;
        }
        let what = if self.cli().is_some() { "messages" } else { "model calls" };
        let mut said = format!("Resumed · {} {what} so far · {}", py_str(&self.meta()["turn"]), self.model());
        if let Some(share) = self.share() {
            said += &format!(" · {:.0}% context", share * 100.0);
        }
        let cost = self.cost(false);
        if !cost.is_empty() {
            said += &format!(" · {cost}");
        }
        self.renderer.notice(&said, Ink::Dim);
    }

    pub(super) fn draw_page(&mut self, steps: usize) {
        self.renderer.clear();
        self.banner();
        if self.agent.as_ref().is_some_and(|agent| !agent.items.is_empty()) {
            self.hidden_steps = self.renderer.replay(&export::timeline(&self.dir), steps);
        }
    }

    /// The name, then what this session is: the model and the sign-in, and the folder. Where the row is too short the
    /// sign-in goes first, then the provider: the model is what a glance is for. A long folder keeps its end.
    fn banner(&mut self) {
        let mut extra = vec![self.account()];
        let provider = text(&self.config(), "provider").unwrap_or_default().to_string();
        if self.cli().is_none() && !provider.is_empty() && provider != rusthand_runtime::providers::RESPONSES {
            extra.insert(0, provider);
        }
        let (model, folder) = (self.model(), short_path(&self.cwd));
        self.renderer.show(move |look| {
            let p = look.p;
            let mut about = [std::slice::from_ref(&model), &extra[..]].concat();
            while about.len() > 1 && super::text::width(&about.join(" · ")) > look.columns {
                about.pop();
            }
            let size = super::text::width(&folder);
            let folder = match size > look.columns {
                true => format!("…{}", super::text::cells(&folder, size - look.columns + 1, size)),
                false => folder.clone(),
            };
            vec![
                vec![span(Style::PLAIN.bold(), "RustHand"), span(p.dim(), format!("  v{VERSION}"))],
                vec![span(p.dim().italic(), "One tool, and the model decides.")],
                Vec::new(),
                vec![span(p.dim(), fit(&about.join(" · "), look.columns))],
                vec![span(p.dim(), folder)],
            ]
        });
    }

    pub(super) fn model(&self) -> String {
        let cfg = self.cfg();
        if let Some(cli) = self.cli() {
            // what the person chose, else what the program said it took
            let model = cfg["model"].as_str().or(self.meta()["cli_model"].as_str());
            let parts = [Some(cli.label), model, cfg["reasoning_effort"].as_str()];
            return parts.into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
        }
        format!("{} · {}", py_str(&cfg["model"]), py_str(&cfg["reasoning_effort"]))
    }

    fn palette(&self) -> &'static Palette {
        self.renderer.log.palette()
    }

    /// The share of the context window the last request used, or an edit since has left.
    pub(super) fn share(&self) -> Option<f64> {
        let used = &self.meta()["last_context_tokens"];
        if let Some((share, _)) = self.estimate.as_ref().filter(|(_, then)| then == used) {
            return Some(*share);
        }
        let window = self.cfg()["context_window"].as_f64().filter(|w| *w > 0.0)?;
        used.as_f64().filter(|used| *used > 0.0).map(|used| (used / window).min(1.0))
    }

    // ---- drawing and waiting ------------------------------------------------------------------------------------------ //
    /// What the keys mean depends on whether a turn runs and whether messages wait.
    fn tell_area(&mut self) {
        (self.area.busy, self.area.queued) = (self.busy(), !self.queued.is_empty());
    }

    fn draw(&mut self) {
        let (columns, height) = self.screen.size();
        self.renderer.screen = height;
        self.renderer.log.set_columns(columns);
        let palette = self.palette();
        let later = self.cli().is_some();
        let view = match &self.question {
            Some(question) => {
                let room = height.saturating_sub(1).max(1);
                let mut view = match question {
                    Question::Pick(picker) => picker.draw(columns, room, palette),
                    Question::Entry(entry) => entry.draw(columns, palette),
                    Question::Wait(wait, said) => {
                        let said = said
                            .as_ref()
                            .map(|said| inputs::shown_so_far(&said.lock().unwrap_or_else(|e| e.into_inner())));
                        wait.draw(said.as_deref(), columns, height, palette)
                    }
                };
                view.rows.insert(0, Vec::new());
                view.cursor.0 += 1;
                view
            }
            None => {
                let activity = self.working.as_ref().map(|working| {
                    let seconds = working.since.elapsed().as_secs_f64();
                    let queued = &self.queued;
                    self.renderer.activity(&Turn { seconds, stopping: working.stopping, queued, later, columns })
                });
                let model = self.model();
                let spent = self.meta()["cost_usd"].as_f64().unwrap_or(0.0) >= 0.01;
                let cost = if spent { self.cost(false) } else { String::new() };
                let level = self.share();
                let activity = activity.unwrap_or_default();
                self.tell_area();
                self.area.later = later;
                self.area.scrolled = self.renderer.log.scrolled();
                let scene = Scene { palette, activity: &activity, model: &model, level, cost: &cost };
                self.area.draw(columns, height, &scene)
            }
        };
        let View { rows: below, cursor } = view;
        // on a very low terminal the end of what is below matters most, but never less than the cursor's row
        let cut = below.len().saturating_sub(height).min(cursor.0);
        let above = height.saturating_sub(below.len() - cut);
        let mut rows = self.renderer.log.view(above);
        rows.resize(above, Vec::new());
        rows.extend(below.into_iter().skip(cut));
        rows.truncate(height);
        for row in rows.iter_mut().filter(|row| line_width(row) > columns) {
            *row = super::text::restyle(row, 0, 0, |style| style);
            let text = super::text::plain(row);
            *row = vec![span(row.first().map_or(Style::PLAIN, |s| s.style), fit(&text, columns))];
        }
        let hidden = matches!(self.question, Some(Question::Pick(_) | Question::Wait(..)));
        self.screen.draw(&rows, (!hidden).then_some((above + cursor.0 - cut, cursor.1)));
        self.drawn = Some(Instant::now());
    }

    /// Wait for the next key or paste, a moment at most; what the agent and the mouse do is dealt with here.
    fn next_input(&mut self) -> Option<Input> {
        self.backlog.extend(self.messages.try_iter());
        // while much is coming in, not every message is worth a frame
        let late = self.drawn.is_none_or(|at| at.elapsed() > Duration::from_millis(50));
        if self.backlog.is_empty() || late {
            self.draw();
        }
        if self.backlog.is_empty() {
            let wait = match () {
                () if self.area.slam.is_some() => 1000 / meter::REFRESH,
                () if self.working.is_some() => 33,
                () => 120,
            };
            match self.messages.recv_timeout(Duration::from_millis(wait)) {
                Ok(message) => self.backlog.push_back(message),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => self.gone = true,
            }
        }
        self.tick();
        match self.backlog.pop_front()? {
            Msg::Input(Input::Mouse(mouse)) => self.mouse(mouse),
            Msg::Input(Input::Report(report)) => {
                let (palette, reply) = self.follow.report(&report);
                self.screen.say(&reply);
                if let Some(palette) = palette {
                    self.renderer.log.set_palette(palette);
                }
            }
            Msg::Input(Input::Closed) => self.gone = true,
            Msg::Input(input) => return Some(input),
            Msg::Agent(kind, data) => self.observe(kind, data),
            Msg::Ended(ended) if self.held.is_some() => {
                if !matches!(ended.outcome, Outcome::Replied { .. }) {
                    self.area.slam = None; // cut short
                }
                self.held_end = Some(ended); // its last lines come after the stage's
            }
            Msg::Ended(ended) => self.ended(*ended),
        }
        None
    }

    fn tick(&mut self) {
        self.renderer.follow();
        if self.held.is_some() && self.area.slam.as_ref().is_none_or(Slam::done) {
            // the stage has closed: its line, then what was held back behind it
            self.area.slam = None;
            for (kind, data) in self.held.take().unwrap_or_default() {
                self.renderer.event(&kind, &data);
            }
            if let Some(ended) = self.held_end.take() {
                self.ended(*ended);
            }
        }
    }

    fn mouse(&mut self, mouse: Mouse) {
        let log = &mut self.renderer.log;
        match mouse {
            Mouse::Wheel(steps) => log.scroll(3 * steps),
            Mouse::Press(row, column) => log.press(row, column),
            Mouse::Drag(row, column) => log.drag(row, column),
            Mouse::Release => {
                if let Some(text) = log.release() {
                    self.copy(&text);
                    self.area.flash(&format!("Copied {} characters", text.chars().count()), 2.0);
                }
            }
        }
    }

    pub(super) fn copy(&mut self, text: &str) {
        if let Some(sequence) = copy(text) {
            self.screen.say(&sequence);
        }
    }

    pub(super) fn set_mouse(&mut self, on: bool) {
        self.mouse = on;
        self.screen.mouse(on);
    }

    pub(super) fn mouse_on(&self) -> bool {
        self.mouse
    }

    pub(super) fn follow_terminal(&mut self, on: bool) {
        let on = on && self.screen.answers();
        let said = self.follow.set(on);
        self.screen.say(&said);
        if on {
            self.screen.say(self.follow.ask());
        }
    }

    // ---- questions ---------------------------------------------------------------------------------------------------- //
    /// Ask until `answer` makes something of an input. `None`: Esc, or the terminal is gone.
    fn asked<T>(&mut self, question: Question, answer: impl Fn(&mut Question, Input) -> Answer<T>) -> Option<T> {
        let before = self.question.replace(question);
        let given = loop {
            if self.gone {
                break None;
            }
            let Some(input) = self.next_input() else { continue };
            if let Input::Key(key) = &input {
                if key.code == crossterm::event::KeyCode::Char('l')
                    && key.modifiers == crossterm::event::KeyModifiers::CONTROL
                {
                    self.screen.forget();
                    continue;
                }
            }
            let Some(question) = &mut self.question else { break None };
            match answer(question, input) {
                Answer::Open => {}
                Answer::Cancelled => break None,
                Answer::Given(given) => break Some(given),
            }
        };
        self.question = before;
        given
    }

    pub(super) fn pick(&mut self, picker: Picker) -> Option<Pick> {
        self.asked(Question::Pick(picker), |question, input| match (question, input) {
            (Question::Pick(picker), Input::Key(key)) => picker.key(&key),
            (Question::Pick(picker), Input::Paste(text)) => {
                picker.paste(&text);
                Answer::Open
            }
            _ => Answer::Open,
        })
    }

    /// The row picked from a short list; `None` for Esc.
    pub(super) fn choose(&mut self, title: &str, subtitle: &str, rows: &[(&str, &str)]) -> Option<usize> {
        let rows = rows.iter().map(|(label, detail)| (label.to_string(), detail.to_string())).collect();
        let picker = Picker { subtitle: subtitle.into(), filterable: false, ..Picker::new(title, rows) };
        match self.pick(picker)? {
            Pick::Row(at) => Some(at),
            _ => None,
        }
    }

    fn entry(&mut self, entry: Entry) -> Option<String> {
        self.asked(Question::Entry(entry), |question, input| match (question, input) {
            (Question::Entry(entry), Input::Key(key)) => entry.key(&key),
            (Question::Entry(entry), Input::Paste(text)) => {
                entry.paste(&text);
                Answer::Open
            }
            _ => Answer::Open,
        })
    }

    pub(super) fn ask(&mut self, title: &str, subtitle: &str, offered: &str) -> Option<String> {
        self.entry(Entry::new(title, subtitle, offered, false))
    }

    /// Something typed without being shown. It is returned and kept nowhere here.
    pub(super) fn secret(&mut self, title: &str, subtitle: &str) -> Option<String> {
        self.entry(Entry::new(title, subtitle, "", true))
    }

    /// Run `work` in a thread while the screen says what is being waited for. `None`: the person stopped waiting; the
    /// work is left to end by itself, unheard. `said`: what it says meanwhile.
    pub(super) fn wait<T: Send + 'static>(
        &mut self,
        label: &str,
        said: Option<inputs::Output>,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let (sender, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(work()));
        let before = self.question.replace(Question::Wait(Wait::new(label), said));
        let result = loop {
            match done.try_recv() {
                Ok(result) => break Some(result),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break None,
                Err(_) if self.gone => break None,
                Err(_) => {}
            }
            let Some(Input::Key(key)) = self.next_input() else { continue };
            use crossterm::event::{KeyCode, KeyModifiers};
            match (key.code, key.modifiers == KeyModifiers::CONTROL) {
                (KeyCode::Esc, _) | (KeyCode::Char('c' | 'd'), true) => break None,
                (KeyCode::Char('o'), true) => {
                    if let Some(Question::Wait(wait, _)) = &mut self.question {
                        wait.whole = !wait.whole;
                    }
                }
                _ => {}
            }
        };
        self.question = before;
        result
    }

    // ---- what a key asked for ------------------------------------------------------------------------------------------- //
    /// Returns whether the session is over.
    fn act(&mut self, act: Act) -> Result<bool> {
        match act {
            Act::Nothing => {}
            Act::Quit => return Ok(true),
            Act::Send(text) => {
                self.area.start("");
                if !text.trim().is_empty() && self.send(&text)? {
                    return Ok(true);
                }
                if !self.prefill.is_empty() {
                    let text = std::mem::take(&mut self.prefill);
                    self.area.give_back(&text);
                }
            }
            Act::Interrupt => self.interrupt(),
            Act::Rewind => {
                self.rewind()?;
                let text = std::mem::take(&mut self.prefill);
                self.area.start(&text);
            }
            Act::SearchSent => self.search_sent(),
            Act::PickModel => self.run_command("/model")?,
            Act::TakeBack => match self.take_back() {
                Some(text) => self.area.restore(&text),
                None => self.area.flash("The model has read it already", 2.0),
            },
            Act::PasteImage => {
                let most = self.most_image_bytes();
                self.area.paste_image(clipboard::image(), most);
            }
            Act::Edit => {
                let text = self.area.attached.expand_pastes(self.area.buffer.text());
                let mut edited = Ok(None);
                self.screen.lend(&mut || edited = editor::edit(&text));
                match edited {
                    Ok(Some(text)) => self.area.restore(&text),
                    Ok(None) => {}
                    Err(why) => self.area.flash(&why, 4.0),
                }
            }
            Act::Expand => self.expand(),
            Act::Redraw => self.screen.forget(),
            Act::Suspend => self.screen.suspend(),
            Act::Scroll(pages) => self.renderer.log.page(pages),
            Act::ToNewest => self.renderer.log.newest(),
            Act::ToMessage(step) => {
                if !self.renderer.log.to_message(step) && step < 0 {
                    self.area.flash("No earlier message of yours", 1.5);
                }
            }
            Act::Find { query, step } => self.area.found = self.renderer.log.search(&query, step),
            Act::EndFind => self.renderer.log.end_search(),
        }
        Ok(false)
    }

    /// Ctrl-O: every run of commands opens up to each command and its whole output, and folds again.
    fn expand(&mut self) {
        let on = !self.renderer.log.expanded();
        self.renderer.log.set_expanded(on);
        if on && self.hidden_steps > 0 && !self.busy() {
            self.draw_page(usize::MAX); // the earlier steps of a resumed session too
            self.area.flash("Showing every step and command · ctrl+o to fold the commands", 4.0);
        } else {
            let said = match on {
                true => "Showing every command and its output · ctrl+o to fold",
                false => "Commands folded · ctrl+o to show them",
            };
            self.area.flash(said, 4.0);
        }
    }

    /// Ctrl-R: what was sent, newest first; the pick goes in the input.
    fn search_sent(&mut self) {
        let mut sent: Vec<String> = Vec::new();
        for text in self.area.buffer.sent().iter().rev() {
            if !sent.contains(text) {
                sent.push(text.clone());
            }
        }
        if sent.is_empty() {
            return self.area.flash("Nothing sent yet", 1.5);
        }
        let rows = sent.iter().map(|text| {
            let more = text.lines().count().saturating_sub(1);
            let first: String = text.lines().next().unwrap_or_default().chars().take(200).collect();
            (first, if more > 0 { format!("+{more} lines") } else { String::new() })
        });
        let subtitle = "Type to filter · Enter puts it in the input".into();
        let picker = Picker { subtitle, ..Picker::new("Search what you sent", rows.collect()) };
        if let Some(Pick::Row(pick)) = self.pick(picker) {
            let left = self.area.attached.for_history(self.area.buffer.text());
            if left != sent[pick] {
                self.area.buffer.remember(&left); // replaced, not lost: ↑ brings it back
            }
            self.area.restore(&sent[pick]);
        }
    }

    pub(super) fn say(&mut self, text: &str, ink: Ink) {
        self.renderer.say(text, ink);
    }

    // ---- sending -------------------------------------------------------------------------------------------------------- //
    /// The `/` menu: this program's commands, then the ones that are messages: the person's, the project's when it is
    /// trusted, the skills by name, /init and /review.
    pub(super) fn menu(&self) -> Vec<(String, String)> {
        let taken: Vec<&str> = slash::all().map(|(name, _)| &name[1..]).collect();
        let own = usercommands::available(&self.home, &self.cwd, self.trusted(), &taken).into_iter().map(|c| {
            let skill = if matches!(c.kind, usercommands::Kind::Skill(_)) { " (skill)" } else { "" };
            (format!("/{}", c.name), c.description + skill)
        });
        slash::all().map(|(name, about)| (name.to_string(), about.to_string())).chain(own).collect()
    }

    /// Deal with what was typed. Returns whether it was /quit.
    pub(super) fn send(&mut self, text: &str) -> Result<bool> {
        let typed = text.trim();
        // a space first sends it to the model, whatever it is
        let literal = text.starts_with(char::is_whitespace);
        if !literal && typed.starts_with('!') {
            self.shell(typed)?;
            return Ok(false);
        }
        let name = typed.split_whitespace().next().filter(|name| !literal && name.starts_with('/')).unwrap_or_default();
        let known = slash::meant(name);
        if slash::all().any(|(command, _)| command == known) {
            let typed = format!("{known}{}", &typed[name.len()..]);
            if known == "/quit" {
                return Ok(true);
            }
            self.renderer.command(&typed);
            if self.busy() && !slash::WHILE_BUSY.contains(&known) {
                let said =
                    format!("{known} runs once the model is done; it is back in the input (esc stops the model)");
                self.say(&said, Ink::Dim);
                self.prefill = typed;
                return Ok(false);
            }
            if let Err(e) = self.command(&typed) {
                self.say(&format!("{known} failed: {e}"), Ink::Err);
            }
            return Ok(false);
        }
        let mut message = text.to_string();
        let letters = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c);
        if name.len() > 1 && name[1..].chars().all(letters) {
            let taken: Vec<&str> = slash::all().map(|(name, _)| &name[1..]).collect();
            match usercommands::expand(&self.home, &self.cwd, typed, self.trusted(), &taken) {
                Some(expanded) => message = expanded,
                None => {
                    let names: Vec<String> = self.menu().into_iter().map(|(name, _)| name).collect();
                    let near = close_matches(name, &names, 1, 0.6);
                    let meant = near.first().map(|near| format!(" Did you mean {near}?")).unwrap_or_default();
                    self.renderer.command(typed);
                    let said =
                        format!("No command {name}.{meant} /help lists them; a space first sends it to the model.");
                    self.say(&said, Ink::Warn);
                    self.prefill = typed.into(); // to correct: a guess put there, Enter would run it
                    return Ok(false);
                }
            }
        }
        if let Some((_, why)) = self.cli().filter(|_| !self.busy()).zip(self.credentials_problem()) {
            self.say(&why, Ink::Err);
            self.prefill = text.into();
            return Ok(false);
        }
        if !self.busy() && self.credentials_problem().is_some() {
            self.area.restore(text); // the message waits in the input while the person signs in
            if self.login()? {
                self.say("Your message is back in the input: Enter sends it.", Ink::Dim);
            }
            return Ok(false);
        }
        let sent = match self.cli() {
            None => self.area.attached.compose(&message, &self.cwd, self.most_image_bytes()),
            Some(cli) => match self.area.attached.by_path(&message) {
                Some(text) => Composed { text, ..Composed::default() },
                None => {
                    let said = format!(
                        "{} is sent text only: save the image from the clipboard as a file and name its path. Your \
                         message is back in the input.",
                        cli.label
                    );
                    self.renderer.notice(&said, Ink::Warn);
                    self.prefill = text.into();
                    return Ok(false);
                }
            },
        };
        if self.busy() {
            if !sent.images.is_empty() {
                let said =
                    "Images go with a new message once the model is done (esc stops it); your message is back in \
                            the input.";
                self.renderer.notice(said, Ink::Warn);
                self.prefill = text.into();
                return Ok(false);
            }
            self.queued.push(text.into());
            self.sent_as.insert(text.into(), sent.text.clone());
            self.control.queue_message(&sent.text, Vec::new());
            return Ok(false);
        }
        self.renderer.log.newest();
        self.renderer.user(typed, &sent.labels);
        for problem in &sent.problems {
            self.say(problem, Ink::Warn);
        }
        self.start_turn(sent.text, sent.images)?;
        Ok(false)
    }

    fn start_turn(&mut self, message: String, images: Vec<Vec<u8>>) -> Result<()> {
        let Some(mut agent) = self.agent.take() else { return Err("the model is working".into()) };
        self.control.reset();
        self.renderer.streamed = 0;
        let cli = agent.cfg["provider"].as_str().and_then(agentcli::by_id);
        if cli.is_some() {
            self.renderer.event("model_call", &Value::Null); // it tells of none of its own
        }
        self.denied = false;
        self.working = Some(Working { since: Instant::now(), stopping: false });
        // turns run meanwhile by another RustHand on this session come first
        let synced = agent.sync();
        (self.cfg, self.meta) = (agent.cfg.clone(), agent.meta.clone());
        let checkpoint = self
            .snaps
            .as_ref()
            .map(|snaps| turn::checkpoint(snaps, &self.dir, &self.records, agent.items.len(), &message));
        self.checkpoint = checkpoint.clone();
        // an agent program collects what there is to know about the folder by itself
        let context = (std::mem::take(&mut self.fresh) && cli.is_none()).then(|| {
            let (home, cwd, trusted) = (self.home.clone(), self.cwd.clone(), self.trusted());
            Box::new(move || home.context_block(&cwd, trusted)) as turn::Context
        });
        let (snaps, dir, said) = (self.snaps.clone(), self.dir.clone(), self.said.clone());
        let job = Job { message, images, context, checkpoint, snaps, dir, said, cli };
        let sender = self.sender.clone();
        std::thread::Builder::new().name("turn".into()).spawn(move || {
            let _ = sender.send(Msg::Ended(Box::new(turn::run(agent, synced, job))));
        })?;
        Ok(())
    }

    fn interrupt(&mut self) {
        if let Some(working) = &mut self.working {
            working.stopping = true;
            self.control.cancel();
        }
    }

    fn take_back(&mut self) -> Option<String> {
        let last = self.queued.last()?;
        if !self.control.unqueue(self.sent_as.get(last).unwrap_or(last)) {
            return None;
        }
        self.queued.pop()
    }

    // ---- what the agent says ------------------------------------------------------------------------------------------------ //
    fn observe(&mut self, kind: String, data: Value) {
        if kind == "delivered" && !self.queued.is_empty() {
            self.queued.remove(0);
        }
        if matches!(kind.as_str(), "model_call" | "tool_start" | "tool_end") && self.busy() {
            // the counters are saved after every call
            if let Ok(Some(meta)) = read_json(&self.dir.join(".state").join("meta.json")) {
                self.meta = meta;
            }
        }
        self.denied |= kind == "denied";
        if kind == "transcript_edit" {
            let first = self.held.is_none();
            if self.context_edited(&data, first) {
                self.held = Some(vec![(kind, data)]);
                return;
            }
        }
        match &mut self.held {
            Some(held) => held.push((kind, data)), // the stage is up: the log waits for its line
            None => self.renderer.event(&kind, &data),
        }
    }

    /// Until the next request reports real usage, the bar shows the runtime's estimate of the edited context. A move big
    /// enough to see plays on the stage (true), one at a time: a second edit meanwhile just moves the bar.
    fn context_edited(&mut self, data: &Value, play: bool) -> bool {
        let window = self.cfg()["context_window"].as_f64().filter(|w| *w > 0.0);
        let (Some(before), Some(window), Some(tokens)) = (self.share(), window, data["tokens_after_est"].as_f64())
        else {
            return false;
        };
        let after = (tokens / window).min(1.0);
        self.estimate = Some((after, self.meta()["last_context_tokens"].clone()));
        if !play || truthy(&data["viewed"]) || (after - before).abs() <= 0.005 {
            return false;
        }
        self.area.slam = Some(Slam::new(before, after, &export::edit_note(data), data["when"] != "between turns"));
        true
    }

    fn ended(&mut self, ended: Ended) {
        let Ended { mut agent, outcome, seconds, usage, .. } = ended;
        agent.notes.append(&mut self.told_next);
        self.agent = Some(agent);
        let stopping = self.working.take().is_some_and(|working| working.stopping);
        let mut fine = false;
        match outcome {
            Outcome::Interrupted => self.renderer.interrupted(),
            Outcome::Failed(why) | Outcome::Busy(why) => {
                self.renderer.settle(false);
                self.renderer.close_turn(rich(Ink::Err, why));
            }
            Outcome::Replied { status, summary } => {
                fine = matches!(status.as_str(), "replied" | "done");
                self.renderer.settle(true);
                self.renderer.close_line();
                self.undo_off();
                if fine {
                    self.renderer.worked(Some(seconds), &used(usage.as_ref()));
                } else {
                    let said = match status.as_str() {
                        "context_full" => format!(
                            "The conversation no longer fits: {summary}. /context opens the transcript so you can cut it \
                             down (the model's own edits work the same way), /new starts a fresh session, /model can \
                             switch to a model with a larger window."
                        ),
                        status => format!("{status}: {summary}"),
                    };
                    self.renderer.close_turn(rich(Ink::Err, said));
                }
                self.after_turn(&status, seconds, fine);
            }
        }
        if let Some(cli) = self.cli().filter(|_| self.denied) {
            self.renderer.notice(&format!("{} did not allow everything. {}", cli.label, cli.allow), Ink::Warn);
        }
        let left: Vec<String> = self.control.take_pending(None).into_iter().map(|(text, _)| text).collect();
        if fine && !stopping && !left.is_empty() {
            // sent after the model's last step: the next message, unless the person stopped the turn as it ended
            self.queued.clear();
            self.sent_as.clear();
            let message = left.join("\n\n");
            self.renderer.user(&message, &[]);
            if let Err(e) = self.start_turn(message, Vec::new()) {
                self.say(&e.to_string(), Ink::Err);
            }
        } else {
            self.return_pending(left);
        }
    }

    /// Said once: why there is no undo here.
    fn undo_off(&mut self) {
        let why = self.snaps.as_ref().and_then(|snaps| snaps.disabled());
        if let Some(why) = why.filter(|_| !std::mem::replace(&mut self.undo_warned, true)) {
            self.renderer.notice(&why, Ink::Warn);
        }
    }

    fn after_turn(&mut self, status: &str, seconds: f64, fine: bool) {
        let (home, dir, cwd) = (self.home.clone(), self.dir.clone(), self.cwd.clone());
        let id = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let about = json!({"session": id, "cwd": cwd.to_string_lossy(), "status": status,
            "elapsed_s": (seconds * 10.0).round() / 10.0});
        // one try per opened session: a failed one is not repeated
        let title = fine && titles::enabled(&home) && !std::mem::replace(&mut self.titled, true);
        std::thread::spawn(move || {
            hooks::run_event(&home.hooks("post_turn"), "post_turn", about, &cwd, false);
            if title {
                titles::auto_title(&home, &dir);
            }
        });
        let settings = self.home.load_settings();
        let notify = text(&settings, "notify").unwrap_or("bell");
        if seconds >= 30.0 && notify != "off" {
            match notify == "system" && cfg!(target_os = "macos") {
                true => {
                    let script = format!("display notification \"Turn ended: {status}\" with title \"RustHand\"");
                    std::thread::spawn(move || {
                        std::process::Command::new("osascript").args(["-e", &script]).output().map(drop)
                    });
                }
                false => self.screen.say("\x07"),
            }
        }
        let (used, window) = (self.meta()["last_context_tokens"].as_f64(), self.cfg()["context_window"].as_f64());
        let share = used.zip(window).filter(|(_, window)| *window > 0.0).map_or(0.0, |(used, window)| used / window);
        if share >= 0.85 && status != "context_full" {
            let said = format!(
                "The context is {:.0}% full. The model sees this too and can trim its transcript; /context lets you do it.",
                share * 100.0
            );
            self.renderer.notice(&said, Ink::Warn);
        }
    }

    /// A failed or stopped turn must leave no invisible messages for the next request: they go back into the input,
    /// before what is typed there.
    fn return_pending(&mut self, left: Vec<String>) {
        let mut queued = std::mem::take(&mut self.queued);
        let sent_as = std::mem::take(&mut self.sent_as);
        let as_typed = |message: String| {
            let at = queued.iter().position(|text| sent_as.get(text).unwrap_or(text) == &message);
            at.map_or(message, |at| queued.remove(at))
        };
        let restored: Vec<String> = left.into_iter().map(as_typed).collect();
        if restored.is_empty() {
            return;
        }
        let first = |text: &String| text.lines().next().unwrap_or_default().chars().take(60).collect::<String>();
        let firsts: Vec<String> = restored.iter().map(first).collect();
        self.say(&format!("Not sent: {} · back in the input", firsts.join(" / ")), Ink::Dim);
        self.area.give_back(&restored.join("\n\n"));
    }

    // ---- !command -------------------------------------------------------------------------------------------------------- //
    /// `!command` runs in the person's shell and the model gets the output with their next message; `!!command` only
    /// runs. It has no keyboard: an editor or a password prompt waits until Esc.
    fn shell(&mut self, typed: &str) -> Result<()> {
        let share = !typed.starts_with("!!");
        let command = typed.trim_start_matches('!').trim().to_string();
        if command.is_empty() {
            return Ok(());
        }
        let most = self.cfg()["tool_output_max_chars"].as_u64().unwrap_or(40_000) as usize;
        let output = inputs::Output::default();
        let killer: Arc<Mutex<Option<Killer>>> = Arc::default();
        let first: String = command.lines().next().unwrap_or_default().chars().take(60).collect();
        let (cwd, said, started, line) = (self.cwd.clone(), output.clone(), killer.clone(), command.clone());
        let ran = self.wait(&format!("Running {}", fit(&first, 48)), Some(output), move || {
            let start = |killer| *started.lock().unwrap_or_else(|e| e.into_inner()) = Some(killer);
            inputs::run_shell(&line, &cwd, most, start, &said)
        });
        let (code, output) = match ran {
            Some(Ok(ran)) => ran,
            Some(Err(e)) => {
                self.renderer.notice(&format!("{first}: {e}"), Ink::Err);
                return Ok(());
            }
            None => {
                if let Some(killer) = &*killer.lock().unwrap_or_else(|e| e.into_inner()) {
                    killer.kill();
                }
                self.renderer.notice(&format!("stopped: {first}"), Ink::Warn);
                return Ok(());
            }
        };
        self.renderer.shell(&command, code, &output);
        if !share {
            return Ok(());
        }
        let shared = format!("I ran this command myself:\n$ {command}\n{}\n[exit {code}]", output.trim_end());
        let cli = self.cli().is_some();
        let later = match self.agent.as_mut() {
            Some(agent) if cli => {
                agent.notes.push(shared);
                "with your next message"
            }
            None if cli => {
                self.told_next.push(shared);
                "with your next message"
            }
            Some(agent) => {
                agent.add_user_context(&shared)?;
                "with your next message"
            }
            None => {
                self.control.queue_message(&shared, Vec::new());
                "at its next step"
            }
        };
        self.say(&format!("The model will see this output {later} (!! runs without sharing)."), Ink::Dim);
        Ok(())
    }
}

/// Whether the cost is what the use would have cost, and not what is paid.
pub(super) fn at_api_prices(meta: &Value) -> bool {
    meta["auth"].as_str().is_some_and(|auth| auth == "chatgpt" || agentcli::by_id(auth).is_some())
}

/// What an agent program says a turn used, as the end of the turn's receipt.
fn used(usage: Option<&Usage>) -> String {
    let Some(usage) = usage else { return String::new() };
    let mut said = String::new();
    if let (Some(input), Some(output)) = (usage.input, usage.output) {
        said += &format!(" · {} in · {} out", short_count(input as f64), short_count(output as f64));
    }
    if let Some(cost) = usage.cost {
        said += &format!(" · ≈${cost:.2} at API prices");
    }
    said
}

/// Who a session talks to, by host name.
pub(super) fn host_of(api_base: &Value) -> String {
    let host = rusthand_runtime::errors::url_host(api_base.as_str().unwrap_or_default());
    if host.is_empty() {
        "the server".into()
    } else {
        host
    }
}

/// The `most` choices nearest to `word`, the best first, that are at least `alike` (0 to 1).
pub(super) fn close_matches(word: &str, choices: &[String], most: usize, alike: f64) -> Vec<String> {
    let word: Vec<char> = word.to_lowercase().chars().collect();
    let score = |choice: &String| {
        let other: Vec<char> = choice.to_lowercase().chars().collect();
        // letters in common and in order, against all there are
        let mut row = vec![0usize; other.len() + 1];
        for a in &word {
            let mut before = 0;
            for (i, b) in other.iter().enumerate() {
                let above = row[i + 1];
                row[i + 1] = if a == b { before + 1 } else { above.max(row[i]) };
                before = above;
            }
        }
        2.0 * row[other.len()] as f64 / (word.len() + other.len()).max(1) as f64
    };
    let mut found: Vec<(f64, &String)> = choices.iter().map(|c| (score(c), c)).filter(|(s, _)| *s >= alike).collect();
    found.sort_by(|a, b| b.0.total_cmp(&a.0));
    found.into_iter().take(most).map(|(_, choice)| choice.clone()).collect()
}

pub(super) fn two(ink: Ink, first: impl Into<String>, second: impl Into<String>) -> (Rich, Rich) {
    (rich(ink, first), rich(Ink::Dim, second))
}
