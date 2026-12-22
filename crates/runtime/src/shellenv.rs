//! The environment bash commands get (`shell_environment_policy`).
//!
//! Commands are not sandboxed, so this is not a security boundary; it keeps API keys and tokens out of commands for
//! people who ask for that, so the model does not see them in a command's output by accident.

use crate::util::{py_str, truthy};
use regex::Regex;
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

pub type Env = BTreeMap<OsString, OsString>;

const CORE_ENV: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "RUSTHAND_HOME",
    "RUSTHAND_SESSION",
    "FREEHAND_SESSION",
];
/// What Windows programs need to start at all, and where they find the person's files.
const CORE_ENV_WINDOWS: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMMONPROGRAMFILES",
    "COMSPEC",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PUBLIC",
    "SYSTEMDRIVE",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "WINDIR",
    "MSYSTEM",
];
const DEFAULT_ENV_EXCLUDES: &[&str] = &["*KEY*", "*SECRET*", "*TOKEN*"];

/// This process's environment.
pub fn current() -> Env {
    std::env::vars_os().collect()
}

/// Set a variable; on Windows names differ only by more than case, so `Path` is replaced by `PATH`.
pub fn set(env: &mut Env, name: impl AsRef<OsStr>, value: impl Into<OsString>) {
    let name = name.as_ref();
    if cfg!(windows) {
        env.retain(|k, _| !k.eq_ignore_ascii_case(name));
    }
    env.insert(name.to_os_string(), value.into());
}

/// Subprocess environment filtering according to `shell_environment_policy`.
///
/// Defaults to inherit="all" with ignore_default_excludes=true so workflows keep working out of the box; setting
/// ignore_default_excludes=false drops variables matching *KEY*, *SECRET*, *TOKEN* (case-insensitive).
pub fn filter_env(env: &Env, policy: &Value) -> Env {
    filter_for(env, policy, cfg!(windows))
}

fn filter_for(env: &Env, policy: &Value, windows: bool) -> Env {
    if !policy.is_object() || !truthy(policy) {
        return env.clone();
    }
    let upper = |k: &OsString| k.to_string_lossy().to_uppercase();
    let inherit = policy["inherit"].as_str().unwrap_or("all").to_lowercase();
    let mut out: Env = match inherit.as_str() {
        "none" => Env::new(),
        "core" => {
            let core = |k: &OsString| {
                if windows {
                    let name = upper(k);
                    CORE_ENV.contains(&name.as_str()) || CORE_ENV_WINDOWS.contains(&name.as_str())
                } else {
                    k.to_str().is_some_and(|name| CORE_ENV.contains(&name))
                }
            };
            env.iter().filter(|(k, _)| core(k)).map(|(k, v)| (k.clone(), v.clone())).collect()
        }
        _ => env.clone(),
    };
    let named = |key: &str| -> Vec<String> {
        policy[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_uppercase).collect()
    };
    let mut excludes = named("exclude");
    if policy["ignore_default_excludes"] == false {
        excludes.extend(DEFAULT_ENV_EXCLUDES.iter().map(|p| p.to_string()));
    }
    let patterns = |names: Vec<String>| names.iter().map(|p| glob(p)).collect::<Vec<Regex>>();
    let excludes = patterns(excludes);
    out.retain(|k, _| !excludes.iter().any(|p| p.is_match(&upper(k))));
    let only = patterns(named("include_only"));
    if !only.is_empty() {
        out.retain(|k, _| only.iter().any(|p| p.is_match(&upper(k))));
    }
    for (k, v) in policy["set"].as_object().into_iter().flatten().filter(|(_, v)| !v.is_null()) {
        set(&mut out, k, py_str(v));
    }
    out
}

/// A shell-style pattern (`*`, `?`, `[abc]`, `[!abc]`) as a regular expression for whole names.
pub fn glob(pattern: &str) -> Regex {
    let mut re = String::from(r"(?s)\A(?:");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        i += 1;
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            '[' => {
                let negated = chars.get(i) == Some(&'!');
                let first = i + usize::from(negated);
                // a "]" right after the bracket is one of the characters
                let close = (first + 1..chars.len()).find(|&j| chars[j] == ']');
                let Some(close) = close else {
                    re.push_str(r"\[");
                    continue;
                };
                re.push_str(if negated { "[^" } else { "[" });
                for &c in &chars[first..close] {
                    if c != '-' && !c.is_alphanumeric() {
                        re.push('\\');
                    }
                    re.push(c);
                }
                re.push(']');
                i = close + 1;
            }
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push_str(r")\z");
    // a class that is not valid (a reversed range) matches nothing
    Regex::new(&re).unwrap_or_else(|_| Regex::new(r"[^\s\S]").expect("a valid pattern"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn base() -> Env {
        env(&[
            ("PATH", "/usr/bin"),
            ("HOME", "/tmp/u"),
            ("OPENAI_API_KEY", "sk-1"),
            ("MY_TOKEN", "t"),
            ("AWS_SECRET_ACCESS_KEY", "s"),
            ("NORMAL_VAR", "ok"),
        ])
    }

    #[test]
    fn policy_filters() {
        let filter = |policy: Value| filter_for(&base(), &policy, false);
        assert_eq!(filter(Value::Null), base());
        assert_eq!(filter(json!({})), base());
        assert_eq!(
            filter(json!({"inherit": "all", "ignore_default_excludes": false})),
            env(&[("PATH", "/usr/bin"), ("HOME", "/tmp/u"), ("NORMAL_VAR", "ok")])
        );
        assert_eq!(
            filter(json!({"inherit": "core", "exclude": ["HOME"], "set": {"CUSTOM": 1, "GONE": null}})),
            env(&[("PATH", "/usr/bin"), ("CUSTOM", "1")])
        );
        assert_eq!(filter(json!({"include_only": ["normal_*"]})), env(&[("NORMAL_VAR", "ok")]));
        assert_eq!(filter(json!({"inherit": "none", "set": {"A": true}})), env(&[("A", "True")]));
    }

    #[test]
    fn windows_core_names_are_kept_whatever_their_case() {
        let vars = env(&[("Path", "C:\\bin"), ("SystemRoot", "C:\\Windows"), ("Other", "x")]);
        let kept = filter_for(&vars, &json!({"inherit": "core"}), true);
        assert_eq!(kept, env(&[("Path", "C:\\bin"), ("SystemRoot", "C:\\Windows")]));
    }

    #[test]
    fn globs_match_whole_names() {
        for (pattern, name, want) in [
            ("A*C", "ABBC", true),
            ("A*C", "ABBCD", false),
            ("A?C", "AC", false),
            ("[AB]X", "BX", true),
            ("[!AB]X", "BX", false),
            ("[A-C]X", "BX", true),
            ("A.C", "ABC", false),
            ("A[", "A[", true),
            ("[]]", "]", true),
        ] {
            assert_eq!(glob(pattern).is_match(name), want, "{pattern} {name}");
        }
    }
}
