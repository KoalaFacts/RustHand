//! Named connections: saving, switching and removing them. No service is called.

use rusthand_app::connections::{clean_models, validate, Refusal, Save};
use rusthand_app::settings::{Config, Home};
use serde_json::{json, Value};
use std::path::Path;
use tempfile::TempDir;

fn home() -> (TempDir, Home) {
    let dir = tempfile::tempdir().unwrap();
    let home = Home(dir.path().join("home"));
    std::fs::create_dir_all(&home.0).unwrap();
    (dir, home)
}

fn chat(base: &str, model: &str) -> Value {
    json!({"provider": "openai-chat", "api_base": base, "model": model})
}

fn add(home: &Home, name: &str, config: Value, key: Option<&str>, default: bool) -> String {
    home.save_connection(&Save { name, config, key, default, ..Save::default() }).unwrap().id
}

fn new_config(home: &Home) -> Config {
    home.new_config(Path::new("/w"), true, &Config::new()).unwrap()
}

fn item(home: &Home, id: &str) -> Value {
    let all = home.connections().unwrap();
    all["items"].as_array().unwrap().iter().find(|p| p["id"] == id).unwrap().clone()
}

#[test]
fn looking_changes_no_file_and_older_settings_become_the_first_connection() {
    let (_dir, home) = home();
    let old = json!({"provider": "openai-chat", "model": "legacy", "auth": "none", "api_base": "http://localhost:9000/v1",
        "bash_timeout_s": 39, "unknown": "keep"});
    std::fs::write(home.settings_path(), old.to_string()).unwrap();
    let seen = home.connections().unwrap();
    assert_eq!((&seen["active"], seen["items"].as_array().unwrap().len()), (&json!("current"), 1));
    assert_eq!(std::fs::read_to_string(home.settings_path()).unwrap(), old.to_string());
    let id = add(&home, "Work", chat("https://work.example/v1", "custom"), None, false);
    let settings = home.read_settings().unwrap();
    assert_eq!(
        (&settings["model"], &settings["unknown"], &settings["bash_timeout_s"]),
        (&json!("legacy"), &json!("keep"), &json!(39))
    );
    home.activate_connection(&id, None).unwrap();
    assert_eq!(new_config(&home)["model"], "custom");
    home.activate_connection("current", None).unwrap();
    assert_eq!(new_config(&home)["model"], "legacy");
}

#[test]
fn each_connection_has_its_own_key_and_none_is_shown() {
    let (_dir, home) = home();
    let ids = ["a", "b"].map(|name| {
        let config = chat(&format!("https://{name}.example/v1/"), "shared");
        add(&home, name, config, Some(&format!("fake-{name}")), false)
    });
    let rows = ids.each_ref().map(|id| item(&home, id));
    assert_ne!(rows[0]["config"]["api_key_env"], rows[1]["config"]["api_key_env"]);
    assert_eq!(rows[0]["credential"]["source"], "saved");
    let settings = std::fs::read_to_string(home.settings_path()).unwrap();
    assert!(!home.connections().unwrap().to_string().contains("fake-") && !settings.contains("fake-"));
    for (id, name) in [(&ids[0], "a"), (&ids[1], "b"), (&ids[0], "a")] {
        home.activate_connection(id, None).unwrap();
        let config = new_config(&home);
        assert_eq!(config["connection_id"], id.as_str());
        assert_eq!(config["api_base"], format!("https://{name}.example/v1"));
    }
}

#[test]
fn a_connection_is_changed_renamed_and_deleted() {
    let (_dir, home) = home();
    let config = chat("https://work.example/v1", "custom");
    let id = add(&home, "Work", config.clone(), Some("fake-key"), true);
    home.save_setting("model", "cli".into()).unwrap(); // another command's change reaches the profile
    home.activate_connection("current", Some("gpt-6-sol")).unwrap();
    home.activate_connection(&id, None).unwrap();
    assert_eq!(home.read_settings().unwrap()["model"], "cli");

    home.save_connection_models(&id, &["m1", " m1 ", "", "m2"]).unwrap();
    let current = item(&home, &id)["config"].clone();
    let renamed = Save { id: Some(&id), name: " Better ", config: current.clone(), ..Save::default() };
    assert!(!home.save_connection(&renamed).unwrap().check_required);
    let row = item(&home, &id);
    assert_eq!((&row["name"], &row["models"]), (&json!("Better"), &json!(["m1", "m2"])));
    assert_eq!(home.saved_models(&new_config(&home)).unwrap(), ["m1", "m2"]);
    let mut moved = current;
    moved["api_base"] = "https://other.example/v1".into();
    let old = new_config(&home);
    assert!(
        home.save_connection(&Save { id: Some(&id), name: "Better", config: moved, ..Save::default() })
            .unwrap()
            .check_required
    );
    assert_eq!(home.saved_models(&old), None); // an old session's service is another one now
    home.save_connection_models(&id, &[]).unwrap();
    assert_eq!(item(&home, &id)["models"], Value::Null);

    let refused = home.delete_connection(&id).unwrap_err();
    assert_eq!((refused.status, refused.message.contains("another default")), (409, true));
    home.activate_connection("current", None).unwrap();
    home.delete_connection(&id).unwrap();
    assert_eq!(home.delete_connection(&id).unwrap_err().status, 404);
    assert_eq!(home.activate_connection(&id, None), Err(Refusal::new(404, "Connection not found.")));
    assert!(home.store().api_keys().values().any(|key| key == "fake-key")); // another may share it
}

#[test]
fn a_connection_that_makes_no_sense_changes_nothing() {
    let (_dir, home) = home();
    home.save_setting("model", "kept".into()).unwrap();
    let before = std::fs::read(home.settings_path()).unwrap();
    for config in [
        json!({"provider": "typo"}),
        json!({"api_base": "http://remote.example/v1"}),
        json!({"api_base": "https://user:pw@x.example/v1"}),
        json!({"api_base": "https://x.example/v1?key=1"}),
        json!({"api_base": "file:///etc/passwd"}),
        json!({"api_base": "https://{resource}.openai.azure.com/openai/v1"}),
        json!({"auth": "chatgpt", "api_base": "https://proxy.example/v1"}),
        json!({"provider": "openai-chat", "auth": "chatgpt"}),
        json!({"provider": "anthropic", "auth": "google", "api_base": "https://x.example/v1"}),
        json!({"provider": "anthropic", "auth": "none"}),
        json!({"api_key_env": "BAD NAME"}),
        json!({"context_window": true}),
        json!({"max_output_tokens": 0}),
        json!({"service_tier": "a b"}),
        json!({"request_extra": []}),
        json!({"gateway": {"api_base": "https://x.example", "other": 1}}),
        json!({"gateway": {"api_base": "http://x.example"}}),
        json!({"model_options": {"private": {"headers": {"secret": "not-supported"}}}}),
        json!({"model_options": {"private": {"context_window": -1}}}),
        json!({"bash_timeout_s": 5}),
        json!([]),
    ] {
        let save = Save { name: "Broken", config: config.clone(), key: Some("fake-key"), ..Save::default() };
        assert_eq!(home.save_connection(&save).unwrap_err().status, 400, "{config}");
    }
    let fine = chat("https://x.example/v1", "m");
    for save in [
        Save { name: " ", config: fine.clone(), ..Save::default() },
        Save { name: "x", config: fine.clone(), key: Some(" "), ..Save::default() },
        Save { name: "x", config: fine.clone(), key: Some("k"), remove_key: true, ..Save::default() },
        Save { name: "x", config: fine, id: Some("nobody"), key: Some("k"), ..Save::default() },
        Save {
            name: "x",
            config: json!({"provider": "openai-chat"}),
            key: Some("k"),
            default: true,
            ..Save::default()
        },
    ] {
        assert!(home.save_connection(&save).is_err(), "{save:?}");
    }
    assert_eq!(std::fs::read(home.settings_path()).unwrap(), before);
    assert!(home.store().api_keys().is_empty());
}

#[test]
fn addresses_on_this_machine_may_be_plain_http() {
    for base in ["http://127.0.0.1:4000/v1/", "http://localhost:11434/v1", "http://[::1]:80/v1", "https://x.example/v1"]
    {
        let config = validate(&json!({"provider": "openai-chat", "api_base": base})).unwrap();
        assert_eq!(config["api_base"], base.trim_end_matches('/'));
    }
    assert!(clean_models(&["a\nb"]).is_err() && clean_models(&["x".repeat(1001).as_str()]).is_err());
}

#[test]
fn a_picker_shows_its_connection_and_nothing_of_the_active_one() {
    let (_dir, home) = home();
    let gateway = json!({"api_base": "https://gateway.example/v1", "api_key_env": "GW_KEY"});
    home.save_setting("gateway", gateway.clone()).unwrap();
    let mut local = chat("http://localhost:9000/v1", "local");
    local["auth"] = "none".into();
    let id = add(&home, "Local", local, None, false);
    let config = home.picker_config(&id, Path::new("/w")).unwrap();
    assert_eq!((&config["api_base"], &config["auth"]), (&json!("http://localhost:9000/v1"), &json!("none")));
    assert_eq!((&config["gateway"], &config["connection_id"]), (&Value::Null, &json!(id)));
    let config = home.picker_config("current", Path::new("/w")).unwrap();
    assert_eq!((&config["api_key_env"], &config["gateway"]), (&json!("GW_KEY"), &gateway));
    assert_eq!(home.picker_config("nobody", Path::new("/w")).unwrap_err().status, 404);
    let presets = home.connections().unwrap()["presets"].clone();
    let azure = presets.as_array().unwrap().iter().find(|p| p["id"] == "azure").unwrap();
    assert_eq!((&azure["deployment"], &azure["places"]["resource"]["value"]), (&json!(true), &json!("")));
}
