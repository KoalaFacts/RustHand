//! The one tool the model gets, `bash`, and the checks on a call's arguments.

use crate::pyjson;
use crate::util::clip;
use serde_json::{json, Value};

/// The tool list sent to the model. The description names the account commands run as.
pub fn tool_specs(user: &str) -> Vec<Value> {
    vec![json!({
        "type": "function",
        "name": "bash",
        "description": format!(
            "Run a bash command (bash -lc) as {user} in the workdir from config.json. Returns combined stdout+stderr \
             and the exit code; the process group is killed after timeout_s seconds (default from config.json). For a \
             job that should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG \
             later."
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "timeout_s": {"type": "integer", "description": "seconds before the command is killed"},
                "description": {"type": "string", "description": DESCRIPTION_GUIDANCE},
            },
            "required": ["command", "description"],
            "additionalProperties": false,
        },
    })]
}

const DESCRIPTION_GUIDANCE: &str = "Required: a clear, concise description of what this command does, in active voice \
and in the person's language. Never use words like 'complex' or 'risk'; just describe what it does. Use plain words, \
not internal reasoning. Do not echo the command's text, flags or file paths: the person often reads this description \
without seeing the command. For simple commands (git, npm, standard CLI tools), keep it brief (about 5–10 English \
words, or similarly concise in the person's language): ls → 'List files in current directory'; git status → 'Show \
working tree status'; npm install → 'Install package dependencies'. For commands harder to parse at a glance (pipes, \
obscure flags, etc.), add enough context to clarify what they do: find . -name '*.tmp' -delete → 'Find and delete \
temporary files recursively'; git reset --hard origin/main → 'Discard all local changes and match remote main'; curl \
-s url | jq '.data[]' → 'Fetch JSON from URL and extract data array elements'.";

pub const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

/// Why a tool call cannot run as given, or `None`. Streamed tool inputs can arrive truncated or mistyped.
pub fn invalid_arguments(name: Option<&str>, args: &Value) -> Option<String> {
    let shown = name.unwrap_or("None");
    let Some(map) = args.as_object() else {
        return Some(format!("{shown}: arguments must be a JSON object; nothing was run"));
    };
    if name != Some("bash") {
        return None;
    }
    if !map.get("command").is_some_and(Value::is_string) {
        let received = pyjson::dumps(args);
        return Some(format!(
            "bash: missing or invalid argument(s) command; nothing was run. Received: {}",
            clip(&received, 500)
        ));
    }
    let numeric = match map.get("timeout_s") {
        None | Some(Value::Null | Value::Number(_) | Value::Bool(_)) => true,
        Some(Value::String(s)) => {
            let digits = s.trim();
            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
        }
        Some(_) => false,
    };
    (!numeric).then(|| "bash: timeout_s must be a number of seconds; nothing was run".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tool_is_upstreams_byte_for_byte() {
        // sha256 of json.dumps(tool_specs("root")) in upstream at the pinned commit
        let text = pyjson::dumps(&Value::Array(tool_specs("root")));
        assert_eq!(
            crate::util::sha(text.as_bytes()),
            "c8edeccfa337ba7260339e3b7267b05713b45303522e2b31119970ac67b9476d",
            "{text}"
        );
    }

    #[test]
    fn a_description_is_always_required() {
        let specs = tool_specs("someone");
        let params = &specs[0]["parameters"];
        let names: Vec<_> = params["properties"].as_object().unwrap().keys().collect();
        assert_eq!(names, ["command", "timeout_s", "description"]);
        assert_eq!(params["required"], json!(["command", "description"]));
        assert!(specs[0]["description"].as_str().unwrap().contains("as someone in the workdir"));
    }

    #[test]
    fn arguments_are_checked() {
        let bash = |args: Value| invalid_arguments(Some("bash"), &args);
        assert_eq!(bash(json!({"command": "ls", "sandbox_permissions": "anything"})), None);
        assert_eq!(bash(json!({"command": "ls", "timeout_s": " 30 "})), None);
        assert_eq!(bash(json!({"command": "ls", "timeout_s": 1.5})), None);
        assert_eq!(bash(json!([])).unwrap(), "bash: arguments must be a JSON object; nothing was run");
        assert_eq!(
            bash(json!({"cmd": "é"})).unwrap(),
            "bash: missing or invalid argument(s) command; nothing was run. Received: {\"cmd\": \"\\u00e9\"}"
        );
        for bad in [json!("soon"), json!([1]), json!("")] {
            assert!(bash(json!({"command": "ls", "timeout_s": bad})).unwrap().contains("timeout_s must be a number"));
        }
        assert_eq!(invalid_arguments(Some("other"), &json!({})), None);
        assert!(invalid_arguments(None, &json!(3)).unwrap().starts_with("None: "));
    }
}
