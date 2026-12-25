//! `rusthand mcp`: the person's servers (list, add, remove), and what the model runs from bash (tools, call).

use crate::acp_mcp;
use crate::cli::McpAction;
use crate::commands::Outcome;
use crate::mcp::{self, indented, result_text, McpError};
use crate::settings::Home;
use rusthand_runtime::brand::{COMMAND, SESSION_ENV};
use rusthand_runtime::pyjson::loads;
use rusthand_runtime::util::{py_str, truthy};
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::Path;
use std::time::Duration;

/// A mistake in what was typed.
fn mistake(why: &str) -> Outcome {
    eprintln!("{why}");
    Ok(2)
}

pub fn run(home: &Home, action: Option<McpAction>) -> Outcome {
    let settings = home.read_settings()?;
    let action = action.unwrap_or(McpAction::List);
    let looks = matches!(action, McpAction::List | McpAction::Tools { .. } | McpAction::Call { .. });
    // run by a session's model: the servers its ACP client supplies are there too
    let session = std::env::var_os(SESSION_ENV).filter(|dir| looks && !dir.is_empty());
    let known = match session.map(|dir| acp_mcp::servers(&settings, Path::new(&dir))) {
        Some(Err(e)) => {
            eprintln!("{e}");
            return Ok(1);
        }
        Some(Ok(known)) => known,
        None => mcp::servers(&settings),
    };
    let (name, limit) = match action {
        McpAction::List => {
            for (name, spec) in &known {
                let kept = if truthy(&spec["persistent"]) { " (persistent)" } else { "" };
                let about = if truthy(&spec["_acp"]) { "ACP session server".into() } else { mcp::describe(spec) };
                println!("{name}  {about}{kept}");
            }
            if known.is_empty() {
                println!(
                    "No MCP servers. Add one with `{COMMAND} mcp add NAME -- COMMAND [ARGS...]` or `{COMMAND} mcp add \
                     NAME --url URL`."
                );
            }
            return Ok(0);
        }
        McpAction::Add { server, url, header, env, persistent, argv } => {
            return add(home, &server, url, [&header, &env], persistent, argv);
        }
        McpAction::Remove { server } => return remove(home, &server),
        McpAction::Daemon { server } => {
            let Some(spec) = known.get(&server) else { return Ok(2) };
            mcp::keep_running(home, &server, spec, mcp::IDLE)?;
            return Ok(0);
        }
        McpAction::Tools { server, tool, json, timeout } => (server, (timeout, Err((tool, json)))),
        McpAction::Call { server, tool, arguments, timeout } => (server, (timeout, Ok((tool, arguments)))),
    };
    let Some(spec) = known.get(&name) else {
        let names = known.keys().map(String::as_str).collect::<Vec<_>>().join(", ");
        return mistake(&match known.is_empty() {
            true => format!("No MCP server is called '{name}'; none is set up (`{COMMAND} mcp add`)."),
            false => format!("No MCP server is called '{name}'; there are: {names}."),
        });
    };
    let (seconds, wanted) = limit;
    let Ok(limit) = Duration::try_from_secs_f64(seconds.min(86_400.0)) else {
        return mistake("--timeout takes a number of seconds.");
    };
    let done = match wanted {
        Ok((tool, arguments)) => {
            let arguments = match read_arguments(&arguments)? {
                Ok(arguments) => arguments,
                Err(why) => return mistake(&why),
            };
            mcp::open(home, &name, spec, limit).and_then(|mut client| client.call(&tool, &arguments)).map(|result| {
                println!("{}", result_text(&result, None));
                i32::from(truthy(&result["isError"]))
            })
        }
        Err((tool, json)) => mcp::open(home, &name, spec, limit)
            .and_then(|mut client| client.tools())
            .and_then(|tools| show(&name, &tools, tool.as_deref(), json)),
    };
    Ok(done.unwrap_or_else(|e| {
        eprintln!("{name}: {e}");
        1
    }))
}

fn read_arguments(given: &str) -> std::io::Result<Result<Value, String>> {
    let mut text = given.to_string();
    if given == "-" {
        let mut raw = Vec::new();
        std::io::stdin().read_to_end(&mut raw)?;
        text = crate::context::unix_lines(&raw);
    }
    Ok(match loads(if text.trim().is_empty() { "{}" } else { &text }) {
        Ok(arguments @ Value::Object(_)) => Ok(arguments),
        Ok(_) => Err("The arguments must be a JSON object, e.g. '{\"path\": \"README.md\"}'.".into()),
        Err(e) => Err(format!("The arguments are not valid JSON ({e}).")),
    })
}

fn show(server: &str, tools: &[Value], wanted: Option<&str>, json: bool) -> Result<i32, McpError> {
    let about = |tool: &Value| tool["description"].as_str().unwrap_or_default().trim().to_string();
    if json {
        println!("{}", indented(&tools.into()));
        return Ok(0);
    }
    if let Some(wanted) = wanted {
        let Some(tool) = tools.iter().find(|tool| tool["name"] == wanted) else {
            let names = tools.iter().map(|tool| py_str(&tool["name"])).collect::<Vec<_>>().join(", ");
            eprintln!("{server} has no tool '{wanted}'; it has: {names}.");
            return Ok(1);
        };
        let schema = Some(&tool["inputSchema"]).filter(|schema| truthy(schema)).cloned().unwrap_or_else(|| json!({}));
        println!("{wanted}\n{}\n\nInput schema:\n{}", about(tool), indented(&schema));
        return Ok(0);
    }
    for tool in tools {
        let first: String = about(tool).lines().next().unwrap_or_default().chars().take(160).collect();
        println!("{}  {first}", py_str(&tool["name"]));
    }
    if tools.is_empty() {
        println!("{server} offers no tools.");
    }
    Ok(0)
}

fn add(
    home: &Home,
    name: &str,
    url: Option<String>,
    [headers, env]: [&[String]; 2],
    persistent: bool,
    argv: Vec<String>,
) -> Outcome {
    let mut pairs: [Map<String, Value>; 2] = Default::default();
    for (pairs, given) in pairs.iter_mut().zip([headers, env]) {
        for pair in given {
            let Some((name, value)) = pair.split_once('=') else {
                return mistake(&format!("'{pair}' is not NAME=VALUE."));
            };
            pairs.insert(name.into(), value.into());
        }
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    if !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !name.chars().all(plain) {
        return mistake("A server's name is letters, digits, `_`, `.` and `-`.");
    }
    let url = url.filter(|url| !url.is_empty());
    let [headers, env] = pairs;
    let spec = match (url, argv.split_first()) {
        (Some(url), None) => {
            let mut spec = json!({ "url": url });
            if !headers.is_empty() {
                spec["headers"] = headers.into();
            }
            spec
        }
        (None, Some((command, args))) => {
            let mut spec = json!({"command": command, "args": args});
            if !env.is_empty() {
                spec["env"] = env.into();
            }
            if persistent {
                spec["persistent"] = true.into();
            }
            spec
        }
        _ => return mistake("Give either --url URL or, after `--`, the command that starts the server."),
    };
    let about = mcp::describe(&spec);
    change(home, |servers| {
        stop(home, name, servers.insert(name.into(), spec));
    })?;
    println!(
        "Added {name}: {about}\nNew sessions are told about it; `{COMMAND} mcp tools {name}` checks that it answers."
    );
    Ok(0)
}

/// One that is kept running is of no use any more.
fn stop(home: &Home, name: &str, old: Option<Value>) {
    if let Some(old) = old.filter(|old| truthy(&old["persistent"])) {
        mcp::stop_kept(home, name, &old);
    }
}

fn change<T>(
    home: &Home,
    change: impl FnOnce(&mut Map<String, Value>) -> T,
) -> Result<T, crate::settings::SettingsError> {
    home.change_settings(|settings| {
        let servers = settings.entry("mcp_servers").or_insert_with(|| json!({}));
        if !servers.is_object() {
            *servers = json!({});
        }
        Ok(change(servers.as_object_mut().expect("it is an object")))
    })
}

fn remove(home: &Home, name: &str) -> Outcome {
    let Some(old) = change(home, |servers| servers.shift_remove(name))? else {
        eprintln!("No MCP server is called '{name}'.");
        return Ok(1);
    };
    stop(home, name, Some(old));
    println!("Removed {name}.");
    Ok(0)
}
