//! Skydive `computer.commands` stream controller and outbound delivery queue.
//!
//! Inbound batches follow the OpenDive `computer.commands` protocol
//! (`op` in `begin`/`delta`/`ready`/`cancelled`, `id` or `command_id`,
//! optional `isTaskStop`). Draft commands never receive an operation ID until
//! a `ready` update admits them. Cancelled commands leave a tombstone so late
//! packets from the same batch cannot revive them. The outbound queue keeps
//! execution receipts and stop signals lossless while preview frames are
//! droppable under backpressure.

use std::collections::{HashMap, HashSet, VecDeque};

use divekit_contract::ExecutionEpoch;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Monotonic identifier minted when a command becomes executable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OperationId(pub u64);

/// A `ready` command that was admitted for execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmittedAction {
    pub operation_id: OperationId,
    pub command_id: String,
    pub batch_seq: i64,
    pub command: Value,
    pub is_task_stop: bool,
}

/// Result of ingesting one `computer.commands` update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    /// Draft created or extended; no execution authority yet.
    Draft { command_id: String },
    /// Draft cancelled before admission.
    Cancelled { command_id: String },
    /// Command admitted with a fresh operation ID.
    Admitted(AdmittedAction),
    /// Late update for an already-cancelled command; never resurrects a draft.
    RejectedCancelled { command_id: String },
    /// Repeated `begin`/`ready`/`delta` for an already-admitted command.
    Duplicate { command_id: String },
    /// `ready`/`delta` arrived without a matching draft.
    MissingCommand { command_id: String },
    /// Unknown op or missing command ID.
    Ignored,
}

impl CommandOutcome {
    pub fn command_id(&self) -> Option<&str> {
        match self {
            Self::Draft { command_id }
            | Self::Cancelled { command_id }
            | Self::RejectedCancelled { command_id }
            | Self::Duplicate { command_id }
            | Self::MissingCommand { command_id } => Some(command_id),
            Self::Admitted(action) => Some(&action.command_id),
            Self::Ignored => None,
        }
    }
}

/// Outbound queue bounds. Preview frames are droppable; receipts and stop
/// signals are never dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamBackpressureConfig {
    pub max_total_items: usize,
    pub max_preview_frames: usize,
}

impl Default for StreamBackpressureConfig {
    fn default() -> Self {
        Self {
            max_total_items: 32,
            max_preview_frames: 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutboundStreamItem {
    PreviewFrame { frame_id: u64, payload: Vec<u8> },
    ExecutionReceipt { operation_id: OperationId, payload: Value },
    StopSignal { epoch: ExecutionEpoch, reason: String },
}

impl OutboundStreamItem {
    fn is_preview(&self) -> bool {
        matches!(self, Self::PreviewFrame { .. })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Enqueued,
    PreviewDropped,
    EvictedPreviews { count: usize },
}

const MAX_TOMBSTONES: usize = 256;
const MAX_ADMITTED_HISTORY: usize = 1024;

/// Processes inbound Skydive command batches and buffers outbound stream items.
#[derive(Clone, Debug)]
pub struct RealtimeStreamController {
    config: StreamBackpressureConfig,
    drafts: HashMap<String, Value>,
    cancelled: HashSet<String>,
    cancelled_order: VecDeque<String>,
    admitted: HashSet<String>,
    admitted_order: VecDeque<String>,
    next_operation_id: u64,
    queue: VecDeque<OutboundStreamItem>,
    dropped_previews: u64,
}

impl Default for RealtimeStreamController {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl RealtimeStreamController {
    pub fn new(config: StreamBackpressureConfig) -> Self {
        Self {
            config,
            drafts: HashMap::new(),
            cancelled: HashSet::new(),
            cancelled_order: VecDeque::new(),
            admitted: HashSet::new(),
            admitted_order: VecDeque::new(),
            next_operation_id: 0,
            queue: VecDeque::new(),
            dropped_previews: 0,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(StreamBackpressureConfig::default())
    }

    pub fn config(&self) -> StreamBackpressureConfig {
        self.config
    }

    /// Ingest a full `computer.commands` message and its ordered `updates`.
    pub fn ingest_commands_message(&mut self, message: &Value) -> Vec<CommandOutcome> {
        let batch_seq = message["batch_seq"].as_i64().unwrap_or(0);
        let Some(updates) = message["updates"].as_array() else {
            return vec![CommandOutcome::Ignored];
        };
        updates
            .iter()
            .map(|update| self.ingest_update_with_batch(update, batch_seq))
            .collect()
    }

    /// Ingest a single update outside a batch (`batch_seq = 0`).
    pub fn ingest_update(&mut self, update: &Value) -> CommandOutcome {
        self.ingest_update_with_batch(update, 0)
    }

    fn ingest_update_with_batch(&mut self, update: &Value, batch_seq: i64) -> CommandOutcome {
        let op = update["op"].as_str().unwrap_or_default();
        let raw_id = update["id"]
            .as_str()
            .or_else(|| update["command_id"].as_str())
            .map(str::trim)
            .unwrap_or_default();
        if raw_id.is_empty() {
            return CommandOutcome::Ignored;
        }
        let command_id = raw_id.to_owned();
        let is_task_stop = update["isTaskStop"]
            .as_bool()
            .or_else(|| update["is_task_stop"].as_bool())
            .unwrap_or(false);
        // Tombstones win over every later op, including a repeated cancel or a
        // `ready` that raced ahead of the cancellation on the wire.
        if self.cancelled.contains(&command_id) {
            return CommandOutcome::RejectedCancelled { command_id };
        }
        match op {
            "begin" => {
                if self.admitted.contains(&command_id) {
                    return CommandOutcome::Duplicate { command_id };
                }
                let command = update
                    .get("command")
                    .filter(|value| value.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.drafts.insert(command_id.clone(), command);
                CommandOutcome::Draft { command_id }
            }
            "delta" => {
                if self.admitted.contains(&command_id) {
                    return CommandOutcome::Duplicate { command_id };
                }
                let Some(draft) = self.drafts.get_mut(&command_id) else {
                    return CommandOutcome::MissingCommand { command_id };
                };
                let Some(field) = update["field"].as_str().filter(|field| !field.is_empty()) else {
                    return CommandOutcome::Draft { command_id };
                };
                let Some(append) = update["append"].as_str() else {
                    return CommandOutcome::Draft { command_id };
                };
                if let Some(map) = draft.as_object_mut()
                    && let Some(Value::String(buffer)) = map.get_mut(field)
                {
                    buffer.push_str(append);
                }
                CommandOutcome::Draft { command_id }
            }
            "cancelled" | "cancel" => {
                self.drafts.remove(&command_id);
                self.remember_cancelled(command_id.clone());
                CommandOutcome::Cancelled { command_id }
            }
            "ready" => {
                if self.admitted.contains(&command_id) {
                    return CommandOutcome::Duplicate { command_id };
                }
                let command = update
                    .get("command")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .or_else(|| self.drafts.remove(&command_id));
                let Some(command) = command else {
                    return CommandOutcome::MissingCommand { command_id };
                };
                self.drafts.remove(&command_id);
                self.next_operation_id = self.next_operation_id.saturating_add(1);
                let operation_id = OperationId(self.next_operation_id);
                self.remember_admitted(command_id.clone());
                CommandOutcome::Admitted(AdmittedAction {
                    operation_id,
                    command_id,
                    batch_seq,
                    command,
                    is_task_stop,
                })
            }
            _ => CommandOutcome::Ignored,
        }
    }

    fn remember_cancelled(&mut self, command_id: String) {
        if self.cancelled.insert(command_id.clone()) {
            self.cancelled_order.push_back(command_id);
            while self.cancelled_order.len() > MAX_TOMBSTONES {
                if let Some(oldest) = self.cancelled_order.pop_front() {
                    self.cancelled.remove(&oldest);
                }
            }
        }
    }

    fn remember_admitted(&mut self, command_id: String) {
        if self.admitted.insert(command_id.clone()) {
            self.admitted_order.push_back(command_id);
            while self.admitted_order.len() > MAX_ADMITTED_HISTORY {
                if let Some(oldest) = self.admitted_order.pop_front() {
                    self.admitted.remove(&oldest);
                }
            }
        }
    }

    /// Queue an outbound item under the configured backpressure policy.
    pub fn enqueue(&mut self, item: OutboundStreamItem) -> EnqueueOutcome {
        let max_total = self.config.max_total_items;
        let max_previews = self.config.max_preview_frames;
        match item {
            OutboundStreamItem::PreviewFrame { .. } => {
                let mut evicted = 0usize;
                while max_previews > 0 && self.queued_previews() >= max_previews {
                    if self.remove_oldest_preview() {
                        evicted += 1;
                    } else {
                        break;
                    }
                }
                if max_previews > 0 && self.queue.len() >= max_total {
                    // Make room for a newer preview only by evicting an older one;
                    // if none exists the incoming preview is dropped instead.
                    if self.remove_oldest_preview() {
                        evicted += 1;
                    } else {
                        self.dropped_previews = self.dropped_previews.saturating_add(1);
                        return if evicted > 0 {
                            EnqueueOutcome::EvictedPreviews { count: evicted }
                        } else {
                            EnqueueOutcome::PreviewDropped
                        };
                    }
                }
                if max_previews == 0 {
                    self.dropped_previews = self.dropped_previews.saturating_add(1);
                    return if evicted > 0 {
                        EnqueueOutcome::EvictedPreviews { count: evicted }
                    } else {
                        EnqueueOutcome::PreviewDropped
                    };
                }
                self.queue.push_back(item);
                if evicted > 0 {
                    EnqueueOutcome::EvictedPreviews { count: evicted }
                } else {
                    EnqueueOutcome::Enqueued
                }
            }
            OutboundStreamItem::ExecutionReceipt { .. } => {
                let mut evicted = 0usize;
                while self.queue.len() >= max_total {
                    if self.remove_oldest_preview() {
                        evicted += 1;
                    } else {
                        break;
                    }
                }
                // Receipts are never dropped, even if every slot holds receipts.
                self.queue.push_back(item);
                if evicted > 0 {
                    EnqueueOutcome::EvictedPreviews { count: evicted }
                } else {
                    EnqueueOutcome::Enqueued
                }
            }
            OutboundStreamItem::StopSignal { .. } => {
                let mut evicted = 0usize;
                while self.remove_oldest_preview() {
                    evicted += 1;
                }
                // Stop signals jump every pending item and are never dropped.
                self.queue.push_front(item);
                if evicted > 0 {
                    EnqueueOutcome::EvictedPreviews { count: evicted }
                } else {
                    EnqueueOutcome::Enqueued
                }
            }
        }
    }

    fn remove_oldest_preview(&mut self) -> bool {
        if let Some(position) = self.queue.iter().position(OutboundStreamItem::is_preview) {
            self.queue.remove(position);
            self.dropped_previews = self.dropped_previews.saturating_add(1);
            true
        } else {
            false
        }
    }

    pub fn dequeue(&mut self) -> Option<OutboundStreamItem> {
        self.queue.pop_front()
    }

    pub fn pending_len(&self) -> usize {
        self.queue.len()
    }

    pub fn queued_previews(&self) -> usize {
        self.queue.iter().filter(|item| item.is_preview()).count()
    }

    pub fn queued_receipts(&self) -> usize {
        self.queue
            .iter()
            .filter(|item| matches!(item, OutboundStreamItem::ExecutionReceipt { .. }))
            .count()
    }

    pub fn queued_stops(&self) -> usize {
        self.queue
            .iter()
            .filter(|item| matches!(item, OutboundStreamItem::StopSignal { .. }))
            .count()
    }

    pub fn dropped_previews(&self) -> u64 {
        self.dropped_previews
    }

    pub fn admitted_count(&self) -> u64 {
        self.next_operation_id
    }

    pub fn is_cancelled(&self, command_id: &str) -> bool {
        self.cancelled.contains(command_id)
    }

    pub fn draft_len(&self) -> usize {
        self.drafts.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(id: &str, op: &str, extra: Value) -> Value {
        let mut value = json!({"id": id, "op": op});
        if let (Some(target), Some(source)) = (value.as_object_mut(), extra.as_object()) {
            for (key, item) in source {
                target.insert(key.clone(), item.clone());
            }
        }
        value
    }

    #[test]
    fn drafts_never_mint_operations_until_ready() {
        let mut controller = RealtimeStreamController::default();
        let outcomes = controller.ingest_commands_message(&json!({
            "type": "computer.commands",
            "batch_seq": 7,
            "updates": [
                update("cmd-1", "begin", json!({"command": {"kind": "text", "text": "hel"}})),
                update("cmd-1", "delta", json!({"field": "text", "append": "lo"})),
            ],
        }));
        assert!(matches!(&outcomes[0], CommandOutcome::Draft { command_id } if command_id == "cmd-1"));
        assert!(matches!(&outcomes[1], CommandOutcome::Draft { command_id } if command_id == "cmd-1"));
        assert_eq!(controller.admitted_count(), 0);
        assert_eq!(controller.pending_len(), 0);
        let ready = controller.ingest_update(&update("cmd-1", "ready", json!({"isTaskStop": true})));
        match ready {
            CommandOutcome::Admitted(action) => {
                assert_eq!(action.operation_id, OperationId(1));
                assert_eq!(action.command_id, "cmd-1");
                assert_eq!(action.batch_seq, 0);
                assert!(action.is_task_stop);
                assert_eq!(action.command["text"], "hello");
            }
            other => panic!("expected admission, got {other:?}"),
        }
        assert_eq!(controller.admitted_count(), 1);
        // A second ready for the same command is a duplicate, never a new op.
        assert!(matches!(
            controller.ingest_update(&update("cmd-1", "ready", json!({}))),
            CommandOutcome::Duplicate { command_id } if command_id == "cmd-1"
        ));
        assert_eq!(controller.admitted_count(), 1);
    }

    #[test]
    fn batch_seq_propagates_and_second_command_gets_next_operation() {
        let mut controller = RealtimeStreamController::default();
        let outcomes = controller.ingest_commands_message(&json!({
            "type": "computer.commands",
            "batch_seq": 12,
            "updates": [
                update("cmd-a", "begin", json!({"command": {"kind": "click"}})),
                update("cmd-a", "ready", json!({})),
                update("cmd-b", "ready", json!({"command_id": "cmd-b", "command": {"kind": "move"}, "is_task_stop": true})),
            ],
        }));
        assert!(matches!(&outcomes[0], CommandOutcome::Draft { .. }));
        match &outcomes[1] {
            CommandOutcome::Admitted(action) => {
                assert_eq!(action.operation_id, OperationId(1));
                assert_eq!(action.batch_seq, 12);
                assert_eq!(action.command["kind"], "click");
            }
            other => panic!("expected admission, got {other:?}"),
        }
        match &outcomes[2] {
            CommandOutcome::Admitted(action) => {
                assert_eq!(action.operation_id, OperationId(2));
                assert_eq!(action.command_id, "cmd-b");
                assert!(action.is_task_stop);
                assert_eq!(action.command["kind"], "move");
            }
            other => panic!("expected admission, got {other:?}"),
        }
        assert_eq!(controller.admitted_count(), 2);
    }

    #[test]
    fn cancel_tombstone_rejects_late_packets_and_prevents_revival() {
        let mut controller = RealtimeStreamController::default();
        controller.ingest_update(&update(
            "cmd-x",
            "begin",
            json!({"command": {"kind": "text", "text": ""}}),
        ));
        assert!(matches!(
            controller.ingest_update(&update("cmd-x", "cancelled", json!({}))),
            CommandOutcome::Cancelled { command_id } if command_id == "cmd-x"
        ));
        assert!(controller.is_cancelled("cmd-x"));
        for op in ["begin", "delta", "ready", "cancelled"] {
            let outcome = controller.ingest_update(&update(
                "cmd-x",
                op,
                json!({"command": {"kind": "click"}, "field": "text", "append": "late"}),
            ));
            assert!(
                matches!(&outcome, CommandOutcome::RejectedCancelled { command_id } if command_id == "cmd-x"),
                "{op} must be rejected after cancellation, got {outcome:?}"
            );
        }
        assert_eq!(controller.admitted_count(), 0);
        assert_eq!(controller.draft_len(), 0);
    }

    #[test]
    fn unknown_ops_and_missing_drafts_are_reported() {
        let mut controller = RealtimeStreamController::default();
        assert_eq!(
            controller.ingest_update(&json!({"op": "delta", "id": "  "})),
            CommandOutcome::Ignored
        );
        assert_eq!(
            controller.ingest_update(&json!({"op": "mystery", "id": "cmd-z"})),
            CommandOutcome::Ignored
        );
        assert!(matches!(
            controller.ingest_update(&update("cmd-z", "ready", json!({}))),
            CommandOutcome::MissingCommand { command_id } if command_id == "cmd-z"
        ));
        assert!(matches!(
            controller.ingest_update(&update("cmd-z", "delta", json!({"field": "text", "append": "x"}))),
            CommandOutcome::MissingCommand { command_id } if command_id == "cmd-z"
        ));
        assert_eq!(controller.admitted_count(), 0);
    }

    #[test]
    fn receipts_and_stops_are_never_dropped_under_backpressure() {
        let mut controller = RealtimeStreamController::new(StreamBackpressureConfig {
            max_total_items: 4,
            max_preview_frames: 2,
        });
        for frame_id in 0..3u64 {
            let outcome = controller.enqueue(OutboundStreamItem::PreviewFrame {
                frame_id,
                payload: vec![frame_id as u8],
            });
            if frame_id < 2 {
                assert_eq!(outcome, EnqueueOutcome::Enqueued);
            } else {
                assert_eq!(outcome, EnqueueOutcome::EvictedPreviews { count: 1 });
            }
        }
        assert_eq!(controller.queued_previews(), 2);
        assert_eq!(controller.dropped_previews(), 1);

        // Receipts first evict pending previews, then remain intact even when
        // every remaining slot is occupied by receipts.
        for operation_id in 1..=4u64 {
            controller.enqueue(OutboundStreamItem::ExecutionReceipt {
                operation_id: OperationId(operation_id),
                payload: json!({"op": operation_id}),
            });
        }
        assert_eq!(controller.queued_previews(), 0);
        for operation_id in 5..=8u64 {
            controller.enqueue(OutboundStreamItem::ExecutionReceipt {
                operation_id: OperationId(operation_id),
                payload: json!({"op": operation_id}),
            });
        }
        assert_eq!(controller.queued_receipts(), 8);
        assert_eq!(controller.queued_previews(), 0);

        // A new preview when the queue is full of receipts is dropped outright.
        let outcome = controller.enqueue(OutboundStreamItem::PreviewFrame {
            frame_id: 99,
            payload: vec![0],
        });
        assert_eq!(outcome, EnqueueOutcome::PreviewDropped);
        assert_eq!(controller.queued_previews(), 0);

        // A stop signal clears previews, sits at the front and is never lost.
        let mut with_preview = RealtimeStreamController::new(StreamBackpressureConfig {
            max_total_items: 4,
            max_preview_frames: 2,
        });
        with_preview.enqueue(OutboundStreamItem::PreviewFrame {
            frame_id: 100,
            payload: vec![1],
        });
        with_preview.enqueue(OutboundStreamItem::PreviewFrame {
            frame_id: 101,
            payload: vec![2],
        });
        assert_eq!(with_preview.queued_previews(), 2);
        assert_eq!(
            with_preview.enqueue(OutboundStreamItem::StopSignal {
                epoch: ExecutionEpoch(3),
                reason: "user-stop".into(),
            }),
            EnqueueOutcome::EvictedPreviews { count: 2 }
        );
        assert_eq!(with_preview.queued_previews(), 0);
        assert_eq!(with_preview.queued_stops(), 1);
        assert_eq!(
            with_preview.dequeue(),
            Some(OutboundStreamItem::StopSignal {
                epoch: ExecutionEpoch(3),
                reason: "user-stop".into(),
            })
        );
        assert_eq!(with_preview.pending_len(), 0);

        let first = controller.dequeue().expect("receipt delivered");
        assert!(matches!(
            first,
            OutboundStreamItem::ExecutionReceipt { operation_id, .. } if operation_id == OperationId(1)
        ));
        let mut delivered = Vec::new();
        while let Some(item) = controller.dequeue() {
            delivered.push(item);
        }
        let receipt_ids: Vec<u64> = delivered
            .iter()
            .filter_map(|item| match item {
                OutboundStreamItem::ExecutionReceipt { operation_id, .. } => Some(operation_id.0),
                _ => None,
            })
            .collect();
        assert_eq!(receipt_ids, (2..=8).collect::<Vec<_>>());
        assert_eq!(controller.pending_len(), 0);
    }
}
