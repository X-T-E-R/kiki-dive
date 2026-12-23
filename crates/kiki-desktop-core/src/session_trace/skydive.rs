//! Reads a SkyDive journal (`skydive-session-*.jsonl` and its manifest).

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use cua_brain::skydive::protocol::NTP_UNIX_OFFSET_MS;
use serde_json::{Value, json};

use super::{
    ClickPointOverlay, NoticeLevel, SessionListItem, SessionStatus, ToolCallStatus, TraceBlock,
    TraceMediaRef,
    describe::{
        collapse_whitespace, describe_finish_reason, describe_focus_pause, describe_skydive_close,
        describe_command_code, is_length_limit, parse_usage, skydive_click_points,
        summarize_tool_call_zh, truncate_chars,
    },
    files::{
        FileFacts, ParsedSession, ReadFailure, describe_io_error, describe_lost_records,
        is_being_written, unreadable_session,
    },
    media::parse_media_ref_from_event,
    timeline::{
        finalize_tool_call_media_and_summaries, sort_timeline_with_initial_context_first,
    },
    validate_safe_id,
};

const SKYDIVE_MANIFEST_FORMAT: &str = "rustcua-skydive-session";

pub(super) fn skydive_manifest_path(jsonl_path: &Path) -> PathBuf {
    let stem = jsonl_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty());
    let manifest_name = match stem {
        Some(stem) => format!("{stem}.manifest.json"),
        None => format!(
            "{}.manifest.json",
            jsonl_path
                .file_name()
                .map_or_else(|| "trace".to_owned(), |n| n.to_string_lossy().into_owned())
        ),
    };
    jsonl_path.with_file_name(manifest_name)
}

struct SkydiveManifestInfo {
    valid: bool,
    has_manifest: bool,
    started_unix_ms: Option<u64>,
    ended_unix_ms: Option<u64>,
    session_id: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
    prompt: Option<String>,
    frame_size: Option<(u32, u32)>,
    emergency_stop: bool,
    summary_indicates_error: bool,
}

fn read_skydive_manifest(jsonl_path: &Path) -> SkydiveManifestInfo {
    let default = SkydiveManifestInfo {
        valid: false,
        has_manifest: false,
        started_unix_ms: None,
        ended_unix_ms: None,
        session_id: None,
        model: None,
        reasoning: None,
        prompt: None,
        frame_size: None,
        emergency_stop: false,
        summary_indicates_error: false,
    };
    let manifest_path = skydive_manifest_path(jsonl_path);
    let Ok(raw) = fs::read_to_string(&manifest_path) else {
        return default;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return SkydiveManifestInfo {
            has_manifest: true,
            ..default
        };
    };
    let valid = value.get("format").and_then(Value::as_str) == Some(SKYDIVE_MANIFEST_FORMAT);
    let meta = value.get("meta");
    let session_id = meta
        .and_then(|m| m.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .filter(|s| validate_safe_id(s).is_ok())
        .map(str::to_owned);
    let model = meta
        .and_then(|m| m.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let reasoning = meta
        .and_then(|m| m.get("reasoning"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let prompt = meta
        .and_then(|m| m.get("prompt"))
        .and_then(Value::as_str)
        .map(collapse_whitespace)
        .filter(|s| !s.is_empty());
    let summary_indicates_error = value.get("summary").is_some_and(|summary| {
        summary.get("error").is_some_and(|e| !e.is_null())
            || summary.get("connected").and_then(Value::as_bool) == Some(false)
            || summary.get("ok").and_then(Value::as_bool) == Some(false)
            || summary.get("failed").and_then(Value::as_bool) == Some(true)
    });
    let dimension = |key: &str| {
        meta.and_then(|m| m.get(key))
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 0)
    };
    SkydiveManifestInfo {
        valid,
        has_manifest: true,
        emergency_stop: value
            .pointer("/summary/emergency_stop")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        frame_size: dimension("frame_width").zip(dimension("frame_height")),
        started_unix_ms: value
            .get("started_unix_ms")
            .and_then(Value::as_u64)
            .filter(|v| *v > 0),
        ended_unix_ms: value
            .get("ended_unix_ms")
            .and_then(Value::as_u64)
            .filter(|v| *v > 0),
        session_id,
        model,
        reasoning,
        prompt,
        summary_indicates_error,
    }
}

pub(super) fn skydive_manifest_session_id(path: &Path) -> Option<String> {
    let manifest = read_skydive_manifest(path);
    if manifest.valid { manifest.session_id } else { None }
}

/// A `skydive-session-*.jsonl` file is only claimed as a SkyDive session when
/// its companion manifest is valid or it carries at least one structurally
/// valid trace line (`kind` + `seq` + object `data`/`event`). Plain JSONL files
/// that merely share the filename prefix are never listed, resolved, or deleted.
pub(super) fn skydive_trace_is_recognizable(path: &Path) -> bool {
    if read_skydive_manifest(path).valid {
        return true;
    }
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    raw.lines().any(|line| {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            return false;
        };
        let Some(record) = value.as_object() else {
            return false;
        };
        record
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| !kind.trim().is_empty())
            && record.get("seq").and_then(Value::as_u64).is_some()
            && (record.get("data").is_some_and(Value::is_object)
                || record.get("event").is_some_and(Value::is_object))
    })
}

fn skydive_line_timestamp_ms(obj: &Value, started_unix_ms: u64) -> u64 {
    if let Some(ntp_ms) = obj.get("ntp_ms").and_then(Value::as_i64) {
        let unix_ms = ntp_ms.saturating_sub(NTP_UNIX_OFFSET_MS);
        if unix_ms > 0 {
            return u64::try_from(unix_ms).unwrap_or(u64::MAX);
        }
    }
    if let Some(ts) = obj.get("ts").and_then(Value::as_f64)
        && ts > 0.0
    {
        return (ts * 1000.0) as u64;
    }
    if let Some(t_ms) = obj.get("t_ms").and_then(Value::as_u64) {
        return started_unix_ms.saturating_add(t_ms);
    }
    started_unix_ms
}

fn extract_skydive_dc_event(obj: &Value) -> Option<Value> {
    let candidate = obj
        .get("event")
        .filter(|value| !value.is_null())
        .or_else(|| obj.get("data").filter(|value| !value.is_null()))?;
    if let Some(candidate_obj) = candidate.as_object()
        && candidate_obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_none_or(str::is_empty)
        && let Some(payload) = candidate_obj.get("payload").filter(|p| p.is_object())
    {
        return Some(payload.clone());
    }
    Some(candidate.clone())
}

fn map_skydive_status(result: &Value) -> (ToolCallStatus, bool) {
    match result.get("status").and_then(Value::as_str) {
        Some("succeeded") => (ToolCallStatus::Succeeded, false),
        Some("failed" | "error") => (ToolCallStatus::Error, true),
        Some("interrupted" | "skipped") => (ToolCallStatus::Stopped, false),
        // Nothing says that it worked.
        _ => (ToolCallStatus::Interrupted, false),
    }
}

/// What a command came to, in words. `None` when there is nothing to add to a
/// success.
fn command_outcome_text(status: ToolCallStatus, code: Option<&str>) -> Option<String> {
    let known = code.and_then(describe_command_code).map(str::to_owned);
    match status {
        ToolCallStatus::Error => Some(known.unwrap_or_else(|| "没有执行成功".to_owned())),
        ToolCallStatus::Stopped => Some(known.unwrap_or_else(|| "没有执行".to_owned())),
        ToolCallStatus::Interrupted => Some("没有记录结果".to_owned()),
        ToolCallStatus::Running | ToolCallStatus::Succeeded => None,
    }
}

fn trimmed_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn skydive_event_text(data: &Value) -> Option<String> {
    if let Some(text) = data.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    for key in ["text", "prompt", "content", "message"] {
        if let Some(text) = data.get(key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[derive(Default)]
struct SkydiveTraceProjection {
    timeline: Vec<TraceBlock>,
    tool_idx_by_call_id: HashMap<String, usize>,
    all_media: Vec<TraceMediaRef>,
    media_tool_call_ids: Vec<Option<String>>,
    turn_count: usize,
    input_tokens: u64,
    cached_tokens: u64,
    reasoning_tokens: u64,
    output_tokens: u64,
    current_turn_id: Option<String>,
    user_turn_seq: usize,
    last_assistant_text: Option<String>,
    first_prompt_event: Option<String>,
    meta_prompt: Option<String>,
    has_initial_prompt_block: bool,
    model: Option<String>,
    reasoning_effort: Option<String>,
    /// Something went wrong and nothing has gone right since.
    failing: bool,
    /// Size of the frames sent, by observation.
    frame_sizes: HashMap<u64, (u32, u32)>,
    latest_frame_size: Option<(u32, u32)>,
}

impl SkydiveTraceProjection {
    fn current_turn_id(&self) -> String {
        self.current_turn_id
            .clone()
            .unwrap_or_else(|| "skydive".to_owned())
    }

    fn push_notice(
        &mut self,
        seq: u64,
        ts: u64,
        level: NoticeLevel,
        title: &str,
        detail: Option<String>,
        event_type: &str,
    ) {
        self.timeline.push(TraceBlock::Notice {
            id: format!("skydive-notice-{seq}-{event_type}"),
            seq,
            timestamp_ms: ts,
            turn_id: None,
            level,
            title: title.to_owned(),
            detail,
            event_type: event_type.to_owned(),
        });
    }

    fn click_points(
        &self,
        command: &Value,
        observation_id: Option<u64>,
    ) -> Vec<ClickPointOverlay> {
        let frame = observation_id
            .and_then(|id| self.frame_sizes.get(&id).copied())
            .or(self.latest_frame_size);
        skydive_click_points(command, frame, observation_id)
    }

    fn apply_user_text(&mut self, seq: u64, ts: u64, text: String, turn_id: Option<String>) {
        self.user_turn_seq += 1;
        self.failing = false;
        let turn_id =
            turn_id.unwrap_or_else(|| format!("skydive-turn-{}", self.user_turn_seq));
        self.current_turn_id = Some(turn_id.clone());
        if self.first_prompt_event.is_none() {
            self.first_prompt_event = Some(text.clone());
        }
        self.turn_count += 1;
        self.timeline.push(TraceBlock::UserMessage {
            id: format!("skydive-user-{seq}"),
            seq,
            timestamp_ms: ts,
            turn_id,
            text,
            initial_observation: None,
            initial_observation_summary: None,
            images: Vec::new(),
        });
    }

    fn register_tool(&mut self, block: TraceBlock, call_id: Option<&str>) -> usize {
        let idx = self.timeline.len();
        self.timeline.push(block);
        if let Some(call_id) = call_id.filter(|cid| !cid.is_empty()) {
            self.tool_idx_by_call_id.insert(call_id.to_owned(), idx);
        }
        idx
    }

    fn ensure_running_command_tool(&mut self, seq: u64, ts: u64, call_id: &str, command: &Value) {
        if self.tool_idx_by_call_id.contains_key(call_id) {
            return;
        }
        let cmd_kind = command
            .get("type")
            .or_else(|| command.get("kind"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("command")
            .to_owned();
        let tool_name = format!("skydive.{cmd_kind}");
        let summary_zh = summarize_tool_call_zh(&tool_name, command);
        let block = TraceBlock::ToolCall {
            id: format!("skydive-tool-{seq}-{call_id}"),
            seq,
            timestamp_ms: ts,
            turn_id: self.current_turn_id(),
            call_id: call_id.to_owned(),
            tool_name,
            summary_zh: Some(summary_zh),
            arguments: command.clone(),
            status: ToolCallStatus::Running,
            is_error: false,
            duration_ms: None,
            output: None,
            output_summary: None,
            authorization_decision: None,
            authorization_label: None,
            observation_id: None,
            after_observation_id: None,
            images: Vec::new(),
            click_points: self.click_points(command, None),
            usage: None,
        };
        self.register_tool(block, Some(call_id));
    }

    fn apply_command_exec(&mut self, seq: u64, ts: u64, data: &Value) {
        let command_id = data
            .get("command_id")
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let command = data
            .get("command")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let cmd_kind = data
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                command
                    .get("type")
                    .or_else(|| command.get("kind"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "command".to_owned());
        let tool_name = format!("skydive.{cmd_kind}");
        let summary_zh = summarize_tool_call_zh(&tool_name, &command);
        let (status, is_error) = map_skydive_status(data);
        if status == ToolCallStatus::Succeeded {
            self.failing = false;
        }
        let code = trimmed_str(data, "code");
        let output_summary = command_outcome_text(status, code);
        let output = data
            .get("output")
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| {
                let detail = trimmed_str(data, "detail");
                (status != ToolCallStatus::Succeeded && (code.is_some() || detail.is_some()))
                    .then(|| json!({ "code": code, "detail": detail }))
            });
        let duration_ms = data
            .get("duration_ms")
            .or_else(|| data.get("elapsed_ms"))
            .and_then(Value::as_u64);
        let observation_id = data.get("source_frame_id").and_then(Value::as_u64);
        let after_observation_id = output
            .as_ref()
            .and_then(|o| o.get("observation_id"))
            .and_then(Value::as_u64);
        let points = self.click_points(&command, observation_id);
        let existing = command_id
            .as_deref()
            .and_then(|cid| self.tool_idx_by_call_id.get(cid).copied());
        if let Some(idx) = existing
            && let Some(TraceBlock::ToolCall {
                tool_name: bname,
                click_points,
                summary_zh: bsummary,
                arguments,
                status: bstatus,
                is_error: berr,
                duration_ms: bdur,
                output: bout,
                output_summary: bsum,
                observation_id: bobs,
                after_observation_id: bafter,
                ..
            }) = self.timeline.get_mut(idx)
        {
            *bname = tool_name;
            *click_points = points;
            *bsummary = Some(summary_zh);
            *arguments = command;
            *bstatus = status;
            *berr = is_error;
            if duration_ms.is_some() {
                *bdur = duration_ms;
            }
            if output.is_some() {
                *bout = output;
            }
            if output_summary.is_some() {
                *bsum = output_summary;
            }
            if observation_id.is_some() {
                *bobs = observation_id;
            }
            if after_observation_id.is_some() {
                *bafter = after_observation_id;
            }
            return;
        }
        let block = TraceBlock::ToolCall {
            id: format!("skydive-tool-{seq}-{}", command_id.as_deref().unwrap_or("cmd")),
            seq,
            timestamp_ms: ts,
            turn_id: self.current_turn_id(),
            call_id: command_id.clone().unwrap_or_default(),
            tool_name,
            summary_zh: Some(summary_zh),
            arguments: command,
            status,
            is_error,
            duration_ms,
            output,
            output_summary,
            authorization_decision: None,
            authorization_label: None,
            observation_id,
            after_observation_id,
            images: Vec::new(),
            click_points: points,
            usage: None,
        };
        self.register_tool(block, command_id.as_deref());
    }

    fn apply_tool_call_inbound(&mut self, seq: u64, ts: u64, data: &Value) {
        let Some(call_id) = data
            .get("call_id")
            .or_else(|| data.get("event_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        if self.tool_idx_by_call_id.contains_key(&call_id) {
            return;
        }
        let tool_name = data
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("tool")
            .to_owned();
        let arguments = data
            .get("arguments")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let summary_zh = summarize_tool_call_zh(&tool_name, &arguments);
        let block = TraceBlock::ToolCall {
            id: format!("skydive-tool-{seq}-{call_id}"),
            seq,
            timestamp_ms: ts,
            turn_id: self.current_turn_id(),
            call_id: call_id.clone(),
            summary_zh: Some(summary_zh),
            arguments,
            tool_name,
            status: ToolCallStatus::Running,
            is_error: false,
            duration_ms: None,
            output: None,
            output_summary: None,
            authorization_decision: None,
            authorization_label: None,
            observation_id: None,
            after_observation_id: None,
            images: Vec::new(),
            click_points: Vec::new(),
            usage: None,
        };
        self.register_tool(block, Some(&call_id));
    }

    fn apply_tool_result_submit(&mut self, seq: u64, ts: u64, data: &Value) {
        let Some(call_id) = data
            .get("call_id")
            .or_else(|| data.get("event_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let (status, is_error) = map_skydive_status(data);
        if status == ToolCallStatus::Succeeded {
            self.failing = false;
        }
        let output_summary = match status {
            ToolCallStatus::Error => "没有执行成功",
            ToolCallStatus::Stopped => "没有执行",
            ToolCallStatus::Interrupted => "没有记录结果",
            ToolCallStatus::Running | ToolCallStatus::Succeeded => "已完成",
        }
        .to_owned();
        if let Some(idx) = self.tool_idx_by_call_id.get(&call_id).copied() {
            if let Some(TraceBlock::ToolCall {
                status: bstatus,
                is_error: berr,
                output_summary: bsum,
                ..
            }) = self.timeline.get_mut(idx)
            {
                if *bstatus == ToolCallStatus::Running {
                    *bstatus = status;
                    *berr = is_error;
                }
                *bsum = Some(output_summary);
            }
            return;
        }
        let block = TraceBlock::ToolCall {
            id: format!("skydive-tool-result-{seq}"),
            seq,
            timestamp_ms: ts,
            turn_id: self.current_turn_id(),
            call_id: call_id.clone(),
            tool_name: "skydive.tool".to_owned(),
            summary_zh: Some("工具调用结果".to_owned()),
            arguments: json!({}),
            status,
            is_error,
            duration_ms: None,
            output: None,
            output_summary: Some(output_summary),
            authorization_decision: None,
            authorization_label: None,
            observation_id: None,
            after_observation_id: None,
            images: Vec::new(),
            click_points: Vec::new(),
            usage: None,
        };
        self.register_tool(block, Some(&call_id));
    }

    fn apply_command_results_outbound(&mut self, data: &Value) {
        let Some(results) = data.get("results").and_then(Value::as_array) else {
            return;
        };
        for result in results {
            let Some(cid) = result
                .get("command_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(idx) = self.tool_idx_by_call_id.get(cid).copied() else {
                continue;
            };
            let (status, is_error) = map_skydive_status(result);
            if let Some(TraceBlock::ToolCall {
                status: bstatus,
                is_error: berr,
                output_summary: bsum,
                output,
                ..
            }) = self.timeline.get_mut(idx)
            {
                if *bstatus == ToolCallStatus::Running {
                    *bstatus = status;
                    *berr = is_error;
                }
                if output.is_none()
                    && let Some(out) = result.get("output").filter(|v| !v.is_null())
                {
                    *output = Some(out.clone());
                }
                if bsum.is_none() {
                    *bsum = command_outcome_text(status, trimmed_str(result, "code"));
                }
            }
        }
    }

    fn handle_event_line(
        &mut self,
        run_dir: &Path,
        kind: &str,
        seq: u64,
        ts: u64,
        data: Option<&Value>,
    ) {
        let data = data.unwrap_or(&Value::Null);
        match kind {
            "session.meta" => {
                if let Some(model) = data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && self.model.is_none()
                {
                    self.model = Some(model.to_owned());
                }
                if let Some(effort) = data
                    .get("reasoning")
                    .or_else(|| data.get("reasoning_effort"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && self.reasoning_effort.is_none()
                {
                    self.reasoning_effort = Some(effort.to_owned());
                }
                if let Some(prompt) = data
                    .get("prompt")
                    .or_else(|| data.get("title"))
                    .and_then(Value::as_str)
                    .map(collapse_whitespace)
                    .filter(|s| !s.is_empty())
                    && self.meta_prompt.is_none()
                {
                    self.meta_prompt = Some(prompt);
                }
            }
            "session.started" | "session.start" => {
                if let Some(model) = data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && self.model.is_none()
                {
                    self.model = Some(model.to_owned());
                }
                let detail = data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|m| format!("模型 {m}"));
                self.push_notice(seq, ts, NoticeLevel::Info, "SkyDive 会话已启动", detail, kind);
            }
            "session.ended" | "session.closed" => {
                let detail = trimmed_str(data, "reason")
                    .and_then(describe_skydive_close)
                    .map(str::to_owned);
                self.push_notice(seq, ts, NoticeLevel::Info, "SkyDive 会话已结束", detail, kind);
            }
            "user.prompt" | "user.message" | "input.text.append" => {
                let Some(text) = skydive_event_text(data) else {
                    return;
                };
                let explicit_turn_id = data
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        data.get("submission_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|id| format!("skydive-submission-{id}"))
                    });
                self.apply_user_text(seq, ts, text, explicit_turn_id);
            }
            "assistant.text" | "assistant.message" => {
                let Some(text) = skydive_event_text(data) else {
                    return;
                };
                let usage = parse_usage(data);
                if let Some(u) = &usage {
                    self.input_tokens = self.input_tokens.saturating_add(u.input_tokens);
                    self.cached_tokens = self.cached_tokens.saturating_add(u.cached_tokens);
                    self.reasoning_tokens = self
                        .reasoning_tokens
                        .saturating_add(u.reasoning_tokens);
                    self.output_tokens = self.output_tokens.saturating_add(u.output_tokens);
                }
                let event_model = data
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if self.model.is_none() && event_model.is_some() {
                    self.model = event_model.clone();
                }
                let elapsed_ms = data
                    .get("elapsed_ms")
                    .or_else(|| data.get("duration_ms"))
                    .and_then(Value::as_u64);
                let turn_id = data
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.current_turn_id());
                self.last_assistant_text = Some(text.clone());
                self.failing = false;
                let finish_reason = trimmed_str(data, "finish_reason");
                self.timeline.push(TraceBlock::AssistantMessage {
                    id: format!("skydive-assistant-{seq}"),
                    seq,
                    timestamp_ms: ts,
                    turn_id,
                    text,
                    model: event_model.or_else(|| self.model.clone()),
                    finish_note: finish_reason.and_then(describe_finish_reason),
                    truncated: finish_reason.is_some_and(is_length_limit),
                    finish_reason: finish_reason.map(str::to_owned),
                    usage,
                    ttft_ms: data.get("ttft_ms").and_then(Value::as_u64),
                    elapsed_ms,
                    duration_ms: elapsed_ms,
                    context_turns: None,
                    shared_turns: None,
                    has_tool_calls: data
                        .get("has_tool_calls")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
            "assistant.thinking" | "thinking" => {
                let Some(text) = skydive_event_text(data) else {
                    return;
                };
                let first_line = text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .unwrap_or("");
                let turn_id = data
                    .get("turn_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.current_turn_id());
                self.timeline.push(TraceBlock::Thinking {
                    id: format!("skydive-thinking-{seq}"),
                    seq,
                    timestamp_ms: ts,
                    turn_id,
                    summary: truncate_chars(first_line, 140),
                    text,
                    reasoning_tokens: data.get("reasoning_tokens").and_then(Value::as_u64),
                    duration_ms: data.get("duration_ms").and_then(Value::as_u64),
                    truncated: data
                        .get("truncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    usage: parse_usage(data),
                });
            }
            "cmd.exec" | "command.exec" => self.apply_command_exec(seq, ts, data),
            "video.frame" => {
                let dimension = |key: &str| {
                    data.get(key)
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                };
                if let Some(size) = dimension("width").zip(dimension("height")) {
                    self.latest_frame_size = Some(size);
                    if let Some(id) = data.get("observation_id").and_then(Value::as_u64) {
                        self.frame_sizes.insert(id, size);
                    }
                }
            }
            "vision_frame_attached" => {
                let media = parse_media_ref_from_event(run_dir, data, seq, ts);
                let cid = media.tool_call_id.clone();
                self.all_media.push(media);
                self.media_tool_call_ids.push(cid);
            }
            "focus.paused" => {
                let detail = trimmed_str(data, "reason")
                    .and_then(describe_focus_pause)
                    .map(str::to_owned);
                self.push_notice(
                    seq,
                    ts,
                    NoticeLevel::Warning,
                    "已暂停桌面控制",
                    detail,
                    "focus.paused",
                );
            }
            "focus.resumed" => {
                self.push_notice(
                    seq,
                    ts,
                    NoticeLevel::Info,
                    "已恢复桌面控制",
                    None,
                    "focus.resumed",
                );
            }
            "display.switched" => {
                self.push_notice(
                    seq,
                    ts,
                    NoticeLevel::Info,
                    "已切换显示器",
                    None,
                    "display.switched",
                );
            }
            "tool.result.send_failed" => {
                self.failing = true;
                let call_id = data
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(idx) = call_id.and_then(|cid| self.tool_idx_by_call_id.get(cid).copied())
                    && let Some(TraceBlock::ToolCall {
                        status,
                        is_error,
                        output_summary,
                        ..
                    }) = self.timeline.get_mut(idx)
                {
                    *status = ToolCallStatus::Error;
                    *is_error = true;
                    *output_summary = Some("工具结果发送失败".to_owned());
                }
                self.push_notice(
                    seq,
                    ts,
                    NoticeLevel::Error,
                    "工具结果发送失败",
                    None,
                    "tool.result.send_failed",
                );
            }
            _ => {}
        }
    }
}

pub(super) fn parse_skydive_session_file(
    run_dir: &Path,
    path: &Path,
    active_session_id: Option<&str>,
) -> Result<ParsedSession, ReadFailure> {
    let facts = FileFacts::of(path);
    let manifest = read_skydive_manifest(path);
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) => {
            return Err(unreadable_session(
                path,
                manifest.session_id,
                manifest.started_unix_ms,
                describe_io_error(&err),
                false,
            ));
        }
    };
    // A live writer's last line may stop in the middle of a character.
    let raw_text = String::from_utf8_lossy(&raw);

    let mut created_at_ms: u64 = manifest.started_unix_ms.unwrap_or(0);
    let mut updated_at_ms: u64 = manifest
        .ended_unix_ms
        .unwrap_or(0)
        .max(manifest.started_unix_ms.unwrap_or(0));
    let mut projection = SkydiveTraceProjection {
        model: manifest.model.clone(),
        reasoning_effort: manifest.reasoning.clone(),
        latest_frame_size: manifest.frame_size,
        ..Default::default()
    };
    let mut raw_event_count: usize = 0;
    let mut valid_trace_lines: usize = 0;
    let mut lost: usize = 0;

    let fallback_started = manifest.started_unix_ms.unwrap_or(facts.modified_ms);
    for (line_idx, raw_line) in raw_text.split_inclusive('\n').enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(trimmed) else {
            // A last line that was cut short is not a record yet.
            lost += usize::from(raw_line.ends_with('\n'));
            continue;
        };
        let Some(record) = obj.as_object() else {
            continue;
        };
        let Some(kind) = record
            .get("kind")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|k| !k.is_empty())
        else {
            continue;
        };
        let seq = record
            .get("seq")
            .and_then(Value::as_u64)
            .unwrap_or((line_idx + 1) as u64);
        let has_payload = record.get("data").is_some_and(Value::is_object)
            || record.get("event").is_some_and(Value::is_object);
        if has_payload && record.get("seq").and_then(Value::as_u64).is_some() {
            valid_trace_lines += 1;
        }
        let ts = skydive_line_timestamp_ms(&obj, fallback_started);
        if ts > 0 {
            if created_at_ms == 0 {
                created_at_ms = ts;
            }
            updated_at_ms = updated_at_ms.max(ts);
        }
        raw_event_count += 1;

        if kind == "dc.recv" || kind == "dc.send" {
            let inbound = kind == "dc.recv"
                || record.get("dir").and_then(Value::as_str) == Some("in");
            if let Some(event) = extract_skydive_dc_event(&obj) {
                let ev_type = event
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if inbound {
                    match ev_type {
                        "session.created" => {
                            let session = event.get("session");
                            if !projection.has_initial_prompt_block
                                && let Some(prompt_text) = session
                                    .and_then(|s| s.get("prompt"))
                                    .or_else(|| event.get("prompt"))
                                    .or_else(|| event.get("initial_prompt"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            {
                                projection.has_initial_prompt_block = true;
                                projection.apply_user_text(
                                    seq,
                                    ts,
                                    prompt_text,
                                    Some("skydive-initial".to_owned()),
                                );
                            }
                            if let Some(usage) = parse_usage(&event) {
                                projection.input_tokens =
                                    projection.input_tokens.saturating_add(usage.input_tokens);
                                projection.cached_tokens =
                                    projection.cached_tokens.saturating_add(usage.cached_tokens);
                                projection.reasoning_tokens = projection
                                    .reasoning_tokens
                                    .saturating_add(usage.reasoning_tokens);
                                projection.output_tokens =
                                    projection.output_tokens.saturating_add(usage.output_tokens);
                            }
                            if projection.model.is_none()
                                && let Some(m) = session
                                    .and_then(|s| s.get("model"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                            {
                                projection.model = Some(m.to_owned());
                            }
                            let detail = session
                                .and_then(|s| s.get("tools"))
                                .and_then(Value::as_array)
                                .map(|tools| format!("{} 个工具可用", tools.len()));
                            projection.push_notice(
                                seq,
                                ts,
                                NoticeLevel::Info,
                                "SkyDive 会话已连接",
                                detail,
                                "session.created",
                            );
                        }
                        "session.closed" | "closed" => {
                            let failed = ["reason", "code", "message"].iter().any(|key| {
                                trimmed_str(&event, key).is_some_and(|text| {
                                    let text = text.to_ascii_lowercase();
                                    text.contains("error") || text.contains("fail")
                                })
                            });
                            if failed {
                                projection.failing = true;
                            }
                            projection.push_notice(
                                seq,
                                ts,
                                if failed { NoticeLevel::Warning } else { NoticeLevel::Info },
                                "SkyDive 会话已关闭",
                                trimmed_str(&event, "reason")
                                    .and_then(describe_skydive_close)
                                    .map(str::to_owned),
                                "session.closed",
                            );
                        }
                        "computer.commands" => {
                            if let Some(updates) = event.get("updates").and_then(Value::as_array) {
                                for update in updates {
                                    if update.get("op").and_then(Value::as_str) != Some("ready") {
                                        continue;
                                    }
                                    let Some(cid) = update
                                        .get("command_id")
                                        .or_else(|| update.get("id"))
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    else {
                                        continue;
                                    };
                                    let Some(command) = update
                                        .get("command")
                                        .filter(|v| v.is_object())
                                    else {
                                        continue;
                                    };
                                    projection.ensure_running_command_tool(
                                        seq, ts, cid, command,
                                    );
                                }
                            }
                        }
                        "tool.call" => projection.apply_tool_call_inbound(seq, ts, &event),
                        "input.text.append" => {
                            if let Some(text) = skydive_event_text(&event) {
                                let turn_id = event
                                    .get("submission_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(|id| format!("skydive-submission-{id}"));
                                projection.apply_user_text(seq, ts, text, turn_id);
                            }
                        }
                        "session.update" | "session.updated" => {
                            if !projection.has_initial_prompt_block
                                && let Some(prompt_text) = event
                                    .get("prompt")
                                    .or_else(|| event.get("text"))
                                    .or_else(|| event.get("session").and_then(|s| s.get("prompt")))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            {
                                projection.has_initial_prompt_block = true;
                                projection.apply_user_text(
                                    seq,
                                    ts,
                                    prompt_text,
                                    Some("skydive-initial".to_owned()),
                                );
                            }
                        }
                        "error" => {
                            projection.failing = true;
                            let message = event
                                .get("message")
                                .or_else(|| event.get("error"))
                                .and_then(Value::as_str)
                                .map(|s| truncate_chars(&collapse_whitespace(s), 240))
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "SkyDive 返回错误".to_owned());
                            projection.push_notice(
                                seq,
                                ts,
                                NoticeLevel::Error,
                                "SkyDive 错误",
                                Some(message),
                                "error",
                            );
                        }
                        _ => {}
                    }
                } else {
                    match ev_type {
                        "computer.command.results" => {
                            projection.apply_command_results_outbound(&event);
                        }
                        "tool.result.submit" => {
                            projection.apply_tool_result_submit(seq, ts, &event);
                        }
                        "input.text.append" => {
                            if let Some(text) = skydive_event_text(&event) {
                                let turn_id = event
                                    .get("submission_id")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(|id| format!("skydive-submission-{id}"));
                                projection.apply_user_text(seq, ts, text, turn_id);
                            }
                        }
                        _ => {}
                    }
                }
            }
            continue;
        }

        let data = record.get("data");
        projection.handle_event_line(run_dir, kind, seq, ts, data);
    }

    if !manifest.valid && valid_trace_lines == 0 {
        return Err(ReadFailure::NotASession);
    }

    let session_id = manifest
        .session_id
        .clone()
        .unwrap_or_else(|| facts.stem.clone());

    // Initial prompt: production SkyDive traces persist it in
    // `manifest.meta.prompt` (the bootstrap signaling request body is not
    // journaled), while resumed/follow-up user text arrives later as real
    // outbound `input.text.append` frames. Project the initial prompt as the
    // first user timeline block unless a matching user block already exists.
    let initial_prompt = manifest
        .prompt
        .clone()
        .or_else(|| projection.meta_prompt.clone())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    if let Some(prompt_text) = initial_prompt {
        if !projection.has_initial_prompt_block {
            projection.has_initial_prompt_block = true;
            let initial_ts = manifest.started_unix_ms.unwrap_or_else(|| {
                if created_at_ms > 0 {
                    created_at_ms
                } else {
                    facts.modified_ms
                }
            });
            projection.turn_count += 1;
            projection.timeline.push(TraceBlock::UserMessage {
                id: "skydive-user-initial".to_owned(),
                seq: 0,
                timestamp_ms: initial_ts,
                turn_id: "skydive-initial".to_owned(),
                text: prompt_text.clone(),
                initial_observation: None,
                initial_observation_summary: None,
                images: Vec::new(),
            });
        }
        projection.first_prompt_event = Some(prompt_text);
    }

    // Attach persisted vision frames to their owning tool call or emit standalone blocks.
    let mut standalone_blocks = Vec::new();
    for (idx, media) in projection.all_media.iter().enumerate() {
        let mut attached = false;
        if let Some(Some(cid)) = projection.media_tool_call_ids.get(idx)
            && let Some(&tool_idx) = projection.tool_idx_by_call_id.get(cid)
            && let Some(TraceBlock::ToolCall { images, .. }) =
                projection.timeline.get_mut(tool_idx)
        {
            images.push(media.clone());
            attached = true;
        }
        if !attached {
            standalone_blocks.push(TraceBlock::VisionFrame {
                id: format!("vision-{}", media.seq),
                seq: media.seq,
                timestamp_ms: media.timestamp_ms,
                turn_id: media.turn_id.clone(),
                media: media.clone(),
            });
        }
    }
    projection.timeline.extend(standalone_blocks);

    let live = is_being_written(path, &session_id)
        || active_session_id == Some(session_id.as_str());
    let status = if manifest.summary_indicates_error || projection.failing {
        SessionStatus::Error
    } else if manifest.emergency_stop {
        SessionStatus::Stopped
    } else if manifest.has_manifest && manifest.ended_unix_ms.is_none() {
        SessionStatus::Interrupted
    } else {
        SessionStatus::Completed
    };
    if !live {
        // An orderly end with calls still open means the user ended it.
        let unfinished = if manifest.ended_unix_ms.is_some() {
            ToolCallStatus::Stopped
        } else {
            ToolCallStatus::Interrupted
        };
        for block in &mut projection.timeline {
            if let TraceBlock::ToolCall { status, .. } = block
                && *status == ToolCallStatus::Running
            {
                *status = unfinished;
            }
        }
    }

    let created_ms = if created_at_ms > 0 {
        created_at_ms
    } else {
        facts.modified_ms
    };
    let updated_ms = if updated_at_ms > 0 {
        updated_at_ms.max(created_ms)
    } else {
        facts.modified_ms.max(created_ms)
    };
    let duration_ms = updated_ms.saturating_sub(created_ms);

    let auto_title = projection
        .first_prompt_event
        .as_deref()
        .or(projection.meta_prompt.as_deref())
        .or(manifest.prompt.as_deref())
        .map(|s| truncate_chars(&collapse_whitespace(s), 80))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名会话".to_owned());
    let preview_text = projection
        .last_assistant_text
        .as_deref()
        .or(projection.first_prompt_event.as_deref())
        .or(projection.meta_prompt.as_deref())
        .or(manifest.prompt.as_deref())
        .map(|s| truncate_chars(&collapse_whitespace(s), 160))
        .unwrap_or_default();

    finalize_tool_call_media_and_summaries(&mut projection.timeline);
    sort_timeline_with_initial_context_first(&mut projection.timeline);
    let tool_call_count = projection
        .timeline
        .iter()
        .filter(|block| matches!(block, TraceBlock::ToolCall { .. }))
        .count();
    let image_count = projection.all_media.len();
    let has_media = image_count > 0;

    let summary = SessionListItem {
        session_id,
        file_name: facts.name,
        file_path: path.display().to_string(),
        title: auto_title.clone(),
        custom_title: None,
        auto_title,
        preview_text,
        archived: false,
        archived_at_ms: None,
        pinned: false,
        engine: "skydive".to_owned(),
        model: projection.model.clone(),
        reasoning_effort: projection.reasoning_effort.clone(),
        status,
        read_error: describe_lost_records(lost),
        created_at_ms: created_ms,
        updated_at_ms: updated_ms,
        duration_ms,
        turn_count: projection.turn_count,
        tool_call_count,
        image_count,
        input_tokens: projection.input_tokens,
        cached_tokens: projection.cached_tokens,
        reasoning_tokens: projection.reasoning_tokens,
        output_tokens: projection.output_tokens,
        file_bytes: facts.bytes,
        has_context_trace: false,
        has_media,
    };

    Ok(ParsedSession {
        summary,
        context_injections: Vec::new(),
        timeline: projection.timeline,
        media: projection.all_media,
        raw_event_count,
    })
}
