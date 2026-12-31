//! The command line: options, subcommands, and what runs without one.

use crate::acp;
use crate::agentcli::{self, CLIS};
use crate::budget::{self, Max};
use crate::check;
use crate::commands;
use crate::headless::{self, Print};
use crate::manage;
use crate::mcpcommands;
use crate::modelmetadata::LEVELS;
use crate::services::SERVICES;
use crate::settings::{Config, Home};
use crate::stats;
use crate::ui::{self, Interactive};
use clap::builder::PossibleValuesParser;
use clap::{Args, Parser, Subcommand};
use rusthand_runtime::auth::DEFAULT_PORT;
use rusthand_runtime::providers::NAMES;
use std::time::Duration;

fn sign_ins() -> PossibleValuesParser {
    PossibleValuesParser::new(["chatgpt", "copilot"].into_iter().chain(SERVICES.iter().map(|s| s.id)))
}

fn connections() -> PossibleValuesParser {
    PossibleValuesParser::new(NAMES.into_iter().chain(CLIS.iter().map(|c| c.id)))
}

/// An agent harness that leaves the decisions to the model. Run without a command for an interactive session in the
/// current directory.
#[derive(Debug, Parser)]
#[command(
    name = "rusthand",
    version,
    after_help = "Exit codes with -p: 0 it ended, 1 it failed, 2 nothing was started, 3 --max-cost or --max-time ended \
                  it, 130 interrupted"
)]
pub struct Cli {
    /// Run TASK without the interactive interface; activity goes to stderr, the final reply to stdout. `-p -` reads
    /// TASK from standard input
    #[arg(short = 'p', long = "print", value_name = "TASK", allow_hyphen_values = true)]
    task: Option<String>,
    /// With -p: print one JSON event per line on stdout (text, tool_start, tool_end, ..., then result)
    #[arg(long)]
    json: bool,
    /// Continue the most recent session in this directory (with -p: TASK is its next message)
    #[arg(short = 'c', long = "continue")]
    cont: bool,
    /// Resume a session by ID (a unique prefix is enough)
    #[arg(long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// Model for this session
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort for this session, among those the model takes (none: thinking off)
    #[arg(long, value_parser = PossibleValuesParser::new(LEVELS))]
    effort: Option<String>,
    /// The model API: OpenAI Responses (the default), OpenAI-compatible Chat Completions (with --api-base), Anthropic;
    /// or a program on this computer that does the work with its own sign-in: Claude Code, Codex, Antigravity
    #[arg(long, value_parser = connections())]
    provider: Option<String>,
    /// API base URL, e.g. https://openrouter.ai/api/v1 for --provider openai-chat
    #[arg(long, value_name = "URL")]
    api_base: Option<String>,
    /// Environment variable that holds the API key
    #[arg(long, value_name = "NAME")]
    api_key_env: Option<String>,
    /// With -p: end the run once it has cost this many US dollars, e.g. 5 or 0.50 (off: no limit, whatever the default).
    /// It is checked after each model call, so the last one can pass it. Refused where the cost is not known: Codex,
    /// Antigravity, a model without a known price
    #[arg(long, value_name = "USD", allow_hyphen_values = true, value_parser = budget::cost)]
    max_cost: Option<Max<f64>>,
    /// With -p: stop the run and all it started after this time, e.g. 90s, 30m or 1h30m (off: no limit, whatever the
    /// default)
    #[arg(long, value_name = "TIME", allow_hyphen_values = true, value_parser = budget::time)]
    max_time: Option<Max<Duration>>,
    #[command(subcommand)]
    command: Option<Command>,
    /// The first message of an interactive session
    #[arg(value_name = "MESSAGE")]
    first: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Sign in with ChatGPT (your ChatGPT plan), or save an API key: `login openai`, `login anthropic`, ...
    Login(Login),
    /// Revoke and remove the ChatGPT sign-in, or remove a saved API key
    Logout(Logout),
    /// Show the sign-in and which API keys are there
    Status,
    /// Choose what new sessions use: `use claude-code`, `use codex`, `use antigravity`, or a saved connection. Without
    /// a name, list them
    Use(Use),
    /// List the models you can use, or sync prices and context windows
    Models(Models),
    /// List, export or delete sessions
    Sessions(Sessions),
    /// What each model call of a session was sent and got back
    Trace(Trace),
    /// Token use: RustHand's, and that of Codex and Claude Code from their local logs
    Stats(Stats),
    /// Reclaim disk space in RustHand's data directory (old trash, orphan traces, snapshots)
    Gc(Gc),
    /// Live check of a provider or sign-in with a tiny agent run
    Check(Check),
    /// List the skills a session here is told about
    Skills,
    /// Trust this folder: its AGENTS.md and project skills are loaded in new sessions
    Trust(Trust),
    /// MCP servers: list, add, remove; `tools` and `call` reach one from a command
    Mcp(Mcp),
    /// ACP v1 agent over standard input and output, for editors and other clients
    Acp,
    /// Offline check of the environment and of what is private (no API calls)
    Doctor,
}

#[derive(Debug, Args)]
pub struct Login {
    /// `chatgpt` signs in through the browser; the others ask for an API key, or for a Google Cloud project
    #[arg(default_value = "chatgpt", value_parser = sign_ins(), hide_possible_values = true)]
    pub service: String,
    /// Save a key under this variable's name instead, for a gateway or another service
    #[arg(long, value_name = "NAME")]
    pub key_env: Option<String>,
    /// Make this the provider of new sessions
    #[arg(long)]
    pub default: bool,
    /// The region of a regional service (bedrock: default AWS_REGION or us-east-1)
    #[arg(long)]
    pub region: Option<String>,
    /// The resource name in an Azure service's address
    #[arg(long)]
    pub resource: Option<String>,
    /// The deployment name an Azure service calls the model by
    #[arg(long)]
    pub deployment: Option<String>,
    /// The Google Cloud project of a Vertex AI service (default GOOGLE_CLOUD_PROJECT)
    #[arg(long)]
    pub project: Option<String>,
    /// Register another ChatGPT account
    #[arg(long)]
    pub new_account: bool,
    /// Local callback port
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// Print the sign-in link instead of opening a browser
    #[arg(long)]
    pub no_browser: bool,
}

#[derive(Debug, Args)]
pub struct Logout {
    #[arg(default_value = "chatgpt", value_parser = sign_ins(), hide_possible_values = true)]
    pub service: String,
    /// Remove the key saved under this variable's name
    #[arg(long, value_name = "NAME")]
    pub key_env: Option<String>,
}

#[derive(Debug, Args)]
pub struct Use {
    /// A connection's ID or name
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct Models {
    /// List another provider's models
    #[arg(long, value_parser = PossibleValuesParser::new(NAMES))]
    pub provider: Option<String>,
    /// Sync context windows and prices from the model catalog (models.dev)
    #[arg(long)]
    pub sync: bool,
    /// Another catalog for --sync
    #[arg(long, value_name = "URL")]
    pub catalog_url: Option<String>,
}

#[derive(Debug, Args)]
pub struct Sessions {
    #[arg(default_value = "list", value_parser = ["list", "export", "rm"])]
    pub action: String,
    /// Session ID (a unique prefix is enough)
    pub id: Option<String>,
    /// List sessions from every directory
    #[arg(long)]
    pub all: bool,
    #[arg(long, default_value_t = 30)]
    pub limit: usize,
    /// export: write to this file instead of stdout (.html for a web page)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<String>,
    /// export: a self-contained web page instead of Markdown
    #[arg(long)]
    pub html: bool,
    /// rm: do not ask
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct Trace {
    /// Session ID (a unique prefix; default: the latest session here)
    pub id: Option<String>,
    /// Print request N exactly as it was sent (JSON)
    #[arg(long, value_name = "N")]
    pub request: Option<u64>,
    /// Rebuild every request and check it against its hash
    #[arg(long)]
    pub verify: bool,
    /// --request: write to this file instead of stdout
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<String>,
}

#[derive(Debug, Args)]
pub struct Stats {
    /// Period in days
    #[arg(long, default_value_t = 7.0)]
    pub days: f64,
    /// One row per tool and model
    #[arg(long)]
    pub by_model: bool,
}

#[derive(Debug, Args)]
pub struct Gc {
    /// Keep trash, outputs and snapshots younger than this many days
    #[arg(long, default_value_t = 30.0)]
    pub days: f64,
    /// Show what would be removed without deleting anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct Check {
    /// Service preset (e.g. gemini, deepseek)
    #[arg(value_parser = PossibleValuesParser::new(SERVICES.iter().map(|s| s.id)), hide_possible_values = true)]
    pub service: Option<String>,
    #[arg(long, value_parser = PossibleValuesParser::new(NAMES))]
    pub provider: Option<String>,
    /// API base URL
    #[arg(long, value_name = "URL")]
    pub api_base: Option<String>,
    /// Environment variable that holds the API key
    #[arg(long, value_name = "NAME")]
    pub api_key_env: Option<String>,
    /// Model (default: the preset's, or a small one on ChatGPT)
    #[arg(long)]
    pub model: Option<String>,
    /// Reasoning effort
    #[arg(long, default_value = "low", value_parser = ["low", "medium", "high"])]
    pub effort: String,
}

#[derive(Debug, Args)]
pub struct Trust {
    /// Do not trust it: its AGENTS.md and project skills are left out
    #[arg(long)]
    pub no: bool,
}

#[derive(Debug, Args)]
pub struct Mcp {
    #[command(subcommand)]
    pub action: Option<McpAction>,
}

#[derive(Debug, Subcommand)]
pub enum McpAction {
    /// The servers in config.json
    List,
    /// Add a server: `add NAME -- COMMAND [ARGS...]` or `add NAME --url URL`
    Add {
        #[arg(value_name = "NAME")]
        server: String,
        /// A server reached over HTTP
        #[arg(long)]
        url: Option<String>,
        /// A header for --url; ${VAR} is taken from the environment at each call
        #[arg(long, value_name = "NAME=VALUE")]
        header: Vec<String>,
        /// A variable for the server's process; ${VAR} is taken from the environment at each call
        #[arg(long, value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Keep the server's process running in the background across calls (it ends after 5 minutes without one)
        #[arg(long)]
        persistent: bool,
        /// After `--`: the command that starts the server
        #[arg(last = true, value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Remove a server
    Remove {
        #[arg(value_name = "NAME")]
        server: String,
    },
    /// A server's tools; with a tool's name, its description and input schema
    Tools {
        #[arg(value_name = "NAME")]
        server: String,
        tool: Option<String>,
        /// Every tool with its schema, as JSON
        #[arg(long)]
        json: bool,
        /// Seconds to wait for the server
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
    },
    /// Call a tool: `call NAME TOOL '{"key": "value"}'` (`-` reads the JSON from standard input)
    Call {
        #[arg(value_name = "NAME")]
        server: String,
        tool: String,
        #[arg(default_value = "{}", allow_hyphen_values = true)]
        arguments: String,
        /// Seconds to wait for the server
        #[arg(long, default_value_t = 120.0)]
        timeout: f64,
    },
    /// The process that keeps a server running
    #[command(name = "_daemon", hide = true)]
    Daemon { server: String },
}

/// Run the command line; returns the exit code.
pub fn main() -> i32 {
    let cli = Cli::parse(); // --help, --version and mistakes end here
    let home = Home::default();
    // going on with settings that cannot be read would mean the defaults, and writing over the file
    if let Err(e) = home.read_settings() {
        eprintln!("{e}");
        return 2;
    }
    run(cli, &home).unwrap_or_else(|e| {
        eprintln!("{e}");
        1
    })
}

fn run(cli: Cli, home: &Home) -> commands::Outcome {
    let limits = (cli.max_cost, cli.max_time);
    if cli.task.is_none() && limits != (None, None) {
        eprintln!("--max-cost and --max-time are for one run with -p: give its task after -p.");
        return Ok(2);
    }
    match cli.command {
        Some(Command::Login(args)) => return commands::login(home, &args),
        Some(Command::Logout(args)) => return commands::logout(home, &args),
        Some(Command::Status) => return commands::status(home),
        Some(Command::Use(args)) => return commands::choose(home, args.connection.as_deref()),
        Some(Command::Models(args)) => return commands::models(home, &args),
        Some(Command::Sessions(args)) => return manage::sessions(home, &args),
        Some(Command::Trace(args)) => return manage::trace(home, &args),
        Some(Command::Stats(args)) => return stats::run(home, args.days, args.by_model),
        Some(Command::Gc(args)) => return manage::gc(home, &args),
        Some(Command::Check(args)) => return check::run(home, &args),
        Some(Command::Skills) => return commands::skills(home),
        Some(Command::Trust(args)) => return commands::trust(home, !args.no),
        Some(Command::Mcp(args)) => return mcpcommands::run(home, args.action),
        Some(Command::Doctor) => return commands::doctor(home),
        Some(Command::Acp) | None => {}
    }
    let mut overrides = Config::new();
    for (key, value) in [
        ("model", &cli.model),
        ("reasoning_effort", &cli.effort),
        ("provider", &cli.provider),
        ("api_base", &cli.api_base),
        ("api_key_env", &cli.api_key_env),
    ] {
        if let Some(value) = value.as_deref().filter(|v| !v.is_empty()) {
            overrides.insert(key.into(), value.into());
        }
    }
    if matches!(cli.command, Some(Command::Acp)) {
        return acp::run(home, overrides);
    }
    let cwd = std::env::current_dir()?;
    if cli.provider.as_deref() == Some("openai-chat") && (cli.api_base.is_none() || cli.model.is_none()) {
        eprintln!(
            "--provider openai-chat needs --api-base and --model (for example --api-base \
             https://openrouter.ai/api/v1 --model <model id> --api-key-env OPENROUTER_API_KEY)."
        );
        return Ok(2);
    }
    let program = cli.provider.as_deref().and_then(agentcli::by_id);
    if let Some(program) = program.filter(|_| cli.api_base.is_some() || cli.api_key_env.is_some()) {
        eprintln!("{} uses its own address and sign-in: leave out --api-base and --api-key-env.", program.label);
        return Ok(2);
    }
    // a program checks what its own model takes
    let own = program.is_some() || cli.provider.is_none() && agentcli::of(&home.load_settings()).is_some();
    if let Some(effort) = cli.effort.as_deref().filter(|_| !cli.cont && cli.resume.is_none() && !own) {
        let mut probe = overrides.clone();
        probe.shift_remove("reasoning_effort");
        let config = home.new_config(&cwd, false, &probe)?;
        let model = config["model"].as_str().unwrap_or_default();
        let offered = home.model_efforts(&config, model);
        if !offered.iter().any(|e| e == effort) {
            match offered.is_empty() {
                true => eprintln!("The reasoning effort of {model} cannot be set."),
                false => eprintln!("{model} takes the reasoning effort {}.", offered.join(", ")),
            }
            return Ok(2);
        }
    }
    let Some(task) = &cli.task else {
        let (cont, resume) = (cli.cont, cli.resume.as_deref());
        return ui::run(home, &cwd, Interactive { overrides, cont, resume, first: cli.first.clone() });
    };
    if let Some(first) = &cli.first {
        eprintln!("Give the task once: after -p, or as '{first}' without -p.");
        return Ok(2);
    }
    let print = Print { task, overrides, json: cli.json, cont: cli.cont, resume: cli.resume.as_deref(), limits };
    headless::run(home, &cwd, print)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_consistent() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["rusthand", "-c", "--model", "m", "-p", "- a list"]).unwrap();
        assert_eq!((cli.task.as_deref(), cli.cont, cli.model.as_deref()), (Some("- a list"), true, Some("m")));
        let cli = Cli::try_parse_from(["rusthand", "fix the failing test"]).unwrap();
        assert_eq!((cli.first.as_deref(), cli.command.is_none()), (Some("fix the failing test"), true));
        for gone in ["--sandbox", "--network", "--yolo"] {
            assert!(Cli::try_parse_from(["rusthand", gone, "-p", "hi"]).is_err());
        }
    }
}
