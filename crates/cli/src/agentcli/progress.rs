//! What a program is doing now and when it was last heard from, so that long work can be told from a hang. Every
//! display takes both, and the words for them, from here.

use super::events::Task;
use super::{AgentCli, Kind};
use crate::ui::text::{duration, fit, visible};
use rusthand_runtime::pyjson::round_to;
use rusthand_runtime::util::now;
use serde_json::{json, Value};

pub(super) enum Doing {
    /// It has not said anything yet.
    Starting,
    Thinking,
    Tools(Vec<Task>),
    /// It has answered, and goes on when one of these is done.
    Background(Vec<Task>),
    /// It has answered, and nothing it told of keeps it from ending.
    Answered,
}

/// `turn` and `silent`: the seconds since the message was sent, and since the program's last line.
pub(super) fn progress(cli: &AgentCli, doing: &Doing, turn: f64, silent: f64) -> Value {
    let none = Vec::new();
    let (id, words, tasks) = match doing {
        Doing::Starting => ("starting", "starting", &none),
        Doing::Thinking => ("thinking", "thinking", &none),
        Doing::Tools(tasks) => ("tool", "running ", tasks),
        Doing::Background(tasks) => ("background", "waiting for background tasks: ", tasks),
        Doing::Answered => ("answered", "it has answered but has not ended", &none),
    };
    // while a tool runs, Claude Code reports every 30 seconds; no other regular report is known
    let heartbeat = cli.kind == Kind::ClaudeCode && id == "tool";
    let heard = match doing {
        Doing::Starting => format!("nothing heard from {} yet", cli.label),
        _ => {
            let note = if heartbeat { "" } else { " (no heartbeat known for this)" };
            format!("last heard from {} {} ago{note}", cli.label, duration(silent))
        }
    };
    let tasks: Vec<(String, Option<f64>)> = tasks
        .iter()
        .map(|task| {
            let first = task.what.trim().lines().next().unwrap_or_default();
            (fit(&visible(first.into()), 80), task.since.map(|since| (now() - since).max(0.0)))
        })
        .collect();
    let mut named: Vec<String> = tasks
        .iter()
        .take(3)
        .map(|(what, seconds)| seconds.map_or(what.clone(), |s| format!("{what} ({})", duration(s))))
        .collect();
    if tasks.len() > named.len() {
        named.push(format!("{} more", tasks.len() - named.len()));
    }
    let tasks: Vec<Value> =
        tasks.iter().map(|(what, s)| json!({"what": what, "seconds": s.map(|s| round_to(s, 1))})).collect();
    json!({"turn_seconds": round_to(turn, 1), "doing": id, "tasks": tasks, "silent_seconds": round_to(silent, 1),
        "heartbeat": heartbeat, "what": format!("{words}{}", named.join(", ")), "heard": heard})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agentcli::by_id;

    #[test]
    fn it_says_what_is_known_and_no_more() {
        let claude = by_id("claude-code").unwrap();
        let said = |doing: Doing| {
            let data = progress(claude, &doing, 100.0, 90.0);
            format!("{} · {}", data["what"].as_str().unwrap(), data["heard"].as_str().unwrap())
        };
        assert_eq!(said(Doing::Starting), "starting · nothing heard from Claude Code yet");
        let heard = "last heard from Claude Code 1m 30s ago";
        assert_eq!(said(Doing::Thinking), format!("thinking · {heard} (no heartbeat known for this)"));
        let task = |what: &str| Task { what: what.into(), since: None };
        let tools = ["$ a\nb", "c\u{1b}", "d", "e", "f"].map(task).to_vec();
        assert_eq!(said(Doing::Tools(tools)), format!("running $ a, c␛, d, 2 more · {heard}"));
    }
}
