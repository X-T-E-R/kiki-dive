//! Queue-full / out-of-band stop regression for the stdio MCP scheduler,
//! driven through the real `deskdive::mcp::serve_rw` entry point with the
//! tests/control_support.rs Harness.
//!
//! Cargo only auto-discovers `tests/*.rs`; this file lives under
//! `tests/wu-1.2/` and needs a `[[test]]` entry in the root Cargo.toml
//! (WU-0.1 owns that file) or must be moved to `tests/mcp_queue_stop.rs`.
//! WU-1.2 verified it by copying it into `tests/` for a real cargo run.

#[path = "../control_support.rs"]
pub mod support;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use deskdive::{
    desktop::Primitive,
    mcp::{RequestCanceller, serve_rw, serve_rw_with_canceller},
    ui_copy::ERR_MCP_BLOCKED,
};
use serde_json::{Value, json};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};

const OVERLOAD_CODE: i32 = -32003;
const OVERLOAD_MESSAGE: &str = "Request queue full (32 pending); wait for in-flight work or send session_stop";

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

fn assert_blocked(response: &Value, state: &str) {
    let error = &response["error"];
    assert_eq!(error["code"], -32001);
    assert_eq!(error["data"]["state"], state);
    assert_eq!(error["message"], ERR_MCP_BLOCKED.replace("{}", state));
}

fn assert_cancelled(response: &Value, message: &str) {
    let error = &response["error"];
    assert_eq!(error["code"], -32001);
    assert_eq!(error["message"], message);
    assert_eq!(error["data"]["state"], "cancelled");
    assert!(
        response.get("result").is_none(),
        "cancelled request must not carry a result"
    );
    let encoded = response.to_string();
    assert!(
        !encoded.contains("\"image\""),
        "cancelled frame leaked an image: {encoded}"
    );
    assert!(
        !encoded.contains("\"imageBase64\""),
        "cancelled frame leaked imageBase64: {encoded}"
    );
    assert!(
        encoded.len() < 1024,
        "cancelled frame must stay minimal ({len} bytes)",
        len = encoded.len()
    );
}

struct RecordingCanceller {
    calls: Arc<Mutex<Vec<(Option<Value>, Option<Value>)>>>,
}

impl RequestCanceller for RecordingCanceller {
    fn cancel(&self, request_id: Option<&Value>, command_id: Option<&Value>) {
        self.calls
            .lock()
            .expect("canceller lock")
            .push((request_id.cloned(), command_id.cloned()));
    }
}

async fn send(writer: &mut WriteHalf<tokio::io::DuplexStream>, value: &Value) {
    let mut line = serde_json::to_string(value).expect("encode request");
    line.push('\n');
    writer.write_all(line.as_bytes()).await.expect("write request");
    writer.flush().await.expect("flush request");
}

fn encode_batch(values: &[Value]) -> Vec<u8> {
    let mut batch = String::new();
    for value in values {
        batch.push_str(&serde_json::to_string(value).expect("encode batch frame"));
        batch.push('\n');
    }
    batch.into_bytes()
}

async fn next_frame(lines: &mut Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(1), lines.next_line())
        .await
        .expect("reply must arrive within 1s")
        .expect("stdout read")
        .expect("stdout closed before expected reply");
    serde_json::from_str(&line).expect("stdout must contain only JSON-RPC")
}

#[tokio::test]
async fn stop_preempts_blocked_action_when_queue_is_full_and_overflow_is_rejected_immediately() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let (client, server) = tokio::io::duplex(256 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control.clone(), BufReader::new(server_reader), server_writer));
    let (client_reader, mut client_writer) = tokio::io::split(client);
    let mut lines = BufReader::new(client_reader).lines();

    // Active ordinary request that blocks for 60 seconds inside the owner.
    send(
        &mut client_writer,
        &call(1, "desktop_act", json!({"action":{"wait":{"secs":60,"nanos":0}}})),
    )
    .await;

    // Fill the ordinary queue to its 32-entry cap (ids 2..=33).
    send(
        &mut client_writer,
        &call(2, "desktop_act", json!({"action":{"text":"queued"}})),
    )
    .await;
    for id in 3..=33i64 {
        send(
            &mut client_writer,
            &json!({"jsonrpc":"2.0","id":id,"method":"ping","params":{}}),
        )
        .await;
    }

    // Three further ordinary requests overflow the queue: they must be
    // rejected at once instead of stopping the stdin reader.
    for id in 34..=36i64 {
        send(
            &mut client_writer,
            &json!({"jsonrpc":"2.0","id":id,"method":"ping","params":{}}),
        )
        .await;
    }
    for id in 34..=36i64 {
        let reply = next_frame(&mut lines).await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
        assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
    }

    // Out-of-band session_stop is still read and preempts the blocked action.
    send(&mut client_writer, &call(37, "session_stop", json!({}))).await;

    // active + 32 queued + stop reply, all within the 1s per-frame budget.
    let mut remaining = Vec::new();
    for _ in 0..34 {
        remaining.push(next_frame(&mut lines).await);
    }
    let active = &remaining[0];
    assert_eq!(active["id"], 1);
    assert_blocked(active, "terminated");
    let queued_action = &remaining[1];
    assert_eq!(queued_action["id"], 2);
    assert_blocked(queued_action, "terminated");
    for (offset, reply) in remaining.iter().enumerate().skip(2).take(31) {
        assert_eq!(reply["id"], offset as i64 + 1, "queued ping order: {reply}");
        assert_eq!(reply["result"], json!({}), "queued ping must succeed: {reply}");
    }
    let stop_reply = remaining.last().expect("stop reply present");
    assert_eq!(stop_reply["id"], 37);
    assert_eq!(stop_reply["result"]["isError"], false);
    assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
    assert!(
        io.applied.lock().expect("applied lock").is_empty(),
        "preempted and queued actions must not reach the desktop"
    );

    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}

#[tokio::test]
async fn targeted_cancelled_notification_preempts_active_action_and_notifies_hook() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let canceller = RecordingCanceller {
        calls: Arc::clone(&recorded),
    };
    let (client, server) = tokio::io::duplex(256 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server);
    let task = tokio::spawn(async move {
        serve_rw_with_canceller(control, BufReader::new(server_reader), server_writer, &canceller).await
    });
    let (client_reader, mut client_writer) = tokio::io::split(client);
    let mut lines = BufReader::new(client_reader).lines();

    // Warm-up status so the active request starts against a known ready session.
    send(&mut client_writer, &call(99, "session_status", json!({}))).await;
    let warmup = next_frame(&mut lines).await;
    assert_eq!(warmup["id"], 99);
    assert_eq!(warmup["result"]["isError"], false);
    assert_eq!(warmup["result"]["structuredContent"]["state"], "ready");

    // One buffered write: targeted cancel for the active request, an unknown
    // request_id + commandId cancel for the idempotent hook, then siblings.
    // The rmcp 3.16.0 CancelledNotification contract carries the typed
    // `requestId` at params level and optional extension ids in `_meta`.
    let batch = encode_batch(&[
        call(1, "desktop_act", json!({"action":{"wait":{"secs":60,"nanos":0}}})),
        json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":1,"_meta":{"command_id":"cmd-wait-1"}},
        }),
        json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":"missing","_meta":{"commandId":"cmd-miss"}},
        }),
        call(2, "session_status", json!({})),
        call(3, "desktop_act", json!({"action":{"text":"sibling"}})),
        json!({"jsonrpc":"2.0","id":4,"method":"ping","params":{}}),
    ]);
    client_writer.write_all(&batch).await.expect("write batch");
    client_writer.flush().await.expect("flush batch");

    let active = next_frame(&mut lines).await;
    assert_eq!(active["id"], 1);
    assert_cancelled(&active, "Request cancelled");

    let status = next_frame(&mut lines).await;
    assert_eq!(status["id"], 2);
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["state"], "ready");
    assert!(status["result"]["structuredContent"]["observation_id"].is_null());

    let sibling = next_frame(&mut lines).await;
    assert_eq!(sibling["id"], 3);
    assert_eq!(sibling["result"]["isError"], false);
    assert_eq!(sibling["result"]["structuredContent"]["status"], "executed");

    let pong = next_frame(&mut lines).await;
    assert_eq!(pong["id"], 4);
    assert_eq!(pong["result"], json!({}));

    let calls = recorded.lock().expect("canceller lock").clone();
    assert_eq!(
        calls,
        vec![
            (Some(json!(1)), Some(json!("cmd-wait-1"))),
            (Some(json!("missing")), Some(json!("cmd-miss"))),
        ]
    );
    let applied = io.applied.lock().expect("applied lock");
    assert_eq!(applied.len(), 1, "only the sibling action may reach the desktop");
    assert!(matches!(&applied[0].1, Primitive::Text(text) if text == "sibling"));

    drop(applied);
    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}

fn assert_no_image(frame: &Value) {
    let encoded = frame.to_string();
    assert!(!encoded.contains("\"image\""), "frame leaked an image block: {encoded}");
    assert!(
        !encoded.contains("\"imageBase64\""),
        "frame leaked imageBase64: {encoded}"
    );
    assert!(
        encoded.len() < 1024,
        "preempted frame must stay a minimal error ({len} bytes)",
        len = encoded.len()
    );
}

type ClientLines = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;

async fn stalled_observe_pipeline(
    io: &Arc<Harness>,
) -> (
    ClientLines,
    WriteHalf<tokio::io::DuplexStream>,
    tokio::task::JoinHandle<Result<(), deskdive::mcp::McpError>>,
) {
    let control = io.start().await;
    io.stall_capture.store(true, std::sync::atomic::Ordering::SeqCst);
    let (client, server) = tokio::io::duplex(256 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control.clone(), BufReader::new(server_reader), server_writer));
    let (client_reader, mut client_writer) = tokio::io::split(client);
    let lines = BufReader::new(client_reader).lines();

    send(&mut client_writer, &call(0, "desktop_observe", json!({}))).await;
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if io
                .trace
                .lock()
                .expect("trace lock")
                .iter()
                .any(|entry| *entry == "observe" || *entry == "capturing")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stalled observe must start before queueing siblings");
    // Independent observe(0) runs on the concurrent observe lane, so ping 1 takes
    // the ordinary active slot (waiting on observe 0's read-write barrier), pings
    // 2..=33 occupy the 32 queued slots, and pings 34..=36 overflow immediately.
    for id in 1..=33i64 {
        send(
            &mut client_writer,
            &json!({"jsonrpc":"2.0","id":id,"method":"ping","params":{}}),
        )
        .await;
    }
    for id in 34..=36i64 {
        send(
            &mut client_writer,
            &json!({"jsonrpc":"2.0","id":id,"method":"ping","params":{}}),
        )
        .await;
    }
    (lines, client_writer, task)
}

#[tokio::test]
async fn untargeted_cancelled_notifications_never_stop_host_or_siblings() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control, BufReader::new(server_reader), server_writer));
    let (client_reader, mut client_writer) = tokio::io::split(client);
    let mut lines = BufReader::new(client_reader).lines();

    let batch = encode_batch(&[
        // Idle untargeted cancels (missing params, empty params, null requestId)
        json!({"jsonrpc":"2.0","method":"notifications/cancelled"}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":null}}),
        // Busy action + untargeted/unknown cancels must NOT stop host; targeted cancel on id=1 cancels only id=1
        call(1, "desktop_act", json!({"action":{"wait":{"secs":60,"nanos":0}}})),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled"}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":null,"_meta":{"command_id":null}}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":999}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
        call(2, "session_status", json!({})),
        json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
    ]);
    client_writer.write_all(&batch).await.expect("write batch");
    client_writer.flush().await.expect("flush batch");

    let mut replies = std::collections::HashMap::new();
    for _ in 0..3 {
        let frame = next_frame(&mut lines).await;
        let id = frame["id"].as_i64().expect("numeric reply id");
        replies.insert(id, frame);
    }

    let active = replies.get(&1).expect("active reply 1");
    assert_cancelled(active, "Request cancelled");
    assert_no_image(active);

    let status = replies.get(&2).expect("status reply 2");
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(
        status["result"]["structuredContent"]["state"], "ready",
        "untargeted/targeted notifications/cancelled must leave host ready"
    );

    let pong = replies.get(&3).expect("pong reply 3");
    assert_eq!(pong["result"], json!({}));
    assert!(io.applied.lock().expect("applied lock").is_empty());

    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}

#[tokio::test]
async fn cancelled_notification_drops_stalled_observe_without_an_image() {
    let io = Arc::new(Harness::default());
    let (mut lines, mut client_writer, task) = stalled_observe_pipeline(&io).await;

    send(
        &mut client_writer,
        &json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":0},
        }),
    )
    .await;

    let mut remaining = Vec::new();
    for _ in 0..37 {
        remaining.push(next_frame(&mut lines).await);
    }
    let mut by_id = std::collections::HashMap::new();
    for frame in &remaining {
        by_id.insert(frame["id"].as_i64().expect("numeric reply id"), frame.clone());
    }
    for id in 34..=36i64 {
        let reply = by_id.get(&id).expect("overflow reply");
        assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
        assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
    }
    let active = by_id.get(&0).expect("cancelled observe reply");
    assert_cancelled(active, "Request cancelled");
    assert_no_image(active);
    let ordered_pings: Vec<i64> = remaining
        .iter()
        .filter_map(|frame| frame["id"].as_i64())
        .filter(|id| (1..=33).contains(id))
        .collect();
    assert_eq!(ordered_pings, (1..=33i64).collect::<Vec<_>>());
    for id in 1..=33i64 {
        let reply = by_id.get(&id).expect("queued ping reply");
        assert_eq!(reply["result"], json!({}));
        assert_no_image(reply);
    }
    assert!(io.applied.lock().expect("applied lock").is_empty());
    assert_eq!(io.captures.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(
        io.trace.lock().expect("trace lock").contains(&"capturing"),
        "the active observe must have reached the stalled capture"
    );

    // Cancelled observe must not publish an execution observation; the host
    // stays live and ready for the queued sibling status.
    send(&mut client_writer, &call(37, "session_status", json!({}))).await;
    let status = next_frame(&mut lines).await;
    assert_eq!(status["id"], 37);
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["state"], "ready");
    let observation_id = status["result"]["structuredContent"]
        .get("observation_id")
        .cloned()
        .unwrap_or(Value::Null);
    assert!(
        observation_id.is_null(),
        "cancelled observe must not publish an observation: {status}"
    );

    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}

#[tokio::test]
async fn session_stop_drops_stalled_observe_and_orders_stop_last() {
    let io = Arc::new(Harness::default());
    let (mut lines, mut client_writer, task) = stalled_observe_pipeline(&io).await;

    send(&mut client_writer, &call(40, "session_stop", json!({}))).await;

    let mut remaining = Vec::new();
    for _ in 0..38 {
        remaining.push(next_frame(&mut lines).await);
    }
    let mut by_id = std::collections::HashMap::new();
    for frame in &remaining {
        by_id.insert(frame["id"].as_i64().expect("numeric reply id"), frame.clone());
    }
    for id in 34..=36i64 {
        let reply = by_id.get(&id).expect("overflow reply");
        assert_eq!(reply["error"]["code"], OVERLOAD_CODE);
        assert_eq!(reply["error"]["message"], OVERLOAD_MESSAGE);
    }
    let active = by_id.get(&0).expect("preempted observe reply");
    assert_blocked(active, "terminated");
    assert!(
        active.get("result").is_none(),
        "preempted observe must not return a result"
    );
    assert_no_image(active);
    let stop_pos = remaining
        .iter()
        .position(|frame| frame["id"].as_i64() == Some(40))
        .expect("stop reply position");
    let observe_pos = remaining
        .iter()
        .position(|frame| frame["id"].as_i64() == Some(0))
        .expect("preempted observe reply position");
    assert!(
        observe_pos < stop_pos,
        "preempted observe (id=0 at {observe_pos}) must be written before session_stop (id=40 at {stop_pos})"
    );
    let ordered_ordinary: Vec<i64> = remaining
        .iter()
        .filter_map(|frame| frame["id"].as_i64())
        .filter(|id| (1..=33).contains(id) || *id == 40)
        .collect();
    let mut expected_ordinary: Vec<i64> = (1..=33i64).collect();
    expected_ordinary.push(40);
    assert_eq!(ordered_ordinary, expected_ordinary);
    for id in 1..=33i64 {
        let reply = by_id.get(&id).expect("queued ping reply");
        assert_eq!(reply["result"], json!({}));
        assert_no_image(reply);
    }
    let stop_reply = remaining.last().expect("stop reply present");
    assert_eq!(
        stop_reply["id"], 40,
        "session_stop must be written strictly last after preempted observe and queued frames"
    );
    assert_eq!(stop_reply["result"]["isError"], false);
    assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
    assert_no_image(stop_reply);
    assert!(io.applied.lock().expect("applied lock").is_empty());

    // The preempted observe left no published execution observation behind.
    send(&mut client_writer, &call(41, "session_status", json!({}))).await;
    let status = next_frame(&mut lines).await;
    assert_eq!(status["id"], 41);
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["state"], "terminated");
    let observation_id = status["result"]["structuredContent"]
        .get("observation_id")
        .cloned()
        .unwrap_or(Value::Null);
    assert!(
        observation_id.is_null(),
        "stopped observe must not publish an observation: {status}"
    );
    assert_no_image(&status);

    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}

#[tokio::test]
async fn cancelled_notification_drops_queued_observe_before_capture_and_preserves_fifo() {
    let io = Arc::new(Harness::default());
    let control = io.start().await;
    io.stall_capture.store(true, std::sync::atomic::Ordering::SeqCst);
    let (client, server) = tokio::io::duplex(256 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server);
    let task = tokio::spawn(serve_rw(control.clone(), BufReader::new(server_reader), server_writer));
    let (client_reader, mut client_writer) = tokio::io::split(client);
    let mut lines = BufReader::new(client_reader).lines();

    // Warm-up status so the batch runs against a known ready session.
    send(&mut client_writer, &call(99, "session_status", json!({}))).await;
    let warmup = next_frame(&mut lines).await;
    assert_eq!(warmup["id"], 99);
    assert_eq!(warmup["result"]["isError"], false);
    assert_eq!(warmup["result"]["structuredContent"]["state"], "ready");
    assert!(warmup["result"]["structuredContent"]["observation_id"].is_null());

    // Active id0 action blocks inside the owner; id1 observe queues behind it
    // (preserving post-action causal freshness) and is cancelled before execution;
    // 32 pings fill the ordinary pending queue; overflow ping id100 synchronizes.
    send(
        &mut client_writer,
        &call(0, "desktop_act", json!({"action":{"wait":{"secs":60,"nanos":0}}})),
    )
    .await;
    send(&mut client_writer, &call(1, "desktop_observe", json!({}))).await;
    send(
        &mut client_writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {"requestId": 1},
        }),
    )
    .await;
    for id in 3..=34i64 {
        send(
            &mut client_writer,
            &json!({"jsonrpc":"2.0","id":id,"method":"ping","params":{}}),
        )
        .await;
    }
    send(
        &mut client_writer,
        &json!({"jsonrpc":"2.0","id":100,"method":"ping","params":{}}),
    )
    .await;

    // Both cancelled id1 (concurrent-observe lane) and overload id100 arrive immediately
    // without waiting for active id0.
    let mut early = std::collections::HashMap::new();
    for _ in 0..2 {
        let frame = next_frame(&mut lines).await;
        early.insert(frame["id"].as_i64().expect("numeric reply id"), frame);
    }
    let overload = early.get(&100).expect("overload reply 100");
    assert_eq!(overload["error"]["code"], OVERLOAD_CODE);
    assert_eq!(overload["error"]["message"], OVERLOAD_MESSAGE);
    let cancelled = early.get(&1).expect("cancelled observe reply 1");
    assert_eq!(cancelled["error"]["code"], -32001);
    assert_eq!(cancelled["error"]["data"]["state"], "cancelled");
    assert_eq!(cancelled["error"]["message"], "Request cancelled before execution");
    assert!(cancelled.get("result").is_none());
    assert_no_image(cancelled);

    // Cancelled queued id1 never started a capture and published no observation.
    let observe_calls = io
        .trace
        .lock()
        .expect("trace lock")
        .iter()
        .filter(|entry| **entry == "observe")
        .count();
    assert_eq!(observe_calls, 0, "queued observe must be dropped before capture");
    assert_eq!(io.captures.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Stop drains the active action and the queue without losing FIFO.
    send(&mut client_writer, &call(40, "session_stop", json!({}))).await;

    let active = next_frame(&mut lines).await;
    assert_eq!(active["id"], 0);
    assert_blocked(&active, "terminated");
    assert!(
        active.get("result").is_none(),
        "preempted action must not return a result"
    );
    assert_no_image(&active);

    for id in 3..=34i64 {
        let reply = next_frame(&mut lines).await;
        assert_eq!(reply["id"], id, "queued ping order: {reply}");
        assert_eq!(reply["result"], json!({}));
        assert_no_image(&reply);
    }

    let stop_reply = next_frame(&mut lines).await;
    assert_eq!(stop_reply["id"], 40);
    assert_eq!(stop_reply["result"]["isError"], false);
    assert_eq!(stop_reply["result"]["structuredContent"]["state"], "terminated");
    assert_no_image(&stop_reply);

    let observe_calls = io
        .trace
        .lock()
        .expect("trace lock")
        .iter()
        .filter(|entry| **entry == "observe")
        .count();
    assert_eq!(observe_calls, 0, "no queued observe may run after cancellation");
    assert_eq!(io.captures.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(io.applied.lock().expect("applied lock").is_empty());

    drop(lines);
    drop(client_writer);
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("serve_rw must finish after stdin closes")
        .expect("serve_rw task")
        .expect("serve_rw result");
}
