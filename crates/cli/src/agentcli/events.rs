//! What the programs report, one JSON object per line, in one form.
//!
//! Formats: Claude Code's `--output-format stream-json`, `codex exec --json` (codex-rs/exec/src/exec_events.rs), and
//! Antigravity's `--output-format stream-json` (https://antigravity.google/docs/cli/headless/). A line of a kind that
//! is not known here is passed over, as newer versions add some.

use super::Kind;
use rusthand_runtime::util::py_str;
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The program's own session, to go on with later.
    Session(String),
    Model(String),
    /// Part of what the model says, or (`whole`) a message of its own.
    Text {
        text: String,
        whole: bool,
    },
    Reasoning(String),
    /// The model is at work; there is nothing to show of it yet.
    Thinking,
    /// All that runs in the background now.
    Background(Vec<Task>),
    ToolStart {
        id: String,
        name: String,
        args: Value,
    },
    ToolEnd {
        id: String,
        name: String,
        args: Value,
        output: String,
        exit_code: Option<i64>,
        failed: bool,
    },
    /// The program did not let its model do something.
    Denied {
        id: String,
        name: String,
        args: Value,
        why: String,
    },
    Warning(String),
    /// One about the program's own set-up, of which there can be dozens in every run.
    Minor(String),
    End {
        ok: bool,
        /// The answer; `None`: the last message is.
        reply: Option<String>,
        error: Option<String>,
        usage: Usage,
        /// The tokens are those of the program's session so far, not only what came since the last `End`. The cost
        /// always is.
        total: bool,
    },
    /// The `End` just told came because the cost limit was reached.
    CostLimit,
}

/// A tool at work or a background task.
#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub what: String,
    /// Seconds since the epoch, when the program says so.
    pub since: Option<f64>,
}

/// What was used, as far as the program says.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    /// All input tokens, cached ones included.
    pub input: Option<i64>,
    pub cached: Option<i64>,
    pub written: Option<i64>,
    pub output: Option<i64>,
    /// In dollars, at API prices.
    pub cost: Option<f64>,
}

impl Usage {
    /// What was used since `before`, for the counts a program gives for its whole session.
    pub fn since(&self, before: &Usage) -> Usage {
        let less = |now: Option<i64>, before: Option<i64>| now.map(|n| (n - before.unwrap_or(0)).max(0));
        Usage {
            input: less(self.input, before.input),
            cached: less(self.cached, before.cached),
            written: less(self.written, before.written),
            output: less(self.output, before.output),
            cost: self.cost.map(|c| (c - before.cost.unwrap_or(0.0)).max(0.0)),
        }
    }

    pub fn add(&mut self, more: &Usage) {
        let sum = |a: Option<i64>, b: Option<i64>| a.map_or(b, |a| Some(a + b.unwrap_or(0)));
        self.input = sum(self.input, more.input);
        self.cached = sum(self.cached, more.cached);
        self.written = sum(self.written, more.written);
        self.output = sum(self.output, more.output);
        self.cost = self.cost.map_or(more.cost, |c| Some(c + more.cost.unwrap_or(0.0)));
    }
}

fn string(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn filled(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.trim().is_empty()).map(String::from)
}

/// The text of a tool's result: a string, or parts of which some are text.
fn content(v: &Value) -> String {
    match v {
        Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => py_str(other),
    }
}

pub fn read(kind: Kind, line: &Value) -> Vec<Event> {
    match kind {
        Kind::ClaudeCode => claude(line),
        Kind::Codex => codex(line),
        Kind::Antigravity => antigravity(line),
    }
}

fn claude(line: &Value) -> Vec<Event> {
    // a sub-agent's words are not the answer's; its tools are shown
    let own = line["parent_tool_use_id"].is_null();
    let parts = line["message"]["content"].as_array().into_iter().flatten();
    match line["type"].as_str().unwrap_or_default() {
        "system" => match line["subtype"].as_str().unwrap_or_default() {
            "init" => {
                let session = filled(&line["session_id"]).map(Event::Session);
                session.into_iter().chain(filled(&line["model"]).map(Event::Model)).collect()
            }
            "permission_denied" => {
                let why = filled(&line["decision_reason"]).or(filled(&line["message"])).unwrap_or_default();
                let (id, name) = (string(&line["tool_use_id"]), string(&line["tool_name"]));
                vec![Event::Denied { id, name, args: Value::Null, why }]
            }
            "api_retry" => {
                let why = filled(&line["error"]).unwrap_or("the service did not answer".into());
                let (n, most) = (py_str(&line["attempt"]), py_str(&line["max_retries"]));
                vec![Event::Warning(format!("retrying ({n}/{most}): {why}"))]
            }
            "thinking_tokens" => vec![Event::Thinking],
            "background_tasks_changed" => {
                let task = |task: &Value| Task {
                    what: filled(&task["description"]).unwrap_or("a task".into()),
                    since: task["start_time"].as_f64().map(|ms| ms / 1000.0),
                };
                vec![Event::Background(line["tasks"].as_array().into_iter().flatten().map(task).collect())]
            }
            _ => Vec::new(),
        },
        "assistant" => parts
            .filter_map(|part| match part["type"].as_str()? {
                "text" if own => Some(Event::Text { text: filled(&part["text"])?, whole: true }),
                "thinking" if own => Some(Event::Reasoning(filled(&part["thinking"])?)),
                "tool_use" => Some(Event::ToolStart {
                    id: string(&part["id"]),
                    name: string(&part["name"]),
                    args: part["input"].clone(),
                }),
                _ => None,
            })
            .collect(),
        "user" => parts
            .filter(|part| part["type"] == "tool_result")
            .map(|part| Event::ToolEnd {
                id: string(&part["tool_use_id"]),
                name: String::new(),
                args: Value::Null,
                output: content(&part["content"]),
                exit_code: None,
                failed: part["is_error"] == true,
            })
            .collect(),
        "result" => {
            let mut out: Vec<Event> = filled(&line["session_id"]).map(Event::Session).into_iter().collect();
            // the whole list; those told before have the same IDs
            out.extend(line["permission_denials"].as_array().into_iter().flatten().map(|d| Event::Denied {
                id: string(&d["tool_use_id"]),
                name: string(&d["tool_name"]),
                args: d["tool_input"].clone(),
                why: String::new(),
            }));
            // by model, for the whole session and with its sub-agents, as the cost is; `usage` has neither. An older
            // version does not give it, and after a crash it can be empty or zero.
            let models = line["modelUsage"].as_object();
            let all = ["inputTokens", "cacheReadInputTokens", "cacheCreationInputTokens", "outputTokens"]
                .map(|key| models.into_iter().flatten().filter_map(|(_, used)| used[key].as_i64()).sum::<i64>());
            let total = all.iter().any(|n| *n > 0);
            let [fresh, cached, written, output] = match total {
                true => all.map(Some),
                false => ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens"]
                    .map(|key| line["usage"][key].as_i64()),
            };
            // a failed call still says "success"
            let ok = line["subtype"] == "success" && line["is_error"] != true;
            let said = filled(&line["result"]);
            let errors: Vec<&str> = line["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let error = said.clone().or_else(|| filled(&json!(errors.join("\n")))).unwrap_or(string(&line["subtype"]));
            out.push(Event::End {
                ok,
                reply: said.filter(|_| ok),
                error: (!ok).then_some(error),
                usage: Usage {
                    input: fresh.map(|n| n + cached.unwrap_or(0) + written.unwrap_or(0)),
                    cached,
                    written,
                    output,
                    cost: line["total_cost_usd"].as_f64(),
                },
                total,
            });
            if line["subtype"] == "error_max_budget_usd" {
                out.push(Event::CostLimit);
            }
            out
        }
        _ => Vec::new(),
    }
}

fn codex(line: &Value) -> Vec<Event> {
    let kind = line["type"].as_str().unwrap_or_default();
    match kind {
        "thread.started" => filled(&line["thread_id"]).map(Event::Session).into_iter().collect(),
        "item.started" | "item.completed" => codex_item(&line["item"], kind == "item.completed"),
        "turn.completed" => {
            let used = &line["usage"];
            let usage = Usage {
                input: used["input_tokens"].as_i64(),
                cached: used["cached_input_tokens"].as_i64(),
                written: used["cache_write_input_tokens"].as_i64(),
                output: used["output_tokens"].as_i64(),
                cost: None,
            };
            // of a run's first one; `run` knows which that is
            vec![Event::End { ok: true, reply: None, error: None, usage, total: true }]
        }
        "turn.failed" => {
            let error = filled(&line["error"]["message"]).unwrap_or("the turn failed".into());
            vec![Event::End { ok: false, reply: None, error: Some(error), usage: Usage::default(), total: false }]
        }
        // also told of a connection that is then made again
        "error" => filled(&line["message"]).map(Event::Warning).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// What a shell is asked to run, where `line` is nothing but a known shell and that one command. Codex joins the words
/// with a POSIX shell's quoting on every system. None for anything else: a shortened line must not hide what runs.
fn inner_command(line: &str) -> Option<String> {
    let mut words = shlex::split(line)?;
    // a word that starts with # begins a comment, which is left out without a word about it
    if shlex::split(&line.replace('#', "_"))?.len() != words.len() {
        return None;
    }
    let command = words.pop().filter(|c| !c.trim().is_empty())?;
    let flag = words.pop()?;
    let (program, before) = words.split_first()?;
    let name = program.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
    let is = |word: &str, known: &[&str]| known.iter().any(|k| word.eq_ignore_ascii_case(k));
    let plain = match name.strip_suffix(".exe").unwrap_or(&name) {
        // -C is another flag than -c here
        "bash" | "zsh" | "sh" | "dash" => before.is_empty() && matches!(flag.as_str(), "-c" | "-lc"),
        "pwsh" | "powershell" => {
            is(&flag, &["-Command", "-c"])
                && before.iter().all(|word| is(word, &["-NoProfile", "-NoLogo", "-NonInteractive"]))
        }
        "cmd" => before.is_empty() && is(&flag, &["/c"]),
        _ => false,
    };
    plain.then_some(command)
}

fn codex_item(item: &Value, done: bool) -> Vec<Event> {
    let id = string(&item["id"]);
    let status = item["status"].as_str().unwrap_or_default();
    let (name, args, output) = match item["type"].as_str().unwrap_or_default() {
        "agent_message" if done => {
            return filled(&item["text"]).map(|text| Event::Text { text, whole: true }).into_iter().collect()
        }
        "reasoning" if done => return filled(&item["text"]).map(Event::Reasoning).into_iter().collect(),
        "error" if done && item["severity"] == "warning" => {
            return filled(&item["message"]).map(Event::Minor).into_iter().collect()
        }
        "error" if done => return filled(&item["message"]).map(Event::Warning).into_iter().collect(),
        "command_execution" => {
            let reported = &item["command"];
            let args = match reported.as_str().and_then(inner_command) {
                Some(command) => json!({"command": command, "reported": reported}),
                None => json!({"command": reported}),
            };
            ("shell".into(), args, string(&item["aggregated_output"]))
        }
        "file_change" => ("file_change".into(), json!({"changes": item["changes"]}), String::new()),
        "mcp_tool_call" => {
            let failed = filled(&item["error"]["message"]);
            let output = failed.unwrap_or_else(|| content(&item["result"]["content"]));
            (format!("{}/{}", string(&item["server"]), string(&item["tool"])), item["arguments"].clone(), output)
        }
        "web_search" => ("web_search".into(), json!({"query": item["query"]}), String::new()),
        "collab_tool_call" => (string(&item["tool"]), json!({}), String::new()),
        // a "tool_call" is only a name, around the items that say what was done
        _ => return Vec::new(),
    };
    if !done {
        return vec![Event::ToolStart { id, name, args }];
    }
    let mut out = Vec::new();
    if status == "declined" {
        let why = "its sandbox or approval policy does not allow it".into();
        out.push(Event::Denied { id: id.clone(), name: name.clone(), args: args.clone(), why });
    }
    let failed = matches!(status, "failed" | "declined");
    out.push(Event::ToolEnd { id, name, args, output, exit_code: item["exit_code"].as_i64(), failed });
    out
}

fn antigravity(line: &Value) -> Vec<Event> {
    match line["event"].as_str().unwrap_or_default() {
        "init" => {
            let session = filled(&line["conversation_id"]).map(Event::Session);
            session.into_iter().chain(filled(&line["init"]["model"]).map(Event::Model)).collect()
        }
        "step_update" => {
            let step = &line["step_update"];
            match step["step_type"].as_str().unwrap_or_default() {
                "agent_response" => {
                    let text = step["text_delta"].as_str().filter(|t| !t.is_empty());
                    text.map(|t| Event::Text { text: t.into(), whole: false }).into_iter().collect()
                }
                "tool" => {
                    let info = &step["tool_info"];
                    let id = py_str(&step["step_index"]);
                    let name = filled(&info["name"]).unwrap_or_else(|| string(&step["tool_name"]));
                    let args = info["parameters"].clone();
                    // "ERROR" as well, which the documentation leaves out
                    if step["state"] == "ACTIVE" {
                        return vec![Event::ToolStart { id, name, args }];
                    }
                    let error = filled(&info["error"]["message"]);
                    let failed = step["state"] == "ERROR" || !info["error"].is_null();
                    let mut out = Vec::new();
                    if let Some(why) = error.clone().filter(|e| e.contains("denied permission")) {
                        out.push(Event::Denied { id: id.clone(), name: name.clone(), args: args.clone(), why });
                    }
                    let output = error.unwrap_or_else(|| content(&info["output"]));
                    out.push(Event::ToolEnd { id, name, args, output, exit_code: None, failed });
                    out
                }
                _ => Vec::new(),
            }
        }
        "result" => {
            let result = &line["result"];
            let used = &result["usage"];
            let cached = used["cache_read_tokens"].as_i64();
            let ok = result["status"] == "SUCCESS";
            let error =
                || filled(&result["error"]).unwrap_or_else(|| format!("ended as {}", py_str(&result["status"])));
            let session = filled(&result["conversation_id"]).map(Event::Session);
            let end = Event::End {
                ok,
                reply: filled(&result["response"]).filter(|_| ok),
                error: (!ok).then(error),
                usage: Usage {
                    input: used["input_tokens"].as_i64().map(|n| n + cached.unwrap_or(0)),
                    cached,
                    written: None,
                    output: used["output_tokens"].as_i64(),
                    cost: None,
                },
                total: true,
            };
            // named without the step; those told of before are known by their tool
            let denied = result["denied_actions"].as_array().into_iter().flatten().map(|d| Event::Denied {
                id: String::new(),
                name: string(&d["action"]),
                args: Value::Null,
                why: String::new(),
            });
            session.into_iter().chain(denied).chain([end]).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_shell_with_one_command_is_taken_apart() {
        let taken = [
            (
                r#""C:\\Users\\me\\AppData\\Local\\Microsoft\\WindowsApps\\pwsh.exe" -Command 'python slow.py'"#,
                "python slow.py",
            ),
            (
                r#""C:\\Users\\me\\AppData\\Local\\Microsoft\\WindowsApps\\pwsh.exe" -NoProfile -Command "Get-Content -LiteralPath .\\note.txt""#,
                r"Get-Content -LiteralPath .\note.txt",
            ),
            (r"/bin/bash -lc 'echo '\''it is'\'' # said'", "echo 'it is' # said"),
            (r#"/bin/zsh -lc "echo \"it's\"""#, r#"echo "it's""#),
            ("sh -c 'cd src\nls -l\n'", "cd src\nls -l\n"),
            ("cmd.exe /c 'dir /b'", "dir /b"),
        ];
        for (line, command) in taken {
            assert_eq!(inner_command(line).as_deref(), Some(command), "{line}");
        }
        let kept = [
            "touch x",
            "bash -lc",
            "bash -lc ''",
            "bash script.sh",
            "bash -C 'ls'",
            "bash -x -c 'ls'",
            "bash -lc 'echo $0' name",
            "bash -lc 'ls' # and more",
            "bash -lc 'ls' && rm x",
            "bash -lc 'ls",
            "pwsh -ExecutionPolicy Bypass -Command 'ls'",
            "pwsh -EncodedCommand bHM=",
            "pwsh -Command ls -Force",
            "python -c 'print(1)'",
            "FOO=1 bash -c 'ls'",
        ];
        for line in kept {
            assert_eq!(inner_command(line), None, "{line}");
        }
    }
}
