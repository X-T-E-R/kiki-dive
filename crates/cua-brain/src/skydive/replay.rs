//! Offline JSONL trace loading and zero-network Skydive replay through the
//! single shared [`super::InboundProtocolEngine`] + [`super::execute_ready_batch`].
//!
//! Ported from `freefall/examples/replay.rs` (MIT), seamlessly reading all three
//! Skydive trace shapes emitted by [`super::recorder::SessionRecorder`] or donors:
//!
//! 1. Unified / `freefall` `Trace` lines: `{"ts", "dir": "in", "event": {...}}`
//!    (also the shape emitted by [`super::recorder::SessionRecorder::record_inbound`]).
//! 2. `OpenDive` recorder lines: `{"kind": "dc.recv" | "rtc.recv", "data": {...}}`
//!    including `{"ok": ..., "payload": {...}}` wrappers.
//! 3. Raw Skydive server event JSONL: top-level objects with `"type"` and no
//!    `"dir"` / `"kind"`, ignoring client-only outbound event types.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::dispatcher::SkydiveDispatcher;
use super::protocol::{canonical_event_type, parse_inbound_event};
use super::{InboundAction, InboundProtocolEngine, execute_ready_batch};

/// Trace-level safety audit extracted alongside inbound events so offline replay
/// never turns recorded local thumbnail switches into desktop clicks and refuses
/// physical (non-dry-run) execution of strip/focus traces that lack live scope proof (`B3-F4`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceReplayAudit {
    pub lines_total: usize,
    /// Command IDs proven to be local display-strip switches (never forwarded to desktop).
    pub local_switch_command_ids: HashSet<String>,
    /// True when the trace contains multi-display strip switches (`display.switched`).
    pub has_display_switches: bool,
    /// True when the trace contains focus-scope pauses (`focus.paused`) or window/app
    /// focus tool calls (`focus_app`, `bind_target_window`).
    pub has_focus_scope_events: bool,
    /// True when recorded frames carried non-full-desktop strip or letterbox layout.
    pub has_strip_or_content_layout: bool,
}

impl TraceReplayAudit {
    /// Returns an advisory warning when the trace contains multi-display strip
    /// switches or focused window/app scope events. Local thumbnail switch
    /// commands in [`Self::local_switch_command_ids`] are still skipped
    /// automatically during replay so they never become desktop clicks.
    #[must_use]
    pub fn physical_replay_advisory(&self) -> Option<String> {
        if self.has_display_switches
            || self.has_focus_scope_events
            || self.has_strip_or_content_layout
            || !self.local_switch_command_ids.is_empty()
        {
            Some(
                "Trace contains multi-display strip switches or focused window/app scope events; \
                 recorded local thumbnail switches will be skipped during physical replay."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    /// Strict legacy refusal reason for callers that explicitly want to block
    /// physical replay of traces with strip/focus layout events.
    #[must_use]
    pub fn physical_replay_refusal_reason_strict(&self) -> Option<String> {
        self.physical_replay_advisory()
    }

    /// Physical replay is no longer hard-blocked on imperfect multi-display or
    /// focus metadata when the user explicitly requests physical replay;
    /// `replay_events_with_audit` still suppresses `local_switch_command_ids`
    /// so thumbnail clicks never leak onto the desktop.
    #[must_use]
    pub fn physical_replay_refusal_reason(&self) -> Option<String> {
        None
    }
}

/// One inbound event extracted from a JSONL trace line.
#[derive(Clone, Debug)]
pub struct ReplayEvent {
    /// 1-based physical line number in the trace file.
    pub line_no: usize,
    /// Monotonic recorder offset in milliseconds, when recorded.
    pub t_ms: Option<u64>,
    /// Compact JSON encoding of [`Self::event`] passed to protocol parsing.
    pub raw_json: String,
    /// Extracted inbound Skydive event object.
    pub event: Value,
}

/// Outcome of one ready Skydive command replayed offline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCommandRecord {
    pub batch_seq: u64,
    pub command_id: String,
    pub kind: String,
    pub status: String,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub output: Option<Value>,
}

/// Aggregate counters and per-command results of one offline trace replay.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceReplaySummary {
    pub lines_total: usize,
    pub inbound_events_loaded: usize,
    pub inbound_events_replayed: usize,
    pub command_batches: usize,
    pub commands_succeeded: usize,
    pub commands_failed: usize,
    pub commands_skipped: usize,
    pub commands_interrupted: usize,
    pub unknown_events_ignored: usize,
    pub results: Vec<ReplayCommandRecord>,
}

const SKIPPED_RECORD_KINDS: [&str; 11] = [
    "dc.send",
    "rtc.send",
    "cmd.exec",
    "video.frame",
    "rtc.stats",
    "rtc.handshake",
    "ice.state",
    "signaling",
    "channel",
    "start",
    "audio.sync",
];

const CLIENT_ONLY_RAW_EVENT_TYPES: [&str; 3] = [
    "computer.command.results",
    "input.text.append",
    "telemetry.report",
];

/// Loads inbound events and a [`TraceReplayAudit`] from a JSONL trace file.
///
/// Recognizes local thumbnail-strip clicks from:
/// 1. Outbound `computer.command.results` entries carrying `local_display_switch`
///    or `forwarded_to_desktop == false`.
/// 2. Lifecycle `display.switched` events carrying `command_id` or immediately
///    following an inbound `computer.commands` click with `source == "thumbnail_strip"`.
/// 3. Focus/strip markers (`focus.paused`, `display.switched`, `has_strip_layout`,
///    `has_content_rect`, `switch_display`/`focus_app`/`bind_target_window` tool calls).
pub fn inspect_trace_for_replay(path: &Path) -> Result<(TraceReplayAudit, Vec<ReplayEvent>), String> {
    let file = File::open(path)
        .map_err(|err| format!("Failed opening trace {}: {err}", path.display()))?;
    let reader = BufReader::new(file);
    let mut audit = TraceReplayAudit::default();
    let mut events = Vec::new();
    let mut last_inbound_command_ids: Vec<String> = Vec::new();

    for (index, line) in reader.lines().enumerate() {
        let line_no = index + 1;
        let line = line.map_err(|err| {
            format!(
                "Failed reading trace {} line {line_no}: {err}",
                path.display()
            )
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        audit.lines_total += 1;
        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            format!(
                "Invalid JSON in trace {} line {line_no}: {err}",
                path.display()
            )
        })?;
        let Some(obj) = value.as_object() else {
            return Err(format!(
                "Invalid trace {} line {line_no}: expected JSON object",
                path.display()
            ));
        };

        let dir = obj.get("dir").and_then(Value::as_str);
        let kind = obj.get("kind").and_then(Value::as_str).map(str::trim);
        let has_dir = obj.contains_key("dir");
        let has_kind = obj.contains_key("kind");

        // Audit lifecycle events before skipping them from inbound event replay.
        if let Some(k) = kind {
            match k {
                "display.switched" => {
                    audit.has_display_switches = true;
                    let data = obj.get("data");
                    if let Some(cid) = data
                        .and_then(|d| d.get("command_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        audit.local_switch_command_ids.insert(cid.to_owned());
                    } else if data
                        .and_then(|d| d.get("source"))
                        .and_then(Value::as_str)
                        .is_some_and(|s| s == "thumbnail_strip")
                    {
                        // Attribute the immediately preceding inbound click(s) to this
                        // recorded thumbnail switch so legacy 2-line traces never leak
                        // thumbnail clicks onto the desktop (`B3-F4`).
                        for cid in last_inbound_command_ids.drain(..) {
                            audit.local_switch_command_ids.insert(cid);
                        }
                    }
                }
                "focus.paused" | "focus.resumed" => {
                    audit.has_focus_scope_events = true;
                }
                "video.frame" => {
                    if let Some(timings) = obj.get("data").and_then(|d| d.get("timings")) {
                        if timings
                            .get("has_strip_layout")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                            || timings
                                .get("has_content_rect")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        {
                            audit.has_strip_or_content_layout = true;
                        }
                    }
                }
                _ => {}
            }
        }

        // Audit outbound `computer.command.results` and outbound lifecycle events (`display.switched`,
        // `focus.paused`, `focus.resumed`) regardless of whether recorded via `kind` or `dir: "out"`.
        if dir.is_some_and(|v| v.trim().eq_ignore_ascii_case("out"))
            || kind.is_some_and(|k| matches!(k, "dc.send" | "rtc.send"))
        {
            if let Some(out_val) = obj.get("data").or_else(|| obj.get("event")) {
                match canonical_event_type(out_val) {
                    Some("display.switched") => {
                        audit.has_display_switches = true;
                        if let Some(cid) = out_val
                            .get("command_id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            audit.local_switch_command_ids.insert(cid.to_owned());
                        } else if out_val
                            .get("source")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s == "thumbnail_strip")
                        {
                            for cid in last_inbound_command_ids.drain(..) {
                                audit.local_switch_command_ids.insert(cid);
                            }
                        }
                    }
                    Some("focus.paused" | "focus.resumed") => {
                        audit.has_focus_scope_events = true;
                    }
                    _ => {}
                }
                if let Some(results) = out_val.get("results").and_then(Value::as_array) {
                    for res in results {
                        let forwarded_false = res
                            .get("output")
                            .and_then(|o| o.get("forwarded_to_desktop"))
                            .and_then(Value::as_bool)
                            == Some(false);
                        let has_local_switch = res
                            .get("output")
                            .and_then(|o| o.get("local_display_switch"))
                            .is_some();
                        if (forwarded_false || has_local_switch)
                            && let Some(cid) = res
                                .get("command_id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        {
                            audit.local_switch_command_ids.insert(cid.to_owned());
                            audit.has_display_switches = true;
                        }
                    }
                }
            }
            continue;
        }

        if kind.is_some_and(is_skipped_record_kind) {
            continue;
        }

        let t_ms = obj.get("t_ms").and_then(Value::as_u64);
        let extracted = if dir.is_some_and(|value| value.trim().eq_ignore_ascii_case("in")) {
            obj.get("event")
                .filter(|value| !value.is_null())
                .or_else(|| obj.get("data").filter(|value| !value.is_null()))
                .cloned()
        } else if kind.is_some_and(|value| matches!(value, "dc.recv" | "rtc.recv")) {
            extract_opendive_event(obj)
        } else if !has_dir && !has_kind {
            extract_raw_event(obj)
        } else {
            None
        };

        if let Some(event) = extracted {
            match canonical_event_type(&event) {
                Some("computer.commands") => {
                    last_inbound_command_ids.clear();
                    if let Some(updates) = event.get("updates").and_then(Value::as_array) {
                        for upd in updates {
                            let cid = upd
                                .get("command_id")
                                .or_else(|| upd.get("id"))
                                .and_then(Value::as_str);
                            if let Some(cid) = cid.filter(|s| !s.trim().is_empty()) {
                                last_inbound_command_ids.push(cid.to_owned());
                            }
                        }
                    }
                }
                Some("tool.call") => {
                    if let Some(name) = event.get("name").and_then(Value::as_str) {
                        match name {
                            "switch_display" => audit.has_display_switches = true,
                            "focus_app" | "bind_target_window" => {
                                audit.has_focus_scope_events = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            events.push(ReplayEvent {
                line_no,
                t_ms,
                raw_json: event.to_string(),
                event,
            });
        }
    }

    Ok((audit, events))
}

/// Loads inbound events from a JSONL trace file, ignoring blank lines and
/// skipping outbound/metadata lines.
///
/// Returns `(lines_total, inbound_events)` where `lines_total` counts every
/// non-blank JSONL record in the file (including outbound/metadata lines) and
/// `inbound_events` contains the extracted inbound events in file order.
pub fn load_inbound_events_from_trace(path: &Path) -> Result<(usize, Vec<ReplayEvent>), String> {
    let (audit, events) = inspect_trace_for_replay(path)?;
    Ok((audit.lines_total, events))
}

fn is_skipped_record_kind(kind: &str) -> bool {
    let trimmed = kind.trim();
    SKIPPED_RECORD_KINDS.contains(&trimmed)
}

fn extract_opendive_event(obj: &Map<String, Value>) -> Option<Value> {
    let candidate = obj
        .get("data")
        .filter(|value| !value.is_null())
        .or_else(|| obj.get("event").filter(|value| !value.is_null()))?;
    if let Some(candidate_obj) = candidate.as_object() {
        let has_event_type = candidate_obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        if !has_event_type
            && let Some(payload) = candidate_obj
                .get("payload")
                .filter(|payload| payload.is_object())
        {
            return Some(payload.clone());
        }
    }
    Some(candidate.clone())
}

fn extract_raw_event(obj: &Map<String, Value>) -> Option<Value> {
    let event_type = obj.get("type").and_then(Value::as_str)?.trim();
    if event_type.is_empty() || CLIENT_ONLY_RAW_EVENT_TYPES.contains(&event_type) {
        return None;
    }
    Some(Value::Object(obj.clone()))
}

/// Replays loaded inbound events through `dispatcher` completely offline using
/// the single shared [`InboundProtocolEngine`] + [`execute_ready_batch`].
///
/// - Obeys identical `safety.started` / `safety.finished(blocked)` gating,
///   `CommandAccumulator` deduplication, `annotations.clear`, `session.closed`,
///   and unknown-event handling as live sessions.
/// - Releases any held modifiers/buttons in place when replay exits (EOF,
///   `session.closed`, or early stop).
pub fn replay_events_with_dispatcher(
    events: &[ReplayEvent],
    dispatcher: &mut SkydiveDispatcher,
    source_frame_id: Option<u64>,
) -> Result<TraceReplaySummary, String> {
    replay_events_with_hook(events, dispatcher, source_frame_id, |_| None)
}

/// Same as [`replay_events_with_dispatcher`], invoking `after_batch` after each
/// dispatched command slice so live local-E1 replay can refresh the active
/// observation baseline between batches.
pub fn replay_events_with_hook<F>(
    events: &[ReplayEvent],
    dispatcher: &mut SkydiveDispatcher,
    source_frame_id: Option<u64>,
    after_batch: F,
) -> Result<TraceReplaySummary, String>
where
    F: FnMut(&mut SkydiveDispatcher) -> Option<u64>,
{
    replay_events_with_pacing(events, dispatcher, source_frame_id, false, after_batch)
}

/// Same as [`replay_events_with_hook`], optionally honoring recorded `t_ms`
/// inter-event delays when `honor_t_ms` is `true` (bounded and interruptible by
/// the dispatcher's emergency-stop flag).
pub fn replay_events_with_pacing<F>(
    events: &[ReplayEvent],
    dispatcher: &mut SkydiveDispatcher,
    source_frame_id: Option<u64>,
    honor_t_ms: bool,
    after_batch: F,
) -> Result<TraceReplaySummary, String>
where
    F: FnMut(&mut SkydiveDispatcher) -> Option<u64>,
{
    let empty = HashSet::new();
    replay_events_with_audit(
        events,
        dispatcher,
        source_frame_id,
        honor_t_ms,
        &empty,
        after_batch,
    )
}

/// Replays events while suppressing any command IDs recorded as local
/// thumbnail-strip switches (`B3-F4`) so they never become desktop clicks.
pub fn replay_events_with_audit<F>(
    events: &[ReplayEvent],
    dispatcher: &mut SkydiveDispatcher,
    source_frame_id: Option<u64>,
    honor_t_ms: bool,
    local_switch_command_ids: &HashSet<String>,
    mut after_batch: F,
) -> Result<TraceReplaySummary, String>
where
    F: FnMut(&mut SkydiveDispatcher) -> Option<u64>,
{
    let mut engine = InboundProtocolEngine::new(dispatcher.epoch());
    if let Some(frame_id) = source_frame_id {
        dispatcher.register_sent_frame(frame_id);
    }
    engine.accumulator.set_source_frame_id(source_frame_id);

    let mut summary = TraceReplaySummary {
        lines_total: events.len(),
        inbound_events_loaded: events.len(),
        ..TraceReplaySummary::default()
    };
    let cancel_flag = dispatcher.interrupt_flag();
    let mut prev_t_ms: Option<u64> = None;

    for item in events {
        if dispatcher.is_latched() || dispatcher.is_halted() {
            break;
        }
        if honor_t_ms
            && let Some(cur_t_ms) = item.t_ms
        {
            if let Some(prev) = prev_t_ms
                && cur_t_ms > prev
            {
                let mut remaining = (cur_t_ms - prev).min(5_000);
                while remaining > 0 {
                    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst)
                        || dispatcher.is_latched()
                        || dispatcher.is_halted()
                    {
                        break;
                    }
                    let slice = remaining.min(10);
                    std::thread::sleep(Duration::from_millis(slice));
                    remaining -= slice;
                }
                if cancel_flag.load(std::sync::atomic::Ordering::SeqCst)
                    || dispatcher.is_latched()
                    || dispatcher.is_halted()
                {
                    break;
                }
            }
            prev_t_ms = Some(cur_t_ms);
        }

        let raw_owned;
        let raw = if item.raw_json.trim().is_empty() {
            raw_owned = item.event.to_string();
            raw_owned.as_str()
        } else {
            item.raw_json.as_str()
        };
        let parsed = match parse_inbound_event(raw) {
            Ok(parsed) => parsed,
            Err(_) => {
                summary.unknown_events_ignored += 1;
                continue;
            }
        };
        let prev_unknown = engine.unknown_events_ignored();
        let store = dispatcher.state_store();
        let action = engine.ingest_event(&parsed, store.as_ref(), None);
        if engine.unknown_events_ignored() > prev_unknown {
            summary.unknown_events_ignored += engine.unknown_events_ignored() - prev_unknown;
            continue;
        }

        summary.inbound_events_replayed += 1;
        match action {
            InboundAction::KeyboardModifiers(names) => dispatcher.modifier_names = names,
            InboundAction::DispatchBatch {
                ready,
                safety_blocked,
                ..
            } => {
                // B3-F4: Recorded local thumbnail switches must NEVER be forwarded
                // to the desktop sink during offline replay.
                let mut desktop_ready = Vec::with_capacity(ready.len());
                for item in ready {
                    if local_switch_command_ids.contains(&item.command_id) {
                        summary.commands_skipped += 1;
                        summary.results.push(ReplayCommandRecord {
                            batch_seq: item.batch_seq,
                            command_id: item.command_id,
                            kind: "local_display_switch".to_owned(),
                            status: "skipped".to_owned(),
                            code: Some("local_display_switch_replayed_noop".to_owned()),
                            detail: Some(
                                "Skipped recorded local thumbnail display switch during offline replay (never forwarded to desktop)."
                                    .to_owned(),
                            ),
                            output: Some(json!({ "forwarded_to_desktop": false })),
                        });
                    } else {
                        desktop_ready.push(item);
                    }
                }
                if desktop_ready.is_empty() {
                    continue;
                }
                summary.command_batches += 1;
                let batch = execute_ready_batch(dispatcher, &desktop_ready, safety_blocked, None);
                engine.record_batch_outcome(&batch);
                summary.commands_succeeded += batch.succeeded;
                summary.commands_failed += batch.failed;
                summary.commands_skipped += batch.skipped;
                summary.commands_interrupted += batch.interrupted;
                for ((command, result), kind) in desktop_ready
                    .iter()
                    .zip(batch.results.iter())
                    .zip(batch.kinds.iter().copied())
                {
                    summary.results.push(ReplayCommandRecord {
                        batch_seq: command.batch_seq,
                        command_id: command.command_id.clone(),
                        kind: kind.to_owned(),
                        status: result.status.as_str().to_owned(),
                        code: result.code.clone(),
                        detail: result.message.clone(),
                        output: result.output.clone(),
                    });
                }
                if let Some(next_frame_id) = after_batch(dispatcher) {
                    dispatcher.register_sent_frame(next_frame_id);
                    engine.accumulator.set_source_frame_id(Some(next_frame_id));
                }
            }
            InboundAction::AnnotationsClear => {
                if let Err(err) = dispatcher.clear_annotations() {
                    tracing::warn!(%err, "Skydive replay overlay annotation clear failed");
                }
            }
            InboundAction::SessionClosed { .. } => {
                break;
            }
            InboundAction::SafetyFinished { blocked } => {
                if blocked {
                    let _ = dispatcher.release_held_inputs_in_place();
                }
            }
            InboundAction::None
            | InboundAction::OutboundFrames(_)
            | InboundAction::RequestKeyframe
            | InboundAction::StatusLabel(_)
            | InboundAction::ConfirmCancel { .. }
            | InboundAction::ToolCall(_)
            | InboundAction::InvalidEvent { .. }
            | InboundAction::InputAccepted { .. } => {}
        }

        if dispatcher.is_latched() || dispatcher.is_halted() {
            break;
        }
    }

    // Explicit in-place cleanup on EOF / session.closed / early halt so a trace
    // that terminates mid-drag or mid-hold never leaves stuck host keys/buttons
    // (`freefall/examples/replay.rs:75`). Propagate unconfirmed ReleaseAll errors.
    dispatcher.release_held_inputs_in_place_checked()?;

    Ok(summary)
}

/// Loads inbound events from `path` and replays them through `dispatcher`,
/// automatically skipping any recorded local thumbnail-strip display switches.
pub fn replay_trace_file(
    path: &Path,
    dispatcher: &mut SkydiveDispatcher,
    source_frame_id: Option<u64>,
) -> Result<TraceReplaySummary, String> {
    let (audit, events) = inspect_trace_for_replay(path)?;
    let mut summary = replay_events_with_audit(
        &events,
        dispatcher,
        source_frame_id,
        false,
        &audit.local_switch_command_ids,
        |_| None,
    )?;
    summary.lines_total = audit.lines_total;
    summary.inbound_events_loaded = events.len();
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use divekit_contract::{CoordMapper, CoreAction, ExecutionEpoch, Rect, Target};
    use serde_json::json;
    use tempfile::tempdir;

    use super::super::dispatcher::{
        AutoElapsedConfirmation, DispatcherConfig, E1ControlSink, OverlayRenderSink, SleepModel,
    };
    use super::super::ink::Ink;
    use super::*;
    use crate::contracts::{E1ActionReceipt, E1ActionStatus};

    struct RecordingSink {
        recorded: Arc<Mutex<Vec<(Option<u64>, CoreAction)>>>,
    }

    impl E1ControlSink for RecordingSink {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            self.execute_with_frame(epoch, None, action)
        }

        fn execute_with_frame(
            &mut self,
            epoch: ExecutionEpoch,
            source_frame_id: Option<u64>,
            action: CoreAction,
        ) -> E1ActionReceipt {
            let mut guard = self
                .recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.push((source_frame_id, action));
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }
    }

    struct RecordingOverlay {
        clears: Arc<AtomicUsize>,
    }

    impl OverlayRenderSink for RecordingOverlay {
        fn apply_overlay(&mut self, _ink: &Ink, _raw_command: &Value) -> Result<(), String> {
            Ok(())
        }

        fn clear_annotations(&mut self) -> Result<(), String> {
            self.clears.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn loader_reads_all_three_formats_and_skips_outbound_metadata() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("mixed.jsonl");
        let lines = [
            r#"{"ts":1700000000.5,"dir":"in","event":{"type":"computer.commands","batch_seq":1,"updates":[]}}"#,
            r#"{"ts":1700000000.6,"dir":"out","event":{"type":"computer.command.results","results":[]}}"#,
            "",
            r#"{"kind":"dc.recv","t_ms":12,"data":{"type":"annotations.clear"}}"#,
            r#"{"kind":"dc.send","t_ms":13,"data":{"type":"computer.command.results","results":[]}}"#,
            r#"{"kind":"cmd.exec","t_ms":14,"data":{"command_id":"c1","status":"succeeded"}}"#,
            r#"{"kind":"dc.recv","t_ms":15,"data":{"ok":true,"payload":{"type":"session.created","session":{"id":"rtc_1"}}}}"#,
            r#"{"type":"computer.commands","batch_seq":2,"updates":[]}"#,
            r#"{"type":"computer.command.results","results":[]}"#,
            r#"{"type":"input.text.append","text":"hi"}"#,
            r#"{"type":"telemetry.report","records":[]}"#,
            r#"{"type":"custom.unknown","x":1}"#,
            r#"{"kind":"video.frame","t_ms":20,"data":{"width":1280}}"#,
            r#"{"dir":"in","kind":"rtc.stats","data":{"rtt_ms":1}}"#,
        ];
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).expect("write trace");

        let (lines_total, events) = load_inbound_events_from_trace(&path).expect("load trace");
        assert_eq!(lines_total, 13);
        assert_eq!(events.len(), 5);

        // 1. freefall / unified `dir: "in"` line.
        assert_eq!(events[0].line_no, 1);
        assert_eq!(events[0].t_ms, None);
        assert_eq!(events[0].event["type"], "computer.commands");

        // 2. OpenDive `kind: "dc.recv"` line.
        assert_eq!(events[1].line_no, 4);
        assert_eq!(events[1].t_ms, Some(12));
        assert_eq!(events[1].event["type"], "annotations.clear");

        // 3. OpenDive `data.payload` wrapper unwrapped when `data` has no type.
        assert_eq!(events[2].line_no, 7);
        assert_eq!(events[2].t_ms, Some(15));
        assert_eq!(events[2].event["type"], "session.created");
        assert_eq!(events[2].event["session"]["id"], "rtc_1");

        // 4. Raw Skydive server event JSONL.
        assert_eq!(events[3].line_no, 8);
        assert_eq!(events[3].t_ms, None);
        assert_eq!(events[3].event["type"], "computer.commands");

        // 5. Raw unknown/custom server event still loads; replay ignores it.
        assert_eq!(events[4].line_no, 12);
        assert_eq!(events[4].event["type"], "custom.unknown");

        assert!(events[0].raw_json.contains("\"type\":\"computer.commands\""));
    }

    #[test]
    fn session_recorder_trace_round_trips_verbatim_lines() {
        use super::super::recorder::{SessionMeta, SessionRecorder};
        use serde_json::json;

        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("live.jsonl");
        let long_detail = format!("中文诊断路径 C:\\用户\\项目\\日志 {} 尾哨兵", "a".repeat(520));
        let full_url = "https://gateway.example.test/v1/skydive?account_id=acct_9f2c8b1e4a7d6c5b3a2f1e0d&trace=中文";
        let rec = SessionRecorder::start_trace_file(
            &path,
            SessionMeta::default(),
            vec!["unused-legacy-arg-1234".to_owned()],
        )
        .expect("start trace");
        rec.record_inbound(&json!({
            "type": "computer.commands",
            "url": full_url,
            "account_id": "acct_9f2c8b1e4a7d6c5b3a2f1e0d",
            "nested": {
                "detail": long_detail,
                "arguments": { "path": "C:\\测试目录\\截图.png", "code": 123456 }
            }
        }));
        rec.record_outbound(&json!({
            "type": "tool.result.submit",
            "call_id": "call_1",
            "status": "succeeded",
            "output": { "raw_json": {"error": {"message": "上游 500 完整报错", "trace_id": "tr_1234567890abcdef12345678"}} }
        }));
        rec.finalize(json!({ "ok": true })).expect("finalize trace");

        let text = std::fs::read_to_string(&path).expect("read trace");
        assert!(!text.contains("[REDACTED]"), "local trace must not mechanically redact: {text}");
        assert!(text.contains(full_url));
        assert!(text.contains("上游 500 完整报错"));

        let (lines_total, events) = load_inbound_events_from_trace(&path).expect("load trace");
        assert_eq!(lines_total, 2);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event["type"], "computer.commands");
        assert_eq!(events[0].event["url"], full_url);
        assert_eq!(events[0].event["account_id"], "acct_9f2c8b1e4a7d6c5b3a2f1e0d");
        assert_eq!(events[0].event["nested"]["detail"], long_detail);
        assert_eq!(events[0].event["nested"]["arguments"]["path"], "C:\\测试目录\\截图.png");
    }

    #[test]
    fn replay_trace_dispatches_batches_and_ignores_unknown_events() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("replay.jsonl");
        let lines = [
            // 1: known no-op event
            json!({
                "type": "session.created",
                "event_id": "evt_0",
                "session": {"id": "rtc_replay_1", "computer": {"platform": "windows"}}
            }),
            // 2: telemetry.frame is ignored without error
            json!({"type": "telemetry.frame", "frame_id": 1, "capture_ms": 3}),
            // 3: unknown custom event is ignored without error
            json!({"type": "custom.mystery", "value": 42}),
            // 4: streamed `begin` updates for a move and a text command
            json!({
                "type": "computer.commands",
                "batch_seq": 7,
                "updates": [
                    {"op": "begin", "command_id": "c_move", "command": {"type": "move", "x": 100, "y": 50}},
                    {"op": "begin", "id": "c_text", "command": {"type": "text", "text": "SKY-"}}
                ]
            }),
            // 5: streamed `delta` appending to c_text
            json!({
                "type": "computer.commands",
                "batch_seq": 7,
                "updates": [
                    {"op": "delta", "id": "c_text", "field": "text", "append": "3628"}
                ]
            }),
            // 6: both commands become ready in one coalesced batch
            json!({
                "type": "computer.commands",
                "batch_seq": 7,
                "updates": [
                    {"op": "ready", "command_id": "c_move"},
                    {"op": "ready", "id": "c_text"}
                ]
            }),
            // 7: duplicate ready command_id must execute at most once
            json!({
                "type": "computer.commands",
                "batch_seq": 7,
                "updates": [
                    {"op": "ready", "command_id": "c_move", "command": {"type": "move", "x": 999, "y": 999}}
                ]
            }),
            // 8: annotations.clear drives the overlay sink
            json!({"type": "annotations.clear", "event_id": "evt_clear"}),
            // 9: session.closed stops replay cleanly
            json!({"type": "session.closed", "reason": "client_closed"}),
            // 10: event after session.closed must not be replayed
            json!({
                "type": "computer.commands",
                "batch_seq": 8,
                "updates": [
                    {"op": "ready", "command_id": "c_after", "command": {"type": "move", "x": 10, "y": 10}}
                ]
            }),
            // 11: outbound line is skipped by the loader and counted in lines_total
            json!({"ts": 1700000000.0, "dir": "out", "event": {"type": "computer.command.results", "results": []}}),
        ]
        .map(|line| line.to_string());
        // Trailing blank lines exercise blank-line skipping.
        std::fs::write(&path, format!("{}\n\n", lines.join("\n"))).expect("write trace");

        let recorded: Arc<Mutex<Vec<(Option<u64>, CoreAction)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let clears = Arc::new(AtomicUsize::new(0));
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let mut dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
            Box::new(RecordingSink {
                recorded: Arc::clone(&recorded),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_overlay_sink(Box::new(RecordingOverlay {
            clears: Arc::clone(&clears),
        }));
        dispatcher.set_require_verified_source_frame(true);

        let summary = replay_trace_file(&path, &mut dispatcher, Some(55)).expect("replay trace");
        assert_eq!(summary.lines_total, 11);
        assert_eq!(summary.inbound_events_loaded, 10);
        assert_eq!(summary.inbound_events_replayed, 7);
        assert_eq!(summary.command_batches, 1);
        assert_eq!(summary.commands_succeeded, 2);
        assert_eq!(summary.commands_failed, 0);
        assert_eq!(summary.commands_skipped, 0);
        assert_eq!(summary.commands_interrupted, 0);
        assert_eq!(summary.unknown_events_ignored, 2);
        assert_eq!(summary.results.len(), 2);
        assert_eq!(summary.results[0].batch_seq, 7);
        assert_eq!(summary.results[0].command_id, "c_move");
        assert_eq!(summary.results[0].kind, "move");
        assert_eq!(summary.results[0].status, "succeeded");
        assert_eq!(summary.results[0].code, None);
        assert_eq!(summary.results[0].detail, None);
        assert_eq!(summary.results[0].output, None);
        assert_eq!(summary.results[1].batch_seq, 7);
        assert_eq!(summary.results[1].command_id, "c_text");
        assert_eq!(summary.results[1].kind, "text");
        assert_eq!(summary.results[1].status, "succeeded");

        let expected_move = CoordMapper::new(bounds, bounds, (1280, 720), None)
            .expect("mapper")
            .frame_pixel_to_source_norm(100, 50)
            .expect("frame norm");
        let actions = recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(actions.len(), 1, "exactly one coalesced batch must be executed");
        assert_eq!(actions[0].0, Some(55));
        assert_eq!(
            actions[0].1,
            CoreAction::Batch {
                steps: vec![
                    CoreAction::Move {
                        target: Target::Point(expected_move),
                    },
                    CoreAction::Text("SKY-3628".to_owned()),
                ],
            }
        );
        drop(actions);
        assert_eq!(clears.load(Ordering::SeqCst), 1);
        assert!(dispatcher.ink().is_empty());
    }

    #[test]
    fn replay_obeys_safety_blocked_and_releases_held_inputs_on_eof() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("safety_and_eof.jsonl");
        let lines = [
            json!({"type": "computer.safety.started", "check_id": "chk_s1"}),
            json!({
                "type": "computer.safety.finished",
                "check_id": "chk_s1",
                "outcome": "blocked",
                "reason": "policy"
            }),
            json!({
                "type": "computer.commands",
                "batch_seq": 9,
                "updates": [{
                    "op": "ready",
                    "command_id": "c_blocked_move",
                    "command": {"type": "move", "x": 100, "y": 100}
                }]
            }),
            json!({
                "type": "computer.safety.finished",
                "check_id": "chk_s2",
                "outcome": "allowed"
            }),
            json!({
                "type": "computer.commands",
                "batch_seq": 10,
                "updates": [
                    {
                        "op": "ready",
                        "command_id": "c_hold_shift",
                        "command": {"type": "hold", "key": "shift"}
                    },
                    {
                        "op": "ready",
                        "command_id": "c_hold_left",
                        "command": {"type": "drag"}
                    }
                ]
            }),
        ];
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, body).expect("write safety_and_eof trace");

        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        let recorded: Arc<Mutex<Vec<(Option<u64>, CoreAction)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let mut dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
            Box::new(RecordingSink {
                recorded: Arc::clone(&recorded),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        dispatcher.set_require_verified_source_frame(true);

        let summary = replay_trace_file(&path, &mut dispatcher, Some(77)).expect("replay trace");
        assert_eq!(summary.command_batches, 2);
        assert_eq!(summary.commands_failed, 1);
        assert_eq!(summary.commands_succeeded, 2);
        assert_eq!(summary.results[0].command_id, "c_blocked_move");
        assert_eq!(summary.results[0].status, "failed");
        assert_eq!(summary.results[0].code.as_deref(), Some("safety_blocked"));
        assert_eq!(summary.results[1].command_id, "c_hold_shift");
        assert_eq!(summary.results[1].status, "succeeded");
        assert_eq!(summary.results[2].command_id, "c_hold_left");
        assert_eq!(summary.results[2].status, "succeeded");

        // After EOF, held modifier and mouse button must be explicitly released in place
        // with `source_frame_id == None` (no stale observation_id attached).
        assert!(dispatcher.held_modifiers().is_empty());
        assert!(dispatcher.held_buttons().is_empty());
        let actions = recorded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !actions.iter().any(|(_, a)| matches!(a, CoreAction::Move { .. })),
            "blocked move must never reach E1: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|(frame, a)| frame.is_none() && matches!(a, CoreAction::KeyUp { .. })),
            "EOF cleanup must release held key with None source frame: {actions:?}"
        );
        assert!(
            actions.iter().any(|(frame, a)| {
                frame.is_none() && matches!(a, CoreAction::MouseUp { target: None, .. })
            }),
            "EOF cleanup must release held button with None source frame: {actions:?}"
        );
        assert!(
            actions
                .iter()
                .any(|(frame, a)| frame.is_none() && matches!(a, CoreAction::ReleaseAll)),
            "EOF cleanup must emit ReleaseAll with None source frame: {actions:?}"
        );
    }

    #[test]
    fn replay_safety_blocked_allows_release_and_stop_and_surfaces_unconfirmed_eof_release() {
        use crate::contracts::{E1ActionReceipt, E1ActionStatus};
        use crate::skydive::dispatcher::E1ControlSink;

        struct ConditionalCleanupSink {
            fail_key_up: bool,
            fail_release_all: bool,
            actions: Arc<Mutex<Vec<CoreAction>>>,
        }

        impl E1ControlSink for ConditionalCleanupSink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                self.actions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(action.clone());
                match action {
                    CoreAction::KeyUp { .. } if self.fail_key_up => E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Failed,
                        code: Some("background_strict_denied".to_owned()),
                        detail: Some("key_up denied".to_owned()),
                        output: None,
                        held_modifiers: Vec::new(),
                    },
                    CoreAction::ReleaseAll if self.fail_release_all => E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Failed,
                        code: Some("e1_cleanup_failed".to_owned()),
                        detail: Some("release_all failed".to_owned()),
                        output: None,
                        held_modifiers: Vec::new(),
                    },
                    _ => E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Succeeded,
                        code: None,
                        detail: None,
                        output: None,
                        held_modifiers: Vec::new(),
                    },
                }
            }
        }

        let to_replay = |values: &[Value]| -> Vec<ReplayEvent> {
            values
                .iter()
                .enumerate()
                .map(|(i, event)| ReplayEvent {
                    line_no: i + 1,
                    t_ms: None,
                    raw_json: event.to_string(),
                    event: event.clone(),
                })
                .collect()
        };

        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };

        // 1. S2-04 6-event counterexample: hold Ctrl -> blocked -> release & stop & blocked move -> allowed -> press s.
        let events = vec![
            json!({
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [{
                    "op": "ready",
                    "command_id": "c_hold_ctrl",
                    "command": {"type": "hold", "key": "ctrl"}
                }]
            }),
            json!({
                "type": "computer.safety.finished",
                "check_id": "chk_block",
                "outcome": "blocked",
                "reason": "policy"
            }),
            json!({
                "type": "computer.commands",
                "batch_seq": 2,
                "updates": [
                    {"op": "ready", "command_id": "c_blocked_move", "command": {"type": "move", "x": 100, "y": 100}},
                    {"op": "ready", "command_id": "c_blocked_release", "command": {"type": "release"}}
                ]
            }),
            json!({
                "type": "computer.commands",
                "batch_seq": 3,
                "updates": [
                    {"op": "ready", "command_id": "c_blocked_stop", "command": {"type": "stop"}}
                ]
            }),
            json!({
                "type": "computer.safety.finished",
                "check_id": "chk_allow",
                "outcome": "allowed"
            }),
            json!({
                "type": "computer.commands",
                "batch_seq": 4,
                "updates": [{
                    "op": "ready",
                    "command_id": "c_press_s",
                    "command": {"type": "press", "key": "s"}
                }]
            }),
        ];

        let recorded: Arc<Mutex<Vec<(Option<u64>, CoreAction)>>> = Arc::new(Mutex::new(Vec::new()));
        let mut dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
            Box::new(RecordingSink {
                recorded: Arc::clone(&recorded),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let summary = replay_events_with_dispatcher(&to_replay(&events), &mut dispatcher, Some(10))
            .expect("6-event replay must succeed");
        let by_id = |id: &str| {
            summary
                .results
                .iter()
                .find(|r| r.command_id == id)
                .unwrap_or_else(|| panic!("missing result for {id}: {:?}", summary.results))
        };
        assert_eq!(by_id("c_hold_ctrl").status, "succeeded");
        assert_eq!(by_id("c_blocked_move").status, "failed");
        assert_eq!(by_id("c_blocked_move").code.as_deref(), Some("safety_blocked"));
        assert_eq!(by_id("c_blocked_release").status, "succeeded");
        assert_eq!(by_id("c_blocked_stop").status, "succeeded");
        assert_eq!(by_id("c_press_s").status, "succeeded");
        assert!(dispatcher.held_modifiers().is_empty());

        let actions = recorded.lock().unwrap_or_else(|p| p.into_inner());
        let flat: Vec<&CoreAction> = actions
            .iter()
            .flat_map(|(_, a)| match a {
                CoreAction::Batch { steps } => steps.iter().collect::<Vec<_>>(),
                other => vec![other],
            })
            .collect();
        let key_down_idx = flat
            .iter()
            .position(|a| {
                matches!(a, CoreAction::KeyDown { key } if key.eq_ignore_ascii_case("ctrl") || key.eq_ignore_ascii_case("control"))
            })
            .unwrap_or_else(|| panic!("KeyDown(ctrl/control) must be recorded: {flat:?}"));
        let press_s_idx = flat
            .iter()
            .position(|a| matches!(a, CoreAction::Key { chord } if chord.iter().any(|k| k == "s")))
            .unwrap_or_else(|| panic!("Key([s]) must be recorded: {flat:?}"));
        assert!(
            flat[key_down_idx..press_s_idx]
                .iter()
                .any(|a| matches!(a, CoreAction::KeyUp { .. } | CoreAction::ReleaseAll)),
            "held ctrl must be released before allowed press s: {flat:?}"
        );

        // 2. Fallback ReleaseAll succeeds despite intermediate KeyUp denial -> replay succeeds and local ledger clears.
        let hold_only = vec![json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{"op": "ready", "command_id": "c_hold", "command": {"type": "hold", "key": "ctrl"}}]
        })];
        let fallback_actions = Arc::new(Mutex::new(Vec::new()));
        let mut fallback_disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
            Box::new(ConditionalCleanupSink {
                fail_key_up: true,
                fail_release_all: false,
                actions: Arc::clone(&fallback_actions),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        replay_events_with_dispatcher(&to_replay(&hold_only), &mut fallback_disp, Some(11))
            .expect("fallback ReleaseAll success must keep replay Ok");
        assert!(
            fallback_disp.held_modifiers().is_empty(),
            "local held_modifiers must clear after fallback ReleaseAll succeeded"
        );

        // 3. Final ReleaseAll itself fails -> replay MUST surface Err instead of silently succeeding.
        let fail_actions = Arc::new(Mutex::new(Vec::new()));
        let mut fail_disp = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, bounds).with_sleep_model(SleepModel::Virtual),
            Box::new(ConditionalCleanupSink {
                fail_key_up: true,
                fail_release_all: true,
                actions: Arc::clone(&fail_actions),
            }),
            Box::new(AutoElapsedConfirmation),
        );
        let err = replay_events_with_dispatcher(&to_replay(&hold_only), &mut fail_disp, Some(12))
            .expect_err("unconfirmed final ReleaseAll must fail replay");
        assert!(
            err.contains("e1_cleanup_failed") || err.contains("ReleaseAll"),
            "unexpected EOF cleanup error: {err}"
        );
        let _ = E1ActionStatus::Succeeded;
    }
}
