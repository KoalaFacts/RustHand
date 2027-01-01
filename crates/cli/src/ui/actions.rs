//! The slash commands of the interactive session, but for signing in and going back.

use super::area::{shortcut_rows, SHORTCUTS};
use super::ask::{ago, Pick, Picker, Row};
use super::changes;
use super::render::{paragraph, Thinking};
use super::repl::{at_api_prices, close_matches, host_of, two, Repl};
use super::rich::{grid, rich, Ink, Rich};
use super::text::{fit, span, width, Line, Style};
use super::theme::{self, THEMES};
use super::turn::records_in;
use super::{editor, slash};
use crate::agentcli::{self, AgentCli};
use crate::commands::discovery_error;
use crate::context::short_path;
use crate::export;
use crate::inputs::FileIndex;
use crate::mcp;
use crate::session::{set_title, Info, Kept, Result};
use crate::settings::{address, gateway_route, provider_of, text, Config, Home};
use rusthand_runtime::auth::{api_key, USAGE_URL};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::providers::{convert::format_name, ANTHROPIC, CHAT, COPILOT, RESPONSES};
use rusthand_runtime::util::{commas, py_str, read_json, truthy, write_json};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

impl Repl {
    /// Run a command as if it was typed.
    pub(super) fn run_command(&mut self, command: &str) -> Result<()> {
        self.renderer.command(command);
        if let Err(e) = self.command(command) {
            self.say(&format!("{command} failed: {e}"), Ink::Err);
        }
        Ok(())
    }

    pub(super) fn command(&mut self, typed: &str) -> Result<()> {
        let (name, argument) = typed.split_once(char::is_whitespace).unwrap_or((typed, ""));
        let argument = argument.trim();
        if let Some(said) = self.cli().and_then(|cli| not_with(cli, name)) {
            self.say(&said, Ink::Dim);
            return Ok(());
        }
        match name {
            "/help" => self.help(),
            "/status" => self.status()?,
            "/usage" => self.usage(),
            "/model" => self.pick_model(argument)?,
            "/effort" => self.pick_effort(argument)?,
            "/thinking" => self.pick_thinking(argument)?,
            "/theme" => self.pick_theme(argument)?,
            "/vim" => {
                let on = toggled(argument, self.area.vim());
                self.area.set_vim(on);
                self.home.save_setting("editor_mode", if on { "vim" } else { "emacs" }.into())?;
                let said = match on {
                    true => {
                        "Vim keys in the input: Esc for normal mode (Esc there stops the model), i to type again. /vim \
                         turns them off."
                    }
                    false => "The usual keys in the input again.",
                };
                self.say(said, Ink::Dim);
            }
            "/mouse" => {
                let on = toggled(argument, self.mouse_on());
                self.set_mouse(on);
                self.home.save_setting("mouse", on.into())?;
                let said = match on {
                    true => {
                        "Mouse on: the wheel scrolls the conversation and a drag copies (with Shift or Option it selects \
                         as the terminal does). /mouse turns it off."
                    }
                    false => "Mouse off: select and copy as the terminal does; PgUp and PgDn scroll. /mouse turns it on.",
                };
                self.say(said, Ink::Dim);
            }
            "/context" => self.edit_context()?,
            "/skills" => self.skills(),
            "/new" => {
                // the folder's own instructions stay in or out as they were
                let kept = self.cfg()["project_instructions"].clone();
                self.overrides.insert("project_instructions".into(), kept);
                let dir = self.new_session();
                self.overrides.shift_remove("project_instructions");
                self.switch_to(&dir?)?;
                let id = self.id();
                self.say(&format!("New session {id}"), Ink::Dim);
            }
            "/fork" => self.fork()?,
            "/resume" => self.resume()?,
            "/rename" if argument.is_empty() => self.say("Usage: /rename <title>", Ink::Dim),
            "/rename" => {
                set_title(&self.dir, argument)?;
                self.say(&format!("Renamed: {argument}"), Ink::Dim);
            }
            "/export" => self.export(argument)?,
            "/copy" => self.copy_reply(argument),
            "/diff" => self.diff(argument)?,
            "/undo" => self.undo()?,
            "/login" => drop(self.login()?),
            "/logout" => self.logout()?,
            "/mcp" => self.mcp(argument),
            _ => {}
        }
        Ok(())
    }

    fn id(&self) -> String {
        self.dir.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    // ---- what there is ------------------------------------------------------------------------------------------------ //
    /// The commands by what they are for, then the keys in as many columns as the width takes.
    fn help(&mut self) {
        self.renderer.show(|look| {
            let p = look.p;
            let title = |text: &str| vec![span(Style::PLAIN.bold(), text)];
            let mut rows: Vec<Line> = Vec::new();
            let name = slash::all().map(|(name, _)| width(name)).max().unwrap_or(0);
            for (group, commands) in slash::GROUPS {
                rows.push(title(group));
                let of = |(command, about): &(&str, &str)| two(Ink::Accent, format!("  {command:<name$}"), *about);
                rows.extend(grid(&commands.iter().map(of).collect::<Vec<_>>(), 2, look.columns, p));
                rows.push(Vec::new());
            }
            rows.push(title("Keys"));
            let mut keys = SHORTCUTS.to_vec();
            keys.extend([("\\ enter", "new line"), ("?", "these keys")]);
            rows.extend(shortcut_rows(&keys, look.columns, p));
            rows
        });
    }

    /// What signs this session's requests, in a few words.
    pub(super) fn account(&self) -> String {
        account(&self.home, &self.config(), self.meta())
    }

    fn key_text(&self, name: &str) -> String {
        key_text(&self.home, name)
    }

    /// Every credential there is, by name only; the one this session signs with is marked.
    pub(super) fn credentials(&self) -> Result<Vec<String>> {
        let store = self.home.store();
        let config = self.config();
        let plan = self.meta()["auth"] == "chatgpt" || self.home.uses_plan(&config);
        let used = |on: bool| if on { " (in use)" } else { "" };
        let mut found = Vec::new();
        if let Some(account) = store.active()?.filter(|account| truthy(&account["refresh_token"])) {
            let name = account["email"].as_str().or(account["subject"].as_str()).unwrap_or("unknown");
            let off = if truthy(&account["plan_usage"]) { "" } else { ", plan usage not enabled" };
            found.push(format!("ChatGPT sign-in ({name}){off}{}", used(plan)));
        }
        let saved = store.api_keys();
        let mut names: Vec<&str> = crate::services::SERVICES.iter().map(|s| s.api_key_env).collect();
        names.extend(saved.keys().map(String::as_str));
        names.sort_unstable();
        names.dedup();
        let own = text(&config, "api_key_env").unwrap_or_default();
        let keys = names.into_iter().map(|name| (name, self.key_text(name))).filter(|(_, said)| !said.is_empty());
        found.extend(keys.map(|(name, said)| format!("{said}{}", used(name == own && !plan))));
        Ok(found)
    }

    fn tokens(&self) -> String {
        let count = |key: &str| self.meta()[key].as_i64().unwrap_or(0);
        let (sent, cached) = (count("input_tokens"), count("cached_tokens"));
        let cached = match sent > 0 {
            true => format!(" ({:.0}% cached)", 100.0 * cached as f64 / sent as f64),
            false => String::new(),
        };
        let cost = Some(self.cost(true)).filter(|cost| !cost.is_empty()).map(|cost| format!(" · {cost}"));
        let cost = cost.unwrap_or_default();
        format!("in {}{cached} · out {}{cost}", commas(sent), commas(count("output_tokens")))
    }

    fn status(&mut self) -> Result<()> {
        let count = |key: &str| self.meta()[key].as_i64().unwrap_or(0);
        if self.cli().is_some() {
            let plain = |name: &str, what: String| (rich(Ink::Dim, name), rich(Ink::Plain, what));
            let rows = vec![
                plain("Model", self.model()),
                plain("Account", self.account()),
                plain("This session", format!("messages {} · tool calls {}", count("turn"), count("tool_calls"))),
                plain("Tokens", self.tokens()),
                plain("Its session", py_str(self.meta().get("cli_session").unwrap_or(&json!("not started yet")))),
                plain("Session", short_path(&self.dir)),
            ];
            self.renderer.show(move |look| grid(&rows, 3, look.columns, look.p));
            return Ok(());
        }
        let config = self.config();
        let used = count("last_context_tokens");
        let context = match self.cfg()["context_window"].as_i64().filter(|w| *w > 0) {
            Some(window) => {
                format!("{} tokens of {} ({:.0}%)", commas(used), commas(window), 100.0 * used as f64 / window as f64)
            }
            None => format!("{} tokens", commas(used)),
        };
        let credentials = self.credentials()?.join(" · ");
        let skills = self.home.skills(&self.cwd, self.trusted()).len();
        let servers = mcp::servers(&self.home.load_settings()).len();
        let plain = |name: &str, what: String| (rich(Ink::Dim, name), rich(Ink::Plain, what));
        let rows = vec![
            plain("Model", format!("{} · {}", self.model(), provider_of(&config))),
            plain("Account", self.account()),
            match credentials.is_empty() {
                true => (rich(Ink::Dim, "Credentials"), rich(Ink::Warn, "none: /login")),
                false => plain("Credentials", credentials),
            },
            plain("Context", context),
            plain(
                "This session",
                format!(
                    "model calls {} · tool calls {} · context edits {}",
                    count("model_calls"),
                    count("tool_calls"),
                    count("transcript_edits")
                ),
            ),
            plain("Tokens", self.tokens()),
            plain(
                "Extras",
                format!(
                    "{servers} MCP server{} (/mcp) · {skills} skill{} (/skills)",
                    if servers == 1 { "" } else { "s" },
                    if skills == 1 { "" } else { "s" }
                ),
            ),
            plain("Session", short_path(&self.dir)),
        ];
        self.renderer.show(move |look| grid(&rows, 3, look.columns, look.p));
        Ok(())
    }

    fn usage(&mut self) {
        let (key, what) = if self.cli().is_some() { ("turn", "message") } else { ("model_calls", "model call") };
        let calls = self.meta()[key].as_i64().unwrap_or(0);
        let said = format!("This session: {calls} {what}{} · {}", if calls == 1 { "" } else { "s" }, self.tokens());
        self.say(&said, Ink::Plain);
        if self.meta()["auth"] == "chatgpt" {
            self.say(&format!("Your ChatGPT plan's usage: {USAGE_URL}"), Ink::Dim);
            // the plan's limits are ChatGPT's to show
        }
    }

    fn skills(&mut self) {
        let skills = self.home.skills(&self.cwd, self.trusted());
        if skills.is_empty() {
            return self.say(&format!("No skills: `{COMMAND} skills` says where they go."), Ink::Dim);
        }
        let rows: Vec<(Rich, Rich)> =
            skills.into_iter().map(|skill| two(Ink::Accent, skill.name, skill.description)).collect();
        self.renderer.show(move |look| grid(&rows, 2, look.columns, look.p));
    }

    /// The person's MCP servers; one of them, asked for its tools. Looking only: the model reaches a server from bash, and
    /// servers are added and removed with `rusthand mcp`.
    fn mcp(&mut self, named: &str) {
        let servers = mcp::servers(&self.home.load_settings());
        if servers.is_empty() {
            let said = format!(
                "No MCP servers. Add one from a shell: `{COMMAND} mcp add NAME -- COMMAND [ARGS...]` or `{COMMAND} mcp \
                 add NAME --url URL`."
            );
            return self.say(&said, Ink::Dim);
        }
        let names: Vec<&String> = servers.keys().collect();
        let name = if !named.is_empty() {
            named.to_string()
        } else {
            let subtitle = format!(
                "Enter asks a server for its tools. The model reaches them from bash ({COMMAND} mcp tools, {COMMAND} mcp \
                 call)."
            );
            let rows = servers.iter().map(|(name, spec)| (name.clone(), mcp::describe(spec))).collect();
            match self.pick(Picker { subtitle, ..Picker::new("MCP servers", rows) }) {
                Some(Pick::Row(at)) => names[at].clone(),
                _ => return,
            }
        };
        let Some(spec) = servers.get(&name).cloned() else {
            let all = names.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", ");
            return self.say(&format!("No MCP server is called '{name}'; there are: {all}."), Ink::Err);
        };
        let about = mcp::describe(&spec);
        let (home, server) = (self.home.clone(), name.clone());
        let asked = self.wait(&format!("Asking {name} for its tools"), None, move || {
            mcp::open(&home, &server, &spec, Duration::from_secs(30)).and_then(|mut client| client.tools())
        });
        let tools = match asked {
            None => return,
            Some(Err(e)) => return self.say(&format!("{name}: {e}"), Ink::Err),
            Some(Ok(tools)) => tools,
        };
        let count = format!(" · {about} · {} tool{}", tools.len(), if tools.len() == 1 { "" } else { "s" });
        let head: Rich = vec![(Ink::Bold, name), (Ink::Dim, count)];
        let first = |tool: &Value| {
            let about = tool["description"].as_str().unwrap_or_default().trim();
            two(Ink::Accent, py_str(&tool["name"]), about.lines().next().unwrap_or_default())
        };
        let rows: Vec<(Rich, Rich)> = tools.iter().map(first).collect();
        self.renderer.show(move |look| [paragraph(&head, look), grid(&rows, 2, look.columns, look.p)].concat());
    }

    // ---- settings ----------------------------------------------------------------------------------------------------- //
    fn set_session(&mut self, key: &str, value: Value) -> Result<()> {
        let path = self.dir.join("config.json");
        self.agent()?.cfg[key] = value.clone();
        let mut config = read_json(&path)?.filter(Value::is_object).unwrap_or_else(|| json!({}));
        config[key] = value;
        write_json(&path, &config)?;
        Ok(())
    }

    /// For this session and new ones.
    fn set_default(&mut self, key: &str, value: Value) -> Result<()> {
        self.set_session(key, value.clone())?;
        self.home.save_session_setting(&self.config(), key, value.clone())?;
        if let Some(given) = self.overrides.get_mut(key) {
            *given = value; // picked since --model or --effort: /new keeps the pick
        }
        Ok(())
    }

    /// The models to pick from: the list saved for the connection, else the service's, fetched once.
    fn listed_models(&mut self) -> Vec<String> {
        let config = self.config();
        if let Some(saved) = self.home.saved_models(&config) {
            return saved;
        }
        let key = format!("{} {}", provider_of(&config), text(&config, "api_base").unwrap_or_default());
        if let Some(known) = self.models.get(&key) {
            return known.clone();
        }
        let home = self.home.clone();
        match self.wait("Listing the models", None, move || fetch_models(&home, &config)) {
            Some(Ok(models)) => {
                self.models.insert(key, models.clone());
                models
            }
            Some(Err(why)) => {
                self.say(&why, Ink::Err);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// The model or the effort of an agent program: it is passed on as it is, and the program says what it does not take.
    fn pass_on(&mut self, cli: &AgentCli, key: &str, what: &str, named: &str) -> Result<()> {
        if named.contains(|c: char| c.is_whitespace() || c.is_control()) {
            self.say(&format!("A {what} is one word."), Ink::Err);
            return Ok(());
        }
        if !named.is_empty() {
            let value = if named == "default" { Value::Null } else { named.into() };
            self.set_default(key, value)?;
        }
        let now = self.cfg()[key].as_str().map_or_else(|| format!("{}'s own default", cli.label), String::from);
        let name = if key == "model" { "/model" } else { "/effort" };
        let said = format!(
            "{}{}: {now} · {name} NAME passes another to {}, which checks it with your next message; {name} default \
             leaves it to {}",
            what[..1].to_uppercase(),
            &what[1..],
            cli.label,
            cli.label
        );
        self.say(&said, Ink::Plain);
        Ok(())
    }

    fn pick_model(&mut self, named: &str) -> Result<()> {
        if let Some(cli) = self.cli() {
            return self.pass_on(cli, "model", "model", named);
        }
        let current = py_str(&self.cfg()["model"]);
        let mut model = named.to_string();
        if named.is_empty() {
            let known = self.listed_models();
            if known.is_empty() {
                self.say("/model NAME switches to another model.", Ink::Dim);
            } else {
                let rows = known.iter().map(|m| (m.clone(), if *m == current { "current" } else { "" }.into()));
                let picker = Picker {
                    at: known.iter().position(|m| *m == current).unwrap_or(0),
                    subtitle: "Used for this session and new ones · type a name the list does not have to use it"
                        .into(),
                    typed: Some(("Use “{}”", "a name the service did not list")),
                    ..Picker::new("Model", rows.collect())
                };
                model = match self.pick(picker) {
                    Some(Pick::Row(at)) => known[at].clone(),
                    Some(Pick::Typed(name)) => name, // asked for as it is: not asked about again
                    _ => String::new(),
                };
            }
        } else if named != current {
            // a typo taken as it is would be the default of new sessions, and the next call would fail
            let known = self.listed_models();
            if !known.is_empty() && !known.iter().any(|m| m == named) {
                let near = close_matches(named, &known, 3, 0.4);
                let mut rows: Vec<Row> = near.iter().map(|m| (m.clone(), String::new())).collect();
                rows.push((format!("Use {named} anyway"), "the service did not list it".into()));
                rows.push((format!("Keep {current}"), String::new()));
                let subtitle = if near.is_empty() { "" } else { "Did you mean one of these?" }.into();
                let picker =
                    Picker { subtitle, ..Picker::new(&format!("{named} is not a model this service lists"), rows) };
                model = match self.pick(picker) {
                    Some(Pick::Row(at)) if at < near.len() => near[at].clone(),
                    Some(Pick::Row(at)) if at == near.len() => named.into(),
                    _ => String::new(),
                };
            }
        }
        if !model.is_empty() {
            self.switch_model(&model)?;
        }
        let model = py_str(&self.cfg()["model"]);
        self.say(&format!("Model: {model}"), Ink::Plain);
        Ok(())
    }

    fn switch_model(&mut self, model: &str) -> Result<()> {
        let gateway = self.cfg()["gateway"].clone();
        if truthy(&gateway) {
            // another API may serve the model, e.g. Claude after GPT: the transcript changes its format
            let route = gateway_route(model, &gateway);
            let provider = provider_of(&route).to_string();
            let agent = self.agent()?;
            if provider != agent.provider.name() {
                let had = !agent.items.is_empty();
                if let Err(why) = agent.switch_api(model, &provider, &route.clone().into()) {
                    self.say(&why, Ink::Err);
                    return Ok(());
                }
                for (key, value) in route {
                    self.set_session(&key, value)?;
                }
                if had {
                    let said = format!(
                        "Switched to the {} API; the transcript was converted and earlier reasoning left out.",
                        format_name(&provider)
                    );
                    self.say(&said, Ink::Dim);
                }
            }
        }
        let effort = self.cfg()["reasoning_effort"].clone();
        self.set_default("model", model.into())?;
        for (key, value) in self.home.model_changes(&self.config(), model) {
            self.set_session(&key, value)?;
        }
        self.renderer.server = host_of(&self.cfg()["api_base"]);
        let offered = self.home.model_efforts(&self.config(), model);
        let now = self.cfg()["reasoning_effort"].clone();
        if now != effort && !offered.is_empty() {
            let said = format!(
                "Reasoning effort: {} → {} ({model} takes {})",
                effort_label(&py_str(&effort), &offered),
                effort_label(&py_str(&now), &offered),
                efforts_text(&offered)
            );
            self.say(&said, Ink::Dim);
        }
        Ok(())
    }

    fn pick_effort(&mut self, named: &str) -> Result<()> {
        if let Some(cli) = self.cli() {
            return self.pass_on(cli, "reasoning_effort", "reasoning effort", named);
        }
        let model = py_str(&self.cfg()["model"]);
        let offered = self.home.model_efforts(&self.config(), &model);
        if offered.is_empty() {
            self.say(&format!("The reasoning effort of {model} cannot be set."), Ink::Dim);
            return Ok(());
        }
        let current = py_str(&self.cfg()["reasoning_effort"]);
        // by the names the picker shows
        let mut effort = offered.iter().find(|e| *e == named || effort_label(e, &offered) == named).cloned();
        if named.is_empty() {
            let rows = offered
                .iter()
                .map(|e| (effort_label(e, &offered), if *e == current { "current" } else { "" }.to_string()));
            let at = offered.iter().position(|e| *e == current).unwrap_or(0);
            let picker = Picker { at, filterable: false, ..Picker::new("Reasoning effort", rows.collect()) };
            effort = match self.pick(picker) {
                Some(Pick::Row(at)) => Some(offered[at].clone()),
                _ => None,
            };
        } else if effort.is_none() {
            self.say(&format!("{model} takes the effort {}", efforts_text(&offered)), Ink::Err);
        }
        if let Some(effort) = effort {
            self.set_default("reasoning_effort", effort.into())?;
        }
        let now = effort_label(&py_str(&self.cfg()["reasoning_effort"]), &offered);
        self.say(&format!("Reasoning effort: {now}"), Ink::Plain);
        Ok(())
    }

    fn pick_thinking(&mut self, named: &str) -> Result<()> {
        let mut mode = Thinking::named(named);
        if named.is_empty() {
            let about = |mode| match mode {
                Thinking::Titles => "not in the conversation, only while a step is under way (the default)",
                Thinking::Full => "each step's whole summary in the conversation",
                Thinking::Off => "nothing anywhere",
            };
            let rows = Thinking::ALL.iter().map(|(mode, name)| (name.to_string(), about(*mode).to_string()));
            let at = Thinking::ALL.iter().position(|(mode, _)| *mode == self.renderer.thinking).unwrap_or(0);
            let picker = Picker { at, filterable: false, ..Picker::new("Reasoning summaries", rows.collect()) };
            if let Some(Pick::Row(at)) = self.pick(picker) {
                mode = Some(Thinking::ALL[at].0);
            }
        } else if mode.is_none() {
            self.say("use one of: titles, full, off", Ink::Err);
        }
        let mode = mode.unwrap_or(self.renderer.thinking);
        self.renderer.thinking = mode;
        let name = Thinking::ALL.iter().find(|(m, _)| *m == mode).map_or("titles", |(_, name)| name);
        self.home.save_setting("show_thinking", name.into())?;
        self.say(&format!("Reasoning summaries: {name} (the full text is always kept in the transcript)"), Ink::Plain);
        Ok(())
    }

    fn pick_theme(&mut self, named: &str) -> Result<()> {
        let current = THEMES.iter().position(|name| *name == self.theme_setting).unwrap_or(0);
        let mut picked = THEMES.iter().position(|name| *name == named);
        if named.is_empty() {
            let row = |(i, name): (usize, &&str)| {
                let about = [
                    if i == current { "current" } else { "" },
                    if i == 0 { "follow the terminal's appearance; /theme auto asks for it again" } else { "" },
                ];
                (name.to_string(), about.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "))
            };
            let rows = THEMES.iter().enumerate().map(row).collect();
            let picker = Picker { at: current, filterable: false, ..Picker::new("Theme", rows) };
            if let Some(Pick::Row(at)) = self.pick(picker) {
                picked = Some(at);
            }
        } else if picked.is_none() {
            self.say(&format!("/theme takes one of: {}", THEMES.join(", ")), Ink::Err);
        }
        if let Some(name) = picked.map(|at| THEMES[at]) {
            self.theme_setting = name.into();
            self.home.save_setting("theme", name.into())?;
            if let Some(palette) = theme::named(name) {
                self.renderer.log.set_palette(palette);
            }
            self.follow_terminal(name == "auto");
        }
        self.say(&format!("Theme: {}", THEMES[picked.unwrap_or(current)]), Ink::Plain);
        Ok(())
    }

    // ---- the conversation ------------------------------------------------------------------------------------------------ //
    fn edit_context(&mut self) -> Result<()> {
        let path = self.dir.join("transcript.json");
        let read = || std::fs::read(&path).unwrap_or_default();
        let before = read();
        let mut done = Ok(true);
        self.screen.lend(&mut || done = editor::edit_file(&path));
        done?;
        let said = match read() == before {
            true => "The context is unchanged.",
            false => "Your edits are sent with the next message (an invalid edit is reported and ignored).",
        };
        self.say(said, Ink::Dim);
        Ok(())
    }

    fn export(&mut self, argument: &str) -> Result<()> {
        let path = match argument.strip_prefix("~/").or_else(|| argument.strip_prefix("~\\").filter(|_| cfg!(windows)))
        {
            Some(rest) => rusthand_runtime::brand::user_home().join(rest),
            None if argument.is_empty() => self.cwd.join(format!("{COMMAND}-{}.html", self.id())),
            None => self.cwd.join(argument),
        };
        let ending = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
        let page = match ending.as_str() {
            "md" | "markdown" => export::markdown(&self.dir),
            _ => export::html(&self.dir),
        };
        std::fs::write(&path, page).map_err(|e| format!("{}: {e}", path.display()))?;
        self.renderer.info(vec![(Ink::Plain, "Saved ".into()), (Ink::Accent, short_path(&path))]);
        Ok(())
    }

    /// /copy: the model's last reply; /copy N: the Nth from the end; /copy code: a code block of it.
    fn copy_reply(&mut self, argument: &str) {
        let (what, rest) = argument.split_once(' ').unwrap_or((argument, ""));
        let code = what == "code";
        let number = if code { rest.trim() } else { what };
        let Ok(n) = (if number.is_empty() { Ok(1) } else { number.parse::<usize>() }) else {
            return self.say("Use /copy, /copy N (the Nth reply from the end) or /copy code.", Ink::Err);
        };
        let said = |entry: &Value| {
            let key = if entry["kind"] == "assistant" { "text" } else { "summary" };
            let text = entry[key].as_str().filter(|text| !text.trim().is_empty())?;
            matches!(entry["kind"].as_str(), Some("assistant" | "finish")).then(|| text.to_string())
        };
        let replies: Vec<String> = export::timeline(&self.dir).iter().filter_map(said).collect();
        if replies.is_empty() {
            return self.say("No reply to copy yet.", Ink::Dim);
        }
        let Some(reply) = n.checked_sub(1).and_then(|n| replies.iter().rev().nth(n)) else {
            let one = replies.len() == 1;
            let (are, ies) = if one { ("is", "y") } else { ("are", "ies") };
            return self.say(&format!("There {are} {} repl{ies} to copy from.", replies.len()), Ink::Dim);
        };
        let (mut text, mut which) = (reply.clone(), "last reply".to_string());
        if n > 1 {
            which = format!("reply {n} from the end");
        }
        if code {
            let blocks = code_blocks(reply);
            let at = match blocks.len() {
                0 => return self.say(&format!("No code block in the model's {which}."), Ink::Dim),
                1 => 0,
                _ => {
                    let row = |(language, code): &(String, String)| {
                        let language = if language.is_empty() { "text" } else { language };
                        let first = fit(code.trim().lines().next().unwrap_or_default(), 70);
                        (first, format!("{language} · {} lines", code.lines().count()))
                    };
                    let subtitle = format!("From the model's {which}");
                    let rows = blocks.iter().map(row).collect();
                    match self.pick(Picker { subtitle, ..Picker::new("Copy which code block?", rows) }) {
                        Some(Pick::Row(at)) => at,
                        _ => return,
                    }
                }
            };
            text.clone_from(&blocks[at].1);
            which = format!("code block from the {which}");
        }
        self.copy(&text);
        let count = commas(text.chars().count() as i64);
        self.say(&format!("Copied the model's {which} ({count} characters)."), Ink::Ok);
    }

    /// What the files changed since the last message, or since the first one this session still has a checkpoint for.
    fn diff(&mut self, argument: &str) -> Result<()> {
        let Some(snaps) = self.snaps.clone() else { return Ok(()) };
        if !self.settle_checkpoint() {
            return Ok(());
        }
        if let Some(why) = snaps.disabled() {
            self.say(&why.replace("undo is off", "there are no file checkpoints"), Ink::Warn);
            return Ok(());
        }
        let entries = snaps.entries();
        let every = argument == "all" || argument.starts_with("all ");
        let path = if every { argument[3..].trim() } else { argument }.to_string();
        let Some(base) = (if every { entries.first() } else { entries.last() }) else {
            self.say("Nothing to compare with yet: the files are recorded when you send a message.", Ink::Dim);
            return Ok(());
        };
        let found = snaps.hurried().diff(&base.commit, None, 10_000_000, &path)?;
        let several = entries.len() > 1;
        let which = if every && several { "your first message" } else { "your last message" };
        let mut since = format!("since {which}, “{}”", fit(&base.label, 50));
        if !every && several {
            since += " (/diff all: the whole session)";
        }
        if found.files.is_empty() {
            let end = if path.is_empty() { ".".into() } else { format!(" in {path}.") };
            self.say(&format!("No file changes {since}{end}"), Ink::Dim);
            return Ok(());
        }
        self.renderer.show(move |look| changes::view(&found.files, &found.patch, &since, look));
        Ok(())
    }

    // ---- other sessions --------------------------------------------------------------------------------------------------- //
    /// Another session on the screen: the last one's conversation goes, this one's comes.
    pub(super) fn switch_to(&mut self, dir: &Path) -> Result<()> {
        self.open(dir)?;
        self.area.attached = Default::default();
        self.page();
        Ok(())
    }

    /// This conversation, up to now, copied into a new session that goes on from here. The files are not copied: both
    /// sessions work on the folder.
    fn fork(&mut self) -> Result<()> {
        if !self.settle_checkpoint() {
            return Ok(());
        }
        let items = self.agent()?.items.clone();
        if items.is_empty() {
            self.say("Nothing to fork yet: send a message first.", Ink::Dim);
            return Ok(());
        }
        let before = self.id();
        let messages = Some(records_in(&self.dir.join("messages.json")).into());
        let dir = self.home.fork(&self.dir, Kept { items: Some(items), messages, rewind_users: None })?;
        self.switch_to(&dir)?;
        let said = format!(
            "Forked into {}; the conversation goes on here. {before} is kept as it was: /resume or {COMMAND} --resume \
             {before}.",
            self.id()
        );
        self.say(&said, Ink::Dim);
        Ok(())
    }

    /// This folder's sessions to switch to; Ctrl-A every folder's. Ctrl-R renames the one marked, Ctrl-D moves it to the
    /// trash.
    fn resume(&mut self) -> Result<()> {
        let mut everywhere = false;
        loop {
            let others = |found: Vec<Info>, own: &Path| -> Vec<Info> {
                found.into_iter().filter(|info| info.path != own).collect()
            };
            let found = match everywhere {
                true => others(self.home.all_sessions(), &self.dir),
                false => others(self.home.sessions_in(&self.cwd, true), &self.dir),
            };
            if found.is_empty() && (everywhere || others(self.home.all_sessions(), &self.dir).is_empty()) {
                self.say("No earlier sessions.", Ink::Dim);
                return Ok(());
            }
            let picker = Picker {
                subtitle: if found.is_empty() { "None in this folder: ctrl+a shows every folder's." } else { "" }
                    .into(),
                actions: "ard",
                keys: format!(
                    "ctrl+a {} · ctrl+r rename · ctrl+d delete",
                    if everywhere { "this folder" } else { "every folder" }
                ),
                ..Picker::new(
                    if everywhere { "Resume a session · every folder" } else { "Resume a session" },
                    found.iter().map(|info| session_row(info, everywhere)).collect(),
                )
            };
            let chosen = match self.pick(picker) {
                None | Some(Pick::Typed(_)) => return Ok(()),
                Some(Pick::Action('a', _)) => {
                    everywhere = !everywhere;
                    continue;
                }
                Some(Pick::Action(action, at)) => {
                    if let Some(info) = at.map(|at| &found[at]) {
                        self.manage(action, info)?;
                    }
                    continue;
                }
                Some(Pick::Row(at)) => &found[at],
            };
            let folder = PathBuf::from(chosen.cwd());
            let moved = folder != self.cwd && folder.is_dir();
            if moved {
                // its folder: commands and @ files are from there
                self.cwd.clone_from(&folder);
                self.area.set_folder(&folder, FileIndex::new(&folder));
            }
            self.switch_to(&chosen.path)?;
            if moved {
                let said =
                    format!("This session works in {}: commands and @ files are from there now.", short_path(&folder));
                self.say(&said, Ink::Dim);
            }
            return Ok(());
        }
    }

    fn manage(&mut self, action: char, info: &Info) -> Result<()> {
        if action == 'r' {
            if let Some(title) = self.ask("Rename the session", "", &info.title) {
                set_title(&info.path, &title)?;
            }
            return Ok(());
        }
        let title = if info.title.is_empty() { info.id() } else { info.title.clone() };
        let trash = format!("moved to {}, from where it can come back", short_path(&self.home.0.join("trash")));
        let rows = [("No, keep it", ""), ("Yes, delete it", trash.as_str())];
        if self.choose(&format!("Delete “{}”?", fit(&title, 50)), "", &rows) == Some(1) {
            if let Err(e) = self.home.trash(&info.path) {
                self.say(&format!("Not deleted: {e}"), Ink::Err);
            }
        }
        Ok(())
    }
}

/// Why a command does nothing in a session with an agent program, for those that are about what it does by itself.
fn not_with(cli: &AgentCli, command: &str) -> Option<String> {
    let label = cli.label;
    Some(match command {
        "/context" => format!("{label} keeps its own context: an edit of RustHand's transcript would not reach it."),
        "/fork" => {
            format!("Not with {label}: both sessions would go on in the same {label} session. /new starts a fresh one.")
        }
        "/login" | "/logout" => format!(
            "{label} has its own sign-in: run `{}` in a terminal for that. RustHand's own keys: `{COMMAND} login` and \
             `{COMMAND} logout`.",
            cli.program
        ),
        "/mcp" | "/skills" => {
            format!("{label} uses the MCP servers and skills set up in {label} itself, not RustHand's.")
        }
        _ => return None,
    })
}

/// `on`, `off`, or the other way round.
fn toggled(argument: &str, now: bool) -> bool {
    match argument {
        "on" => true,
        "off" => false,
        _ => !now,
    }
}

/// What signs this session's requests, in a few words.
pub(crate) fn account(home: &Home, config: &Config, meta: &Value) -> String {
    if let Some(cli) = agentcli::of(config) {
        return format!("{}'s own sign-in", cli.label);
    }
    let provider = provider_of(config);
    let base = text(config, "api_base").unwrap_or_default().trim_end_matches('/').to_string();
    let own = address(provider).unwrap_or_default().0.trim_end_matches('/');
    let via = match base.is_empty() || own.is_empty() || base == own {
        true => String::new(),
        false => format!(" via {}", host_of(&base.as_str().into())),
    };
    let key = key_text(home, text(config, "api_key_env").unwrap_or_default());
    let plan = meta["auth"] == "chatgpt" || !truthy(&meta["auth"]) && home.uses_plan(config);
    match provider {
        _ if text(config, "auth") == Some("google") => "Google Cloud sign-in".into(),
        ANTHROPIC if key.is_empty() => format!("Anthropic API{via} · no key: /login"),
        ANTHROPIC => format!("Anthropic API{via} · {key}"),
        CHAT => {
            let host = if base.is_empty() { "set api_base".into() } else { host_of(&base.as_str().into()) };
            format!("{host} · {}", if key.is_empty() { "no API key" } else { &key })
        }
        _ if plan && via.is_empty() => "ChatGPT plan".into(),
        _ if !key.is_empty() => format!("{key}{via}"),
        _ if !via.is_empty() => format!("no API key{via}"),
        _ => "Not signed in: /login, or set OPENAI_API_KEY".into(),
    }
}

/// "NAME saved" or "NAME in the environment"; empty for no such key.
fn key_text(home: &Home, name: &str) -> String {
    match () {
        () if name.is_empty() => String::new(),
        () if in_environment(name) => format!("{name} in the environment"),
        () if home.store().api_keys().contains_key(name) => format!("{name} saved"),
        () => String::new(),
    }
}

pub(super) fn in_environment(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// "none" is thinking off, and a model that only turns thinking on or off has on and off.
fn effort_label(effort: &str, offered: &[String]) -> String {
    match effort {
        "none" => "off".into(),
        "high" if offered == ["none", "high"] => "on".into(),
        effort => effort.into(),
    }
}

pub(crate) fn efforts_text(offered: &[String]) -> String {
    let names: Vec<String> = offered.iter().map(|e| effort_label(e, offered)).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.join(""),
    }
}

/// The models a session with this configuration can switch to, or what to do about it.
fn fetch_models(home: &Home, config: &Config) -> std::result::Result<Vec<String>, String> {
    const LIMIT: Duration = Duration::from_secs(15);
    let provider = provider_of(config);
    let store = home.store();
    let gateway = config.get("gateway").filter(|gateway| truthy(gateway));
    let from = |key: &str| gateway.map_or(text(config, key), |gateway| gateway[key].as_str());
    let base = from("api_base").unwrap_or_default().to_string();
    let key = api_key(&store, from("api_key_env")).filter(|_| text(config, "auth") != Some("none"));
    let own = base.trim_end_matches('/') == address(RESPONSES)?.0;
    let token = match () {
        () if provider == COPILOT => return Err("GitHub Copilot is not ported yet (PLAN.md, Phase 10).".into()),
        () if text(config, "auth") == Some("google") => {
            return Err(rusthand_runtime::google::problem().unwrap_or_else(|| {
                "Vertex AI does not list its models here; enter a model ID, like claude-opus-5-5.".into()
            }))
        }
        () if gateway.is_none() && provider == RESPONSES && own && home.uses_plan(config) => {
            store.access_token(false).map_err(|e| e.to_string())?
        }
        () if key.is_none() && gateway.is_none() && provider == ANTHROPIC => {
            return Err("No Anthropic API key: /login saves one.".into())
        }
        () => key.unwrap_or_default(),
    };
    let api = if gateway.is_some() { RESPONSES } else { provider };
    let models = home.refresh_models(&token, &base, api, LIMIT).map_err(|e| discovery_error(&e))?;
    let shown = models.iter().filter(|m| m.get("visibility").is_none_or(|v| v == "list"));
    Ok(shown.filter_map(|m| m["slug"].as_str().filter(|slug| !slug.is_empty()).map(String::from)).collect())
}

/// The fenced code blocks of a reply: language and code.
fn code_blocks(reply: &str) -> Vec<(String, String)> {
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut open: Option<(&str, String, Vec<&str>)> = None;
    for line in reply.lines() {
        let text = line.trim_start_matches(' ');
        let indented = line.len() - text.len() > 3;
        match &mut open {
            Some((fence, language, code)) => {
                if !indented && text.trim_end() == *fence {
                    blocks.push((std::mem::take(language), code.join("\n").trim_end().into()));
                    open = None;
                } else {
                    code.push(line);
                }
            }
            None => {
                let fence = ["```", "~~~"].into_iter().find(|fence| !indented && text.starts_with(fence));
                if let Some(fence) = fence {
                    let marks = text.len() - text.trim_start_matches(&fence[..1]).len();
                    open = Some((&text[..marks], text[marks..].trim().into(), Vec::new()));
                }
            }
        }
    }
    blocks
}

fn session_row(info: &Info, folders: bool) -> Row {
    let title = if info.title.is_empty() { "(no title)" } else { &info.title };
    let cost = info.meta["cost_usd"].as_f64().filter(|cost| *cost >= 0.01 && info.meta["cost_known"] != false);
    let about = if at_api_prices(&info.meta) { "≈" } else { "" };
    let cost = cost.map(|cost| format!(" · {about}${cost:.2}")).unwrap_or_default();
    let calls = format!("{} call{}", info.turns, if info.turns == 1 { "" } else { "s" });
    let detail = format!("{} · {calls}{cost}", ago(info.updated));
    if !folders {
        return (title.into(), detail);
    }
    // the folder first, and a title short enough to leave it room; the folder's end tells it apart
    let folder = short_path(Path::new(info.cwd()));
    let size = folder.chars().count();
    let folder = match size > 40 {
        true => format!("…{}", folder.chars().skip(size - 39).collect::<String>()),
        false => folder,
    };
    (fit(title, 44), format!("{folder} · {detail}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_blocks_are_found_with_their_language() {
        let reply =
            "a\n```rust\nfn x() {}\n\n```\nb\n````md\n```\ninner\n```\n````\n    ```\nnot one\n~~~\ny\n~~~\n```open\nz";
        let blocks = code_blocks(reply);
        let expected = [("rust", "fn x() {}"), ("md", "```\ninner\n```"), ("", "y")];
        assert_eq!(blocks, expected.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[test]
    fn efforts_have_the_names_people_know() {
        let of = |names: &[&str]| efforts_text(&names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!(of(&["none", "high"]), "off or on");
        assert_eq!((of(&["low", "medium", "high"]), of(&["low"])), ("low, medium or high".into(), "low".into()));
    }

    #[test]
    fn a_row_shows_what_tells_a_session_apart() {
        let info = Info {
            path: "x".into(),
            data: json!({"cwd": "/a/very/long/folder/name/that/goes/on/and/on/project"}),
            meta: json!({"cost_usd": 1.234, "auth": "chatgpt"}),
            title: String::new(),
            turns: 1,
            updated: rusthand_runtime::util::now() - 300.0,
            asked: 0.0,
            has_messages: true,
        };
        assert_eq!(session_row(&info, false), ("(no title)".into(), "5m ago · 1 call · ≈$1.23".into()));
        let detail = session_row(&info, true).1;
        assert!(detail.starts_with('…') && detail.contains("/on/project · 5m ago"), "{detail}");
    }
}
