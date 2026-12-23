//! Integration regression tests for `session_trace`:
//! - DeepSeek 4 timeline optimizations (marked initial context, preserved empty
//!   tool-call usage/duration, pre/post media ordering + clickPoint, summaryZh)
//! - SkyDive `skydive-session-*.jsonl` scanning, live-writer protection, delete
//! - Retention policy DTO / config roundtrip, cleanup engine (dry-run / execute),
//!   draft-policy override with zero side effects on `deskdive.toml`
//! - Read-only compatibility across the real historical `~/.kikidive/run` dir.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cua_brain::{
    skydive::{SessionMeta, SessionRecorder, protocol::NTP_UNIX_OFFSET_MS, protocol::build_input_text_append_json},
    zenpi_bridge::zenpi::{
        core::{Turn, TurnRole},
        session::{InterruptedOperation, OperationKind, OperationOutcome, SessionStore},
    },
};
use deskdive::config::SessionRetentionPolicy;
use kiki_desktop_core::{
    commands::DesktopAppState,
    host::{DesktopApp, DesktopEvent, DesktopEvents, Received},
    session_trace::{
        ListAgentSessionsParams, MediaClickPoint, NoticeLevel, SessionCleanupReport, SessionRetentionPolicyDto,
        SessionStatus, SessionsChangedEvent, ToolCallStatus, TraceBlock, delete_agent_session,
        delete_agent_session_in_dir, get_agent_session_detail_in_dir, list_agent_sessions,
        list_agent_sessions_in_dir, load_session_retention_policy_from_config_dir, rename_agent_session,
        rename_agent_session_in_dir, restore_auto_session_title, run_auto_session_cleanup,
        run_session_cleanup, run_session_cleanup_in_dir, save_session_retention_policy,
        save_session_retention_policy_impl, set_agent_session_archived,
        set_agent_session_archived_in_dir, set_agent_session_pinned, set_agent_session_pinned_in_dir, watch_sessions,
    },
};
use serde_json::{Value, json};

const DAY_MS: u64 = 86_400_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn all_sessions_params() -> Option<ListAgentSessionsParams> {
    Some(ListAgentSessionsParams {
        archived: Some("all".to_owned()),
        ..Default::default()
    })
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn dir_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            total = total.saturating_add(dir_bytes(&entry.path()));
        }
    }
    total
}

fn read_meta_sidecar(run_dir: &Path) -> Value {
    let raw = fs::read_to_string(run_dir.join("sessions-meta.json")).expect("read sidecar");
    serde_json::from_str(&raw).expect("parse sidecar")
}

/// Rewrites every JSONL record's `timestamp_ms` (and turn/header timestamps) to
/// a deterministic old timestamp so retention tests can create aged journals
/// that still decode cleanly through `SessionStore::open_existing`.
fn rewrite_timestamps(path: &Path, base_ms: u64) {
    let raw = fs::read_to_string(path).expect("read jsonl");
    let mut out = String::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut value: Value = serde_json::from_str(trimmed).expect("parse jsonl line");
        let ts = base_ms + (idx as u64) * 1_000;
        let obj = value.as_object_mut().expect("jsonl line object");
        obj.insert("timestamp_ms".to_owned(), json!(ts));
        if obj.get("kind").and_then(Value::as_str) == Some("session") {
            obj.insert("created_at_ms".to_owned(), json!(base_ms));
        }
        if let Some(turn) = obj.get_mut("turn").and_then(Value::as_object_mut) {
            turn.insert("created_at_ms".to_owned(), json!(ts));
        }
        out.push_str(&serde_json::to_string(&value).expect("serialize line"));
        out.push('\n');
    }
    fs::write(path, out).expect("rewrite jsonl timestamps");
}

fn write_chat_session(run_dir: &Path, stem: &str, age_days: u64) -> (String, PathBuf) {
    let path = run_dir.join(format!("brain-session-{stem}.jsonl"));
    let mut store = SessionStore::open(&path).expect("open chat session");
    let sid = store.session_id().to_owned();
    store
        .append_turn(Turn::new("u-1", TurnRole::User, "旧会话用户消息"))
        .expect("append user turn");
    store
        .append_turn(Turn::new("a-1", TurnRole::Assistant, "旧会话助手回复"))
        .expect("append assistant turn");
    drop(store);
    if age_days > 0 {
        let base = now_ms().saturating_sub(age_days.saturating_mul(DAY_MS));
        rewrite_timestamps(&path, base);
    }
    (sid, path)
}

fn write_skydive_session(
    run_dir: &Path,
    stem: &str,
    sid: &str,
    started_ms: u64,
    ended_ms: Option<u64>,
    lines: &[Value],
) -> (PathBuf, PathBuf) {
    let jsonl = run_dir.join(format!("skydive-session-{stem}.jsonl"));
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).expect("serialize trace line"));
        body.push('\n');
    }
    fs::write(&jsonl, body).expect("write skydive trace");
    let manifest_path = run_dir.join(format!("skydive-session-{stem}.manifest.json"));
    let manifest = json!({
        "schema_version": 1,
        "format": "rustcua-skydive-session",
        "started_unix_ms": started_ms,
        "ended_unix_ms": ended_ms,
        "meta": {
            "session_id": sid,
            "model": "sd-model",
            "reasoning": "medium",
            "prompt": "旧 SkyDive 任务"
        },
        "event_count": lines.len(),
        "video_frames": 0,
    });
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write skydive manifest");
    (jsonl, manifest_path)
}

fn wait_for_manifest_session_id(manifest_path: &Path, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = fs::read_to_string(manifest_path)
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
            && value.pointer("/meta/session_id").and_then(Value::as_str) == Some(expected)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "manifest {} never recorded session_id '{expected}'",
            manifest_path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Snapshot limited to session journals, manifests, writer locks, media dir and
/// the sidecar metadata so unrelated live daemon files (`daemon.log`,
/// `delivery.sqlite3`, `runtime.lock`) never race the read-only assertion.
fn session_entries_snapshot(dir: &Path) -> Vec<(String, u64, u128)> {
    dir_snapshot(dir)
        .into_iter()
        .filter(|(name, _, _)| {
            name.starts_with("brain-session-")
                || name.starts_with("skydive-session-")
                || name == "sessions-meta.json"
                || name == "media"
        })
        .collect()
}

fn dir_snapshot(dir: &Path) -> Vec<(String, u64, u128)> {
    let mut entries: Vec<(String, u64, u128)> = fs::read_dir(dir)
        .expect("read dir snapshot")
        .flatten()
        .map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok();
            let len = if path.is_dir() {
                0
            } else {
                meta.as_ref().map_or(0, |m| m.len())
            };
            let mtime = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            (name, len, mtime)
        })
        .collect();
    entries.sort();
    entries
}

fn tool_summary_zh_map(
    detail: &kiki_desktop_core::session_trace::SessionTraceDetail,
) -> Vec<(String, Option<String>)> {
    detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::ToolCall {
                call_id, summary_zh, ..
            } => Some((call_id.clone(), summary_zh.clone())),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 1. DeepSeek 4 timeline optimizations
// ---------------------------------------------------------------------------

#[test]
fn deepseek4_timeline_optimizations_mark_context_order_media_preserve_usage_and_summary_zh() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-deepseek4.jsonl");
    let mut store = SessionStore::open(&path).expect("open chat session");
    let sid = store.session_id().to_owned();

    // seq 1: user turn carrying initial desktop observation.
    store
        .append_turn(Turn::new(
            "u-turn-1",
            TurnRole::User,
            "帮我点击按钮并输入 hello\n\nInitial desktop observation:\n{\"observation_id\":7,\"active_window\":{\"title\":\"设置\",\"app\":\"Settings\"}}",
        ))
        .expect("append user turn");

    // seq 2: `context_injected` is journaled AFTER the user turn, yet must be
    // rendered as the very first timeline block (marked initial context).
    store
        .append_event(json!({
            "type": "context_injected",
            "engine": "chat",
            "provider": "local",
            "model": "gpt-4o",
            "reasoning_effort": "high",
            "instructions_digest": "inst-digest-1",
            "tools_digest": "tools-digest-1",
            "system_prompt": "你是桌面助手。",
            "tools": [{"name": "desktop_act", "description": "执行桌面动作"}],
            "added_tools": [],
            "turn_id": "u-turn-1",
            "context_turns": 1,
            "shared_turns": 0
        }))
        .expect("append context_injected");

    // seq 3: assistant turn with EMPTY text but tool calls + usage + request timing.
    let mut assistant = Turn::new("a-turn-1", TurnRole::Assistant, "");
    assistant.metadata = Some(json!({
        "model": "gpt-4o",
        "reasoning": "先点击中间按钮，然后输入 hello。",
        "reasoning_duration_ms": 120,
        "reasoning_truncated": false,
        "usage": {
            "input_tokens": 1000,
            "cache_read_tokens": 300,
            "reasoning_tokens": 20,
            "output_tokens": 50,
            "total_tokens": 1050
        },
        "request": {
            "started_ms": 1000,
            "first_token_ms": 1200,
            "completed_ms": 1800,
            "context_turns": 2,
            "shared_turns": 1
        },
        "tool_calls": [{
            "id": "call_1",
            "name": "desktop_act",
            "arguments": {
                "steps": [
                    {"op": "click", "target": {"x": 0.5, "y": 0.5}, "button": "left", "count": 1},
                    {"op": "text", "text": "hello"}
                ]
            }
        }]
    }));
    store.append_turn(assistant).expect("append assistant");

    // seq 4: tool result for call_1.
    let mut tool_turn = Turn::new(
        "tool-turn-1",
        TurnRole::Tool,
        "{\"output\":{\"observation_id\":7,\"after_observation_id\":8}}",
    );
    tool_turn.metadata = Some(json!({
        "tool_call_id": "call_1",
        "tool_name": "desktop_act",
        "operation_id": "op-1",
        "is_error": false,
        "duration_ms": 250
    }));
    store.append_turn(tool_turn).expect("append tool turn");

    // seq 5 + 6: vision frames attached out of order (post_action journaled first).
    let media_dir = run_dir.join("media").join(&sid);
    fs::create_dir_all(&media_dir).expect("create media dir");
    fs::write(media_dir.join("post.jpg"), [1u8, 2, 3]).expect("write post frame");
    fs::write(media_dir.join("pre.jpg"), [4u8, 5, 6]).expect("write pre frame");
    store
        .append_event(json!({
            "type": "vision_frame_attached",
            "media_id": "bbbbbbbbbbbbbbbb",
            "rel_path": format!("media/{sid}/post.jpg"),
            "mime_type": "image/jpeg",
            "source": "post_action",
            "observation_id": 8,
            "turn_id": "u-turn-1",
            "tool_call_id": "call_1",
            "label": "动作后",
            "width": 1280,
            "height": 720,
            "bytes": 3
        }))
        .expect("append post frame");
    store
        .append_event(json!({
            "type": "vision_frame_attached",
            "media_id": "aaaaaaaaaaaaaaaa",
            "rel_path": format!("media/{sid}/pre.jpg"),
            "mime_type": "image/jpeg",
            "source": "pre_action_baseline",
            "observation_id": 7,
            "turn_id": "u-turn-1",
            "tool_call_id": "call_1",
            "label": "动作前",
            "width": 1280,
            "height": 720,
            "bytes": 3
        }))
        .expect("append pre frame");

    // seq 7: assistant turn exercising summaryZh for many tools.
    let mut summary_turn = Turn::new("a-turn-2", TurnRole::Assistant, "下一步");
    summary_turn.metadata = Some(json!({
        "model": "gpt-4o",
        "tool_calls": [
            {"id": "c-dbl", "name": "desktop_act", "arguments": {"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}, "count": 2}]}},
            {"id": "c-right", "name": "desktop_act", "arguments": {"steps": [{"op": "click", "target": {"x": 0.25, "y": 0.75}, "button": "right"}]}},
            {"id": "c-drag", "name": "desktop_act", "arguments": {"steps": [{"op": "drag", "from": {"x": 0.1, "y": 0.2}, "to": {"x": 0.8, "y": 0.9}}]}},
            {"id": "c-key", "name": "desktop_act", "arguments": {"steps": [{"op": "key", "chord": ["Ctrl", "C"]}]}},
            {"id": "c-scroll", "name": "desktop_act", "arguments": {"steps": [{"op": "scroll", "target": {"x": 0.5, "y": 0.5}, "delta": 3}]}},
            {"id": "c-wait", "name": "desktop_act", "arguments": {"steps": [{"op": "wait_ms", "ms": 200}]}},
            {"id": "c-observe", "name": "desktop_observe", "arguments": {}},
            {"id": "c-roi", "name": "desktop_observe", "arguments": {"roi": {"x": 10, "y": 20, "width": 300, "height": 400}}},
            {"id": "c-zoom", "name": "roi_zoom", "arguments": {}},
            {"id": "c-win", "name": "desktop_windows", "arguments": {}},
            {"id": "c-read", "name": "read_file", "arguments": {"path": "src/main.rs"}},
            {"id": "c-write", "name": "write_file", "arguments": {"path": "out.txt"}},
            {"id": "c-edit", "name": "edit_file", "arguments": {"path": "src/lib.rs"}},
            {"id": "c-cmd", "name": "run_command", "arguments": {"command": "echo hi"}},
            {"id": "c-ego", "name": "ego_browser", "arguments": {}},
            {"id": "c-phone", "name": "phone_tap", "arguments": {}},
            {"id": "c-uu", "name": "uu_click", "arguments": {}},
            {"id": "c-unknown", "name": "mystery_tool", "arguments": {}}
        ]
    }));
    store.append_turn(summary_turn).expect("append summary turn");
    drop(store);

    let detail = get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail");

    // (1) Initial context injection placed at timeline[0] and explicitly marked.
    assert!(
        matches!(
            detail.timeline.first(),
            Some(TraceBlock::ContextInjection {
                injection_index: 0,
                is_initial_context: true,
                body_captured: true,
                ..
            })
        ),
        "timeline[0] must be the marked initial context injection, got {:?}",
        detail.timeline.first()
    );
    assert!(detail.context_injections[0].is_initial_context);
    assert!(
        matches!(
            detail.timeline.get(1),
            Some(TraceBlock::UserMessage { text, .. }) if text == "帮我点击按钮并输入 hello"
        ),
        "timeline[1] must be the first user turn after the marked initial context"
    );

    // Empty-text assistant turn keeps usage + measured duration.
    let assistant_block = detail
        .timeline
        .iter()
        .find_map(|block| match block {
            TraceBlock::AssistantMessage {
                turn_id,
                text,
                usage,
                duration_ms,
                elapsed_ms,
                has_tool_calls,
                ..
            } if turn_id == "a-turn-1" => {
                Some((text.clone(), usage.clone(), *duration_ms, *elapsed_ms, *has_tool_calls))
            }
            _ => None,
        })
        .expect("assistant block for a-turn-1 must be kept despite empty text");
    assert_eq!(assistant_block.0, "");
    assert!(assistant_block.4, "has_tool_calls stays true");
    let usage = assistant_block.1.expect("usage preserved on empty tool-call turn");
    assert_eq!(usage.total_tokens, 1050);
    assert_eq!(usage.input_tokens, 1000);
    assert_eq!(usage.cached_tokens, 300);
    assert_eq!(usage.reasoning_tokens, 20);
    assert_eq!(usage.output_tokens, 50);
    assert_eq!(assistant_block.2, Some(800));
    assert_eq!(assistant_block.3, Some(800));

    // Thinking block carries usage too.
    let thinking = detail
        .timeline
        .iter()
        .find_map(|block| match block {
            TraceBlock::Thinking {
                summary,
                duration_ms,
                usage,
                ..
            } => Some((summary.clone(), *duration_ms, usage.clone())),
            _ => None,
        })
        .expect("thinking block");
    assert_eq!(thinking.0, "先点击中间按钮，然后输入 hello。");
    assert_eq!(thinking.1, Some(120));
    assert_eq!(thinking.2.as_ref().map(|u| u.reasoning_tokens), Some(20));

    // call_1: summaryZh, usage, duration, pre/post media order + clickPoint.
    let call_1 = detail
        .timeline
        .iter()
        .find_map(|block| match block {
            TraceBlock::ToolCall {
                call_id,
                summary_zh,
                usage,
                duration_ms,
                status,
                images,
                observation_id,
                after_observation_id,
                ..
            } if call_id == "call_1" => Some((
                summary_zh.clone(),
                usage.clone(),
                *duration_ms,
                status.clone(),
                images.clone(),
                *observation_id,
                *after_observation_id,
            )),
            _ => None,
        })
        .expect("call_1 tool block");
    assert_eq!(call_1.0.as_deref(), Some("点击坐标 (50%, 50%)、输入文本「hello」"));
    assert_eq!(call_1.1.as_ref().map(|u| u.total_tokens), Some(1050));
    assert_eq!(call_1.2, Some(250));
    assert_eq!(call_1.3, ToolCallStatus::Succeeded);
    assert_eq!(call_1.4.len(), 2, "both vision frames attach to call_1");
    assert_eq!(call_1.4[0].source, "pre_action_baseline");
    assert_eq!(call_1.4[1].source, "post_action");
    assert_eq!(
        call_1.4[0].click_point,
        Some(MediaClickPoint {
            x: 0.5,
            y: 0.5,
            normalized: Some(true)
        })
    );
    assert_eq!(call_1.4[1].click_point, None);
    assert!(call_1.4[0].available_on_disk);
    assert_eq!(call_1.5, Some(7));
    assert_eq!(call_1.6, Some(8));

    // Wire JSON keys expected by the desktop frontend.
    let detail_json = serde_json::to_value(&detail).expect("serialize detail");
    assert_eq!(
        detail_json["timeline"][0]["isInitialContext"],
        json!(true),
        "wire JSON must expose isInitialContext on the first timeline block"
    );
    assert_eq!(detail_json["context_injections"][0]["isInitialContext"], json!(true));
    let call_1_json = detail_json["timeline"]
        .as_array()
        .expect("timeline array")
        .iter()
        .find(|b| b["kind"] == "tool_call" && b["call_id"] == "call_1")
        .expect("serialized call_1");
    assert_eq!(
        call_1_json["summaryZh"],
        json!("点击坐标 (50%, 50%)、输入文本「hello」")
    );
    assert_eq!(
        call_1_json["images"][0]["clickPoint"],
        json!({"x": 0.5, "y": 0.5, "normalized": true})
    );
    assert!(call_1_json["images"][1].get("clickPoint").is_none());

    // summaryZh coverage for the remaining tools.
    let summaries: std::collections::HashMap<String, Option<String>> =
        tool_summary_zh_map(&detail).into_iter().collect();
    let expected_exact = [
        ("c-dbl", "双击 (50%, 50%)"),
        ("c-right", "右键点击 (25%, 75%)"),
        ("c-drag", "拖拽 (10%, 20%) → (80%, 90%)"),
        ("c-key", "按下快捷键 Ctrl+C"),
        ("c-scroll", "向下滚动页面"),
        ("c-wait", "等待 200ms"),
        ("c-observe", "截取当前屏幕"),
        ("c-roi", "观察区域 (10, 20, 300×400)"),
        ("c-zoom", "局部放大查看屏幕区域"),
        ("c-win", "读取当前窗口列表"),
        ("c-read", "读取文件 src/main.rs"),
        ("c-write", "写入文件 out.txt"),
        ("c-edit", "修改文件 src/lib.rs"),
        ("c-cmd", "执行终端命令"),
        ("c-unknown", "调用工具 mystery_tool"),
    ];
    for (call_id, expected) in expected_exact {
        assert_eq!(
            summaries.get(call_id).and_then(|s| s.as_deref()),
            Some(expected),
            "summaryZh mismatch for {call_id}"
        );
    }
    for (call_id, prefix) in [
        ("c-ego", "操作浏览器（ego_browser）"),
        ("c-phone", "操控手机（phone_tap）"),
        ("c-uu", "操控远程桌面（uu_click）"),
    ] {
        assert_eq!(
            summaries.get(call_id).and_then(|s| s.as_deref()),
            Some(prefix),
            "summaryZh mismatch for {call_id}"
        );
    }
}

#[test]
fn historical_backfill_without_context_injected_marks_initial_context_block() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let path = run_dir.join("brain-session-historical.jsonl");
    let mut store = SessionStore::open(&path).expect("open chat session");
    let sid = store.session_id().to_owned();

    store
        .append_turn(Turn::new(
            "u-hist-1",
            TurnRole::User,
            "整理一下桌面\n\nInitial desktop observation:\n{\"observation_id\":3,\"active_window\":{\"title\":\"桌面\",\"app\":\"Explorer\"}}",
        ))
        .expect("append user turn");
    let mut assistant = Turn::new("a-hist-1", TurnRole::Assistant, "好的，已整理。");
    assistant.metadata = Some(json!({
        "model": "gpt-4o",
        "request": {
            "instructions_digest": "inst-hist",
            "tools_digest": "tools-hist",
            "started_ms": 100,
            "completed_ms": 400,
            "context_turns": 1
        }
    }));
    store.append_turn(assistant).expect("append assistant turn");
    drop(store);

    let detail = get_agent_session_detail_in_dir(run_dir, &sid, None).expect("detail");
    assert!(
        matches!(
            detail.timeline.first(),
            Some(TraceBlock::ContextInjection {
                body_captured: false,
                is_initial_context: true,
                injection_index: 0,
                ..
            })
        ),
        "historical journal must synthesize a marked body-less initial context block at timeline[0]"
    );
    assert_eq!(detail.context_injections.len(), 1);
    assert!(detail.context_injections[0].is_initial_context);
    assert!(!detail.context_injections[0].body_captured);
    assert!(detail.context_injections[0].initial_observation.is_some());
    let json = serde_json::to_value(&detail).expect("serialize");
    assert_eq!(json["timeline"][0]["isInitialContext"], json!(true));
    assert_eq!(json["timeline"][0]["kind"], json!("context_injection"));
    assert_eq!(json["context_injections"][0]["isInitialContext"], json!(true));
}

// ---------------------------------------------------------------------------
// 2. SkyDive recorder projection + live-writer protection (production chain)
// ---------------------------------------------------------------------------

#[test]
fn skydive_recorder_live_protection_and_completed_projection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let trace_path = run_dir.join("skydive-session-sky-live.jsonl");
    let initial_prompt = "帮我整理桌面文件";

    let rec = SessionRecorder::start_trace_file(
        &trace_path,
        SessionMeta {
            endpoint: "https://cpr.example.test".to_owned(),
            media_mode: "direct".to_owned(),
            prompt: initial_prompt.to_owned(),
            model: "sd-test-model".to_owned(),
            reasoning: "high".to_owned(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            session_id: None,
        },
        vec![],
    )
    .expect("start skydive recorder");
    let manifest_path = run_dir.join("skydive-session-sky-live.manifest.json");
    assert_eq!(rec.manifest_path(), manifest_path.as_path());
    rec.update_meta(Some("skydive-rtc-123".to_owned()));
    wait_for_manifest_session_id(&manifest_path, "skydive-rtc-123");

    // Real inbound `session.created` carrying numeric usage counters plus a
    // credential field that must be redacted before disk.
    rec.record_inbound(&json!({
        "type": "session.created",
        "event_id": "evt-created-1",
        "session": {
            "id": "sess-wire-1",
            "model": "sd-test-model",
            "tools": [{"name": "mouse.click"}, {"name": "keyboard.type"}],
            "computer": {"platform": "windows"}
        },
        "usage": {
            "input_tokens": 120,
            "output_tokens": 30,
            "cached_tokens": 12,
            "reasoning_tokens": 7,
            "total_tokens": 150
        },
        "access_token": "sk-live-secret-9999"
    }));

    // Production follow-up path: `build_input_text_append_json` ->
    // `record_outbound` (same frames session.rs:2568-2577 writes).
    let followup_one = build_input_text_append_json("帮我打开设置页面", "user", Some("sub-1"));
    let followup_one_val: Value = serde_json::from_str(&followup_one).expect("followup json");
    rec.record_outbound(&followup_one_val);

    rec.record_inbound(&json!({
        "type": "computer.commands",
        "batch_seq": 1,
        "updates": [{
            "op": "ready",
            "command_id": "cmd-1",
            "command": {"type": "click", "x": 640, "y": 320, "button": "left"}
        }]
    }));
    rec.record_command_exec(json!({
        "batch_seq": 1,
        "command_id": "cmd-1",
        "kind": "click",
        "command": {"type": "click", "x": 640, "y": 320, "button": "left"},
        "status": "succeeded",
        "code": "ok",
        "output": {"observation_id": 42},
        "source_frame_id": 5
    }));
    rec.record_outbound(&json!({
        "type": "computer.command.results",
        "results": [{"command_id": "cmd-1", "status": "succeeded", "output": {"observation_id": 42}}]
    }));
    rec.record_inbound(&json!({
        "type": "computer.commands",
        "batch_seq": 2,
        "updates": [{
            "op": "ready",
            "command_id": "cmd-2",
            "command": {"type": "type", "text": "控制面板"}
        }]
    }));
    rec.record_command_exec(json!({
        "batch_seq": 2,
        "command_id": "cmd-2",
        "kind": "type",
        "command": {"type": "type", "text": "控制面板"},
        "status": "succeeded",
        "code": "ok"
    }));
    rec.record_inbound(&json!({
        "type": "tool.call",
        "event_id": "evt-1",
        "call_id": "tc-1",
        "name": "mouse.click",
        "arguments": {"x": 10, "y": 20}
    }));
    rec.record_outbound(&json!({
        "type": "tool.result.submit",
        "event_id": "evt-2",
        "call_id": "tc-1",
        "status": "succeeded",
        "output": {"ok": true}
    }));
    rec.record_frame_pushed(42, 1280, 720, [0, 0, 1920, 1080], true);
    rec.record_event("cmd.batch", json!({"batch_seq": 2, "command_ids": ["cmd-2"]}));

    let followup_two = build_input_text_append_json("再帮我截一张图确认", "user", Some("sub-2"));
    let followup_two_val: Value = serde_json::from_str(&followup_two).expect("followup2 json");
    rec.record_outbound(&followup_two_val);

    // ---- Live checks: running status + delete refusal while recorder holds lock.
    assert!(SessionRecorder::is_active_skydive_writer(&trace_path));
    let live_list = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("list while live");
    let live_item = live_list
        .sessions
        .iter()
        .find(|s| s.session_id == "skydive-rtc-123")
        .expect("live skydive session must be listed");
    assert_eq!(live_item.engine, "skydive");
    assert_eq!(live_item.status, SessionStatus::Running);
    assert_eq!(live_item.model.as_deref(), Some("sd-test-model"));
    assert_eq!(live_item.reasoning_effort.as_deref(), Some("high"));

    let delete_err =
        delete_agent_session_in_dir(run_dir, "skydive-rtc-123").expect_err("live skydive writer must refuse deletion");
    assert!(
        delete_err.contains("会话正在进行"),
        "unexpected delete error: {delete_err}"
    );
    assert!(trace_path.exists(), "live trace must survive refused delete");

    // Add a newer completed synthetic trace so the live session falls outside
    // `max_sessions = 1`; running protection must still win over the count cap.
    let newer_started = now_ms() + 60_000;
    write_skydive_session(
        run_dir,
        "newer",
        "skydive-newer",
        newer_started,
        Some(newer_started + 1_000),
        &[json!({
            "seq": 1,
            "t_ms": 10,
            "ntp_ms": (newer_started + 10) as i64 + NTP_UNIX_OFFSET_MS,
            "kind": "signaling",
            "data": {"http_status": 200, "session_id": "skydive-newer"}
        })],
    );
    let cap_policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 1,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let cap_report = run_session_cleanup_in_dir(run_dir, &cap_policy, None, false).expect("cleanup while live");
    assert_eq!(
        cap_report.deleted_sessions, 0,
        "live skydive session must never be deleted by count threshold"
    );
    assert!(cap_report.skipped_running >= 1);
    assert!(trace_path.exists());
    assert!(SessionRecorder::writer_lock_path(&trace_path).exists());

    // ---- Finalize: lock released, session projects as completed.
    rec.finalize(json!({"commands_succeeded": 2, "commands_failed": 0}))
        .expect("finalize recorder");
    assert!(!SessionRecorder::is_active_skydive_writer(&trace_path));

    // Independently read back the raw JSONL written by the real recorder:
    // numeric usage counters survive as JSON numbers; the credential is redacted.
    let raw_trace = fs::read_to_string(&trace_path).expect("read raw trace");
    assert!(
        !raw_trace.contains("sk-live-secret-9999"),
        "credential leaked into skydive trace"
    );
    let created_line = raw_trace
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line.pointer("/event/type").and_then(Value::as_str) == Some("session.created"))
        .expect("session.created trace line");
    let created_event = created_line
        .get("event")
        .and_then(Value::as_object)
        .expect("session.created event object");
    assert_eq!(created_event["usage"]["input_tokens"], json!(120));
    assert_eq!(created_event["usage"]["output_tokens"], json!(30));
    assert_eq!(created_event["usage"]["total_tokens"], json!(150));
    assert_eq!(created_event["usage"]["cached_tokens"], json!(12));
    assert_eq!(created_event["usage"]["reasoning_tokens"], json!(7));
    assert!(created_event["usage"]["input_tokens"].is_u64());
    assert_eq!(created_event["access_token"], json!("[REDACTED]"));

    let list_after = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("list after finalize");
    let item = list_after
        .sessions
        .iter()
        .find(|s| s.session_id == "skydive-rtc-123")
        .expect("completed skydive session listed");
    assert_eq!(item.engine, "skydive");
    assert_eq!(item.status, SessionStatus::Completed);
    assert_eq!(item.title, initial_prompt);
    assert_eq!(item.preview_text, initial_prompt);
    assert_eq!(item.model.as_deref(), Some("sd-test-model"));
    assert_eq!(item.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(item.turn_count, 3);
    assert_eq!(item.tool_call_count, 3);
    assert_eq!(item.input_tokens, 120);
    assert_eq!(item.output_tokens, 30);
    assert_eq!(item.cached_tokens, 12);
    assert_eq!(item.reasoning_tokens, 7);
    assert_eq!(item.file_bytes, file_len(&trace_path));

    let detail = get_agent_session_detail_in_dir(run_dir, "skydive-rtc-123", None).expect("skydive detail");
    assert_eq!(detail.summary.engine, "skydive");
    assert_eq!(detail.summary.status, SessionStatus::Completed);
    assert!(detail.context_injections.is_empty());
    assert_eq!(detail.summary.input_tokens, 120);
    assert_eq!(detail.summary.output_tokens, 30);

    // User timeline blocks: manifest initial prompt + both real follow-ups.
    let user_blocks: Vec<(String, u64)> = detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::UserMessage { text, timestamp_ms, .. } => Some((text.clone(), *timestamp_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_blocks.len(),
        3,
        "expected initial prompt + 2 follow-ups, got {user_blocks:?}"
    );
    assert_eq!(user_blocks[0].0, initial_prompt);
    assert_eq!(user_blocks[1].0, "帮我打开设置页面");
    assert_eq!(user_blocks[2].0, "再帮我截一张图确认");
    assert!(
        user_blocks.iter().all(|(_, ts)| *ts > 0),
        "user blocks must carry timestamps: {user_blocks:?}"
    );

    // Actions and results projected in order between the user turns.
    let index_of_user = |text: &str| {
        detail
            .timeline
            .iter()
            .position(|block| matches!(block, TraceBlock::UserMessage { text: t, .. } if t == text))
            .unwrap_or_else(|| panic!("missing user block {text}"))
    };
    let index_of_tool = |call_id: &str| {
        detail
            .timeline
            .iter()
            .position(|block| matches!(block, TraceBlock::ToolCall { call_id: cid, .. } if cid == call_id))
            .unwrap_or_else(|| panic!("missing tool block {call_id}"))
    };
    let initial_idx = index_of_user(initial_prompt);
    let followup1_idx = index_of_user("帮我打开设置页面");
    let cmd1_idx = index_of_tool("cmd-1");
    let cmd2_idx = index_of_tool("cmd-2");
    let tc1_idx = index_of_tool("tc-1");
    let followup2_idx = index_of_user("再帮我截一张图确认");
    assert_eq!(initial_idx, 0, "initial prompt must open the timeline");
    assert!(
        followup1_idx < cmd1_idx && cmd1_idx < cmd2_idx && cmd2_idx < tc1_idx && tc1_idx < followup2_idx,
        "timeline order mismatch: initial={initial_idx} followup1={followup1_idx} cmd1={cmd1_idx} cmd2={cmd2_idx} tc1={tc1_idx} followup2={followup2_idx}"
    );

    // Command exec + tool call projection.
    let tool_by_call: std::collections::HashMap<String, (String, ToolCallStatus, Option<String>)> = detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::ToolCall {
                call_id,
                tool_name,
                status,
                summary_zh,
                ..
            } => Some((call_id.clone(), (tool_name.clone(), *status, summary_zh.clone()))),
            _ => None,
        })
        .collect();
    assert_eq!(tool_by_call.len(), 3);
    let cmd1 = tool_by_call.get("cmd-1").expect("cmd-1 projected");
    assert_eq!(cmd1.0, "skydive.click");
    assert_eq!(cmd1.1, ToolCallStatus::Succeeded);
    assert_eq!(cmd1.2.as_deref(), Some("点击坐标 (640, 320)"));
    let cmd2 = tool_by_call.get("cmd-2").expect("cmd-2 projected");
    assert_eq!(cmd2.0, "skydive.type");
    assert_eq!(cmd2.1, ToolCallStatus::Succeeded);
    assert_eq!(cmd2.2.as_deref(), Some("输入文本「控制面板」"));
    let tc1 = tool_by_call.get("tc-1").expect("tc-1 projected");
    assert_eq!(tc1.0, "mouse.click");
    assert_eq!(tc1.1, ToolCallStatus::Succeeded);
    assert_eq!(tc1.2.as_deref(), Some("点击坐标"));

    assert!(detail.timeline.iter().any(|block| matches!(
        block,
        TraceBlock::Notice { title, .. } if title == "SkyDive 会话已连接"
    )));

    // Pin / archive / rename sidecar metadata works for SkyDive sessions.
    let pin_receipt = set_agent_session_pinned_in_dir(run_dir, "skydive-rtc-123", true).expect("pin skydive");
    assert_eq!(pin_receipt.session_id, "skydive-rtc-123");
    assert!(pin_receipt.pinned);
    let archive_receipt = set_agent_session_archived_in_dir(run_dir, "skydive-rtc-123", true).expect("archive");
    assert!(archive_receipt.archived);
    let active_list = list_agent_sessions_in_dir(run_dir, None, None).expect("active list");
    assert!(
        active_list.sessions.iter().all(|s| s.session_id != "skydive-rtc-123"),
        "archived skydive session must leave the active view"
    );
    let rename_receipt = rename_agent_session_in_dir(run_dir, "skydive-rtc-123", "自定义标题").expect("rename skydive");
    assert_eq!(rename_receipt.custom_title.as_deref(), Some("自定义标题"));
    let all_after_rename = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("all list");
    let renamed = all_after_rename
        .sessions
        .iter()
        .find(|s| s.session_id == "skydive-rtc-123")
        .expect("renamed listed");
    assert_eq!(renamed.title, "自定义标题");
    assert!(renamed.pinned);
    assert!(renamed.archived);

    // Delete removes trace + lock + manifest and the sidecar entry.
    let delete_receipt = delete_agent_session_in_dir(run_dir, "skydive-rtc-123").expect("delete completed skydive");
    assert!(delete_receipt.deleted);
    assert!(!trace_path.exists(), "trace jsonl removed");
    assert!(
        !SessionRecorder::writer_lock_path(&trace_path).exists(),
        "writer lock removed"
    );
    assert!(!manifest_path.exists(), "companion manifest removed");
    let sidecar = read_meta_sidecar(run_dir);
    let sessions = sidecar
        .get("sessions")
        .and_then(Value::as_object)
        .expect("sidecar sessions map");
    assert!(!sessions.contains_key("skydive-rtc-123"));
}

#[test]
fn skydive_recorded_error_notices_and_crash_interrupted_state() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();

    // Real recorder chain: inbound protocol error + real `focus.paused` event.
    let trace_error = run_dir.join("skydive-session-error.jsonl");
    let rec = SessionRecorder::start_trace_file(
        &trace_error,
        SessionMeta {
            prompt: "测试错误会话".to_owned(),
            model: "sd-err-model".to_owned(),
            reasoning: "low".to_owned(),
            ..Default::default()
        },
        vec![],
    )
    .expect("start error recorder");
    let error_manifest = run_dir.join("skydive-session-error.manifest.json");
    rec.update_meta(Some("skydive-error-1".to_owned()));
    wait_for_manifest_session_id(&error_manifest, "skydive-error-1");
    rec.record_inbound(&json!({
        "type": "error",
        "event_id": "evt-err-1",
        "message": "rtc disconnected"
    }));
    rec.record_event("focus.paused", json!({"reason": "window_minimized"}));
    rec.finalize(json!({"commands_succeeded": 0, "commands_failed": 0}))
        .expect("finalize error recorder");

    // Crash-state fixture: a hard-killed writer leaves `<stem>.manifest.json`
    // without `ended_unix_ms` and a running command from a real inbound
    // `computer.commands` frame (no invented user/assistant events).
    let base = now_ms().saturating_sub(2 * DAY_MS);
    let (jsonl_interrupted, _manifest_interrupted) = write_skydive_session(
        run_dir,
        "interrupted",
        "skydive-interrupted-1",
        base,
        None,
        &[json!({
            "seq": 1,
            "t_ms": 10,
            "ntp_ms": (base + 100) as i64 + NTP_UNIX_OFFSET_MS,
            "dir": "in",
            "kind": "dc.recv",
            "event": {
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [{
                    "op": "ready",
                    "command_id": "cmd-open",
                    "command": {"type": "click", "x": 12, "y": 34}
                }]
            },
            "data": {
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [{
                    "op": "ready",
                    "command_id": "cmd-open",
                    "command": {"type": "click", "x": 12, "y": 34}
                }]
            }
        })],
    );

    let list = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("list");
    let errored = list
        .sessions
        .iter()
        .find(|s| s.session_id == "skydive-error-1")
        .expect("errored session listed");
    assert_eq!(errored.engine, "skydive");
    assert_eq!(errored.status, SessionStatus::Error);
    let interrupted = list
        .sessions
        .iter()
        .find(|s| s.session_id == "skydive-interrupted-1")
        .expect("interrupted session listed");
    assert_eq!(interrupted.status, SessionStatus::Interrupted);

    let error_detail = get_agent_session_detail_in_dir(run_dir, "skydive-error-1", None).expect("error detail");
    assert!(error_detail.timeline.iter().any(|block| matches!(
        block,
        TraceBlock::Notice {
            level,
            title,
            detail,
            ..
        } if *level == NoticeLevel::Error
            && title == "SkyDive 错误"
            && detail.as_deref() == Some("rtc disconnected")
    )));
    assert!(error_detail.timeline.iter().any(|block| matches!(
        block,
        TraceBlock::Notice { title, detail, .. }
            if title == "已暂停桌面控制" && detail.as_deref() == Some("目标窗口已最小化")
    )));
    assert!(error_detail.timeline.iter().any(|block| matches!(
        block,
        TraceBlock::UserMessage { text, .. } if text == "测试错误会话"
    )));

    let interrupted_detail =
        get_agent_session_detail_in_dir(run_dir, "skydive-interrupted-1", None).expect("interrupted detail");
    assert!(interrupted_detail.timeline.iter().any(|block| matches!(
        block,
        TraceBlock::ToolCall { call_id, status, .. }
            if call_id == "cmd-open" && *status == ToolCallStatus::Interrupted
    )));
    assert!(trace_error.exists() && jsonl_interrupted.exists());
}

// ---------------------------------------------------------------------------
// 3. Retention cleanup engine
// ---------------------------------------------------------------------------

#[test]
fn retention_cleanup_dry_run_execute_protects_pinned_running_and_removes_sidecar() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let old_base = now_ms().saturating_sub(40 * DAY_MS);

    // A: old pinned chat session with media.
    let (sid_a, jsonl_a) = write_chat_session(run_dir, "old-pinned", 40);
    let lock_a = SessionStore::writer_lock_path(&jsonl_a);
    let media_a = run_dir.join("media").join(&sid_a);
    fs::create_dir_all(&media_a).expect("media dir A");
    fs::write(media_a.join("shot.jpg"), vec![9u8; 128]).expect("media A");
    set_agent_session_pinned_in_dir(run_dir, &sid_a, true).expect("pin A");

    // B: recent pinned chat session.
    let (sid_b, jsonl_b) = write_chat_session(run_dir, "recent-pinned", 1);
    set_agent_session_pinned_in_dir(run_dir, &sid_b, true).expect("pin B");

    // C: old skydive session with companion manifest + media.
    let (jsonl_c, manifest_c) = write_skydive_session(
        run_dir,
        "old-sky",
        "skydive-old-1",
        old_base,
        Some(old_base + 5_000),
        &[json!({
            "seq": 1,
            "t_ms": 10,
            "ntp_ms": (old_base + 1_000) as i64 + NTP_UNIX_OFFSET_MS,
            "kind": "signaling",
            "data": {"http_status": 200, "session_id": "skydive-old-1"}
        })],
    );
    let media_c = run_dir.join("media").join("skydive-old-1");
    fs::create_dir_all(&media_c).expect("media dir C");
    fs::write(media_c.join("frame.bin"), vec![3u8; 64]).expect("media C");
    rename_agent_session_in_dir(run_dir, "skydive-old-1", "旧任务").expect("rename C");

    // F: old archived chat session.
    let (sid_f, jsonl_f) = write_chat_session(run_dir, "old-archived", 60);
    set_agent_session_archived_in_dir(run_dir, &sid_f, true).expect("archive F");

    // D: live chat writer.
    let (_sid_d, jsonl_d) = write_chat_session(run_dir, "live-chat", 0);
    let mut live_chat = SessionStore::open(&jsonl_d).expect("live chat handle");

    // E: live skydive recorder.
    let trace_e = run_dir.join("skydive-session-live-sky.jsonl");
    let live_sky = SessionRecorder::start_trace_file(
        &trace_e,
        SessionMeta {
            prompt: "实时任务".to_owned(),
            model: "sd-live-model".to_owned(),
            reasoning: "low".to_owned(),
            ..Default::default()
        },
        vec![],
    )
    .expect("start live skydive");
    live_sky.update_meta(Some("skydive-live-1".to_owned()));
    wait_for_manifest_session_id(
        &run_dir.join("skydive-session-live-sky.manifest.json"),
        "skydive-live-1",
    );

    let expected_c = file_len(&jsonl_c) + file_len(&manifest_c) + dir_bytes(&media_c);
    let meta_path = run_dir.join("sessions-meta.json");
    let meta_before = fs::read(&meta_path).expect("sidecar before");

    // Dry run: only C would be deleted; A & B pinned; F archived; D & E running.
    let protect_policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 30,
        max_sessions: 0,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let dry = run_session_cleanup_in_dir(run_dir, &protect_policy, None, true).expect("dry run");
    assert!(dry.dry_run);
    assert_eq!(dry.deleted_sessions, 1);
    assert_eq!(dry.deleted_session_ids, ["skydive-old-1"]);
    assert_eq!(dry.reclaimed_bytes, expected_c);
    assert_eq!(dry.skipped_pinned, 2);
    assert_eq!(dry.skipped_archived, 1);
    assert_eq!(dry.skipped_running, 2);
    assert!(dry.errors.is_empty(), "dry errors: {:?}", dry.errors);

    // Zero side effects from dry run.
    assert_eq!(fs::read(&meta_path).expect("sidecar after dry"), meta_before);
    for path in [&jsonl_a, &lock_a, &jsonl_b, &jsonl_c, &manifest_c, &jsonl_d, &trace_e] {
        assert!(path.exists(), "dry run must keep {}", path.display());
    }
    assert!(media_a.exists() && media_c.exists());

    // Real run, with every limit on and an older file that says not to protect
    // pinned ones: still only C goes.
    let delete_policy = SessionRetentionPolicy {
        protect_pinned: false,
        max_sessions: 1,
        ..protect_policy.clone()
    };
    let report = run_session_cleanup_in_dir(run_dir, &delete_policy, None, false).expect("real cleanup");
    assert!(!report.dry_run);
    assert_eq!(report.deleted_sessions, 1);
    assert_eq!(report.reclaimed_bytes, expected_c);
    assert_eq!(report.skipped_pinned, 2);
    assert_eq!(report.skipped_archived, 1);
    assert_eq!(report.skipped_running, 2);
    assert!(report.errors.is_empty(), "cleanup errors: {:?}", report.errors);

    assert!(jsonl_a.exists() && lock_a.exists() && media_a.join("shot.jpg").exists());
    assert!(jsonl_f.exists());
    assert!(!jsonl_c.exists() && !manifest_c.exists() && !media_c.exists());
    assert!(jsonl_b.exists());
    assert!(jsonl_d.exists());
    assert!(trace_e.exists());
    assert!(SessionStore::is_active_writer(&jsonl_d, &_sid_d));

    let meta_after = read_meta_sidecar(run_dir);
    let sessions_after = meta_after
        .get("sessions")
        .and_then(Value::as_object)
        .expect("sessions map");
    assert!(sessions_after.contains_key(&sid_b), "pinned B metadata kept");
    assert!(sessions_after.contains_key(&sid_a) && sessions_after.contains_key(&sid_f));
    assert!(!sessions_after.contains_key("skydive-old-1"), "deleted C metadata removed");

    live_sky.finalize(json!({"ok": true})).expect("finalize live sky");
    live_chat
        .append_turn(Turn::new("after-1", TurnRole::Assistant, "still writable"))
        .expect("live chat handle untouched");
}

#[test]
fn retention_thresholds_zero_disable_count_disk_limits_auto_gate_and_corrupt_sidecar() {
    let zero = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 0,
        max_disk_mb: 0,
        protect_pinned: true,
    };

    // (1) All-zero thresholds disable every limit.
    let dir1 = tempfile::tempdir().expect("dir1");
    let dir1_path = dir1.path();
    let (_sid1, p1) = write_chat_session(dir1_path, "s1", 1);
    let (_sid2, p2) = write_chat_session(dir1_path, "s2", 2);
    let (_sid3, p3) = write_chat_session(dir1_path, "s3", 3);
    let r = run_session_cleanup_in_dir(dir1_path, &zero, None, false).expect("zero cleanup");
    assert_eq!(r.deleted_sessions, 0);
    assert_eq!(r.reclaimed_bytes, 0);
    assert!(p1.exists() && p2.exists() && p3.exists());

    // (2) max_sessions counts newest-first.
    let count_policy = SessionRetentionPolicy {
        max_sessions: 1,
        ..zero.clone()
    };
    let expected_s2 = file_len(&p2) + file_len(&SessionStore::writer_lock_path(&p2));
    let expected_s3 = file_len(&p3) + file_len(&SessionStore::writer_lock_path(&p3));
    let dry = run_session_cleanup_in_dir(dir1_path, &count_policy, None, true).expect("count dry");
    assert_eq!(dry.deleted_sessions, 2);
    assert_eq!(dry.reclaimed_bytes, expected_s2 + expected_s3);
    assert!(p1.exists() && p2.exists() && p3.exists());
    let real = run_session_cleanup_in_dir(dir1_path, &count_policy, None, false).expect("count real");
    assert_eq!(real.deleted_sessions, 2);
    assert_eq!(real.reclaimed_bytes, expected_s2 + expected_s3);
    assert!(p1.exists() && !p2.exists() && !p3.exists());

    // (3) max_disk_mb evicts the oldest session whose media pushes total over the cap.
    let dir2 = tempfile::tempdir().expect("dir2");
    let dir2_path = dir2.path();
    let (_sid_new, p_new) = write_chat_session(dir2_path, "new", 1);
    let (sid_old, p_old) = write_chat_session(dir2_path, "old", 2);
    let media_old = dir2_path.join("media").join(&sid_old);
    fs::create_dir_all(&media_old).expect("media dir old");
    let blob_len = 1_600_000u64;
    fs::write(media_old.join("blob.bin"), vec![7u8; blob_len as usize]).expect("blob");
    let old_footprint = file_len(&p_old) + file_len(&SessionStore::writer_lock_path(&p_old)) + blob_len;
    let disk_policy = SessionRetentionPolicy {
        max_disk_mb: 1,
        ..zero.clone()
    };
    let dry_disk = run_session_cleanup_in_dir(dir2_path, &disk_policy, None, true).expect("disk dry");
    assert_eq!(dry_disk.deleted_sessions, 1);
    assert_eq!(dry_disk.reclaimed_bytes, old_footprint);
    assert!(p_old.exists() && media_old.exists());
    let real_disk = run_session_cleanup_in_dir(dir2_path, &disk_policy, None, false).expect("disk real");
    assert_eq!(real_disk.deleted_sessions, 1);
    assert_eq!(real_disk.reclaimed_bytes, old_footprint);
    assert!(p_new.exists() && !p_old.exists() && !media_old.exists());

    // (4) A pinned session survives the disk cap, whatever `protect_pinned` in an older file says.
    let dir3 = tempfile::tempdir().expect("dir3");
    let dir3_path = dir3.path();
    let (_sid_new3, p_new3) = write_chat_session(dir3_path, "new", 1);
    let (sid_old3, p_old3) = write_chat_session(dir3_path, "old", 2);
    let media_old3 = dir3_path.join("media").join(&sid_old3);
    fs::create_dir_all(&media_old3).expect("media dir old3");
    fs::write(media_old3.join("blob.bin"), vec![5u8; blob_len as usize]).expect("blob3");
    set_agent_session_pinned_in_dir(dir3_path, &sid_old3, true).expect("pin old3");
    let pinned_protect = SessionRetentionPolicy {
        max_disk_mb: 1,
        protect_pinned: true,
        ..zero.clone()
    };
    let r = run_session_cleanup_in_dir(dir3_path, &pinned_protect, None, true).expect("pinned dry");
    assert_eq!(r.deleted_sessions, 0);
    assert_eq!(r.skipped_pinned, 1);
    assert!(p_old3.exists() && media_old3.exists());
    let pinned_unprotected = SessionRetentionPolicy {
        max_disk_mb: 1,
        protect_pinned: false,
        ..zero.clone()
    };
    let r = run_session_cleanup_in_dir(dir3_path, &pinned_unprotected, None, false).expect("pinned real");
    assert_eq!(r.deleted_sessions, 0);
    assert_eq!(r.skipped_pinned, 1);
    assert!(p_new3.exists() && p_old3.exists() && media_old3.exists());

    let enabled = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 30,
        max_sessions: 0,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    // (5) Corrupt sidecar fails closed; active_session_id protects a matching session.
    let dir5 = tempfile::tempdir().expect("dir5");
    let dir5_path = dir5.path();
    let (sid5, p5) = write_chat_session(dir5_path, "expired", 40);
    fs::write(dir5_path.join("sessions-meta.json"), "{ not valid json").expect("corrupt sidecar");
    let err =
        run_session_cleanup_in_dir(dir5_path, &enabled, None, false).expect_err("corrupt sidecar must fail cleanup");
    assert!(!err.is_empty());
    assert!(p5.exists(), "corrupt sidecar must never delete sessions");
    fs::remove_file(dir5_path.join("sessions-meta.json")).expect("remove corrupt sidecar");
    let active =
        run_session_cleanup_in_dir(dir5_path, &enabled, Some(&sid5), false).expect("active-protected cleanup");
    assert_eq!(active.deleted_sessions, 0);
    assert_eq!(active.skipped_running, 1);
    assert!(p5.exists(), "active session must be protected by session id");
}

// ---------------------------------------------------------------------------
// 4. Retention policy DTO / config roundtrip + draft policy dry run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retention_policy_dto_config_roundtrip_preserves_comments_and_guards_corrupt_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path();
    let toml_path = cfg_dir.join("deskdive.toml");

    // Wire JSON shape (camelCase keys) used by the frontend.
    let dto = SessionRetentionPolicyDto {
        enabled: true,
        max_age_days: 0,
        max_sessions: 0,
        max_disk_mb: 0,
    };
    let dto_json = serde_json::to_value(&dto).expect("serialize dto");
    assert_eq!(
        dto_json,
        json!({
            "enabled": true,
            "maxAgeDays": 0,
            "maxSessions": 0,
            "maxDiskMb": 0
        })
    );
    let roundtrip: SessionRetentionPolicyDto = serde_json::from_value(dto_json.clone()).expect("deserialize dto");
    assert_eq!(roundtrip, dto);
    assert_eq!(
        SessionRetentionPolicyDto::default(),
        SessionRetentionPolicyDto {
            enabled: false,
            max_age_days: 30,
            max_sessions: 200,
            max_disk_mb: 1024
        }
    );
    let report_json = serde_json::to_value(SessionCleanupReport {
        dry_run: true,
        deleted_sessions: 2,
        deleted_session_ids: vec!["a".to_owned(), "b".to_owned()],
        reclaimed_bytes: 123,
        skipped_pinned: 1,
        skipped_archived: 4,
        skipped_running: 3,
        skipped_unreadable: 5,
        errors: vec!["oops".to_owned()],
    })
    .expect("serialize report");
    assert_eq!(
        report_json,
        json!({
            "dryRun": true,
            "deletedSessions": 2,
            "deletedSessionIds": ["a", "b"],
            "reclaimedBytes": 123,
            "skippedPinned": 1,
            "skippedArchived": 4,
            "skippedRunning": 3,
            "skippedUnreadable": 5,
            "errors": ["oops"]
        })
    );

    // Missing config returns defaults without error.
    let loaded_default = load_session_retention_policy_from_config_dir(cfg_dir).expect("load default");
    assert_eq!(loaded_default, SessionRetentionPolicyDto::default());

    // Pre-seed a user config with comments + an unrelated extension key + custom policy.
    let seeded = "# user comment kept\nversion = 1\ncustom_extension_key = \"keep-me\"\n\n[session_retention]\nenabled = true\nmax_age_days = 7\nmax_sessions = 5\nmax_disk_mb = 64\nprotect_pinned = false\n";
    fs::write(&toml_path, seeded).expect("seed config");
    let loaded = load_session_retention_policy_from_config_dir(cfg_dir).expect("load seeded");
    assert_eq!(
        loaded,
        SessionRetentionPolicyDto {
            enabled: false,
            max_age_days: 7,
            max_sessions: 5,
            max_disk_mb: 64
        },
        "`enabled = true` in an older file was the default, not a choice"
    );

    // Saving updates only retention while preserving comments/unknown keys.
    let state = DesktopAppState::with_config_dir(cfg_dir.to_path_buf());
    let receipt = save_session_retention_policy_impl(&state, None, dto.clone())
        .await
        .expect("save policy");
    assert_eq!(SessionRetentionPolicyDto::from(&receipt.snapshot.config.session_retention), dto);
    let saved_text = fs::read_to_string(&toml_path).expect("read saved toml");
    assert!(saved_text.contains("# user comment kept"), "comment lost: {saved_text}");
    assert!(
        saved_text.contains("custom_extension_key"),
        "unknown extension key lost: {saved_text}"
    );
    assert!(
        saved_text.contains("max_age_days = 0"),
        "policy not written: {saved_text}"
    );
    assert!(saved_text.contains("auto_delete = true"), "choice not written: {saved_text}");
    let reloaded = load_session_retention_policy_from_config_dir(cfg_dir).expect("reload");
    assert_eq!(reloaded, dto);

    // Corrupt TOML: load errors, save refuses and leaves bytes untouched.
    let corrupt = "version = [broken\n";
    fs::write(&toml_path, corrupt).expect("write corrupt config");
    let corrupt_bytes = fs::read(&toml_path).expect("read corrupt");
    let load_err =
        load_session_retention_policy_from_config_dir(cfg_dir).expect_err("corrupt config must surface load error");
    assert!(load_err.contains("会话清理规则"), "unexpected load error: {load_err}");
    let save_err =
        save_session_retention_policy_impl(&state, None, dto.clone()).await.expect_err("corrupt config must refuse overwrite");
    assert!(
        save_err.contains("配置文件不是有效的 TOML"),
        "unexpected save error: {save_err}"
    );
    assert_eq!(
        fs::read(&toml_path).expect("read corrupt after save attempt"),
        corrupt_bytes,
        "corrupt config bytes must be untouched"
    );
}

#[tokio::test]
async fn draft_policy_dry_run_uses_draft_and_never_touches_desktdive_toml_or_sessions() {
    let cfg_tmp = tempfile::tempdir().expect("cfg tempdir");
    let cfg_dir = cfg_tmp.path();
    let run_tmp = tempfile::tempdir().expect("run tempdir");
    let run_dir = run_tmp.path();
    let toml_path = cfg_dir.join("deskdive.toml");

    // Persisted saved policy disables every threshold (0 == unlimited).
    let saved_dto = SessionRetentionPolicyDto {
        enabled: true,
        max_age_days: 0,
        max_sessions: 0,
        max_disk_mb: 0,
    };
    let state = DesktopAppState::with_config_dir(cfg_dir.to_path_buf());
    save_session_retention_policy_impl(&state, None, saved_dto.clone())
        .await
        .expect("save saved policy");
    let toml_before = fs::read(&toml_path).expect("read deskdive.toml before");
    let cfg_entries_before = dir_snapshot(cfg_dir);
    let saved_policy = load_session_retention_policy_from_config_dir(cfg_dir)
        .expect("load saved policy")
        .to_config();

    // One session aged 40 days.
    let (_sid, jsonl_old) = write_chat_session(run_dir, "draft-target", 40);
    let run_entries_before = dir_snapshot(run_dir);
    assert!(!run_dir.join("sessions-meta.json").exists());

    // Draft policy: 30-day cap -> the aged session IS eligible.
    let draft_dto = SessionRetentionPolicyDto {
        enabled: true,
        max_age_days: 30,
        max_sessions: 0,
        max_disk_mb: 0,
    };
    let draft_policy = draft_dto.to_config();
    let report = run_session_cleanup_in_dir(run_dir, &draft_policy, None, true)
        .expect("draft dry run");
    assert!(report.dry_run);
    assert_eq!(
        report.deleted_sessions, 1,
        "draft policy (30 days) must mark the 40-day-old session even though saved policy disables age"
    );
    assert!(report.reclaimed_bytes > 0);
    assert!(report.errors.is_empty(), "draft dry run errors: {:?}", report.errors);

    // Falsifiable invariant #1: the draft dry run deleted nothing.
    assert!(jsonl_old.exists(), "dry run must not delete session files");
    assert_eq!(
        dir_snapshot(run_dir),
        run_entries_before,
        "dry run must not create/modify any run-dir file"
    );
    // Falsifiable invariant #2: saved deskdive.toml is byte-for-byte untouched.
    assert_eq!(
        fs::read(&toml_path).expect("read deskdive.toml after"),
        toml_before,
        "draft dry run must never rewrite deskdive.toml"
    );
    assert_eq!(
        dir_snapshot(cfg_dir),
        cfg_entries_before,
        "draft dry run must not add backups or sibling config files"
    );
    // Falsifiable invariant #3: saved policy on disk still has 0 limits.
    let still_saved = load_session_retention_policy_from_config_dir(cfg_dir).expect("reload saved");
    assert_eq!(still_saved, saved_dto);
    assert_eq!(still_saved.max_age_days, 0);

    // Control: without override the saved (unlimited) policy marks nothing.
    let control = run_session_cleanup_in_dir(run_dir, &saved_policy, None, true)
        .expect("saved policy dry run");
    assert_eq!(control.deleted_sessions, 0);
    assert_eq!(control.reclaimed_bytes, 0);
    assert!(jsonl_old.exists());

    // Explicit save command path is the only way config changes.
    let switched = SessionRetentionPolicyDto {
        max_age_days: 30,
        ..saved_dto.clone()
    };
    save_session_retention_policy_impl(&state, None, switched)
        .await
        .expect("explicit save");
    let after_save = load_session_retention_policy_from_config_dir(cfg_dir).expect("load switched");
    assert_eq!(after_save.max_age_days, 30);
    assert_ne!(
        fs::read(&toml_path).expect("read toml after explicit save"),
        toml_before
    );
}

// ---------------------------------------------------------------------------
// 5. Plain JSONL with `skydive-session-` prefix is never claimed
// ---------------------------------------------------------------------------

#[test]
fn plain_jsonl_with_skydive_prefix_is_never_listed_resolved_or_deleted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let notes = run_dir.join("skydive-session-notes.jsonl");
    fs::write(&notes, "{\"note\":\"do not delete\"}\n").expect("write notes");
    let before = fs::read(&notes).expect("read notes before");

    let list = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("list");
    assert!(list.sessions.is_empty(), "plain JSONL must not be listed as a session");

    assert!(
        get_agent_session_detail_in_dir(run_dir, "skydive-session-notes", None).is_err(),
        "plain JSONL must not resolve as a session detail"
    );
    assert!(
        delete_agent_session_in_dir(run_dir, "skydive-session-notes").is_err(),
        "plain JSONL must refuse deletion"
    );
    assert!(set_agent_session_pinned_in_dir(run_dir, "skydive-session-notes", true).is_err());

    let zero = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 0,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let report = run_session_cleanup_in_dir(run_dir, &zero, None, false).expect("cleanup");
    assert_eq!(report.deleted_sessions, 0);
    assert_eq!(
        fs::read(&notes).expect("read notes after"),
        before,
        "plain JSONL bytes must remain untouched"
    );
}

#[test]
fn r2_a07_identical_text_followup_renders_two_independent_user_turns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run_dir = dir.path();
    let trace_path = run_dir.join("skydive-session-same-text.jsonl");

    let mut meta = SessionMeta::default();
    meta.prompt = "继续".to_owned();
    meta.model = "sd-test-model".to_owned();
    meta.session_id = Some("skydive-same-text-1".to_owned());

    let rec = SessionRecorder::start_trace_file(&trace_path, meta, Vec::new())
        .expect("start recorder");
    rec.record_inbound(&json!({
        "type": "session.created",
        "session": {
            "id": "skydive-same-text-1",
            "model": "sd-test-model"
        }
    }));
    let followup_json =
        cua_brain::skydive::protocol::build_input_text_append_json("继续", "sub-same-2", None);
    let followup_val: Value = serde_json::from_str(&followup_json).expect("valid followup json");
    rec.record_outbound(&followup_val);
    let followup_json_2 =
        cua_brain::skydive::protocol::build_input_text_append_json("继续", "sub-same-3", None);
    let followup_val_2: Value =
        serde_json::from_str(&followup_json_2).expect("valid second followup json");
    rec.record_outbound(&followup_val_2);
    rec.finalize(json!({"commands_succeeded": 0, "commands_failed": 0}))
        .expect("finalize recorder");

    let detail = get_agent_session_detail_in_dir(run_dir, "skydive-same-text-1", None)
        .expect("skydive detail");
    let user_blocks: Vec<(&str, &str)> = detail
        .timeline
        .iter()
        .filter_map(|b| match b {
            TraceBlock::UserMessage { text, turn_id, .. } => Some((text.as_str(), turn_id.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        user_blocks.len(),
        3,
        "identical-text follow-ups must preserve initial prompt and every follow-up as separate blocks: {user_blocks:?}"
    );
    assert_eq!(user_blocks[0], ("继续", "skydive-initial"));
    assert_eq!(user_blocks[1], ("继续", "skydive-turn-1"));
    assert_eq!(user_blocks[2], ("继续", "skydive-turn-2"));
    assert_eq!(detail.summary.turn_count, 3);
}

// ---------------------------------------------------------------------------
// 6. What a session is said to have come to
// ---------------------------------------------------------------------------

fn begin(store: &mut SessionStore, operation_id: &str, kind: OperationKind, turn_id: &str) {
    store
        .begin_operation(&InterruptedOperation {
            operation_id: operation_id.to_owned(),
            kind,
            turn_id: turn_id.to_owned(),
            retry_requires_confirmation: false,
        })
        .expect("begin operation");
}

fn ask(store: &mut SessionStore, turn_id: &str, text: &str) {
    store
        .append_turn(Turn::new(turn_id, TurnRole::User, text))
        .expect("append user turn");
}

fn answer(store: &mut SessionStore, turn_id: &str, text: &str) {
    store
        .append_turn(Turn::new(turn_id, TurnRole::Assistant, text))
        .expect("append assistant turn");
}

fn call_tool(store: &mut SessionStore, turn_id: &str, call_id: &str) {
    let mut turn = Turn::new(turn_id, TurnRole::Assistant, "");
    turn.metadata = Some(json!({
        "tool_calls": [{
            "id": call_id,
            "name": "desktop_act",
            "arguments": {"steps": [{"op": "drag", "target": {"x": 0.1, "y": 0.2}, "to": {"x": 0.3, "y": 0.4}}]}
        }]
    }));
    store.append_turn(turn).expect("append tool call");
}

fn tool_result(store: &mut SessionStore, turn_id: &str, call_id: &str, operation_id: &str, outcome: &str) {
    let mut turn = Turn::new(turn_id, TurnRole::Tool, json!({"output": {}}).to_string());
    turn.metadata = Some(json!({
        "tool_call_id": call_id,
        "tool_name": "desktop_act",
        "operation_id": operation_id,
        "is_error": outcome != "succeeded",
        "outcome": outcome
    }));
    store.append_turn(turn).expect("append tool result");
}

fn list_one(run_dir: &Path) -> kiki_desktop_core::session_trace::SessionListItem {
    let mut listed = list_agent_sessions_in_dir(run_dir, all_sessions_params(), None).expect("list");
    assert_eq!(listed.sessions.len(), 1);
    listed.sessions.remove(0)
}

fn tool_statuses(detail: &kiki_desktop_core::session_trace::SessionTraceDetail) -> Vec<(String, ToolCallStatus, bool)> {
    detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::ToolCall { call_id, status, is_error, .. } => Some((call_id.clone(), *status, *is_error)),
            _ => None,
        })
        .collect()
}

fn notices(detail: &kiki_desktop_core::session_trace::SessionTraceDetail) -> Vec<(NoticeLevel, String, Option<String>)> {
    detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::Notice { level, title, detail, .. } => Some((*level, title.clone(), detail.clone())),
            _ => None,
        })
        .collect()
}

/// One turn in which the user pressed stop while a tool ran.
fn stopped_turn(store: &mut SessionStore, n: u32) {
    let (turn, model, tool, call) = (
        format!("turn-{n}"),
        format!("provider-turn-{n}"),
        format!("tool-op-{n}"),
        format!("call-{n}"),
    );
    ask(store, &turn, "帮我整理桌面");
    begin(store, &model, OperationKind::Provider, &turn);
    call_tool(store, &format!("assistant-{n}"), &call);
    begin(store, &tool, OperationKind::Tool, &turn);
    tool_result(store, &format!("result-{n}"), &call, &tool, "cancelled");
    store.finish_operation(&tool, OperationOutcome::Cancelled).expect("tool op");
    store.finish_operation(&model, OperationOutcome::Cancelled).expect("model op");
}

#[test]
fn a_stopped_task_is_not_a_failure_and_says_so_once() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = SessionStore::open(tmp.path().join("brain-session-stopped.jsonl")).expect("open");
    let sid = store.session_id().to_owned();
    stopped_turn(&mut store, 1);
    drop(store);

    assert_eq!(list_one(tmp.path()).status, SessionStatus::Stopped);
    let detail = get_agent_session_detail_in_dir(tmp.path(), &sid, None).expect("detail");
    assert_eq!(tool_statuses(&detail), [("call-1".to_owned(), ToolCallStatus::Stopped, false)]);
    assert_eq!(notices(&detail), [(NoticeLevel::Warning, "已停止".to_owned(), None)]);
}

#[test]
fn a_call_without_a_result_is_not_shown_as_done() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = SessionStore::open(tmp.path().join("brain-session-crashed.jsonl")).expect("open");
    let sid = store.session_id().to_owned();
    ask(&mut store, "turn-1", "打开记事本");
    begin(&mut store, "provider-turn-1", OperationKind::Provider, "turn-1");
    call_tool(&mut store, "assistant-1", "call-1");
    begin(&mut store, "tool-op-1", OperationKind::Tool, "turn-1");
    drop(store);

    assert_eq!(list_one(tmp.path()).status, SessionStatus::Interrupted);
    let detail = get_agent_session_detail_in_dir(tmp.path(), &sid, None).expect("detail");
    assert_eq!(tool_statuses(&detail), [("call-1".to_owned(), ToolCallStatus::Interrupted, false)]);
}

#[test]
fn a_session_stands_by_its_latest_turn() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = SessionStore::open(tmp.path().join("brain-session-continued.jsonl")).expect("open");
    stopped_turn(&mut store, 1);

    // The user goes on; one tool fails, the model works around it and answers.
    ask(&mut store, "turn-2", "继续");
    begin(&mut store, "provider-turn-2", OperationKind::Provider, "turn-2");
    call_tool(&mut store, "assistant-2", "call-2");
    begin(&mut store, "tool-op-2", OperationKind::Tool, "turn-2");
    tool_result(&mut store, "result-2", "call-2", "tool-op-2", "failed");
    store.finish_operation("tool-op-2", OperationOutcome::Failed).expect("tool op");
    answer(&mut store, "assistant-3", "整理好了。");
    store.finish_operation("provider-turn-2", OperationOutcome::Succeeded).expect("model op");
    drop(store);
    assert_eq!(list_one(tmp.path()).status, SessionStatus::Completed);

    let mut store = SessionStore::open(tmp.path().join("brain-session-continued.jsonl")).expect("reopen");
    ask(&mut store, "turn-3", "再来一次");
    begin(&mut store, "provider-turn-3", OperationKind::Provider, "turn-3");
    store.finish_operation("provider-turn-3", OperationOutcome::Failed).expect("model op");
    drop(store);
    assert_eq!(list_one(tmp.path()).status, SessionStatus::Error);
}

#[test]
fn timeline_texts_are_words_for_the_user() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut store = SessionStore::open(tmp.path().join("brain-session-words.jsonl")).expect("open");
    let sid = store.session_id().to_owned();
    stopped_turn(&mut store, 1);
    store
        .append_event(json!({"type": "context_compacted", "turn_id": "turn-1", "before_turns": 40, "after_turns": 4}))
        .expect("compaction");
    ask(&mut store, "turn-2", "继续");
    begin(&mut store, "provider-turn-2", OperationKind::Provider, "turn-2");
    call_tool(&mut store, "assistant-2", "call-2");
    begin(&mut store, "tool-op-2", OperationKind::Tool, "turn-2");
    store
        .append_event(json!({"type": "authorization_decided", "call_id": "call-2", "decision": "deny"}))
        .expect("authorization");
    tool_result(&mut store, "result-2", "call-2", "tool-op-2", "denied");
    store.finish_operation("tool-op-2", OperationOutcome::Failed).expect("tool op");
    let mut cut = Turn::new("assistant-3", TurnRole::Assistant, "说到一半");
    cut.metadata = Some(json!({"annotations": [{"finish_reason": "length"}]}));
    store.append_turn(cut).expect("cut answer");
    store.finish_operation("provider-turn-2", OperationOutcome::Failed).expect("model op");
    drop(store);

    let detail = get_agent_session_detail_in_dir(tmp.path(), &sid, None).expect("detail");
    let mut texts = Vec::new();
    let mut cut_note = None;
    let mut refused = None;
    for block in &detail.timeline {
        match block {
            TraceBlock::Notice { title, detail, .. } => {
                texts.push(title.clone());
                texts.extend(detail.clone());
            }
            TraceBlock::ToolCall { call_id, summary_zh, output_summary, authorization_label, click_points, .. } => {
                texts.extend(summary_zh.clone());
                texts.extend(output_summary.clone());
                texts.extend(click_points.iter().filter_map(|point| point.label.clone()));
                if call_id == "call-2" {
                    refused.clone_from(authorization_label);
                }
            }
            TraceBlock::AssistantMessage { finish_note, truncated, text, .. } if text == "说到一半" => {
                cut_note = Some((*truncated, finish_note.clone()));
            }
            _ => {}
        }
    }
    assert!(texts.len() >= 5, "too few texts to judge: {texts:?}");
    for text in &texts {
        assert!(
            text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
                && !text.chars().any(|c| c.is_ascii_alphabetic()),
            "not in the user's words: {text:?} of {texts:?}"
        );
    }
    assert_eq!(refused.as_deref(), Some("已拒绝"));
    assert_eq!(cut_note, Some((true, Some("达到长度上限，内容已截断".to_owned()))));
}

#[test]
fn both_engines_count_what_the_user_asked_and_skydive_marks_its_clicks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let mut store = SessionStore::open(run_dir.join("brain-session-rounds.jsonl")).expect("open");
    ask(&mut store, "turn-1", "你好");
    answer(&mut store, "assistant-1", "你好。");
    drop(store);
    assert_eq!(list_one(run_dir).turn_count, 1);

    let trace = run_dir.join("skydive-session-clicks.jsonl");
    let rec = SessionRecorder::start_trace_file(
        &trace,
        SessionMeta {
            prompt: "点一下按钮".to_owned(),
            model: "sd-model".to_owned(),
            ..Default::default()
        },
        vec![],
    )
    .expect("start recorder");
    rec.update_meta(Some("skydive-clicks-1".to_owned()));
    rec.record_frame_pushed(7, 1280, 720, [0, 0, 2560, 1440], true);
    rec.record_command_exec(json!({
        "command_id": "cmd-1",
        "kind": "click",
        "command": {"type": "click", "x": 640, "y": 180},
        "status": "succeeded",
        "source_frame_id": 7
    }));
    rec.record_command_exec(json!({
        "command_id": "cmd-2",
        "kind": "click",
        "command": {"type": "click", "x": 1, "y": 1},
        "source_frame_id": 7
    }));
    rec.finalize(json!({"commands_succeeded": 1, "commands_failed": 0})).expect("finalize");

    let detail = get_agent_session_detail_in_dir(run_dir, "skydive-clicks-1", None).expect("detail");
    assert_eq!(detail.summary.turn_count, 1);
    let clicks: Vec<(f64, f64, Option<u64>)> = detail
        .timeline
        .iter()
        .filter_map(|block| match block {
            TraceBlock::ToolCall { call_id, click_points, .. } if call_id == "cmd-1" => Some(click_points),
            _ => None,
        })
        .flatten()
        .map(|point| (point.x, point.y, point.observation_id))
        .collect();
    let [(x, y, Some(7))] = clicks[..] else {
        panic!("one click on frame 7: {clicks:?}");
    };
    assert!((x - 0.5).abs() < 0.001 && (y - 0.25).abs() < 0.001, "({x}, {y})");
    assert_eq!(
        tool_statuses(&detail)[1],
        ("cmd-2".to_owned(), ToolCallStatus::Interrupted, false),
        "a command without a recorded result has not succeeded"
    );
}

#[test]
fn an_empty_title_brings_the_automatic_one_back() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (sid, _) = write_chat_session(tmp.path(), "titled", 0);
    rename_agent_session_in_dir(tmp.path(), &sid, "我的标题").expect("rename");
    let renamed = list_one(tmp.path());
    assert_eq!((renamed.title.as_str(), renamed.auto_title.as_str()), ("我的标题", "旧会话用户消息"));

    let receipt = rename_agent_session_in_dir(tmp.path(), &sid, "  ").expect("restore");
    assert_eq!(receipt.custom_title, None);
    let restored = list_one(tmp.path());
    assert_eq!((restored.title.as_str(), restored.custom_title), ("旧会话用户消息", None));
}

#[test]
fn an_unreadable_session_is_listed_with_the_reason_and_only_the_user_deletes_it() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path();
    let (sid, path) = write_chat_session(run_dir, "broken", 60);
    let newer = fs::read_to_string(&path).expect("read").replacen("\"schema_version\":1", "\"schema_version\":99", 1);
    fs::write(&path, newer).expect("pretend a newer version wrote it");
    let reason = "会话文件的格式不受支持，可能由更新的版本写入。";

    let item = list_one(run_dir);
    assert_eq!((item.session_id.as_str(), item.status), (sid.as_str(), SessionStatus::Unreadable));
    assert_eq!(item.read_error.as_deref(), Some(reason));
    assert_eq!(get_agent_session_detail_in_dir(run_dir, &sid, None).expect_err("no detail"), reason);

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 1,
        max_sessions: 1,
        max_disk_mb: 1,
        protect_pinned: true,
    };
    let report = run_session_cleanup_in_dir(run_dir, &policy, None, false).expect("cleanup");
    assert_eq!((report.deleted_sessions, report.skipped_unreadable), (0, 1));
    assert!(path.exists());

    delete_agent_session_in_dir(run_dir, &sid).expect("the user deletes it");
    assert!(!path.exists());
}

#[test]
fn records_that_are_lost_are_counted_and_the_rest_is_shown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (sid, path) = write_chat_session(tmp.path(), "holed", 1);
    let whole = fs::read_to_string(&path).expect("read");
    assert_eq!(list_one(tmp.path()).read_error, None);

    // A writer that was killed leaves half a line behind; nothing was lost.
    fs::write(&path, format!("{whole}{{\"kind\":\"tu")).expect("cut short");
    assert_eq!(list_one(tmp.path()).read_error, None);

    let mut lines: Vec<&str> = whole.lines().collect();
    let last = lines.len() - 1;
    lines[last] = "{\"kind\":\"turn\",\"seq\":";
    fs::write(&path, lines.join("\n") + "\n").expect("damage");
    let item = list_one(tmp.path());
    assert_eq!((item.title.as_str(), item.turn_count), ("旧会话用户消息", 1));
    assert_eq!(item.read_error.as_deref(), Some("有 1 条记录已损坏，没有显示。"));
    let detail = get_agent_session_detail_in_dir(tmp.path(), &sid, None).expect("detail");
    assert_eq!(detail.summary.read_error, item.read_error);

    let (trace, _) = write_skydive_session(tmp.path(), "holed", "skydive-holed-1", now_ms(), Some(now_ms()), &[json!({
        "seq": 1, "t_ms": 10, "kind": "signaling", "data": {"http_status": 200}
    })]);
    let mut raw = fs::read_to_string(&trace).expect("read trace");
    raw.push_str("{\"seq\":2,\n{\"seq\":3");
    fs::write(&trace, raw).expect("damage trace");
    let detail = get_agent_session_detail_in_dir(tmp.path(), "skydive-holed-1", None).expect("skydive detail");
    assert_eq!(detail.summary.read_error.as_deref(), Some("有 1 条记录已损坏，没有显示。"));
}

#[test]
fn listing_reads_a_journal_again_only_when_it_changed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (_, path) = write_chat_session(tmp.path(), "cached", 0);
    let modified = fs::metadata(&path).and_then(|meta| meta.modified()).expect("mtime");
    assert_eq!(list_one(tmp.path()).title, "旧会话用户消息");

    // Same length and time: nothing tells it apart, so what is known is used.
    let changed = fs::read_to_string(&path).expect("read").replace("旧会话用户消息", "新会话用户消息");
    let write_at = |time: SystemTime| {
        fs::write(&path, &changed).expect("write");
        fs::File::options().write(true).open(&path).and_then(|file| file.set_modified(time)).expect("set mtime");
    };
    write_at(modified);
    assert_eq!(list_one(tmp.path()).title, "旧会话用户消息");

    write_at(modified + Duration::from_secs(1));
    assert_eq!(list_one(tmp.path()).title, "新会话用户消息");
}

// ---------------------------------------------------------------------------
// 7. What the UI hears
// ---------------------------------------------------------------------------

fn test_app(config_dir: &Path) -> DesktopApp {
    fs::create_dir_all(config_dir.join("run")).expect("run dir");
    let mut state = DesktopAppState::with_config_dir(config_dir.to_path_buf());
    state.auto_spawn_embedded_daemon = false;
    DesktopApp::new(state, tokio::runtime::Handle::current())
}

/// The next change to the sessions, within ten seconds.
async fn next_change(events: &mut DesktopEvents) -> SessionsChangedEvent {
    let search = async {
        loop {
            if let Some(Received::Event(event)) = events.recv().await
                && let DesktopEvent::SessionsChanged(change) = *event
            {
                return change;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), search).await.expect("a change is reported")
}

fn updated(session_id: &str) -> SessionsChangedEvent {
    SessionsChangedEvent {
        updated: vec![session_id.to_owned()],
        removed: Vec::new(),
    }
}

fn removed(session_id: &str) -> SessionsChangedEvent {
    SessionsChangedEvent {
        updated: Vec::new(),
        removed: vec![session_id.to_owned()],
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_watch_reports_a_session_that_appears_grows_ends_and_goes_away() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = test_app(tmp.path());
    let run_dir = tmp.path().join("run");
    let mut events = app.subscribe();
    let watch = watch_sessions(&app);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let path = run_dir.join("brain-session-live.jsonl");
    let mut store = SessionStore::open(&path).expect("open");
    let sid = store.session_id().to_owned();
    ask(&mut store, "turn-1", "你好");
    // The journal may be seen before or after the first turn is in it.
    assert_eq!(next_change(&mut events).await, updated(&sid));
    let mut listed = list_agent_sessions(&app, None).await.expect("list").sessions;
    assert_eq!(listed.remove(0).status, SessionStatus::Running);

    tokio::time::sleep(Duration::from_millis(1500)).await;
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(10), events.recv()).await {}
    answer(&mut store, "assistant-1", "你好。");
    assert_eq!(next_change(&mut events).await, updated(&sid));

    // Ending writes nothing; the writer only lets go.
    drop(store);
    assert_eq!(next_change(&mut events).await, updated(&sid));
    let mut listed = list_agent_sessions(&app, None).await.expect("list").sessions;
    assert_eq!(listed.remove(0).status, SessionStatus::Completed);

    delete_agent_session_in_dir(&run_dir, &sid).expect("delete");
    assert_eq!(next_change(&mut events).await, removed(&sid));

    drop(watch);
    write_chat_session(&run_dir, "later", 0);
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), events.recv()).await.is_err(),
        "nobody watches any more"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_user_s_edits_are_reported() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = test_app(tmp.path());
    let (sid, _) = write_chat_session(&tmp.path().join("run"), "edited", 0);
    let mut events = app.subscribe();

    rename_agent_session(&app, sid.clone(), "我的标题".to_owned()).await.expect("rename");
    assert_eq!(next_change(&mut events).await, updated(&sid));
    let receipt = restore_auto_session_title(&app, sid.clone()).await.expect("restore");
    assert_eq!(receipt.custom_title, None);
    assert_eq!(next_change(&mut events).await, updated(&sid));
    set_agent_session_pinned(&app, sid.clone(), true).await.expect("pin");
    assert_eq!(next_change(&mut events).await, updated(&sid));
    set_agent_session_archived(&app, sid.clone(), true).await.expect("archive");
    assert_eq!(next_change(&mut events).await, updated(&sid));
    delete_agent_session(&app, sid.clone()).await.expect("delete");
    assert_eq!(next_change(&mut events).await, removed(&sid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_a_task_cleans_up_only_once_the_user_turned_it_on() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = test_app(tmp.path());
    let run_dir = tmp.path().join("run");
    let old = now_ms().saturating_sub(400 * DAY_MS);
    let (journal, _) = write_skydive_session(&run_dir, "old", "skydive-old-1", old, Some(old + 1_000), &[json!({
        "seq": 1,
        "t_ms": 10,
        "ntp_ms": (old + 1_000) as i64 + NTP_UNIX_OFFSET_MS,
        "kind": "signaling",
        "data": {"http_status": 200, "session_id": "skydive-old-1"}
    })]);

    run_auto_session_cleanup(&app).await;
    assert!(journal.exists(), "nothing is deleted before the user asks for it");

    let mut events = app.subscribe();
    let on = SessionRetentionPolicyDto {
        enabled: true,
        ..SessionRetentionPolicyDto::default()
    };
    let preview = run_session_cleanup(&app, true, Some(on.clone())).await.expect("preview");
    assert_eq!(preview.deleted_session_ids, ["skydive-old-1"]);
    assert!(journal.exists());

    save_session_retention_policy(&app, on.clone()).await.expect("turn on");
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(Received::Event(event)) = events.recv().await
                && let DesktopEvent::ConfigChanged(snapshot) = *event
            {
                return SessionRetentionPolicyDto::from(&snapshot.config.session_retention);
            }
        }
    })
    .await
    .expect("every window hears about the rule");
    assert_eq!(told, on);

    run_auto_session_cleanup(&app).await;
    assert!(!journal.exists());
    assert_eq!(next_change(&mut events).await, removed("skydive-old-1"));
}

// ---------------------------------------------------------------------------
// 8. Read-only compatibility against the real historical run directory
// ---------------------------------------------------------------------------

#[test]
#[ignore = "requires KIKIDIVE_TEST_RUN_DIR pointing to an existing historical run corpus"]
fn compat_parse_all_real_run_dir_readonly_and_zero_mutations() {
    let real_dir = std::env::var_os("KIKIDIVE_TEST_RUN_DIR")
        .map(PathBuf::from)
        .expect("KIKIDIVE_TEST_RUN_DIR must be set when running this ignored corpus test");
    assert!(
        real_dir.is_dir(),
        "KIKIDIVE_TEST_RUN_DIR does not point to an existing directory: {}",
        real_dir.display()
    );

    let before = session_entries_snapshot(&real_dir);
    let session_files: Vec<String> = fs::read_dir(&real_dir)
        .expect("read real run dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            name.ends_with(".jsonl") && (name.starts_with("brain-session-") || name.starts_with("skydive-session-"))
        })
        .collect();
    assert!(
        session_files.len() >= 100,
        "expected a substantial historical corpus, found {} session files",
        session_files.len()
    );

    let listed =
        list_agent_sessions_in_dir(&real_dir, all_sessions_params(), None).expect("list real historical sessions");
    assert_eq!(
        listed.sessions.len(),
        session_files.len(),
        "every recognized historical session file must parse and be listed"
    );
    for item in &listed.sessions {
        let detail = get_agent_session_detail_in_dir(&real_dir, &item.session_id, None)
            .unwrap_or_else(|err| panic!("detail parse failed for {}: {err}", item.session_id));
        assert_eq!(detail.summary.session_id, item.session_id);
        assert_eq!(detail.summary.engine, item.engine);
        assert!(
            !detail.timeline.is_empty(),
            "historical session {} produced an empty timeline",
            item.session_id
        );
        assert!(
            matches!(
                detail.timeline.first(),
                Some(TraceBlock::ContextInjection {
                    is_initial_context: true,
                    injection_index: 0,
                    ..
                })
            ),
            "historical session {} must open with the marked initial context block",
            item.session_id
        );
    }

    // Dry-run cleanup with all thresholds disabled must be a pure read.
    let zero = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 0,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let report =
        run_session_cleanup_in_dir(&real_dir, &zero, None, true).expect("read-only cleanup scan on real run dir");
    assert_eq!(report.deleted_sessions, 0);
    assert_eq!(report.reclaimed_bytes, 0);
    assert!(report.errors.is_empty(), "real scan errors: {:?}", report.errors);

    let after = session_entries_snapshot(&real_dir);
    assert_eq!(
        before, after,
        "read-only listing/detail/dry-run cleanup must not create or modify any session file, lock, manifest, media or sidecar in the real run dir"
    );
}
