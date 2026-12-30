//! Reads a chat journal (`brain-session-*.jsonl`).

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::Path,
};

use cua_brain::session_history::SessionJournalReader;
use serde_json::{Value, json};

use super::{
    ContextInjectionItem, NoticeLevel, SessionListItem, SessionStatus, ToolCallStatus, TraceBlock,
    TraceMediaRef, TraceToolSummary,
    describe::{
        collapse_whitespace, describe_authorization, describe_finish_reason, extract_click_points,
        extract_finish_reason, extract_reasoning_text, is_length_limit, parse_usage,
        split_user_prompt_and_observation, summarize_initial_observation, summarize_tool_call_zh,
        settle_tool_status, summarize_tool_output, truncate_chars,
    },
    files::{
        FileFacts, ParsedSession, ReadFailure, describe_io_error, describe_lost_records,
        is_being_written, unreadable_session,
    },
    media::parse_media_ref_from_event,
    validate_safe_id,
    outcome::{Ending, TurnOutcome},
    timeline::{
        finalize_tool_call_media_and_summaries, sort_timeline_with_initial_context_first,
    },
};

/// Operations of the model, as opposed to those of its tools.
const MODEL_OPERATION_PREFIX: &str = "provider-";

/// The notices one turn has given rise to. Stopping cancels every operation in
/// flight, and a retried request fails once per attempt; each is told once.
#[derive(Default)]
struct TurnNotices {
    ended: bool,
    model_failure: Option<usize>,
}

impl TurnNotices {
    fn operation_finished(
        &mut self,
        timeline: &mut Vec<TraceBlock>,
        seq: u64,
        timestamp_ms: u64,
        ending: Ending,
        is_model_request: bool,
    ) {
        let mut push = |level, title: &str| {
            timeline.push(TraceBlock::Notice {
                id: format!("notice-op-{seq}"),
                seq,
                timestamp_ms,
                turn_id: None,
                level,
                title: title.to_owned(),
                detail: None,
                event_type: "operation_finished".to_owned(),
            });
            timeline.len() - 1
        };
        match ending {
            Ending::Stopped if !self.ended => {
                push(NoticeLevel::Warning, "已停止");
                self.ended = true;
            }
            Ending::Interrupted if !self.ended => {
                push(NoticeLevel::Warning, "任务意外中断");
                self.ended = true;
            }
            // A failed tool says so on its own row.
            Ending::Failed if is_model_request && self.model_failure.is_none() => {
                self.model_failure = Some(push(NoticeLevel::Error, "模型请求失败"));
            }
            Ending::Succeeded if is_model_request => {
                if let Some(TraceBlock::Notice { level, title, .. }) = self
                    .model_failure
                    .take()
                    .and_then(|idx| timeline.get_mut(idx))
                {
                    *level = NoticeLevel::Warning;
                    *title = "模型请求失败，已重试成功".to_owned();
                }
            }
            _ => {}
        }
    }
}

struct ToolCallBinding {
    timeline_idx: usize,
    call_id: String,
    root_turn_id: Option<String>,
    call_seq: u64,
    observation_id: Option<u64>,
    after_observation_id: Option<u64>,
}

/// The id a journal's first line gives, also in a format this build cannot
/// read. `None` for a file that is not a session.
pub(super) fn persisted_chat_session_id(path: &Path) -> Option<String> {
    if let Ok(Some(header)) = SessionJournalReader::read_persisted_header(path) {
        return Some(header.session_id);
    }
    let mut first = String::new();
    BufReader::new(fs::File::open(path).ok()?)
        .read_line(&mut first)
        .ok()?;
    let header: Value = serde_json::from_str(&first).ok()?;
    if header.get("kind").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let session_id = header.get("session_id").and_then(Value::as_str)?;
    validate_safe_id(session_id).ok()?;
    Some(session_id.to_owned())
}

/// How many complete lines the file has. A last one that was cut short is not
/// a record yet.
fn count_records(path: &Path) -> usize {
    fs::read(path).map_or(0, |raw| {
        raw.split_inclusive(|byte| *byte == b'\n')
            .filter(|line| line.ends_with(b"\n") && !line.trim_ascii().is_empty())
            .count()
    })
}

/// Only a file with a persisted session header is one of ours. Without it the
/// file is somebody else's, whatever its name.
fn open_journal(path: &Path) -> Result<SessionJournalReader, ReadFailure> {
    if let Err(err) = fs::File::open(path) {
        return Err(unreadable_session(path, None, None, describe_io_error(&err), false));
    }
    let header = match SessionJournalReader::read_persisted_header(path) {
        Ok(Some(header)) => header,
        Ok(None) | Err(_) => {
            return Err(match persisted_chat_session_id(path) {
                Some(session_id) => unreadable_session(
                    path,
                    Some(session_id),
                    None,
                    "会话文件的格式不受支持，可能由更新的版本写入。".to_owned(),
                    true,
                ),
                None => ReadFailure::NotASession,
            });
        }
    };
    match SessionJournalReader::open_existing(path) {
        Ok(store) if store.has_valid_header() => Ok(store),
        Ok(_) => Err(ReadFailure::NotASession),
        Err(err) => {
            tracing::debug!(%err, path = %path.display(), "session journal rejected");
            Err(unreadable_session(
                path,
                Some(header.session_id),
                Some(header.created_at_ms),
                "会话文件已损坏，读不出内容。".to_owned(),
                true,
            ))
        }
    }
}

pub(super) fn parse_chat_session_file(
    run_dir: &Path,
    path: &Path,
    include_detail: bool,
    active_session_id: Option<&str>,
) -> Result<ParsedSession, ReadFailure> {
    // Counted first: records written in between are extra, not lost.
    let written = count_records(path);
    let store = open_journal(path)?;
    let lost = written.saturating_sub(store.records().len());
    let facts = FileFacts::of(path);

    let session_id = store.session_id().to_owned();
    let mut created_at_ms: Option<u64> = Some(store.header().created_at_ms);
    let mut updated_at_ms: u64 = store.header().created_at_ms;
    let mut engine = "chat".to_owned();
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;

    let mut first_user_prompt_clean: Option<String> = None;
    let mut first_initial_obs: Option<Value> = None;
    let mut last_assistant_text: Option<String> = None;

    let mut turn_count: usize = 0;
    let mut tool_call_count: usize = 0;
    let mut input_tokens: u64 = 0;
    let mut cached_tokens: u64 = 0;
    let mut reasoning_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut raw_event_count: usize = 0;

    let mut has_context_trace = false;
    let mut first_req_instructions_digest: Option<String> = None;
    let mut first_req_tools_digest: Option<String> = None;
    let mut first_req_seq: u64 = 0;
    let mut first_req_ts: u64 = 0;
    let mut first_req_context_turns: Option<usize> = None;

    // One per user message, with an extra first one for what precedes them.
    let mut turns: Vec<TurnOutcome> = vec![TurnOutcome::default()];
    let mut turn_notices = TurnNotices::default();
    // (timeline index, turn index) of every tool block.
    let mut tool_turns: Vec<(usize, usize)> = Vec::new();

    // Correlation maps for tool calls & durations (F4: keyed by unique operation_id)
    let mut tool_started_ts_by_op: HashMap<String, u64> = HashMap::new();
    let mut tool_call_id_by_op: HashMap<String, String> = HashMap::new();
    let mut tool_finished_duration_by_op: HashMap<String, u64> = HashMap::new();
    let mut tool_idx_by_op_id: HashMap<String, usize> = HashMap::new();
    let mut explicit_duration_tool_idxs: HashSet<usize> = HashSet::new();
    let mut pending_legacy_duration_fallback: Vec<(usize, Option<String>, String, u64)> =
        Vec::new();
    let mut tool_started_ts_by_call: HashMap<String, u64> = HashMap::new();
    let mut auth_decision_by_call: HashMap<String, String> = HashMap::new();

    // Detail accumulators (F5: per-invocation bindings with root_turn_id + call_seq)
    let mut context_injections: Vec<ContextInjectionItem> = Vec::new();
    let mut timeline: Vec<TraceBlock> = Vec::new();
    let mut all_media: Vec<TraceMediaRef> = Vec::new();
    let mut tool_block_idx_by_call_id: HashMap<String, usize> = HashMap::new();
    let mut tool_bindings: Vec<ToolCallBinding> = Vec::new();
    let mut user_block_idx_by_turn_id: HashMap<String, usize> = HashMap::new();
    let mut first_user_block_idx: Option<usize> = None;
    let mut current_root_turn_id: Option<String> = None;

    for record in store.records() {
        let rec = record.value();
        let seq = record.sequence;
        let ts = rec
            .get("timestamp_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if ts > 0 {
            if created_at_ms.is_none() {
                created_at_ms = Some(ts);
            }
            updated_at_ms = updated_at_ms.max(ts);
        }
        match record.kind.as_str() {
            "session" => {
                if let Some(cat) = rec.get("created_at_ms").and_then(Value::as_u64) {
                    created_at_ms = Some(cat);
                    updated_at_ms = updated_at_ms.max(cat);
                }
            }
            "event" => {
                raw_event_count += 1;
                let Some(ev) = rec.get("event") else {
                    continue;
                };
                let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
                match ev_type {
                    "operation_started" => {
                        if let Some(op_id) = ev.get("operation_id").and_then(Value::as_str)
                            && let Some(turn) = turns.last_mut()
                        {
                            turn.started(op_id);
                        }
                    }
                    "operation_finished" => {
                        let op_id = ev
                            .get("operation_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let ending = Ending::parse(
                            ev.get("outcome").and_then(Value::as_str).unwrap_or(""),
                        );
                        let is_model_request = op_id.starts_with(MODEL_OPERATION_PREFIX);
                        if let Some(turn) = turns.last_mut() {
                            turn.finished(op_id, ending, is_model_request);
                        }
                        if include_detail {
                            turn_notices.operation_finished(
                                &mut timeline,
                                seq,
                                ts,
                                ending,
                                is_model_request,
                            );
                        }
                    }
                    "authorization_decided" => {
                        if let (Some(call_id), Some(decision)) = (
                            ev.get("call_id").and_then(Value::as_str),
                            ev.get("decision").and_then(Value::as_str),
                        ) {
                            auth_decision_by_call.insert(call_id.to_owned(), decision.to_owned());
                            if include_detail
                                && let Some(&idx) = tool_block_idx_by_call_id.get(call_id)
                                && let Some(TraceBlock::ToolCall {
                                    authorization_decision,
                                    authorization_label,
                                    ..
                                }) = timeline.get_mut(idx)
                            {
                                *authorization_decision = Some(decision.to_owned());
                                *authorization_label = describe_authorization(decision);
                            }
                        }
                    }
                    "tool_execution_started" => {
                        if let Some(op_id) = ev.get("operation_id").and_then(Value::as_str) {
                            tool_started_ts_by_op.insert(op_id.to_owned(), ts);
                            if let Some(call_id) = ev.get("call_id").and_then(Value::as_str) {
                                tool_call_id_by_op.insert(op_id.to_owned(), call_id.to_owned());
                                tool_started_ts_by_call.insert(call_id.to_owned(), ts);
                            }
                        }
                    }
                    "tool_execution_finished" => {
                        let op_id = ev
                            .get("operation_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let explicit_dur = ev.get("duration_ms").and_then(Value::as_u64);
                        let paired_dur = explicit_dur.or_else(|| {
                            tool_started_ts_by_op
                                .get(op_id)
                                .copied()
                                .and_then(|started_ts| {
                                    (ts >= started_ts).then(|| ts.saturating_sub(started_ts))
                                })
                        });
                        if let Some(dur) = paired_dur
                            && !op_id.is_empty()
                        {
                            tool_finished_duration_by_op.insert(op_id.to_owned(), dur);
                            if include_detail {
                                let target_idx = tool_idx_by_op_id.get(op_id).copied().or_else(|| {
                                    tool_call_id_by_op
                                        .get(op_id)
                                        .and_then(|cid| tool_block_idx_by_call_id.get(cid).copied())
                                });
                                if let Some(idx) = target_idx
                                    && !explicit_duration_tool_idxs.contains(&idx)
                                    && let Some(TraceBlock::ToolCall { duration_ms, .. }) =
                                        timeline.get_mut(idx)
                                {
                                    *duration_ms = Some(dur);
                                    if explicit_dur.is_some() {
                                        explicit_duration_tool_idxs.insert(idx);
                                    }
                                }
                            }
                        }
                    }
                    "context_injected" => {
                        has_context_trace = true;
                        if let Some(eng) = ev.get("engine").and_then(Value::as_str)
                            && !eng.trim().is_empty()
                        {
                            engine = eng.to_owned();
                        }
                        if let Some(m) = ev.get("model").and_then(Value::as_str)
                            && !m.trim().is_empty()
                        {
                            model = Some(m.to_owned());
                        }
                        if let Some(eff) = ev.get("reasoning_effort").and_then(Value::as_str)
                            && !eff.trim().is_empty()
                        {
                            reasoning_effort = Some(eff.to_owned());
                        }
                        if include_detail {
                            let tools: Vec<TraceToolSummary> = ev
                                .get("tools")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|t| {
                                            Some(TraceToolSummary {
                                                name: t.get("name")?.as_str()?.to_owned(),
                                                description: t
                                                    .get("description")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("")
                                                    .to_owned(),
                                                side_effect: t
                                                    .get("side_effect")
                                                    .and_then(Value::as_str)
                                                    .map(str::to_owned),
                                                schema_summary: t
                                                    .get("schema_summary")
                                                    .and_then(Value::as_str)
                                                    .map(str::to_owned),
                                                required_params: t
                                                    .get("required_params")
                                                    .and_then(Value::as_array)
                                                    .map(|a| {
                                                        a.iter()
                                                            .filter_map(Value::as_str)
                                                            .map(str::to_owned)
                                                            .collect()
                                                    })
                                                    .unwrap_or_default(),
                                            })
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            let added_tools: Vec<String> = ev
                                .get("added_tools")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let injection_index = context_injections.len();
                            let inst_digest = ev
                                .get("instructions_digest")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let tools_digest = ev
                                .get("tools_digest")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let turn_id = ev
                                .get("turn_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let ctx_turns = ev
                                .get("context_turns")
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            let shared_turns = ev
                                .get("shared_turns")
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            let ev_engine =
                                ev.get("engine").and_then(Value::as_str).map(str::to_owned);
                            let ev_provider = ev
                                .get("provider")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let ev_model =
                                ev.get("model").and_then(Value::as_str).map(str::to_owned);
                            let ev_effort = ev
                                .get("reasoning_effort")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let tool_count = tools.len();
                            let truncated = ev
                                .get("truncated")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            context_injections.push(ContextInjectionItem {
                                index: injection_index,
                                seq,
                                timestamp_ms: ts,
                                turn_id: turn_id.clone(),
                                body_captured: true,
                                truncated,
                                instructions_digest: inst_digest.clone(),
                                system_prompt: ev
                                    .get("system_prompt")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                tools_digest: tools_digest.clone(),
                                tools,
                                added_tools: added_tools.clone(),
                                engine: ev_engine.clone(),
                                provider: ev_provider.clone(),
                                model: ev_model.clone(),
                                reasoning_effort: ev_effort.clone(),
                                context_turns: ctx_turns,
                                shared_turns,
                                initial_observation: if injection_index == 0 {
                                    first_initial_obs.clone()
                                } else {
                                    None
                                },
                                is_initial_context: injection_index == 0,
                            });
                            timeline.push(TraceBlock::ContextInjection {
                                id: format!("ctx-{seq}"),
                                seq,
                                timestamp_ms: ts,
                                turn_id,
                                injection_index,
                                body_captured: true,
                                truncated,
                                instructions_digest: inst_digest,
                                tools_digest,
                                tool_count,
                                added_tools,
                                engine: ev_engine,
                                provider: ev_provider,
                                model: ev_model,
                                reasoning_effort: ev_effort,
                                context_turns: ctx_turns,
                                shared_turns,
                                is_initial_context: injection_index == 0,
                            });
                        }
                    }
                    "vision_frame_attached" => {
                        all_media.push(parse_media_ref_from_event(run_dir, ev, seq, ts));
                    }
                    "semantic_checkpoint" => {
                        if include_detail {
                            timeline.push(TraceBlock::Notice {
                                id: format!("notice-ckpt-{seq}"),
                                seq,
                                timestamp_ms: ts,
                                turn_id: None,
                                level: NoticeLevel::Info,
                                title: "已压缩较早的对话内容".to_owned(),
                                detail: ev
                                    .get("summary")
                                    .and_then(Value::as_str)
                                    .map(|s| truncate_chars(&collapse_whitespace(s), 160)),
                                event_type: ev_type.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "turn" => {
                let Some(turn) = rec.get("turn") else {
                    continue;
                };
                let role = turn.get("role").and_then(Value::as_str).unwrap_or("");
                let turn_id = turn
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let turn_ts = turn
                    .get("created_at_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(ts);
                let content = turn
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let metadata = turn.get("metadata");
                match role {
                    "user" => {
                        turn_count += 1;
                        turns.push(TurnOutcome::default());
                        turn_notices = TurnNotices::default();
                        if !turn_id.is_empty() {
                            current_root_turn_id = Some(turn_id.clone());
                        }
                        let (clean, obs) = split_user_prompt_and_observation(content);
                        if first_user_prompt_clean.is_none() && !clean.is_empty() {
                            first_user_prompt_clean = Some(clean.clone());
                        }
                        if first_initial_obs.is_none() && obs.is_some() {
                            first_initial_obs = obs.clone();
                        }
                        if include_detail {
                            let summary = obs.as_ref().and_then(summarize_initial_observation);
                            let idx = timeline.len();
                            if first_user_block_idx.is_none() {
                                first_user_block_idx = Some(idx);
                            }
                            if !turn_id.is_empty() {
                                user_block_idx_by_turn_id.insert(turn_id.clone(), idx);
                            }
                            timeline.push(TraceBlock::UserMessage {
                                id: format!("user-{seq}"),
                                seq,
                                timestamp_ms: turn_ts,
                                turn_id,
                                text: clean,
                                initial_observation: obs,
                                initial_observation_summary: summary,
                                images: Vec::new(),
                            });
                        }
                    }
                    "assistant" => {
                        if !content.trim().is_empty() {
                            last_assistant_text = Some(content.trim().to_owned());
                        }
                        let turn_model = metadata
                            .and_then(|m| m.get("model"))
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        if model.is_none() {
                            model = turn_model.clone();
                        }
                        let usage = metadata.and_then(parse_usage);
                        if let Some(u) = &usage {
                            input_tokens = input_tokens.saturating_add(u.input_tokens);
                            cached_tokens = cached_tokens.saturating_add(u.cached_tokens);
                            reasoning_tokens = reasoning_tokens.saturating_add(u.reasoning_tokens);
                            output_tokens = output_tokens.saturating_add(u.output_tokens);
                        }
                        let req = metadata.and_then(|m| m.get("request"));
                        if first_req_instructions_digest.is_none()
                            && let Some(r) = req
                        {
                            first_req_instructions_digest = r
                                .get("instructions_digest")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            first_req_tools_digest = r
                                .get("tools_digest")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            first_req_seq = seq;
                            first_req_ts = turn_ts;
                            first_req_context_turns = r
                                .get("context_turns")
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                        }
                        let tool_calls = metadata
                            .and_then(|m| m.get("tool_calls"))
                            .and_then(Value::as_array);
                        let has_tool_calls = tool_calls.is_some_and(|calls| !calls.is_empty());
                        if let Some(calls) = tool_calls {
                            tool_call_count += calls.len();
                        }
                        if include_detail {
                            if let Some(reasoning_text) = metadata.and_then(extract_reasoning_text) {
                                let first_line = reasoning_text
                                    .lines()
                                    .map(str::trim)
                                    .find(|l| !l.is_empty())
                                    .unwrap_or("");
                                let r_dur = metadata
                                    .and_then(|m| m.get("reasoning_duration_ms"))
                                    .and_then(Value::as_u64);
                                let r_truncated = metadata
                                    .and_then(|m| m.get("reasoning_truncated"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                timeline.push(TraceBlock::Thinking {
                                    id: format!("thinking-{seq}"),
                                    seq,
                                    timestamp_ms: turn_ts,
                                    turn_id: turn_id.clone(),
                                    summary: truncate_chars(first_line, 140),
                                    text: reasoning_text,
                                    reasoning_tokens: usage
                                        .as_ref()
                                        .map(|u| u.reasoning_tokens)
                                        .filter(|&v| v > 0),
                                    duration_ms: r_dur,
                                    truncated: r_truncated,
                                    usage: usage.clone(),
                                });
                            }
                            let ttft_ms = req.and_then(|r| {
                                let started = r.get("started_ms")?.as_u64()?;
                                let first = r.get("first_token_ms")?.as_u64()?;
                                Some(first.saturating_sub(started))
                            });
                            let elapsed_ms = req.and_then(|r| {
                                let started = r.get("started_ms")?.as_u64()?;
                                let completed = r.get("completed_ms")?.as_u64()?;
                                Some(completed.saturating_sub(started))
                            });
                            let context_turns = req
                                .and_then(|r| r.get("context_turns"))
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            let shared_turns = req
                                .and_then(|r| r.get("shared_turns"))
                                .and_then(Value::as_u64)
                                .and_then(|v| usize::try_from(v).ok());
                            let finish_reason = metadata.and_then(extract_finish_reason);
                            // DeepSeek timeline #2: never drop turn-level usage/duration on
                            // empty-text tool-call turns.
                            if !content.trim().is_empty()
                                || !has_tool_calls
                                || usage.is_some()
                                || elapsed_ms.is_some()
                            {
                                timeline.push(TraceBlock::AssistantMessage {
                                    id: format!("assistant-{seq}"),
                                    seq,
                                    timestamp_ms: turn_ts,
                                    turn_id: turn_id.clone(),
                                    text: content.to_owned(),
                                    model: turn_model,
                                    finish_note: finish_reason
                                        .as_deref()
                                        .and_then(describe_finish_reason),
                                    truncated: finish_reason.as_deref().is_some_and(is_length_limit),
                                    finish_reason,
                                    usage: usage.clone(),
                                    ttft_ms,
                                    elapsed_ms,
                                    duration_ms: elapsed_ms,
                                    context_turns,
                                    shared_turns,
                                    has_tool_calls,
                                });
                            }
                            if let Some(refusal) = metadata
                                .and_then(|m| m.get("refusal"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                timeline.push(TraceBlock::Notice {
                                    id: format!("notice-refusal-{seq}"),
                                    seq,
                                    timestamp_ms: turn_ts,
                                    turn_id: Some(turn_id.clone()),
                                    level: NoticeLevel::Warning,
                                    title: "模型拒绝了这个请求".to_owned(),
                                    detail: Some(refusal.to_owned()),
                                    event_type: "refusal".to_owned(),
                                });
                            }
                            if let Some(calls) = tool_calls {
                                for (call_idx, call) in calls.iter().enumerate() {
                                    let call_id = call
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let tool_name = call
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_owned();
                                    let arguments = call
                                        .get("arguments")
                                        .cloned()
                                        .unwrap_or_else(|| json!({}));
                                    let click_points =
                                        extract_click_points(&tool_name, &arguments, None);
                                    let summary_zh =
                                        Some(summarize_tool_call_zh(&tool_name, &arguments));
                                    let idx = timeline.len();
                                    tool_turns.push((idx, turns.len() - 1));
                                    if !call_id.is_empty() {
                                        tool_block_idx_by_call_id.insert(call_id.clone(), idx);
                                        tool_bindings.push(ToolCallBinding {
                                            timeline_idx: idx,
                                            call_id: call_id.clone(),
                                            root_turn_id: current_root_turn_id.clone(),
                                            call_seq: seq,
                                            observation_id: None,
                                            after_observation_id: None,
                                        });
                                    }
                                    let auth = auth_decision_by_call.get(&call_id).cloned();
                                    timeline.push(TraceBlock::ToolCall {
                                        id: format!("tool-{seq}-{call_idx}"),
                                        seq,
                                        timestamp_ms: turn_ts,
                                        turn_id: turn_id.clone(),
                                        call_id,
                                        tool_name,
                                        summary_zh,
                                        arguments,
                                        status: ToolCallStatus::Running,
                                        is_error: false,
                                        duration_ms: None,
                                        output: None,
                                        output_summary: None,
                                        authorization_label: auth
                                            .as_deref()
                                            .and_then(describe_authorization),
                                        authorization_decision: auth,
                                        observation_id: None,
                                        after_observation_id: None,
                                        images: Vec::new(),
                                        click_points,
                                        usage: if call_idx == 0 { usage.clone() } else { None },
                                    });
                                }
                            }
                        }
                    }
                    "tool" => {
                        if include_detail {
                            let call_id = metadata
                                .and_then(|m| m.get("tool_call_id"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let tool_name = metadata
                                .and_then(|m| m.get("tool_name"))
                                .and_then(Value::as_str)
                                .unwrap_or("tool");
                            let is_err = metadata
                                .and_then(|m| m.get("is_error"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let outcome = metadata
                                .and_then(|m| m.get("outcome"))
                                .and_then(Value::as_str)
                                .unwrap_or(if is_err { "failed" } else { "succeeded" });
                            let op_id = metadata
                                .and_then(|m| m.get("operation_id"))
                                .and_then(Value::as_str);
                            let meta_dur = metadata
                                .and_then(|m| m.get("duration_ms"))
                                .and_then(Value::as_u64);
                            let parsed_output = serde_json::from_str::<Value>(content)
                                .unwrap_or_else(|_| Value::String(content.to_owned()));
                            let inner_output = parsed_output.get("output").unwrap_or(&parsed_output);
                            let obs_id = inner_output
                                .get("observation_id")
                                .and_then(Value::as_u64);
                            let after_obs_id = inner_output
                                .get("after_observation_id")
                                .and_then(Value::as_u64);
                            let recorded = match Ending::parse(outcome) {
                                Ending::Stopped => ToolCallStatus::Stopped,
                                Ending::Interrupted => ToolCallStatus::Interrupted,
                                Ending::Succeeded if !is_err => ToolCallStatus::Succeeded,
                                Ending::Succeeded | Ending::Failed => ToolCallStatus::Error,
                            };
                            let result_status =
                                settle_tool_status(tool_name, &parsed_output, recorded);
                            let summary =
                                summarize_tool_output(tool_name, &parsed_output, result_status);
                            // F4: Explicit measured duration_ms takes top priority; otherwise wait
                            // for paired `tool_execution_finished.timestamp_ms - started.timestamp_ms`
                            // instead of prematurely locking in `turn_ts - started`.
                            let immediate_dur = meta_dur.or_else(|| {
                                op_id.and_then(|op| tool_finished_duration_by_op.get(op).copied())
                            });
                            if let Some(&idx) = tool_block_idx_by_call_id.get(call_id)
                                && let Some(TraceBlock::ToolCall {
                                    status,
                                    is_error,
                                    duration_ms,
                                    output,
                                    output_summary,
                                    observation_id,
                                    after_observation_id,
                                    click_points,
                                    ..
                                }) = timeline.get_mut(idx)
                            {
                                *status = result_status;
                                *is_error = result_status == ToolCallStatus::Error;
                                if let Some(d) = immediate_dur {
                                    *duration_ms = Some(d);
                                    if meta_dur.is_some() {
                                        explicit_duration_tool_idxs.insert(idx);
                                    }
                                } else {
                                    pending_legacy_duration_fallback.push((
                                        idx,
                                        op_id.map(str::to_owned),
                                        call_id.to_owned(),
                                        turn_ts,
                                    ));
                                }
                                *output = Some(parsed_output);
                                *output_summary = Some(summary);
                                *observation_id = obs_id;
                                *after_observation_id = after_obs_id;
                                for pt in click_points.iter_mut() {
                                    if pt.observation_id.is_none() {
                                        pt.observation_id = obs_id;
                                    }
                                }
                                if let Some(op) = op_id {
                                    tool_idx_by_op_id.insert(op.to_owned(), idx);
                                }
                                if let Some(binding) = tool_bindings
                                    .iter_mut()
                                    .rev()
                                    .find(|b| b.timeline_idx == idx)
                                {
                                    binding.observation_id = obs_id;
                                    binding.after_observation_id = after_obs_id;
                                }
                            } else {
                                // Orphan tool result (e.g. truncated history)
                                let idx = timeline.len();
                                if let Some(op) = op_id {
                                    tool_idx_by_op_id.insert(op.to_owned(), idx);
                                }
                                if meta_dur.is_some() {
                                    explicit_duration_tool_idxs.insert(idx);
                                } else if immediate_dur.is_none() {
                                    pending_legacy_duration_fallback.push((
                                        idx,
                                        op_id.map(str::to_owned),
                                        call_id.to_owned(),
                                        turn_ts,
                                    ));
                                }
                                tool_bindings.push(ToolCallBinding {
                                    timeline_idx: idx,
                                    call_id: call_id.to_owned(),
                                    root_turn_id: current_root_turn_id.clone(),
                                    call_seq: seq,
                                    observation_id: obs_id,
                                    after_observation_id: after_obs_id,
                                });
                                timeline.push(TraceBlock::ToolCall {
                                    id: format!("tool-result-{seq}"),
                                    seq,
                                    timestamp_ms: turn_ts,
                                    turn_id,
                                    call_id: call_id.to_owned(),
                                    tool_name: tool_name.to_owned(),
                                    arguments: json!({}),
                                    status: result_status,
                                    is_error: result_status == ToolCallStatus::Error,
                                    duration_ms: immediate_dur,
                                    output: Some(parsed_output),
                                    output_summary: Some(summary),
                                    authorization_decision: auth_decision_by_call
                                        .get(call_id)
                                        .cloned(),
                                    authorization_label: auth_decision_by_call
                                        .get(call_id)
                                        .and_then(|decision| describe_authorization(decision)),
                                    observation_id: obs_id,
                                    after_observation_id: after_obs_id,
                                    images: Vec::new(),
                                    click_points: Vec::new(),
                                    summary_zh: Some(summarize_tool_call_zh(tool_name, &json!({}))),
                                    usage: None,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // Fallback legacy tool duration ONLY if neither explicit `duration_ms`
    // nor a paired `tool_execution_finished` event arrived.
    if include_detail {
        for (idx, op_id, call_id, turn_ts) in pending_legacy_duration_fallback {
            if let Some(TraceBlock::ToolCall { duration_ms, .. }) = timeline.get_mut(idx)
                && duration_ms.is_none()
            {
                let started = op_id
                    .as_deref()
                    .and_then(|op| tool_started_ts_by_op.get(op).copied())
                    .or_else(|| tool_started_ts_by_call.get(&call_id).copied());
                if let Some(started_ts) = started
                    && turn_ts >= started_ts
                {
                    *duration_ms = Some(turn_ts.saturating_sub(started_ts));
                }
            }
        }
    }

    // Backfill historical context_injection when no `context_injected` event existed
    if include_detail
        && context_injections.is_empty()
        && (first_req_instructions_digest.is_some()
            || first_req_tools_digest.is_some()
            || first_initial_obs.is_some())
    {
        context_injections.push(ContextInjectionItem {
            index: 0,
            seq: first_req_seq,
            timestamp_ms: first_req_ts,
            turn_id: None,
            body_captured: false,
            truncated: false,
            instructions_digest: first_req_instructions_digest.clone(),
            system_prompt: None,
            tools_digest: first_req_tools_digest.clone(),
            tools: Vec::new(),
            added_tools: Vec::new(),
            engine: Some(engine.clone()),
            provider: None,
            model: model.clone(),
            reasoning_effort: reasoning_effort.clone(),
            context_turns: first_req_context_turns,
            shared_turns: None,
            initial_observation: first_initial_obs.clone(),
            is_initial_context: true,
        });
        // DeepSeek timeline #1: historical journals without `context_injected`
        // still get a marked, body-less initial context block at timeline[0].
        timeline.push(TraceBlock::ContextInjection {
            id: format!("ctx-backfill-{first_req_seq}"),
            seq: first_req_seq,
            timestamp_ms: first_req_ts,
            turn_id: None,
            injection_index: 0,
            body_captured: false,
            truncated: false,
            instructions_digest: first_req_instructions_digest.clone(),
            tools_digest: first_req_tools_digest.clone(),
            tool_count: 0,
            added_tools: Vec::new(),
            engine: Some(engine.clone()),
            provider: None,
            model: model.clone(),
            reasoning_effort: reasoning_effort.clone(),
            context_turns: first_req_context_turns,
            shared_turns: None,
            is_initial_context: true,
        });
    } else if include_detail
        && let Some(first_ctx) = context_injections.first_mut()
        && first_ctx.initial_observation.is_none()
    {
        first_ctx.initial_observation = first_initial_obs.clone();
    }

    // A call without a result is still running only in the latest turn of a
    // session that something is writing.
    let live = include_detail
        && (is_being_written(path, &session_id) || active_session_id == Some(session_id.as_str()));
    for (idx, turn) in tool_turns {
        let Some(TraceBlock::ToolCall { status, .. }) = timeline.get_mut(idx) else {
            continue;
        };
        if *status != ToolCallStatus::Running || (live && turn + 1 == turns.len()) {
            continue;
        }
        *status = if turns[turn].was_stopped() {
            ToolCallStatus::Stopped
        } else {
            ToolCallStatus::Interrupted
        };
    }

    // Attach media frames to their owning user_message / tool_call blocks using
    // per-invocation (root_turn_id, call_id, call_seq) correlation (F5), or emit
    // standalone `vision_frame` blocks.
    if include_detail {
        let mut standalone_blocks = Vec::new();
        for media in &all_media {
            let mut attached = false;
            if media.source == "initial_screen" && media.tool_call_id.is_none() {
                let target_uidx = media
                    .turn_id
                    .as_deref()
                    .and_then(|tid| user_block_idx_by_turn_id.get(tid).copied())
                    .or(first_user_block_idx);
                if let Some(uidx) = target_uidx
                    && let Some(TraceBlock::UserMessage { images, .. }) = timeline.get_mut(uidx)
                {
                    images.push(media.clone());
                    attached = true;
                }
            } else if let Some(cid) = &media.tool_call_id {
                let matched_idx = if let Some(m_turn) = media.turn_id.as_deref() {
                    tool_bindings
                        .iter()
                        .filter(|b| {
                            b.call_id == *cid
                                && b.root_turn_id.as_deref() == Some(m_turn)
                                && b.call_seq <= media.seq
                        })
                        .max_by_key(|b| b.call_seq)
                        .or_else(|| {
                            tool_bindings.iter().find(|b| {
                                b.call_id == *cid && b.root_turn_id.as_deref() == Some(m_turn)
                            })
                        })
                        .map(|b| b.timeline_idx)
                } else {
                    None
                }
                .or_else(|| {
                    tool_bindings
                        .iter()
                        .filter(|b| b.call_id == *cid && b.call_seq <= media.seq)
                        .max_by_key(|b| b.call_seq)
                        .or_else(|| tool_bindings.iter().find(|b| b.call_id == *cid))
                        .map(|b| b.timeline_idx)
                });
                if let Some(tidx) = matched_idx
                    && let Some(TraceBlock::ToolCall { images, .. }) = timeline.get_mut(tidx)
                {
                    images.push(media.clone());
                    attached = true;
                }
            } else if let Some(obs_id) = media.observation_id {
                let matched_idx = tool_bindings
                    .iter()
                    .filter(|b| {
                        b.after_observation_id == Some(obs_id)
                            && (media.turn_id.is_none() || b.root_turn_id == media.turn_id)
                            && b.call_seq <= media.seq
                    })
                    .max_by_key(|b| b.call_seq)
                    .or_else(|| {
                        tool_bindings
                            .iter()
                            .filter(|b| {
                                b.observation_id == Some(obs_id)
                                    && (media.turn_id.is_none() || b.root_turn_id == media.turn_id)
                                    && b.call_seq <= media.seq
                            })
                            .max_by_key(|b| b.call_seq)
                    })
                    .or_else(|| {
                        tool_bindings
                            .iter()
                            .find(|b| {
                                b.after_observation_id == Some(obs_id)
                                    || b.observation_id == Some(obs_id)
                            })
                    })
                    .map(|b| b.timeline_idx);
                if let Some(tidx) = matched_idx
                    && let Some(TraceBlock::ToolCall { images, .. }) = timeline.get_mut(tidx)
                {
                    images.push(media.clone());
                    attached = true;
                }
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
        timeline.extend(standalone_blocks);
        finalize_tool_call_media_and_summaries(&mut timeline);
        sort_timeline_with_initial_context_first(&mut timeline);
    }

    let created_ms = created_at_ms.unwrap_or(facts.modified_ms);
    let updated_ms = if updated_at_ms > 0 {
        updated_at_ms
    } else {
        facts.modified_ms.max(created_ms)
    };
    let duration_ms = updated_ms.saturating_sub(created_ms);
    let status = turns
        .last()
        .map_or(SessionStatus::Completed, TurnOutcome::status);

    let auto_title = first_user_prompt_clean
        .as_deref()
        .map(|s| truncate_chars(&collapse_whitespace(s), 80))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名会话".to_owned());
    let preview_text = last_assistant_text
        .as_deref()
        .or(first_user_prompt_clean.as_deref())
        .map(|s| truncate_chars(&collapse_whitespace(s), 160))
        .unwrap_or_default();

    let image_count = all_media.len();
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
        engine,
        model,
        reasoning_effort,
        status,
        read_error: describe_lost_records(lost),
        created_at_ms: created_ms,
        updated_at_ms: updated_ms,
        duration_ms,
        turn_count,
        tool_call_count,
        image_count,
        input_tokens,
        cached_tokens,
        reasoning_tokens,
        output_tokens,
        file_bytes: facts.bytes,
        has_context_trace,
        has_media,
    };

    Ok(ParsedSession {
        summary,
        context_injections,
        timeline,
        media: all_media,
        raw_event_count,
    })
}
