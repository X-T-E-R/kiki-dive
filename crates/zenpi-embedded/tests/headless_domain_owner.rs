#[path = "support/sequential_host.rs"]
mod sequential_host;
use sequential_host::run_headless_sequential;

use serde_json::Value;
use tempfile::tempdir;
use zenpi::{core::Agent, session::SessionStore};

fn records(bytes: &[u8]) -> Vec<Value> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).expect("valid JSONL response"))
        .collect()
}

#[test]
fn headless_layout_and_pane_owner_persist_project_state_and_fail_closed() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let previous = std::env::var_os("ZENPI_HOME");
    unsafe { std::env::set_var("ZENPI_HOME", &home) };
    let session_path = dir.path().join("session.jsonl");
    let agent = Agent::with_echo(SessionStore::open(&session_path).unwrap());
    let input = [
        serde_json::json!({"type":"command","id":"pane","text":"/pane collapse resources"}),
        serde_json::json!({"type":"command","id":"layout","text":"/layout show"}),
        serde_json::json!({"type":"command","id":"bad","text":"/pane focus terminal"}),
        serde_json::json!({"type":"shutdown","id":"shutdown"}),
    ]
    .into_iter()
    .map(|value| serde_json::to_string(&value).unwrap())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let mut output = Vec::new();
    run_headless_sequential(agent, input.into_bytes(), &mut output).unwrap();
    let records = records(&output);
    assert_eq!(
        records
            .iter()
            .find(|record| record["id"] == "pane")
            .unwrap()["success"],
        true
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record["id"] == "layout")
            .unwrap()["data"]["accepted"],
        true
    );
    let bad = records.iter().find(|record| record["id"] == "bad").unwrap();
    assert_eq!(bad["success"], false);
    assert_eq!(bad["code"], "pane_unavailable");
    assert!(home.join("layout.json").is_file());
    assert!(
        std::fs::read_to_string(home.join("layout.json"))
            .unwrap()
            .contains("resources")
    );
    if let Some(value) = previous {
        unsafe { std::env::set_var("ZENPI_HOME", value) };
    } else {
        unsafe { std::env::remove_var("ZENPI_HOME") };
    }
}
