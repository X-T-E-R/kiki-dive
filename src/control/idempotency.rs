//! Shared per-session command idempotency and eviction watermark ledger used by
//! both the model-free [`super::core_runtime`] owner and the full Form B owner.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

use cua_contract::{ClientIdentity, Envelope, GrantId};
use serde::Serialize;

/// Bounded wait before `Stop` returns `cleanup_confirmed: false` while leaving
/// backend input release running in the background.
pub(crate) const STOP_CLEANUP_WAIT: Duration = Duration::from_millis(50);

/// Maximum number of completed command results retained for exact idempotent replay
/// within a single `(session_id, generation_id)` window.
pub(crate) const MAX_COMPLETED_COMMANDS: usize = 1024;

#[derive(Clone, Debug)]
struct CompletedEntry<R> {
    holder: Option<ClientIdentity>,
    lease_id: Option<GrantId>,
    fingerprint: u64,
    seq: u64,
    result: R,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LedgerLookup<R> {
    /// Never seen in this generation.
    Fresh,
    /// Identical `(command_id, holder, lease_id, payload fingerprint, seq)` — replay cached result.
    Replay(R),
    /// Same `command_id` reused with a different holder, lease, payload, or sequence number.
    Conflict,
    /// Already consumed and evicted from the 1,024-slot replay window, or `seq` already spent.
    EvictedOrConsumed,
}

/// Computes the canonical deduplication key for a submission envelope.
pub(crate) fn dedup_key_for(envelope: &Envelope) -> Option<String> {
    let trimmed = envelope.command_id.trim();
    if !trimmed.is_empty() {
        Some(trimmed.to_owned())
    } else if envelope.seq > 0 {
        Some(format!("__seq:{}", envelope.seq))
    } else {
        None
    }
}

/// Stable 64-bit FNV-1a fingerprint over any serializable request payload.
pub(crate) fn request_fingerprint<T: Serialize>(payload: &T) -> u64 {
    let bytes = serde_json::to_vec(payload).unwrap_or_default();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Per-generation bounded idempotency ledger that prevents duplicate execution
/// both inside the replay window and after eviction.
#[derive(Debug)]
pub(crate) struct IdempotencyLedger<R> {
    completed_commands: HashMap<String, CompletedEntry<R>>,
    completed_order: VecDeque<String>,
    evicted_command_ids: HashSet<String>,
    evicted_max_seq: u64,
    consumed_seqs: HashMap<u64, String>,
}

impl<R> Default for IdempotencyLedger<R> {
    fn default() -> Self {
        Self {
            completed_commands: HashMap::new(),
            completed_order: VecDeque::new(),
            evicted_command_ids: HashSet::new(),
            evicted_max_seq: 0,
            consumed_seqs: HashMap::new(),
        }
    }
}

impl<R: Clone> IdempotencyLedger<R> {
    pub(crate) fn clear(&mut self) {
        self.completed_commands.clear();
        self.completed_order.clear();
        self.evicted_command_ids.clear();
        self.evicted_max_seq = 0;
        self.consumed_seqs.clear();
    }

    pub(crate) fn lookup(
        &self,
        key: &str,
        holder: &Option<ClientIdentity>,
        lease_id: Option<GrantId>,
        fingerprint: u64,
        seq: u64,
    ) -> LedgerLookup<R> {
        if let Some(entry) = self.completed_commands.get(key) {
            if &entry.holder == holder
                && entry.lease_id == lease_id
                && entry.fingerprint == fingerprint
                && (seq == 0 || entry.seq == seq)
            {
                return LedgerLookup::Replay(entry.result.clone());
            }
            return LedgerLookup::Conflict;
        }
        if self.evicted_command_ids.contains(key)
            || (seq > 0 && (seq <= self.evicted_max_seq || self.consumed_seqs.contains_key(&seq)))
        {
            return LedgerLookup::EvictedOrConsumed;
        }
        LedgerLookup::Fresh
    }

    pub(crate) fn record(
        &mut self,
        key: String,
        holder: Option<ClientIdentity>,
        lease_id: Option<GrantId>,
        fingerprint: u64,
        seq: u64,
        result: R,
    ) {
        if self.completed_commands.len() >= MAX_COMPLETED_COMMANDS
            && let Some(oldest) = self.completed_order.pop_front()
        {
            if let Some(evicted) = self.completed_commands.remove(&oldest) {
                self.evicted_max_seq = self.evicted_max_seq.max(evicted.seq);
            }
            self.evicted_command_ids.insert(oldest);
        }
        if !self.completed_commands.contains_key(&key) {
            self.completed_order.push_back(key.clone());
        }
        self.completed_commands.insert(
            key.clone(),
            CompletedEntry {
                holder,
                lease_id,
                fingerprint,
                seq,
                result,
            },
        );
        if seq > 0 {
            self.consumed_seqs.insert(seq, key);
        }
    }
}
