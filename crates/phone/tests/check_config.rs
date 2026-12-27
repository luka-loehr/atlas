use serde_json::json;
use std::{fs, process::Command};

#[test]
fn check_config_validates_before_starting_any_services() {
    let path =
        std::env::temp_dir().join(format!("atlas-phone-{:032x}.json", rand::random::<u128>()));
    let mut config = json!({
        "listen": "100.64.0.2:8792",
        "clients": [{"owner":"demo", "ip":"100.64.0.3", "sha256":"0".repeat(64), "devices":["one"]}],
        "devices": [{"name":"one","serial":"test1"},{"name":"two","serial":"test2"}]
    });
    let check = |value: &serde_json::Value| {
        fs::write(&path, value.to_string()).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_atlas-phoned"))
            .arg("--check-config")
            .arg(&path)
            .env("ADB", "not-an-adb-executable")
            .output()
            .unwrap();
        fs::remove_file(&path).unwrap();
        assert!(output.stdout.is_empty());
        output
    };
    let valid = check(&config);
    assert!(valid.status.success(), "{valid:?}");
    assert!(valid.stderr.is_empty());
    config["devices"][1]["name"] = json!("one");
    let duplicate = check(&config);
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("duplicate device alias"));
}
