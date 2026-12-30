//! P1-2 regression tests: same-session Ego runtime reuse without leaking the
//! top-level `Console` lead-in declaration.
//!
//! The live tests only exercise Node-side state (`globalThis`, temp files) in
//! randomly named `rc-<uuid>` sessions, never touch any user TaskSpace or open
//! any page, and end every session with `process.exit(0)`.

use std::path::Path;
use std::time::{Duration, Instant};

use cua_browser::{EgoRunner, build_eval_expr};
use divekit_contract::ExecutionEpoch;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Serializes live session checks so latency measurements do not contend with
/// another test's Ego child process.
static LIVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn eval_expr_scopes_console_lead_in_inside_lexical_block() {
    let entry = r#"await import("file:///C:/tmp/round-1.mjs")"#;
    let expr = build_eval_expr(entry);
    assert_eq!(
        expr,
        r#"{ const { Console } = await import("node:console"); globalThis.console = new Console(process.stdout, process.stderr); await import("file:///C:/tmp/round-1.mjs"); } void 0;"#
    );
    assert!(
        expr.starts_with("{ const { Console } = await import(\"node:console\");"),
        "the Console declaration must start a lexical block: {expr}"
    );
    assert!(
        !expr.starts_with("const { Console }"),
        "the declaration must not leak into the persistent top-level eval scope: {expr}"
    );
    let entry_pos = expr.find(entry).expect("entry must be embedded verbatim");
    let block_close = expr.rfind('}').expect("lexical block must be closed");
    assert!(
        entry_pos < block_close,
        "the module import entry must run inside the lexical block: {expr}"
    );
    assert!(expr.ends_with("} void 0;"), "unexpected suffix: {expr}");
}

fn parse_marked_json(receipt: &divekit_contract::BrowserReceipt, marker: &str) -> Value {
    for text in [&receipt.stdout, &receipt.stderr] {
        for line in text.lines() {
            let trimmed = line.trim();
            if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(trimmed)
                && value.get("marker").and_then(Value::as_str) == Some(marker)
            {
                return value;
            }
        }
    }
    panic!(
        "missing JSON marker {marker:?} in ego output: stdout={:?} stderr={:?}",
        receipt.stdout, receipt.stderr
    );
}

fn combined_output(receipt: &divekit_contract::BrowserReceipt) -> String {
    format!("{}{}", receipt.stdout, receipt.stderr)
}

fn assert_clean_success(receipt: &divekit_contract::BrowserReceipt, label: &str) {
    let combined = combined_output(receipt);
    assert!(
        receipt.ok && !receipt.cancelled && !receipt.timed_out && receipt.error.is_none(),
        "{label} failed: ok={} cancelled={} timed_out={} exit={:?} error={:?} output={combined}",
        receipt.ok,
        receipt.cancelled,
        receipt.timed_out,
        receipt.exit_code,
        receipt.error
    );
    assert!(
        !combined.contains("already been declared"),
        "{label} hit repeated top-level declaration: {combined}"
    );
}

fn reuse_script(run_index: usize) -> String {
    let x = 40 + run_index;
    format!(
        r#"// 中文注释：多行脚本，含 "双引号"、'单引号' 与 `反引号`
const x = {x};
globalThis.__p1EgoReuseCounter = (globalThis.__p1EgoReuseCounter || 0) + 1;
const label = "热复用-中文-\"引号\"-'单引号'";
console.log(JSON.stringify({{
  marker: "p1-ego-reuse",
  pid: process.pid,
  counter: globalThis.__p1EgoReuseCounter,
  x,
  label,
  multiline: "第一行\n第二行",
  run: {run_index},
}}));
"#
    )
}

fn isolation_script(slot: &str, value: &str) -> String {
    let slot_js = serde_json::to_string(slot).expect("slot json");
    let value_js = serde_json::to_string(value).expect("value json");
    format!(
        r#"const shared = {value_js};
globalThis.__p1EgoIsolationCounter = (globalThis.__p1EgoIsolationCounter || 0) + 1;
console.log(JSON.stringify({{
  marker: "p1-ego-isolation",
  pid: process.pid,
  slot: {slot_js},
  counter: globalThis.__p1EgoIsolationCounter,
  foreign: typeof globalThis.__p1EgoForeign,
  shared,
}}));
if ({slot_js} === "A") globalThis.__p1EgoForeign = "A-secret";
"#
    )
}

fn delayed_side_effect_script(pid_file: &Path, late_file: &Path) -> String {
    let pid_js = serde_json::to_string(&pid_file.to_string_lossy()).expect("pid path json");
    let late_js = serde_json::to_string(&late_file.to_string_lossy()).expect("late path json");
    format!(
        r#"import fs from "node:fs";
fs.writeFileSync({pid_js}, String(process.pid));
await new Promise((resolve) => setTimeout(resolve, 4000));
fs.writeFileSync({late_js}, "LATE_SIDE_EFFECT");"#
    )
}

async fn cleanup_session(runner: &EgoRunner, command_id: Uuid, label: &str) {
    let receipt = runner
        .run(
            command_id,
            ExecutionEpoch(1),
            "process.exit(0);",
            Some(10_000),
            CancellationToken::new(),
        )
        .await;
    eprintln!(
        "cleanup {label}: ok={} exit={:?} error={:?}",
        receipt.ok, receipt.exit_code, receipt.error
    );
    assert!(
        receipt.ok && receipt.exit_code == Some(0) && receipt.error.is_none(),
        "cleanup {label} must end the self-created session runtime cleanly: ok={} exit={:?} error={:?} stderr={}",
        receipt.ok,
        receipt.exit_code,
        receipt.error,
        receipt.stderr
    );
}

#[tokio::test]
async fn same_session_reuses_runtime_without_redeclaring_console() {
    let _guard = LIVE_LOCK.lock().await;
    let runner = EgoRunner::discover().expect("ego-browser CLI must be installed to run P1-2 live tests");
    let command_id = Uuid::new_v4();

    // Run 1 builds the session runtime; runs 2..N are warm same-session reuses.
    // Taking 6 warm samples keeps the median robust to single-call scheduler noise.
    const RUN_COUNT: usize = 7;
    let mut timings_ms = Vec::new();
    let mut receipts = Vec::new();
    for run_index in 1..=RUN_COUNT {
        let started = Instant::now();
        let receipt = runner
            .run(
                command_id,
                ExecutionEpoch(1),
                &reuse_script(run_index),
                Some(30_000),
                CancellationToken::new(),
            )
            .await;
        timings_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        receipts.push(receipt);
    }
    cleanup_session(&runner, command_id, "reuse").await;

    let mut counters = Vec::new();
    let mut pids = Vec::new();
    for (index, receipt) in receipts.iter().enumerate() {
        let label = format!("same-session run {}", index + 1);
        assert_clean_success(receipt, &label);
        let value = parse_marked_json(receipt, "p1-ego-reuse");
        let counter = value["counter"].as_u64().expect("counter number");
        counters.push(counter);
        pids.push(value["pid"].as_u64().expect("pid number"));
        assert_eq!(value["run"].as_u64(), Some((index + 1) as u64));
        assert_eq!(value["x"].as_i64(), Some((41 + index) as i64));
        assert_eq!(value["label"].as_str(), Some("热复用-中文-\"引号\"-'单引号'"));
        assert_eq!(value["multiline"].as_str(), Some("第一行\n第二行"));
    }

    let warm_ms: Vec<f64> = timings_ms[1..].to_vec();
    let mut sorted_warm = warm_ms.clone();
    sorted_warm.sort_by(f64::total_cmp);
    let mid = sorted_warm.len() / 2;
    let warm_p50 = if sorted_warm.len() % 2 == 1 {
        sorted_warm[mid]
    } else {
        (sorted_warm[mid - 1] + sorted_warm[mid]) / 2.0
    };
    eprintln!(
        "P1-2 same-session timings ms: 1st={:.2} 2nd={:.2} 3rd={:.2} warm_p50={:.2} target_40ms_met={} all={:?}",
        timings_ms[0],
        timings_ms[1],
        timings_ms[2],
        warm_p50,
        warm_p50 <= 40.0,
        timings_ms
    );

    assert_eq!(
        counters,
        (1..=RUN_COUNT as u64).collect::<Vec<_>>(),
        "session runtime counter must increment one per run"
    );
    for (index, pid) in pids.iter().enumerate().skip(1) {
        assert_eq!(
            *pid, pids[0],
            "run {} must reuse the same runtime PID as run 1",
            index + 1
        );
    }
    // Wall clock on a shared Windows host includes scheduler/child-spawn noise,
    // so the hard regression gate is that warm runs drop well below the cold
    // runtime build; the 40 ms p50 acceptance target is reported above.
    let cold_ms = timings_ms[0];
    assert!(
        timings_ms[1] < cold_ms && timings_ms[2] < cold_ms,
        "2nd/3rd runs must be faster than the cold 1st run: {:?}",
        timings_ms
    );
    assert!(
        warm_p50 <= cold_ms * 0.75,
        "warm same-session p50 ({:.2} ms) must drop well below cold first run ({:.2} ms): {:?}",
        warm_p50,
        cold_ms,
        timings_ms
    );
    assert!(
        warm_p50 <= 100.0,
        "warm same-session p50 must stay in the hot-runtime range (40 ms target, 100 ms hard ceiling), got {:.2} ms: {:?}",
        warm_p50,
        timings_ms
    );
}

#[tokio::test]
async fn different_sessions_are_fully_isolated() {
    let _guard = LIVE_LOCK.lock().await;
    let runner = EgoRunner::discover().expect("ego-browser CLI must be installed to run P1-2 live tests");
    let session_a = Uuid::new_v4();
    let session_b = Uuid::new_v4();

    let mut receipts = Vec::new();
    for (label, command_id, slot, value) in [
        ("A run 1", session_a, "A", "A-1"),
        ("B run 1", session_b, "B", "B-1"),
        ("A run 2", session_a, "A", "A-2"),
        ("B run 2", session_b, "B", "B-2"),
    ] {
        let receipt = runner
            .run(
                command_id,
                ExecutionEpoch(1),
                &isolation_script(slot, value),
                Some(30_000),
                CancellationToken::new(),
            )
            .await;
        receipts.push((label, slot, value, receipt));
    }
    cleanup_session(&runner, session_a, "isolation A").await;
    cleanup_session(&runner, session_b, "isolation B").await;

    for (label, slot, value, receipt) in &receipts {
        assert_clean_success(receipt, label);
        let parsed = parse_marked_json(receipt, "p1-ego-isolation");
        assert_eq!(parsed["slot"].as_str(), Some(*slot));
        assert_eq!(parsed["shared"].as_str(), Some(*value));
    }

    let counters: Vec<u64> = receipts
        .iter()
        .map(|(_, _, _, receipt)| parse_marked_json(receipt, "p1-ego-isolation")["counter"].as_u64().unwrap())
        .collect();
    assert_eq!(
        counters,
        vec![1, 1, 2, 2],
        "each session must maintain its own counter without cross-talk"
    );
    // A run 1 starts clean, B never sees A's global write, A run 2 still sees
    // A's own write, B run 2 still never sees it.
    let foreign: Vec<String> = receipts
        .iter()
        .map(|(_, _, _, receipt)| {
            parse_marked_json(receipt, "p1-ego-isolation")["foreign"]
                .as_str()
                .expect("foreign state string")
                .to_owned()
        })
        .collect();
    assert_eq!(
        foreign,
        vec!["undefined", "undefined", "string", "undefined"],
        "globalThis state must be isolated per command_id session"
    );
}

#[tokio::test]
async fn timeout_and_cancel_stop_isolated_session_runtime() {
    let _guard = LIVE_LOCK.lock().await;
    let runner = EgoRunner::discover().expect("ego-browser CLI must be installed to run P1-2 live tests");
    let dir = tempfile::tempdir().expect("temp dir");

    // 1. Official `--timeout-ms 1200` must stop the session runtime so the
    //    delayed side effect after 4 s never happens.
    let timeout_session = Uuid::new_v4();
    let pid_timeout = dir.path().join("pid_timeout.txt");
    let late_timeout = dir.path().join("late_timeout.txt");
    let timeout_script = delayed_side_effect_script(&pid_timeout, &late_timeout);
    let started_timeout = Instant::now();
    let timed_out = runner
        .run(
            timeout_session,
            ExecutionEpoch(1),
            &timeout_script,
            Some(1_200),
            CancellationToken::new(),
        )
        .await;

    // 2. Cancellation after the script has started must terminate the child
    //    and Ego must stop its session runtime before the delayed write.
    let cancel_session = Uuid::new_v4();
    let pid_cancel = dir.path().join("pid_cancel.txt");
    let late_cancel = dir.path().join("late_cancel.txt");
    let cancel_script = delayed_side_effect_script(&pid_cancel, &late_cancel);
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let runner_clone = runner.clone();
    let started_cancel = Instant::now();
    let handle = tokio::spawn(async move {
        runner_clone
            .run(cancel_session, ExecutionEpoch(1), &cancel_script, Some(60_000), cancel)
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
    let cancel_elapsed = cancel_sent.elapsed();

    assert!(timed_out.timed_out, "expected timeout receipt: {timed_out:?}");
    assert!(!timed_out.ok);
    assert!(pid_timeout.exists(), "timeout script must have actually started");
    assert!(
        timed_out
            .error
            .as_deref()
            .is_some_and(|error| error.contains("timed out")),
        "timeout receipt must explain the deadline: {:?}",
        timed_out.error
    );
    assert!(cancelled.cancelled, "expected cancellation receipt: {cancelled:?}");
    assert!(!cancelled.ok);
    assert!(
        cancel_elapsed < Duration::from_secs(3),
        "cancel must terminate promptly, took {cancel_elapsed:?}"
    );

    // The session runtime stopped by the timeout must restart cleanly for the
    // same command_id (no stale state carried over from the killed runtime).
    let after_timeout = runner
        .run(
            timeout_session,
            ExecutionEpoch(1),
            r#"globalThis.__p1EgoAfterTimeout = (globalThis.__p1EgoAfterTimeout || 0) + 1;
console.log(JSON.stringify({ marker: "p1-ego-after-timeout", pid: process.pid, counter: globalThis.__p1EgoAfterTimeout }));"#,
            Some(30_000),
            CancellationToken::new(),
        )
        .await;
    assert_clean_success(&after_timeout, "after-timeout fresh runtime");
    let after_value = parse_marked_json(&after_timeout, "p1-ego-after-timeout");
    assert_eq!(
        after_value["counter"].as_u64(),
        Some(1),
        "session runtime must be fresh after a timeout: {after_value}"
    );
    cleanup_session(&runner, timeout_session, "timeout").await;
    cleanup_session(&runner, cancel_session, "cancel").await;

    // Wait past 5.2 s since both delayed scripts started and prove zero late side effects.
    for started in [started_timeout, started_cancel] {
        if let Some(remaining) = Duration::from_millis(5_200).checked_sub(started.elapsed()) {
            tokio::time::sleep(remaining).await;
        }
    }
    assert!(
        !late_timeout.exists(),
        "timed-out session runtime still wrote late marker file"
    );
    assert!(
        !late_cancel.exists(),
        "cancelled session runtime still wrote late marker file"
    );
}
