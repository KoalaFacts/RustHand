//! The one tool: run a bash command and show the model what it printed.

use crate::agent::Agent;
use crate::brand;
use crate::errors::CallError;
use crate::proc::{return_code, Tree};
use crate::pyjson::{dumps, round_to};
use crate::shell::{self, NO_BASH};
use crate::shellenv;
use crate::util::{clip, now, py_str, shell_path, truncate_middle, truthy};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// An output longer than twice this is read only at its ends.
const HALF_READ: u64 = 2_000_000;

impl Agent {
    /// Where the output of the turn's tool call number `k` goes.
    pub fn out_path(&self, k: usize) -> PathBuf {
        self.out_dir.join(format!("t{:03}_c{k}.txt", self.count("turn")))
    }

    /// Wait for the snapshot of the files: nothing runs before there is one it could be undone to. A display is told
    /// when there is something to wait for, and when that is over.
    pub fn wait_for_files(&mut self) -> Result<(), CallError> {
        let Some(taken) = self.tools_gate.clone().filter(|taken| !taken()) else { return Ok(()) };
        self.link.observe("recording", json!({"on": true}));
        let mut waited = Ok(());
        while waited.is_ok() && !taken() {
            waited = self.control.sleep(0.05);
        }
        self.link.observe("recording", json!({"on": false}));
        waited
    }

    /// Run a command. `Ok` is what the model sees; `Err` ends the turn (it was cancelled), except for a problem with
    /// this machine, which the loop tells the model.
    pub(crate) fn tool_bash(&mut self, args: &Value, k: usize) -> Result<String, CallError> {
        let line = if truthy(&args["command"]) { py_str(&args["command"]) } else { String::new() };
        let setting = Some(&self.cfg["bash_timeout_s"]).filter(|v| truthy(v));
        let timeout = match Some(&args["timeout_s"]).filter(|v| !v.is_null()).or(setting) {
            None => 120,
            Some(v) => match v.as_f64().or_else(|| v.as_str()?.trim().parse().ok()).filter(|n| n.is_finite()) {
                Some(n) => n as i64,
                None => {
                    let shown = dumps(v);
                    let shown = clip(&shown, 200);
                    return Ok(format!(
                        "bash: timeout_s must be a number of seconds, got {shown}; the command was not run"
                    ));
                }
            },
        };
        if !(1..=86400).contains(&timeout) {
            return Ok(format!(
                "bash: timeout_s must be between 1 and 86400 seconds, got {timeout}; the command was not run"
            ));
        }
        let failed = |e: io::Error| crate::link::local_error("the command could not be started", e);
        let cwd = PathBuf::from(self.cfg["workdir"].as_str().filter(|d| !d.is_empty()).unwrap_or("/app"));
        std::fs::create_dir_all(&cwd).map_err(failed)?;
        let outfile = self.out_path(k);
        let mut env = shellenv::filter_env(&shellenv::current(), &self.cfg["shell_environment_policy"]);
        for name in [brand::SESSION_ENV, brand::UPSTREAM_SESSION_ENV] {
            shellenv::set(&mut env, name, shell_path(&self.h));
        }
        if let Some(reason) = self.pre_bash_hook.as_ref().and_then(|hook| hook(&line)) {
            return Ok(format!("bash: blocked by hook: {reason}"));
        }
        let Some(bash) = shell::find_bash() else {
            return Ok(format!("bash: {NO_BASH}; the command was not run"));
        };
        let started = now();
        let header = format!("$ {line}\n");
        let script = self.state_dir.join(format!("command-{k}.sh"));
        let start = || -> io::Result<(Tree, shell::Shell)> {
            let mut file = File::create(&outfile)?;
            file.write_all(header.as_bytes())?;
            let mut shell = shell::prepare(&bash, &line, &cwd, env, &script)?;
            shell.command.stdin(Stdio::null()).stderr(file.try_clone()?).stdout(file);
            let command = std::mem::replace(&mut shell.command, std::process::Command::new(""));
            Ok((Tree::spawn(command)?, shell))
        };
        let (mut tree, script) = start().map_err(failed)?;
        self.control.set_command(Some(tree.killer()));
        let mut killed = false;
        let status = tree.wait(Some(Duration::from_secs(timeout as u64))).and_then(|ended| match ended {
            Some(status) => Ok(status),
            None => {
                killed = true;
                tree.kill()
            }
        });
        self.control.set_command(None);
        drop(script);
        self.control.check()?; // the cancel killed it: the turn ends, the output is not shown to the model
        let code = return_code(status.map_err(failed)?);
        let took = now() - started;
        if let Some(hook) = &self.post_bash_hook {
            hook(&line, code, took);
        }
        let text = read_output(&outfile, &header).map_err(failed)?;
        self.add("bash_calls", 1);
        self.link.journal(
            "tool_result",
            json!({"tool": "bash", "exit_code": code, "killed": killed, "duration_s": round_to(took, 1),
                "chars": text.chars().count(), "output": outfile.to_string_lossy()}),
        )?;
        let limit = crate::providers::whole(&self.cfg["tool_output_max_chars"]).unwrap_or(40000).max(0) as usize;
        let shown = truncate_middle(&text, limit, Some(&shell_path(&outfile)));
        let end = match killed {
            true => format!("[killed after {timeout}s timeout]"),
            false => format!("[exit {code}, {took:.1}s]"),
        };
        Ok(match shown.trim().is_empty() {
            true => end,
            false => format!("{}\n{end}", shown.trim_end_matches('\n')),
        })
    }
}

/// What a command printed, without the line that names it. Of a very long output, its beginning and end.
fn read_output(path: &Path, header: &str) -> io::Result<String> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut raw = Vec::new();
    if size <= 2 * HALF_READ {
        file.read_to_end(&mut raw)?;
    } else {
        (&file).take(HALF_READ).read_to_end(&mut raw)?;
        let left_out = size - 2 * HALF_READ;
        let place = shell_path(path);
        raw.extend(format!("\n…[{left_out} bytes omitted here; full output: {place}]…\n").as_bytes());
        file.seek(SeekFrom::Start(size - HALF_READ))?;
        file.read_to_end(&mut raw)?;
    }
    let text = String::from_utf8_lossy(&raw);
    let text = text.strip_prefix(header).unwrap_or(&text);
    // Windows programs end lines with CR LF; the model gets lines the way it writes them.
    Ok(if cfg!(windows) { text.replace("\r\n", "\n") } else { text.to_string() })
}
