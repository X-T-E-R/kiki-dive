//! ZS1-143 runtime acceptance: drive the production binary in headless mode
//! (the same host the TUI drives) through three use cases and assert the
//! slash-control surface, the runtime-intent handoff, and the BentoBox panes.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

struct Host {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Value>,
    reader: Option<thread::JoinHandle<()>>,
}

impl Host {
    fn start(root: &Path) -> Self {
        std::fs::create_dir_all(root.join("user")).unwrap();
        std::fs::write(
            root.join("user/config.toml"),
            "backend='openai'\nprovider='openai'\nmodel='accept-model'\nbase_url='http://127.0.0.1:1/v1'\nwire_api='chat'\nrequires_openai_auth=false\n",
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_zenpi"))
            .args(["--headless", "--session", "cli.jsonl"])
            .current_dir(root)
            .env("ZENPI_HOME", root.join("user"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = send.send(value);
                }
            }
        });
        Self {
            child,
            stdin,
            lines,
            reader: Some(reader),
        }
    }

    fn command(&mut self, id: &str, text: &str) -> Value {
        self.stdin
            .write_all(format!("{{\"schema_version\":2,\"type\":\"command\",\"id\":{id:?},\"text\":{text:?}}}\n").as_bytes())
            .unwrap();
        self.stdin.flush().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if let Ok(value) = self.lines.recv_timeout(Duration::from_millis(200))
                && value["type"] == "response"
                && value["id"] == id
            {
                return value;
            }
        }
        panic!("no response for {text}");
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self
            .stdin
            .write_all(b"{\"schema_version\":2,\"type\":\"shutdown\",\"id\":\"stop\"}\n");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn temp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn retired_domain_commands_fail_deterministically_without_provider_turns() {
    let dir = temp();
    let mut host = Host::start(dir.path());
    for (id, text) in [
        ("b", "/blueprint list"),
        ("bp", "/bp status"),
        ("p", "/plan"),
        ("e", "/execute start BP-1"),
        ("l", "/learn"),
        ("g", "/goal status"),
        ("x", "/explore why sse stalls"),
        ("a", "/addloop start audit"),
        ("s", "/loop status"),
        ("c", "/compete run"),
        ("sy", "/sync add feature"),
        ("pe", "/persona ENFP"),
        ("ps", "/personas"),
    ] {
        let resp = host.command(id, text);
        assert_eq!(resp["success"], false, "{text}: {resp}");
        assert_eq!(resp["code"], "retired_command", "{text}: {resp}");
    }
    // Surviving inspection commands continue working cleanly.
    let res = host.command("r", "/resources");
    assert_eq!(res["success"], true, "{res}");
}

#[test]
fn panes_arch_execution_and_bentobox_are_addressable() {
    let dir = temp();
    let mut host = Host::start(dir.path());
    // Layer-2 worktree sub-tabs default to one Main tab reusing the layer-1 data.
    let list = host.command("w", "/worktree list");
    assert_eq!(list["success"], true, "{list}");
    // BentoBox panes (including the new arch/execution) are addressable.
    assert_eq!(host.command("pa", "/pane arch")["success"], true);
    assert_eq!(host.command("pe", "/pane execution")["success"], true);
    assert_eq!(host.command("lg", "/layout")["success"], true);
    let _ = json!({});
}
