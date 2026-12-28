//! Bounded Chat SSE folding. Tool calls become executable only after the
//! complete stream has a valid terminal reason and every argument object parses.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    time::Instant,
};

use super::content::{
    attachment_source, attachment_turn_matches, attachments_for_context, strip_internal_turn_ids,
};
use super::{
    emit_completion_events, extract_annotations, is_recv_body_poll_timeout, is_stream_timeout,
    parse_tool_call, parse_usage, read_bounded_json_body,
};
use crate::backend::{
    AttachmentKind, BackendError, Completion, CompletionRequest, MAX_STREAM_RESPONSE_BYTES,
    ProviderEvent, RequestAttachment, StopReason, transport,
};
use crate::core::{Turn, TurnRole};
use crate::tools::ToolCall;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_CALLS: usize = 128;
const MAX_REASONING_BYTES: usize = 4 * 1024 * 1024;
const MAX_REASONING_DETAILS: usize = 128;

/// Visible aliases and opaque replay details have separate lifetimes. Details
/// never become visible deltas, and only a successful terminal publishes history.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reasoning {
    field: Option<String>,
    text: String,
    details: Vec<Value>,
}

fn reasoning_field(field: &str) -> bool {
    matches!(field, "reasoning_content" | "reasoning" | "reasoning_text")
}

fn validate_detail(detail: &Value) -> Result<(), BackendError> {
    let object = detail
        .as_object()
        .ok_or_else(|| invalid("Chat reasoning detail must be an object"))?;
    for field in ["id", "format", "index"] {
        if let Some(value) = object.get(field) {
            let valid = match field {
                "id" => value.is_null() || value.is_string(),
                "format" => value.is_string(),
                _ => value.is_number(),
            };
            if !valid {
                return Err(invalid("invalid Chat reasoning detail metadata"));
            }
        }
    }
    let valid = match detail["type"].as_str() {
        Some("reasoning.text") => {
            detail["text"].is_string()
                && object
                    .get("signature")
                    .is_none_or(|v| v.is_null() || v.is_string())
        }
        Some("reasoning.summary") => detail["summary"].is_string(),
        Some("reasoning.encrypted") => detail["data"].is_string(),
        _ => false,
    };
    if !valid {
        return Err(invalid("invalid or unsupported Chat reasoning detail"));
    }
    Ok(())
}

impl Reasoning {
    fn validate(&self) -> Result<(), BackendError> {
        if self.field.as_deref().is_some_and(|f| !reasoning_field(f))
            || (self.field.is_some() == self.text.is_empty())
            || self.details.len() > MAX_REASONING_DETAILS
            || serde_json::to_vec(self)
                .map_err(|_| invalid("Chat reasoning encoding"))?
                .len()
                > MAX_REASONING_BYTES
        {
            return Err(invalid("invalid or oversized Chat reasoning state"));
        }
        for detail in &self.details {
            validate_detail(detail)?;
        }
        Ok(())
    }

    fn fold(&mut self, delta: &Value) -> Result<Option<String>, BackendError> {
        let mut selected = None;
        // Preserve strict typing even for aliases after the selected one.
        for field in ["reasoning_content", "reasoning", "reasoning_text"] {
            if let Some(text) = string_field(delta, field)?.filter(|s| !s.is_empty())
                && selected.is_none()
            {
                selected = Some((field, text));
            }
        }
        if let Some((field, text)) = selected {
            if self.text.len().saturating_add(text.len()) > MAX_REASONING_BYTES {
                return Err(invalid("Chat reasoning text exceeds bound"));
            }
            self.field.get_or_insert_with(|| field.to_owned());
            self.text.push_str(text);
            if !self.details.is_empty() {
                self.validate()?;
            }
        }
        if let Some(details) = delta.get("reasoning_details").filter(|v| !v.is_null()) {
            let details = details
                .as_array()
                .ok_or_else(|| invalid("Chat reasoning_details must be an array"))?;
            if details.len() > MAX_REASONING_DETAILS {
                return Err(invalid("too many Chat reasoning details"));
            }
            for detail in details {
                validate_detail(detail)?;
                let key = match detail["type"].as_str() {
                    Some("reasoning.text") => Some("text"),
                    Some("reasoning.summary") => Some("summary"),
                    _ => None,
                };
                if let Some(key) = key
                    && let Some(last) = self
                        .details
                        .last_mut()
                        .filter(|last| last["type"] == detail["type"])
                {
                    let mut text = last[key].as_str().expect("validated detail").to_owned();
                    text.push_str(detail[key].as_str().expect("validated detail"));
                    last[key] = Value::String(text);
                    let fields: &[&str] = if key == "text" {
                        &["id", "format", "index", "signature"]
                    } else {
                        &["id", "format", "index"]
                    };
                    for &field in fields {
                        let missing = last.get(field).is_none_or(|v| {
                            v.is_null()
                                || (matches!(field, "format" | "signature")
                                    && v.as_str() == Some(""))
                        });
                        if missing && let Some(value) = detail.get(field) {
                            last[field] = value.clone();
                        }
                    }
                } else {
                    if self.details.len() >= MAX_REASONING_DETAILS {
                        return Err(invalid("too many Chat reasoning details"));
                    }
                    self.details.push(detail.clone());
                }
                self.validate()?;
            }
        }
        Ok(selected.map(|(_, text)| text.to_owned()))
    }

    fn annotate(
        mut self,
        provider: &str,
        model: &str,
        annotations: &mut Vec<Value>,
    ) -> Result<(), BackendError> {
        // Provider annotations cannot supply host-owned replay envelopes.
        if annotations
            .iter()
            .any(|a| a["type"] == "native_history" || a.get("chat_reasoning").is_some())
        {
            return Err(invalid(
                "provider supplied reserved Chat history annotation",
            ));
        }
        if self.text.is_empty() && self.details.is_empty() {
            return Ok(());
        }
        if provider == "opencode-go" && self.field.as_deref() == Some("reasoning") {
            self.field = Some("reasoning_content".into());
        }
        self.validate()?;
        if !self.text.is_empty() {
            annotations.push(json!({"type":"reasoning", "text":self.text}));
        }
        let signature = history_digest(provider, model, &self)?;
        annotations.push(
            json!({"type":"native_history", "wire":"chat_completions", "provider":provider,
            "model":model, "chat_reasoning":self, "signature":signature}),
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReasoningHistory {
    #[serde(rename = "type")]
    kind: String,
    wire: String,
    provider: String,
    model: String,
    chat_reasoning: Reasoning,
    signature: String,
}

fn history_digest(
    provider: &str,
    model: &str,
    reasoning: &Reasoning,
) -> Result<String, BackendError> {
    Ok(format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&("chat_reasoning_v1", provider, model, reasoning))
                .map_err(|_| invalid("Chat reasoning encoding"))?
        )
    ))
}

fn history(
    turn: &crate::core::Turn,
    provider: &str,
    model: &str,
    wire: &str,
) -> Result<Option<Reasoning>, BackendError> {
    let mut found = None;
    for value in turn
        .metadata
        .as_ref()
        .and_then(|m| m["annotations"].as_array())
        .into_iter()
        .flatten()
        .filter(|a| {
            a.get("chat_reasoning").is_some()
                || (a["type"] == "native_history" && a["wire"] == "chat_completions")
        })
    {
        if found.is_some() || turn.role != crate::core::TurnRole::Assistant {
            return Err(invalid("duplicate or misplaced Chat reasoning history"));
        }
        if serde_json::to_vec(value)
            .map_err(|_| invalid("Chat history encoding"))?
            .len()
            > MAX_REASONING_BYTES + 4096
        {
            return Err(invalid("Chat reasoning history exceeds bound"));
        }
        let saved: ReasoningHistory = serde_json::from_value(value.clone())
            .map_err(|_| invalid("invalid Chat reasoning history"))?;
        saved.chat_reasoning.validate()?;
        if saved.kind != "native_history"
            || saved.wire != "chat_completions"
            || wire != saved.wire
            || saved.provider != provider
            || saved.model != model
        {
            return Err(BackendError::Configuration(
                "Chat reasoning history cannot move to another provider/model/wire".into(),
            ));
        }
        if saved.signature != history_digest(provider, model, &saved.chat_reasoning)? {
            return Err(invalid("Chat reasoning history integrity mismatch"));
        }
        found = Some(saved.chat_reasoning);
    }
    Ok(found)
}

pub(crate) fn validate_history(
    turn: &crate::core::Turn,
    provider: &str,
    model: &str,
    wire: &str,
) -> Result<(), BackendError> {
    history(turn, provider, model, wire).map(|_| ())
}

fn replay(
    turn: &crate::core::Turn,
    provider: &str,
    model: &str,
    message: &mut Value,
) -> Result<(), BackendError> {
    if let Some(saved) = history(turn, provider, model, "chat_completions")? {
        if !saved.details.is_empty() {
            message["reasoning_details"] = Value::Array(saved.details);
        } else if let Some(field) = saved.field {
            message[field] = Value::String(saved.text);
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::InvalidResponse(message.into())
}

#[derive(Default)]
struct PendingCall {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    ready_emitted: bool,
}

#[derive(Default)]
struct Stream {
    completion: Completion,
    calls: BTreeMap<u64, PendingCall>,
    reasoning: Reasoning,
    finish_reason: Option<String>,
    started: bool,
    done: bool,
}

fn string_field<'a>(value: &'a Value, field: &str) -> Result<Option<&'a str>, BackendError> {
    match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        _ => Err(invalid(format!("Chat {field} must be a string"))),
    }
}

fn bind(slot: &mut Option<String>, value: Option<&str>, label: &str) -> Result<(), BackendError> {
    if let Some(value) = value {
        if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
            return Err(invalid(format!("invalid Chat {label}")));
        }
        if slot.as_deref().is_some_and(|old| old != value) {
            return Err(invalid(format!("Chat {label} changed during stream")));
        }
        *slot = Some(value.to_owned());
    }
    Ok(())
}

// JSON fallback and SSE share completed-call validation before any ready tool.
fn completed_call(
    id: &str,
    name: &str,
    arguments: &str,
    ids: &mut BTreeSet<String>,
) -> Result<ToolCall, BackendError> {
    bind(&mut None, Some(id), "tool call ID")?;
    bind(&mut None, Some(name), "tool function name")?;
    if !ids.insert(id.to_owned()) {
        return Err(invalid("duplicate Chat tool call ID"));
    }
    let call = parse_tool_call(id, name, arguments)?;
    if !call.arguments.is_object() {
        return Err(invalid("Chat tool arguments must be an object"));
    }
    Ok(call)
}

fn validate_json(payload: &Value) -> Result<Vec<ToolCall>, BackendError> {
    if let Some(error) = payload.get("error") {
        return Err(super::provider_error("Chat", error));
    }
    if payload.get("status").is_some_and(|v| v != "completed")
        || payload
            .get("incomplete_details")
            .is_some_and(|v| !v.is_null())
    {
        return Err(invalid("Chat JSON provider error or incomplete status"));
    }
    let choices = payload
        .get("choices")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Chat JSON lacks choices"))?;
    if choices.len() != 1
        || choices[0]
            .get("index")
            .is_some_and(|v| v.as_u64() != Some(0))
    {
        return Err(invalid(
            "Chat JSON must return one choice with index zero when supplied",
        ));
    }
    let choice = &choices[0];
    let message = choice
        .get("message")
        .filter(|v| v.is_object())
        .ok_or_else(|| invalid("Chat JSON message must be an object"))?;
    for field in ["id", "model"] {
        bind(&mut None, string_field(payload, field)?, field)?;
    }
    string_field(message, "refusal")?;
    if payload
        .get("usage")
        .is_some_and(|v| !v.is_null() && !v.is_object())
    {
        return Err(invalid("invalid Chat usage"));
    }
    let mut calls = Vec::new();
    let mut ids = BTreeSet::new();
    if let Some(values) = message.get("tool_calls").filter(|v| !v.is_null()) {
        let values = values
            .as_array()
            .ok_or_else(|| invalid("Chat tool_calls must be an array"))?;
        if values.len() > MAX_CALLS {
            return Err(invalid("Chat tool call limit exceeded"));
        }
        for value in values {
            if string_field(value, "type")?.is_some_and(|v| v != "function") {
                return Err(invalid("unsupported Chat tool call type"));
            }
            let id =
                string_field(value, "id")?.ok_or_else(|| invalid("Chat tool call has no ID"))?;
            let function = value
                .get("function")
                .filter(|v| v.is_object())
                .ok_or_else(|| invalid("Chat function must be an object"))?;
            let name = string_field(function, "name")?
                .ok_or_else(|| invalid("Chat tool call has no name"))?;
            let arguments = string_field(function, "arguments")?
                .ok_or_else(|| invalid("Chat tool call has no arguments"))?;
            calls.push(completed_call(id, name, arguments, &mut ids)?);
        }
    }
    match string_field(choice, "finish_reason")? {
        // Compatible servers often end complete tool calls with "stop".
        Some("tool_calls") if !calls.is_empty() => {}
        Some("stop" | "length") => {}
        _ => return Err(invalid("Chat JSON missing or incomplete finish_reason")),
    }
    Ok(calls)
}

impl Stream {
    fn try_emit_ready(
        call: &mut PendingCall,
        allow_empty_args: bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        if call.ready_emitted {
            return Ok(());
        }
        let (Some(call_id), Some(name)) = (&call.id, &call.name) else {
            return Ok(());
        };
        let parsed = if call.arguments.trim().is_empty() {
            allow_empty_args.then(|| json!({}))
        } else {
            super::parse_complete_tool_call_arguments(&call.arguments)
        };
        if let Some(arguments) = parsed {
            call.ready_emitted = true;
            sink(ProviderEvent::ToolCallReady {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments,
            })?;
        }
        Ok(())
    }

    fn flush_ready_in_order(
        &mut self,
        allow_empty_args: bool,
        stream_terminal: bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let mut expected_next_index = 0_u64;
        for (&index, call) in &mut self.calls {
            if call.id.is_none() || call.name.is_none() {
                break;
            }
            if !stream_terminal {
                if index != expected_next_index {
                    break;
                }
                expected_next_index = index + 1;
            }
            Self::try_emit_ready(call, allow_empty_args, sink)?;
        }
        Ok(())
    }

    fn event(
        &mut self,
        data: &[u8],
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        if data.is_empty() {
            return Ok(());
        }
        if self.done {
            return Err(invalid("Chat data after [DONE]"));
        }
        if data == b"[DONE]" {
            if self.finish_reason.is_none() {
                return Err(invalid("Chat [DONE] without finish_reason"));
            }
            self.done = true;
            return Ok(());
        }
        let value: Value = serde_json::from_slice(data)
            .map_err(|e| invalid(format!("invalid Chat SSE JSON: {e}")))?;
        if let Some(error) = value.get("error") {
            return Err(super::provider_error("Chat", error));
        }
        bind(
            &mut self.completion.response_id,
            string_field(&value, "id")?,
            "response ID",
        )?;
        bind(
            &mut self.completion.model,
            string_field(&value, "model")?,
            "model",
        )?;
        if !self.started {
            self.started = true;
            sink(ProviderEvent::ResponseCreated {
                response_id: self.completion.response_id.clone(),
                model: self.completion.model.clone(),
            })?;
        }
        if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
            if !usage.is_object() {
                return Err(invalid("invalid Chat usage"));
            }
            self.completion.usage = parse_usage(usage);
        }
        // A chunk without choices (usage-only or keep-alive) carries no delta.
        let Some(choices) = value.get("choices").filter(|v| !v.is_null()) else {
            return Ok(());
        };
        let choices = choices
            .as_array()
            .ok_or_else(|| invalid("Chat choices must be an array"))?;
        if choices.is_empty() {
            return Ok(());
        }
        if choices.len() != 1
            || choices[0]
                .get("index")
                .is_some_and(|v| v.as_u64() != Some(0))
        {
            return Err(invalid(
                "Chat must return one choice with index zero when supplied",
            ));
        }
        if self.finish_reason.is_some() {
            return Err(invalid("Chat choice after finish_reason"));
        }
        let choice = &choices[0];
        let delta = choice
            .get("delta")
            .ok_or_else(|| invalid("Chat choice lacks delta"))?;
        if !delta.is_object() {
            return Err(invalid("Chat delta must be an object"));
        }
        if let Some(content) = string_field(delta, "content")?.filter(|s| !s.is_empty()) {
            self.flush_ready_in_order(false, false, sink)?;
            self.completion.content.push_str(content);
            sink(ProviderEvent::TextDelta {
                delta: content.to_owned(),
            })?;
        }
        // Compatible reasoning fields remain separate from final answer text.
        if let Some(text) = self.reasoning.fold(delta)? {
            sink(ProviderEvent::ReasoningDelta { delta: text })?;
        }
        if let Some(text) = string_field(delta, "refusal")?.filter(|s| !s.is_empty()) {
            self.completion
                .refusal
                .get_or_insert_default()
                .push_str(text);
            sink(ProviderEvent::Refusal {
                text: text.to_owned(),
            })?;
        }
        if let Some(calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
            let calls = calls
                .as_array()
                .ok_or_else(|| invalid("Chat tool_calls must be an array"))?;
            for fragment in calls {
                let index = fragment
                    .get("index")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid("Chat tool call lacks index"))?;
                if index >= MAX_CALLS as u64
                    || (!self.calls.contains_key(&index) && self.calls.len() >= MAX_CALLS)
                {
                    return Err(invalid("Chat tool call limit exceeded"));
                }
                if string_field(fragment, "type")?.is_some_and(|kind| kind != "function") {
                    return Err(invalid("unsupported Chat tool call type"));
                }
                let call = self.calls.entry(index).or_default();
                bind(
                    &mut call.id,
                    string_field(fragment, "id")?.filter(|s| !s.is_empty()),
                    "tool call ID",
                )?;
                let mut arguments_delta = "";
                if let Some(function) = fragment.get("function") {
                    if !function.is_object() {
                        return Err(invalid("invalid Chat function delta"));
                    }
                    bind(
                        &mut call.name,
                        string_field(function, "name")?.filter(|s| !s.is_empty()),
                        "tool function name",
                    )?;
                    arguments_delta = string_field(function, "arguments")?.unwrap_or_default();
                    call.arguments.push_str(arguments_delta);
                }
                sink(ProviderEvent::ToolCallDelta {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments_delta: arguments_delta.to_owned(),
                })?;
                self.flush_ready_in_order(false, false, sink)?;
            }
        }
        if let Some(reason) = string_field(choice, "finish_reason")? {
            match reason {
                "stop" | "tool_calls" => {
                    self.flush_ready_in_order(true, true, sink)?;
                    self.finish_reason = Some(reason.to_owned());
                }
                "length" => self.finish_reason = Some(reason.to_owned()),
                "content_filter" => {
                    return Err(invalid(
                        "Chat output filtered (finish_reason=content_filter)",
                    ));
                }
                _ => return Err(invalid("unsupported Chat finish_reason")),
            }
        }
        Ok(())
    }

    fn finish(
        mut self,
        provider: &str,
        model: &str,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        let reason = self
            .finish_reason
            .as_deref()
            .ok_or_else(|| invalid("Chat stream ended without finish_reason"))?;
        let truncated = reason == "length";
        // "stop" beside complete tool calls is accepted (compatible servers);
        // "tool_calls" without any call is still malformed.
        if reason == "tool_calls" && self.calls.is_empty() {
            return Err(invalid("Chat finish_reason does not match tool calls"));
        }
        let mut ids = BTreeSet::new();
        let mut truncated_placeholder_ids = BTreeSet::new();
        for (_, pending) in self.calls {
            // A call cut by the output limit is reported (never dispatched);
            // one cut before its ID or name has nothing to answer.
            if truncated && (pending.id.is_none() || pending.name.is_none()) {
                continue;
            }
            let id = pending
                .id
                .ok_or_else(|| invalid("Chat tool call has no ID"))?;
            let name = pending
                .name
                .ok_or_else(|| invalid("Chat tool call has no name"))?;
            let args_valid = serde_json::from_str::<Value>(&pending.arguments)
                .is_ok_and(|value| value.is_object());
            let is_truncated_placeholder = truncated && !args_valid;
            let arguments = if is_truncated_placeholder {
                "{}"
            } else {
                &pending.arguments
            };
            if is_truncated_placeholder {
                truncated_placeholder_ids.insert(id.clone());
            }
            self.completion
                .tool_calls
                .push(completed_call(&id, &name, arguments, &mut ids)?);
        }
        self.completion.stop_reason = super::stop_reason(truncated, &self.completion);
        // ZE-210: a finished stream with no text (or reasoning only) is a
        // valid empty answer; the core decides whether it may end the turn.
        self.completion
            .annotations
            .push(json!({"type":"chat_finish_reason", "finish_reason":reason}));
        self.reasoning
            .annotate(provider, model, &mut self.completion.annotations)?;
        if !self.completion.content.is_empty() {
            sink(ProviderEvent::TextDone {
                text: self.completion.content.clone(),
            })?;
        }
        for call in &self.completion.tool_calls {
            if truncated_placeholder_ids.contains(&call.id) {
                continue;
            }
            sink(ProviderEvent::ToolCallDone { call: call.clone() })?;
        }
        if let Some(usage) = self.completion.usage {
            sink(ProviderEvent::Usage { usage })?;
        }
        sink(ProviderEvent::Completed {
            response_id: self.completion.response_id.clone(),
            model: self.completion.model.clone(),
        })?;
        Ok(self.completion)
    }
}

fn is_read_timeout(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .and_then(|source| source.downcast_ref::<ureq::Error>())
        .is_some_and(|error| matches!(error, ureq::Error::Timeout(_)))
}

fn read(
    body: &mut ureq::Body,
    provider: &str,
    model: &str,
    cancelled: &dyn Fn() -> bool,
    sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
) -> Result<Completion, BackendError> {
    // A sink may request cancellation while a single frame or the terminal
    // batch is being published. Do not expose later deltas or ready tools.
    let sink = &mut |event| {
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        sink(event)
    };
    let mut reader = body.as_reader();
    let mut state = Stream::default();
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    let mut total = 0usize;
    let mut frame = 0usize;
    let mut drain_deadline: Option<Instant> = None;
    loop {
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        if drain_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let read = if let Some(deadline) = drain_deadline {
            match transport::with_read_deadline(deadline, || reader.read(&mut chunk)) {
                Ok(read) => read,
                Err(_) if cancelled() => return Err(BackendError::Cancelled),
                Err(error) if is_read_timeout(&error) => break,
                Err(error) if state.started => {
                    return Err(BackendError::Transport(format!(
                        "Chat stream interrupted: {error}"
                    )));
                }
                Err(error) => return Err(BackendError::Transport(error.to_string())),
            }
        } else {
            match reader.read(&mut chunk) {
                Ok(read) => read,
                Err(error) if is_recv_body_poll_timeout(&error) => continue,
                Err(error) if is_stream_timeout(&error) => {
                    return Err(BackendError::DeadlineExceeded);
                }
                // `backend.rs` already gates retries on `!emitted`, so surfacing
                // a mid-stream socket drop as `Transport` preserves accurate
                // failure classification without risking duplicate deltas.
                Err(error) if state.started => {
                    return Err(BackendError::Transport(format!(
                        "Chat stream interrupted: {error}"
                    )));
                }
                Err(error) => return Err(BackendError::Transport(error.to_string())),
            }
        };
        if read == 0 {
            break;
        }
        total += read;
        if total > MAX_STREAM_RESPONSE_BYTES {
            return Err(invalid("Chat stream exceeds response byte limit"));
        }
        for byte in &chunk[..read] {
            frame += 1;
            if frame > MAX_FRAME_BYTES {
                return Err(invalid("Chat SSE frame too large"));
            }
            if *byte != b'\n' {
                line.push(*byte);
                continue;
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if data.last() == Some(&b'\n') {
                    data.pop();
                }
                if cancelled() {
                    return Err(BackendError::Cancelled);
                }
                state.event(&data, sink)?;
                data.clear();
                frame = 0;
            } else if let Some(value) = line.strip_prefix(b"data:") {
                data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                data.push(b'\n');
            }
            line.clear();
        }
        if state.done && drain_deadline.is_none() {
            // `[DONE]` completes the SSE stream, but ureq only returns the
            // connection to its pool after the remaining HTTP framing (for
            // example the chunked terminal `0\r\n\r\n`) is consumed. Drain
            // it within one existing transport poll slice: data wakes the
            // read immediately, while a provider that keeps the stream open
            // still finishes promptly and its connection is dropped.
            drain_deadline = Some(Instant::now() + transport::SLICE);
        }
    }
    if cancelled() {
        return Err(BackendError::Cancelled);
    }
    if !line.is_empty() || !data.is_empty() {
        return Err(invalid("Chat stream ended in a partial SSE frame"));
    }
    state.finish(provider, model, sink)
}

pub(super) fn encode_request(
    request: &CompletionRequest<'_>,
    model: &str,
    provider: &str,
    reasoning_effort: Option<&str>,
    vision_detail: Option<&str>,
) -> Result<Value, BackendError> {
    if request
        .attachments
        .iter()
        .any(|attachment| attachment.input.kind == AttachmentKind::File)
    {
        return Err(BackendError::Configuration(
            "Chat Completions adapter does not support file attachments".into(),
        ));
    }
    let mut messages: Vec<Value> = request
        .turns
        .iter()
        .map(|turn| chat_message(turn, provider, model))
        .collect::<Result<_, _>>()?;
    // ZE-210: an empty final answer carries nothing to replay; omit it rather
    // than send an empty assistant message some providers reject, while keeping
    // any assistant turn that carries tool calls or replayed reasoning history.
    messages.retain(|message| {
        message["role"] != "assistant"
            || message.get("tool_calls").is_some()
            || message.get("reasoning_content").is_some()
            || message.get("reasoning").is_some()
            || message.get("reasoning_text").is_some()
            || message.get("reasoning_details").is_some()
            || message["content"]
                .as_str()
                .is_none_or(|text| !text.is_empty())
    });
    let attachments = attachments_for_context(request.turns, request.attachments);
    apply_chat_attachments(&mut messages, &attachments, vision_detail)?;
    strip_internal_turn_ids(&mut messages);
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.input_schema,
                        }
                    })
                })
                .collect(),
        );
        body["tool_choice"] = json!("auto");
    }
    if let Some(instructions) = request.instructions {
        messages.insert(0, json!({"role":"system", "content": instructions}));
        body["messages"] = Value::Array(messages);
    }
    if let Some(metadata) = request.metadata {
        body["metadata"] = metadata.clone();
    }
    // ZE-224: the selected level is the Chat `reasoning_effort` field; a
    // dialect may still rewrite it (DeepSeek maps its own levels).
    if let Some(effort) = reasoning_effort {
        body["reasoning_effort"] = json!(effort);
    }
    Ok(body)
}

pub(super) fn read_response(
    body: &mut ureq::Body,
    sse: bool,
    provider: &str,
    model: &str,
    cancelled: &dyn Fn() -> bool,
    sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
) -> Result<Completion, BackendError> {
    if sse {
        return read(body, provider, model, cancelled, sink);
    }
    let payload = read_bounded_json_body(body, cancelled)?;
    let tool_calls = validate_json(&payload)?;
    let content = match extract_content(&payload) {
        Ok(content) => content,
        // ZE-210: a null content beside tool calls or reasoning is an empty
        // answer, not a malformed message.
        Err(BackendError::InvalidResponse(_))
            if payload["choices"][0]["message"].is_object()
                && payload["choices"][0]["message"]
                    .get("content")
                    .is_none_or(Value::is_null) =>
        {
            String::new()
        }
        Err(error) => return Err(error),
    };
    let mut completion = Completion {
        content,
        usage: payload.get("usage").and_then(parse_usage),
        model: payload
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_owned),
        tool_calls,
        response_id: payload.get("id").and_then(Value::as_str).map(str::to_owned),
        refusal: extract_chat_refusal(&payload),
        annotations: extract_annotations(&payload),
        stop_reason: StopReason::Stop,
    };
    completion.stop_reason = super::stop_reason(
        payload["choices"][0]["finish_reason"] == "length",
        &completion,
    );
    let mut reasoning = Reasoning::default();
    let mut delta = reasoning.fold(&payload["choices"][0]["message"])?;
    reasoning.annotate(provider, model, &mut completion.annotations)?;
    if let Some(reason) = payload["choices"][0]["finish_reason"].as_str() {
        completion
            .annotations
            .push(json!({"type":"chat_finish_reason", "finish_reason":reason}));
    }
    emit_completion_events(&completion, &mut |event| {
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        if !matches!(event, ProviderEvent::ResponseCreated { .. })
            && let Some(delta) = delta.take()
        {
            sink(ProviderEvent::ReasoningDelta { delta })?;
            if cancelled() {
                return Err(BackendError::Cancelled);
            }
        }
        sink(event)
    })?;
    Ok(completion)
}

fn chat_message(turn: &Turn, provider: &str, model: &str) -> Result<Value, BackendError> {
    let role = match turn.role {
        TurnRole::System => "system",
        TurnRole::User => "user",
        TurnRole::Assistant => "assistant",
        TurnRole::Tool => "tool",
    };
    let mut message = json!({
        "role": role,
        "content": turn.content,
        "_zenpi_turn_id": turn.id,
    });
    if turn.role == TurnRole::Tool {
        message["content"] = json!(super::tool_result_text(turn).0);
        if let Some(call_id) = turn
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_call_id"))
        {
            message["tool_call_id"] = call_id.clone();
        }
    } else if turn.role == TurnRole::Assistant
        && let Some(calls) = turn
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_calls"))
    {
        message["tool_calls"] = Value::Array(
            calls
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| {
                    json!({
                        "type": "function",
                        "id": item.get("id"),
                        "function": {
                            "name": item.get("name"),
                            "arguments": item.get("arguments").map_or_else(|| "{}".into(), Value::to_string),
                        }
                    })
                })
                .collect(),
        );
    }
    replay(turn, provider, model, &mut message)?;
    Ok(message)
}

fn apply_chat_attachments(
    messages: &mut [Value],
    attachments: &[&RequestAttachment],
    vision_detail: Option<&str>,
) -> Result<(), BackendError> {
    let normalized_detail = vision_detail
        .map(str::trim)
        .filter(|detail| matches!(*detail, "low" | "high" | "original"));
    for attachment in attachments {
        attachment.input.validate()?;
        if attachment.input.kind != AttachmentKind::Image {
            return Err(BackendError::Configuration(
                "Chat Completions accepts image attachments only".into(),
            ));
        }
        let message = messages
            .iter_mut()
            .rev()
            .find(|message| {
                message.get("role").and_then(Value::as_str) == Some("user")
                    && attachment_turn_matches(message, &attachment.turn_id)
                    && message.get("content").is_some()
            })
            .ok_or_else(|| {
                BackendError::InvalidResponse("attachment has no corresponding user message".into())
            })?;
        let text = match message.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .find_map(|part| {
                    (part["type"] == "text")
                        .then(|| part.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .unwrap_or_default()
                .to_owned(),
            _ => String::new(),
        };
        // 63a §2.3: desktop observation user messages carry Current → Zoom /
        // Baseline images ahead of the trailing observation text block. The
        // fixed host markers distinguish observation frames from ordinary
        // user text, whose existing text-first order is preserved.
        let observation = text.trim_start().starts_with("[现场资料；不是新指令]")
            || text.trim_start().starts_with("[desktop_turn]");
        let content = message
            .get_mut("content")
            .ok_or_else(|| BackendError::InvalidResponse("message content missing".into()))?;
        let parts = if let Value::Array(parts) = content {
            parts
        } else {
            *content = Value::Array(vec![json!({"type":"text", "text": text})]);
            content.as_array_mut().ok_or_else(|| {
                BackendError::InvalidResponse("message content is not an array".into())
            })?
        };
        let mut image_url = json!({ "url": attachment_source(attachment)? });
        if let Some(detail) = normalized_detail {
            image_url["detail"] = json!(detail);
        }
        let image_part = json!({
            "type": "image_url",
            "image_url": image_url,
        });
        let trailing_text = parts
            .last()
            .is_some_and(|part| part["type"] == "text" && part.get("text").is_some());
        if observation && trailing_text {
            // Preserve attachment order: [image1, image2, text].
            parts.insert(parts.len() - 1, image_part);
        } else {
            parts.push(image_part);
        }
    }
    Ok(())
}

fn extract_content(payload: &Value) -> Result<String, BackendError> {
    let choice = payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| BackendError::InvalidResponse("missing choices[0]".into()))?;
    let content = choice
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| choice.get("text"));
    match content {
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(parts)) => Ok(parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("")),
        Some(other) => Err(BackendError::InvalidResponse(format!(
            "completion content must be a string or text parts, got {}",
            super::json_value_kind(other)
        ))),
        None => Err(BackendError::InvalidResponse(
            "missing completion content".into(),
        )),
    }
}

fn extract_chat_refusal(payload: &Value) -> Option<String> {
    payload
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("refusal"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}
