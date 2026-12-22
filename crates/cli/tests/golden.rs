//! Settings, connections and small text helpers against upstream's own answers (tests/golden/settings.json, generated
//! from the commit pinned in PLAN.md).

use rusthand_app::connections::switch_provider;
use rusthand_app::context::front_matter;
use rusthand_app::export;
use rusthand_app::modelicons::icon_for;
use rusthand_app::session::clip_title;
use rusthand_app::settings::{fit_effort, Config, Home};
use rusthand_runtime::util::write_json;
use serde_json::{json, Value};
use std::collections::BTreeMap;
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

#[test]
fn a_session_is_exported_as_upstream_does() {
    let golden: Value = serde_json::from_str(include_str!("golden/export.json")).unwrap();
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("sessions").join(golden["session"]["id"].as_str().unwrap());
    let place = dir.to_string_lossy().into_owned();
    for folder in ["log", ".state"] {
        std::fs::create_dir_all(dir.join(folder)).unwrap();
    }
    for (name, text) in golden["files"].as_object().unwrap() {
        std::fs::write(dir.join(name), text.as_str().unwrap()).unwrap();
    }
    let mut journal = String::new();
    for event in golden["journal"].as_array().unwrap() {
        let mut event = event.clone();
        if let Some(name) = event["output"].as_str().and_then(|o| o.strip_prefix("@DIR@/")).map(String::from) {
            event["output"] = dir.join(name).to_string_lossy().into();
        }
        journal += &(event.to_string() + "\n");
    }
    std::fs::write(dir.join("log").join("journal.jsonl"), journal + "not json\n").unwrap();
    for (name, part) in [
        ("transcript.json", "transcript"),
        ("session.json", "session"),
        ("config.json", "config"),
        (".state/meta.json", "meta"),
    ] {
        write_json(&dir.join(name), &golden[part]).unwrap();
    }
    let mut got = export::timeline(&dir);
    for entry in &mut got {
        if let Some(path) = entry["result"]["output"].as_str().map(|p| p.replace(&place, "@DIR@").replace('\\', "/")) {
            entry["result"]["output"] = path.into();
        }
    }
    let want = golden["timeline"].as_array().unwrap();
    for (i, (got, want)) in got.iter().zip(want).enumerate() {
        assert_eq!(got, want, "entry {i}");
    }
    assert_eq!(got.len(), want.len());
    let same_lines = |got: &str, want: &Value| {
        let want = want.as_str().unwrap();
        for (i, (got, want)) in got.lines().zip(want.lines()).enumerate() {
            assert_eq!(got, want, "line {}", i + 1);
        }
        assert_eq!(got.lines().count(), want.lines().count());
    };
    same_lines(&export::markdown(&dir), &golden["markdown"]);
    let page = export::html(&dir);
    let page = &page[page.find("</style>").unwrap()..];
    let (body, end) = page.split_once("<footer>").unwrap();
    let (want, want_end) = golden["html"].as_str().unwrap().split_once("<footer>").unwrap();
    // one entry a line, and tags apart, so that a difference is easy to see
    let apart = |html: &str| html.replace("><", ">\n<");
    same_lines(&apart(body), &apart(want).into());
    assert_eq!(end.rsplit("session ").next(), want_end.rsplit("session ").next());
}

#[test]
fn models_get_upstreams_icons() {
    let golden: BTreeMap<String, String> = serde_json::from_str(include_str!("golden/icons.json")).unwrap();
    let wrong = golden.iter().filter(|(name, icon)| icon_for(name).unwrap_or_default() != **icon);
    let wrong: Vec<String> = wrong.map(|(name, icon)| format!("{name}: {:?}, not {icon}", icon_for(name))).collect();
    assert!(wrong.is_empty() && golden.len() > 400, "{wrong:#?}");
}
