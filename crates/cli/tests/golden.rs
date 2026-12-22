//! Settings, connections and small text helpers against upstream's own answers (tests/golden/settings.json, generated
//! from the commit pinned in PLAN.md).

use rusthand_app::connections::switch_provider;
use rusthand_app::context::front_matter;
use rusthand_app::session::clip_title;
use rusthand_app::settings::{fit_effort, Config, Home};
use rusthand_runtime::util::write_json;
use serde_json::{json, Value};
use std::path::Path;

fn golden(part: &str) -> Vec<Value> {
    let all: Value = serde_json::from_str(include_str!("golden/settings.json")).unwrap();
    all[part].as_array().unwrap().clone()
}

fn config(value: &Value) -> Config {
    value.as_object().unwrap().clone()
}

#[test]
fn new_sessions_get_upstreams_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home(dir.path().into());
    for case in golden("new_config") {
        write_json(&home.settings_path(), &case["settings"]).unwrap();
        let interactive = case["interactive"] == true;
        let got = home.new_config(Path::new("/w"), interactive, &config(&case["overrides"])).unwrap();
        assert_eq!(Value::Object(got), case["want"], "{} {}", case["settings"], case["overrides"]);
    }
}

#[test]
fn switching_the_provider_keeps_upstreams_profiles() {
    for case in golden("switch") {
        let mut data = config(&case["settings"]);
        let dropped = switch_provider(&mut data, case["provider"].as_str().unwrap(), &config(&case["extra"])).unwrap();
        assert_eq!(json!(dropped), case["dropped"], "{}", case["settings"]);
        // profile IDs are random
        let name = |id: &str, p: &Value| match id {
            "current" => id.to_string(),
            _ => format!("{}#{}", p["name"].as_str().unwrap(), p["config"]["api_base"].as_str().unwrap_or_default()),
        };
        let profiles = config(&data["connections"]);
        let active = data["active_connection"].as_str().unwrap().to_string();
        data.insert("active_connection".into(), name(&active, &profiles[&active]).into());
        let renamed: Config = profiles.iter().map(|(id, p)| (name(id, p), p.clone())).collect();
        data.insert("connections".into(), renamed.into());
        assert_eq!(Value::Object(data), case["want"], "{} -> {}", case["settings"], case["provider"]);
    }
}

#[test]
fn small_helpers_answer_as_upstreams() {
    for case in golden("fit") {
        let offered: Vec<String> = serde_json::from_value(case["offered"].clone()).unwrap();
        assert_eq!(fit_effort(&case["effort"], &offered), case["want"], "{case}");
    }
    for case in golden("front_matter") {
        assert_eq!(json!(front_matter(case["text"].as_str().unwrap())), case["want"], "{case}");
    }
    for case in golden("clip_title") {
        assert_eq!(clip_title(case["text"].as_str().unwrap(), 80), case["want"], "{case}");
    }
    let dir = tempfile::tempdir().unwrap();
    let all: Value = serde_json::from_str(include_str!("golden/settings.json")).unwrap();
    for (model, want) in all["metadata"].as_object().unwrap() {
        assert_eq!(&Value::Object(Home(dir.path().into()).model_metadata(model)), want, "{model}");
    }
}
