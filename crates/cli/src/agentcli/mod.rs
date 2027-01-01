//! Agent programs a person has installed and signed in to (Claude Code, Codex, Antigravity) as connections. Not in
//! upstream.
//!
//! Each runs an agent loop of its own, with its own prompt, tools, sign-in and permissions, so none of them is a
//! [`rusthand_runtime::providers::Provider`], which makes single model calls. RustHand starts the unmodified program,
//! hands it the message, shows what it reports and keeps the session. It never reads the program's credentials, and
//! never passes a flag that skips its approvals or its sandbox.

mod events;
mod progress;
mod run;

pub use events::Usage;
pub(crate) use run::shown;
pub use run::{run, Ended};

use crate::settings::{provider_of, text, Config};
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::shell::find_program;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    ClaudeCode,
    Codex,
    Antigravity,
}

#[derive(Debug)]
pub struct AgentCli {
    pub kind: Kind,
    /// The value of `provider` in a configuration.
    pub id: &'static str,
    pub label: &'static str,
    /// What is looked for on PATH.
    pub program: &'static str,
    /// Where a person allows what it denied.
    pub allow: &'static str,
}

pub const CLIS: [AgentCli; 3] = [
    AgentCli {
        kind: Kind::ClaudeCode,
        id: "claude-code",
        label: "Claude Code",
        program: "claude",
        allow: "To allow it, add a rule to \"permissions\" in .claude/settings.json here or in your home folder \
                (https://code.claude.com/docs/en/permissions).",
    },
    AgentCli {
        kind: Kind::Codex,
        id: "codex",
        label: "Codex",
        program: "codex",
        allow: "To allow it, set \"sandbox_mode\" (for example \"workspace-write\") in Codex's own config.toml.",
    },
    AgentCli {
        kind: Kind::Antigravity,
        id: "antigravity",
        label: "Antigravity",
        program: "agy",
        allow: "To allow it, add a rule to \"permissions\" in ~/.gemini/antigravity-cli/settings.json \
                (https://antigravity.google/docs/permissions/).",
    },
];

pub fn by_id(id: &str) -> Option<&'static AgentCli> {
    CLIS.iter().find(|c| c.id == id)
}

/// The program a configuration runs, when it runs one.
pub fn of(config: &Config) -> Option<&'static AgentCli> {
    by_id(provider_of(config))
}

/// One message, as the program is started for it.
#[derive(Clone, Copy, Debug, Default)]
struct Turn<'a> {
    model: Option<&'a str>,
    effort: Option<&'a str>,
    /// The program's own session to go on with.
    resume: Option<&'a str>,
    /// In dollars, for a program that has an option for it.
    max_cost: Option<f64>,
}

impl AgentCli {
    pub fn find(&self) -> Option<PathBuf> {
        find_program(self.program)
    }

    /// Why an editor (ACP) or another program cannot hold a session with it: only the terminal and `-p` run these so far.
    pub fn only_in_terminal(&self) -> String {
        format!(
            "{} works in a terminal only so far: `{COMMAND}`, or `{COMMAND} -p \"TASK\"`. For a session here, choose \
             another connection: `{COMMAND} use` lists them.",
            self.label
        )
    }

    pub fn missing(&self) -> String {
        format!(
            "{} was not found: there is no `{}` on PATH. Install it, run `{}` once to sign in, then try again.",
            self.label, self.program, self.program
        )
    }

    /// The configuration of a session with it: only what the person set, so that the program's own defaults hold for
    /// everything else.
    pub fn config(&self, cwd: &Path, set: &Config, overrides: &Config) -> Config {
        let chosen = |key: &str| text(overrides, key).or(text(set, key));
        let mut config = Config::new();
        config.insert("provider".into(), self.id.into());
        config.insert("model".into(), json!(chosen("model")));
        config.insert("reasoning_effort".into(), json!(chosen("reasoning_effort")));
        config.insert("workdir".into(), cwd.to_string_lossy().into());
        config
    }

    /// The message is not among the arguments: it goes to standard input ([`AgentCli::input`]). A launcher may be a
    /// .cmd file, whose arguments cmd.exe reads by rules of its own, and a command line has a length limit.
    fn command(&self, program: &Path, turn: Turn) -> Command {
        let mut command = Command::new(program);
        // `--name=value`, so that no value can be taken for another option
        let mut with = |name: &str, value: Option<&str>| {
            if let Some(value) = value {
                command.arg(format!("{name}={value}"));
            }
        };
        match self.kind {
            Kind::ClaudeCode => {
                with("--model", turn.model);
                with("--effort", turn.effort);
                with("--resume", turn.resume);
                with("--max-budget-usd", turn.max_cost.map(|c| c.to_string()).as_deref());
                command.args(["-p", "--output-format", "stream-json", "--verbose"]);
            }
            Kind::Codex => {
                command.arg("exec");
                if turn.resume.is_some() {
                    command.arg("resume");
                }
                command.arg("--json");
                if let Some(model) = turn.model {
                    command.arg(format!("--model={model}"));
                }
                if let Some(effort) = turn.effort {
                    command.arg(format!("--config=model_reasoning_effort={effort}"));
                }
                command.args(turn.resume).arg("-");
            }
            Kind::Antigravity => {
                with("--model", turn.model);
                with("--effort", turn.effort);
                with("--conversation", turn.resume);
                // a shared server would go on with the work after a cancel: it is outside the process tree
                command.args(["--input-format", "stream-json", "--output-format", "stream-json", "--no-server"]);
            }
        }
        command
    }

    /// What the program reads from standard input.
    fn input(&self, message: &str) -> String {
        match self.kind {
            Kind::ClaudeCode | Kind::Codex => message.into(),
            Kind::Antigravity => format!("{}\n", json!({"event": "user", "message": {"content": message}})),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cli: &AgentCli, turn: Turn) -> String {
        let command = cli.command(Path::new("x"), turn);
        command.get_args().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn each_program_is_started_with_its_own_options() {
        let turn = Turn { model: Some("m"), effort: Some("low"), resume: Some("s-1"), max_cost: None };
        let [claude, codex, agy] = &CLIS;
        assert_eq!(args(claude, turn), "--model=m --effort=low --resume=s-1 -p --output-format stream-json --verbose");
        let limited = Turn { max_cost: Some(0.5), ..Turn::default() };
        assert_eq!(args(claude, limited), "--max-budget-usd=0.5 -p --output-format stream-json --verbose");
        assert_eq!(args(codex, Turn::default()), "exec --json -");
        assert_eq!(args(codex, turn), "exec resume --json --model=m --config=model_reasoning_effort=low s-1 -");
        assert_eq!(
            args(agy, turn),
            "--model=m --effort=low --conversation=s-1 --input-format stream-json --output-format stream-json --no-server"
        );
        assert_eq!(agy.input("a \"b\"\nc"), "{\"event\":\"user\",\"message\":{\"content\":\"a \\\"b\\\"\\nc\"}}\n");
        assert_eq!(claude.input("/x"), "/x");
    }

    #[test]
    fn nothing_skips_approvals_or_the_sandbox() {
        let turn = Turn { model: Some("m"), effort: Some("low"), resume: Some("s"), max_cost: Some(5.0) };
        for cli in &CLIS {
            for turn in [turn, Turn::default()] {
                let args = args(cli, turn);
                for word in ["dangerous", "bypass", "skip", "yolo", "full-access", "allow", "permission"] {
                    assert!(!args.contains(word), "{args}");
                }
            }
        }
    }
}
