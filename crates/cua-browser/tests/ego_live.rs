//! Real end-to-end check against the locally installed official `ego-browser` CLI.
//!
//! The script runs in a freshly named isolated TaskSpace and always closes it
//! in `finally { await task.finish({ keep: [] }) }`, so it never leaves an
//! orphan Space and never touches any user Space or tab.

use std::time::{Duration, Instant};

use cua_browser::EgoRunner;
use divekit_contract::ExecutionEpoch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SCRIPT: &str = r##"
const name = "rustcua-stage1b-e2e-" + Date.now();
const task = await taskSpace(name);
try {
  const page = task.page("p1");
  const html = '<!doctype html><html><head><meta charset="utf-8"></head>' +
    '<body><input id="q" value="上海"><div id="out"></div></body></html>';
  await page.goto("data:text/html;charset=utf-8," + encodeURIComponent(html));
  await page.evaluate(() => {
    document.querySelector("#out").textContent = document.querySelector("#q").value;
  });
  console.log(await page.snapshot());
} finally {
  await task.finish({ keep: [] });
}
"##;

#[tokio::test]
async fn ego_runner_live_status_and_snapshot_roundtrip() {
    let runner = EgoRunner::discover().expect("ego-browser must be installed for the ego_live test");
    let cancel = CancellationToken::new();

    let status = runner.status(cancel.clone()).await;
    println!("ego-browser status: {status:?}");
    assert!(status.available, "ego-browser CLI unavailable: {status:?}");
    assert!(status.cli_version.is_some(), "expected --version output: {status:?}");

    let output = runner
        .run(Uuid::new_v4(), ExecutionEpoch(1), SCRIPT, Some(60_000), cancel)
        .await;
    // `ego-browser nodejs` forwards script console output to stderr; stdout is empty.
    let combined = format!("{}{}", output.stdout, output.stderr);
    println!("ego stdout:\n{}", output.stdout);
    println!("ego stderr:\n{}", output.stderr);
    assert!(
        output.ok,
        "ego-browser run failed: exit={:?} error={:?}",
        output.exit_code, output.error
    );
    assert!(
        combined.contains("上海"),
        "page snapshot must contain 上海: {combined}"
    );
}

#[tokio::test]
async fn ego_runner_timeout_and_cancel_terminate_hung_script() {
    let runner = EgoRunner::discover().expect("ego-browser must be installed for the ego_live test");
    let dir = tempfile::tempdir().expect("temp dir");

    let build_delayed_script = |pid_file: &std::path::Path, late_file: &std::path::Path| {
        let pid_js = serde_json::to_string(&pid_file.to_string_lossy().to_string()).unwrap();
        let late_js = serde_json::to_string(&late_file.to_string_lossy().to_string()).unwrap();
        format!(
            r#"import fs from "node:fs";
fs.writeFileSync({pid_js}, String(process.pid));
await new Promise((resolve) => setTimeout(resolve, 4000));
fs.writeFileSync({late_js}, "LATE_SIDE_EFFECT");"#
        )
    };

    // 1. Official `--timeout-ms 2000` must terminate the isolated session runtime
    //    inside ego.exe so the 4s delayed write NEVER happens even past 5.5s.
    let pid_timeout = dir.path().join("pid_timeout.txt");
    let late_timeout = dir.path().join("late_timeout.txt");
    let timeout_script = build_delayed_script(&pid_timeout, &late_timeout);
    let started_timeout = Instant::now();
    let timed_out = runner
        .run(
            Uuid::new_v4(),
            ExecutionEpoch(1),
            &timeout_script,
            Some(2_000),
            CancellationToken::new(),
        )
        .await;
    assert!(timed_out.timed_out, "expected timeout: {timed_out:?}");
    assert!(!timed_out.ok);
    assert!(pid_timeout.exists(), "script must have actually started before timeout");

    // 2. Cancelling after the script has started must kill our CLI child and
    //    abort the official `--session` runtime so its 4s delayed write NEVER happens.
    let pid_cancel = dir.path().join("pid_cancel.txt");
    let late_cancel = dir.path().join("late_cancel.txt");
    let cancel_script = build_delayed_script(&pid_cancel, &late_cancel);
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let runner_clone = runner.clone();
    let started_cancel = Instant::now();
    let handle = tokio::spawn(async move {
        runner_clone
            .run(Uuid::new_v4(), ExecutionEpoch(1), &cancel_script, Some(60_000), cancel)
            .await
    });
    let pid_deadline = Instant::now() + Duration::from_secs(5);
    while !pid_cancel.exists() {
        assert!(Instant::now() < pid_deadline, "cancel script never wrote PID file");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let cancel_sent = Instant::now();
    cancel_trigger.cancel();
    let cancelled = handle.await.expect("join cancelled run");
    assert!(cancelled.cancelled, "expected cancellation: {cancelled:?}");
    assert!(!cancelled.ok);
    assert!(
        cancel_sent.elapsed() < Duration::from_secs(3),
        "cancel must terminate promptly, took {:?}",
        cancel_sent.elapsed()
    );

    // Wait past 5.2s since both scripts started and prove zero late side effects.
    for started in [started_timeout, started_cancel] {
        if let Some(remaining) = Duration::from_millis(5_200).checked_sub(started.elapsed()) {
            tokio::time::sleep(remaining).await;
        }
    }
    assert!(
        !late_timeout.exists(),
        "R4 FAILED: timed-out ego-browser session still wrote late marker file!"
    );
    assert!(
        !late_cancel.exists(),
        "R4 FAILED: cancelled ego-browser session still wrote late marker file!"
    );
}
