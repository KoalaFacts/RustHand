//! The interactive terminal: the input at the bottom, and what scrolls above it.

pub(crate) mod actions;
pub mod area;
pub mod ask;
pub mod attachments;
pub(crate) mod back;
pub mod buffer;
pub mod changes;
pub mod editor;
pub mod keys;
pub mod log;
pub mod markdown;
pub mod meter;
pub mod palette;
pub mod phrases;
pub mod render;
pub mod repl;
pub mod rich;
pub mod screen;
mod signin;
pub mod slash;
pub mod syntax;
pub mod text;
pub mod theme;
pub(crate) mod turn;
pub mod vi;

use crate::agentcli;
use crate::session::Result;
use crate::settings::{Config, Home};
use repl::{Msg, Repl, Start};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::util::read_json;
use std::path::Path;
use std::sync::mpsc::channel;

/// Which session an interactive run works on.
pub struct Interactive<'a> {
    pub overrides: Config,
    /// The last one here.
    pub cont: bool,
    /// ... or the one this names; empty: the last one here.
    pub resume: Option<&'a str>,
    pub first: Option<String>,
}

/// Run a session with a person at the terminal.
pub fn run(home: &Home, cwd: &Path, options: Interactive) -> Result<i32> {
    if !screen::attended() {
        eprintln!("The interactive session needs a terminal; use `{COMMAND} -p \"TASK\"` for scripts.");
        return Ok(2);
    }
    let mut resume = None;
    if let Some(id) = options.resume.filter(|id| !id.is_empty()) {
        resume = home.find(id);
        if resume.is_none() {
            eprintln!("No single session matches '{id}' (see `{COMMAND} sessions --all`).");
            return Ok(2);
        }
    } else if options.cont || options.resume.is_some() {
        resume = home.sessions_in(cwd, false).into_iter().next().map(|info| info.path);
        if resume.is_none() {
            eprintln!("No earlier session in this directory; starting a new one.");
        }
    }
    let config = match &resume {
        Some(dir) => read_json(&dir.join("config.json"))?.and_then(|config| config.as_object().cloned()),
        None => Some(home.new_config(cwd, true, &options.overrides)?),
    };
    if let Some(program) = config.as_ref().and_then(agentcli::of) {
        eprintln!("{}", program.only_headless());
        return Ok(2);
    }
    let (sender, messages) = channel();
    let input = sender.clone();
    let tty = screen::Tty::open(move |typed| input.send(Msg::Input(typed)).is_ok())?;
    let start = Start { overrides: options.overrides, resume, first: options.first };
    Repl::new(home, cwd, Box::new(tty), sender, messages).run(start)
}
