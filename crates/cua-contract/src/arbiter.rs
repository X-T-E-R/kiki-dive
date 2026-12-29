//! Shared physical input-domain keys, canonicalization, and the single
//! authoritative physical input-domain arbiter.
//!
//! Pure std-only contract + state-machine module (zero async runtime, zero OS I/O,
//! zero model/browser/GUI dependencies):
//! - `deskdive` / Form B and standalone `deskdive` tests use `cua_contract::UnifiedDomainArbiter` directly.
//! - `cua-devices` wraps/re-exports the exact same `UnifiedDomainArbiter` with `DeviceError`
//!   and `tokio_util::sync::CancellationToken` bridging.
//! - Physically one arbiter implementation exists across the entire workspace.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical physical input domain key shared across Form B (`DaemonServer`),
/// Core leases, Uplink, and `cua-devices`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum PhysicalDomainKey {
    /// All local desktop monitors, local windows, and UU Win32 foreground windows
    /// share the host OS physical keyboard and pointer.
    Local,
    /// One Android phone device identified by canonical serial.
    Phone(String),
    /// One remote desktop target (`uu-device:<id>`, `uu:<hwnd>`, `pve:<host>:<vmid>`,
    /// `vnc:<host>:<port>`, `v42:<computer>:desktop`, etc.).
    Remote(String),
    /// Any other opaque external domain (`ego:*`, `camera:*`, custom).
    Opaque(String),
}

impl PhysicalDomainKey {
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Local => "local:desktop".to_owned(),
            Self::Phone(serial) => format!("phone:{serial}"),
            Self::Remote(id) => format!("remote:{id}"),
            Self::Opaque(raw) => raw.clone(),
        }
    }
}

/// Access mode requested on a [`PhysicalDomainKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainAccess {
    /// Exclusive write authority (mouse/keyboard/touch/window focus mutation).
    Write,
    /// Non-blocking passive observation / stream subscription.
    PassiveRead,
}

/// One domain reservation entry submitted for atomic acquisition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainReservation {
    pub key: PhysicalDomainKey,
    pub access: DomainAccess,
}

impl DomainReservation {
    #[must_use]
    pub fn write(key: PhysicalDomainKey) -> Self {
        Self {
            key,
            access: DomainAccess::Write,
        }
    }

    #[must_use]
    pub fn passive_read(key: PhysicalDomainKey) -> Self {
        Self {
            key,
            access: DomainAccess::PassiveRead,
        }
    }
}

/// One conflict reported when atomic acquisition fails (zero keys acquired).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainConflict {
    pub key: PhysicalDomainKey,
    pub holder_id: String,
    pub reason: String,
    pub epoch: u64,
}

/// Receipt returned on successful atomic acquisition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationReceipt {
    pub grant_id: u64,
    pub epoch: u64,
    pub domains: Vec<DomainReservation>,
}

/// High-priority revocation event emitted synchronously when human takeover or
/// emergency stop invalidates one or more physical domains.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainRevocationEvent {
    pub domains: Vec<PhysicalDomainKey>,
    pub epoch: u64,
    pub emergency_stop: bool,
    pub reason: String,
}

/// Non-blocking callback notified synchronously when a domain is revoked.
pub type DomainRevocationListener = Arc<dyn Fn(DomainRevocationEvent) + Send + Sync>;

/// Single authoritative physical input-domain arbitration trait.
///
/// Implemented once by [`UnifiedDomainArbiter`] across `deskdive`, Form B,
/// and `cua-devices`.
pub trait DomainArbiter: Send + Sync {
    /// Atomically acquire all requested reservations (all-or-nothing).
    fn try_acquire(
        &self,
        holder_id: &str,
        reservations: &[DomainReservation],
    ) -> Result<ReservationReceipt, Vec<DomainConflict>>;

    /// Release an active grant by ID.
    fn release(&self, grant_id: u64);

    /// Transition an active grant's write domains into unconfirmed-cleanup
    /// quarantine until the underlying runner genuinely exits.
    fn quarantine(&self, grant_id: u64) -> Option<u64>;

    /// Quarantine explicit physical write domains even if the original grant
    /// was already revoked by takeover or emergency stop before cleanup settled.
    fn quarantine_domains(
        &self,
        holder_id: &str,
        domains: &[PhysicalDomainKey],
    ) -> Option<u64>;

    /// Release a previously quarantined write reservation.
    fn release_quarantine(&self, quarantine_id: u64);

    /// Read current monotonic control epoch for a physical domain.
    fn epoch_for(&self, key: &PhysicalDomainKey) -> u64;

    /// Whether global emergency stop is currently latched.
    fn is_emergency_latched(&self) -> bool;

    /// Whether any active write grant currently holds write authority on `key`.
    fn has_active_write(&self, key: &PhysicalDomainKey) -> bool;

    /// Subscribe to non-blocking domain revocation notifications (human takeover / estop).
    fn subscribe_revocations(&self, listener: DomainRevocationListener);
}

/// Who currently holds write control of an input domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlHolder {
    #[default]
    Free,
    Agent,
    Human,
}

/// Takeover / hold kind (distinguishing soft touch takeover, persistent manual
/// human lock, and agent-initiated pause).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlKind {
    #[default]
    Soft,
    ManualLock,
    AgentPause,
}

/// Configurable human-coexistence policy per domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPolicy {
    pub auto_yield: bool,
    pub deadband_px: u32,
    pub last_actor_wins: bool,
}

impl Default for ControlPolicy {
    fn default() -> Self {
        Self {
            auto_yield: false,
            deadband_px: crate::policy::DEFAULT_DEADBAND_PX,
            last_actor_wins: true,
        }
    }
}

/// Authoritative control & takeover state for a target/domain.
/// Independent from connection phase and from global `emergency_latched`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlState {
    pub holder: ControlHolder,
    pub kind: ControlKind,
    pub policy: ControlPolicy,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
}

/// Origin of a control/takeover/emergency mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorOrigin {
    Human,
    Agent,
    System,
}

/// Structured error returned by [`UnifiedDomainArbiter`] authority checks.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum ArbiterError {
    #[error("emergency stop is latched (epoch {epoch})")]
    EmergencyStopLatched { epoch: u64 },
    #[error("control epoch revoked (current {current_epoch}, supplied {supplied_epoch})")]
    EpochRevoked {
        current_epoch: u64,
        supplied_epoch: u64,
    },
    #[error("human takeover active on {domain}: {reason}")]
    HumanTakeoverActive { domain: String, reason: String },
    #[error("operation not permitted: {reason}")]
    NotPermitted { reason: String },
}

/// Std-only cancellation handle bound to an active write grant.
///
/// Supports synchronous non-blocking cancellation checks and registering bridge
/// callbacks (e.g. forwarding to `tokio_util::sync::CancellationToken`).
#[derive(Clone, Default)]
pub struct ArbiterCancelToken {
    cancelled: Arc<AtomicBool>,
    callbacks: Arc<Mutex<Vec<Box<dyn FnOnce() + Send + 'static>>>>,
}

impl std::fmt::Debug for ArbiterCancelToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArbiterCancelToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

impl ArbiterCancelToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn cancel(&self) {
        let already = self.cancelled.swap(true, Ordering::AcqRel);
        if already {
            return;
        }
        let cbs = {
            let mut guard = self.callbacks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for cb in cbs {
            cb();
        }
    }

    pub fn on_cancel(&self, callback: impl FnOnce() + Send + 'static) {
        let mut guard = self.callbacks.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            drop(guard);
            callback();
        } else {
            guard.push(Box::new(callback));
        }
    }
}

/// Summary of an active write grant revoked during takeover/disconnect/stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokedGrantSummary {
    pub owner_id: String,
    pub write_keys: Vec<PhysicalDomainKey>,
}

/// Result of acquiring a write lease from [`UnifiedDomainArbiter`].
#[derive(Clone, Debug)]
pub struct AcquiredDomainLease {
    pub receipt: ReservationReceipt,
    pub emergency_epoch: u64,
    pub cancel: ArbiterCancelToken,
}

struct ActiveWriteGrant {
    owner_id: String,
    write_keys: Vec<PhysicalDomainKey>,
    /// Per-domain epoch captured at acquisition time (F02: multi-domain leases
    /// such as `[Remote, Local]` may have distinct epochs `[2, 4]`; verifying
    /// each domain against its own granted epoch allows valid multi-domain
    /// leases immediately while still rejecting any domain that later advances).
    domain_epochs: BTreeMap<PhysicalDomainKey, u64>,
    epoch: u64,
    emergency_epoch: u64,
    /// True for explicit outer task/session leases (`try_acquire` / `acquire_lease*`);
    /// false for standalone atomic-action ephemeral grants so concurrent calls with the
    /// same `owner_id` cannot silently borrow each other's temporary lease (D3).
    borrowable_outer_grant: bool,
    cancel: ArbiterCancelToken,
}

struct HumanGesture {
    owner: String,
    connection: Option<u64>,
}

#[derive(Default)]
struct ArbiterInner {
    next_grant_id: u64,
    active: HashMap<u64, ActiveWriteGrant>,
    quarantined: HashMap<u64, ActiveWriteGrant>,
    control_by_domain: BTreeMap<PhysicalDomainKey, ControlState>,
    /// Active continuous human gesture session IDs per physical domain (H1).
    /// While non-empty, agent writes are blocked without any 10s auto-clear timer
    /// until explicit `human_gesture_end`, `release_takeover`, disconnect, or estop.
    human_gestures: BTreeMap<PhysicalDomainKey, BTreeMap<String, HumanGesture>>,
    emergency_latched: bool,
    emergency_epoch: u64,
    emergency_reason: Option<String>,
    listeners: Vec<DomainRevocationListener>,
}

/// Single authoritative physical input-domain arbiter shared across the entire
/// workspace (`deskdive`, Form B `DaemonServer`, Operator, Uplink, Core, and `cua-devices`).
#[derive(Default)]
pub struct UnifiedDomainArbiter {
    inner: Mutex<ArbiterInner>,
}

impl UnifiedDomainArbiter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, ArbiterInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn control_mut<'a>(
        map: &'a mut BTreeMap<PhysicalDomainKey, ControlState>,
        key: &PhysicalDomainKey,
    ) -> &'a mut ControlState {
        map.entry(key.clone()).or_default()
    }

    fn effective_control_state_locked(
        inner: &ArbiterInner,
        domains: &[PhysicalDomainKey],
    ) -> ControlState {
        if domains.is_empty() {
            return ControlState::default();
        }
        let mut states: Vec<(&PhysicalDomainKey, ControlState, bool)> =
            Vec::with_capacity(domains.len());
        for key in domains {
            let st = inner
                .control_by_domain
                .get(key)
                .cloned()
                .unwrap_or_default();
            let gesture_active = inner
                .human_gestures
                .get(key)
                .is_some_and(|s| !s.is_empty());
            states.push((key, st, gesture_active));
        }

        let rank = |st: &ControlState, gesture: bool| -> u8 {
            match (st.holder, st.kind) {
                (ControlHolder::Human, ControlKind::ManualLock) => 5,
                (ControlHolder::Human, ControlKind::Soft) if gesture => 4,
                (ControlHolder::Human, ControlKind::Soft) => 3,
                (ControlHolder::Agent, ControlKind::AgentPause) => 2,
                (ControlHolder::Agent, _) => 1,
                _ if gesture => 4,
                _ => 0,
            }
        };

        let (_, winner, _) = states
            .iter()
            .max_by_key(|(_, st, gesture)| (rank(st, *gesture), st.epoch))
            .expect("domains checked non-empty");

        // The wire carries one scalar. Every component is monotonic within a runtime;
        // summing them advances the ticket even when a smaller component changes.
        let epoch = states.iter().map(|(_, st, _)| st.epoch).sum();
        let auto_yield = states.iter().any(|(_, st, _)| st.policy.auto_yield);
        let deadband_px = states
            .iter()
            .find(|(k, _, _)| **k == PhysicalDomainKey::Local)
            .or_else(|| states.first())
            .map_or(crate::policy::DEFAULT_DEADBAND_PX, |(_, st, _)| {
                st.policy.deadband_px
            });
        let last_actor_wins = states.iter().all(|(_, st, _)| st.policy.last_actor_wins);

        let mut out = winner.clone();
        out.epoch = epoch;
        out.policy = ControlPolicy {
            auto_yield,
            deadband_px,
            last_actor_wins,
        };
        out
    }

    /// Inspect current emergency-stop epoch.
    #[must_use]
    pub fn emergency_epoch(&self) -> u64 {
        self.lock_inner().emergency_epoch
    }

    /// Inspect current control epoch for a physical domain.
    #[must_use]
    pub fn domain_epoch(&self, key: &PhysicalDomainKey) -> u64 {
        self.lock_inner()
            .control_by_domain
            .get(key)
            .map(|c| c.epoch)
            .unwrap_or(0)
    }

    /// Inspect per-domain control epochs for a compound target's domain set (D5).
    #[must_use]
    pub fn domain_epochs(&self, domains: &[PhysicalDomainKey]) -> BTreeMap<PhysicalDomainKey, u64> {
        let guard = self.lock_inner();
        let mut out = BTreeMap::new();
        for key in domains {
            let epoch = guard
                .control_by_domain
                .get(key)
                .map(|c| c.epoch)
                .unwrap_or(0);
            out.insert(key.clone(), epoch);
        }
        out
    }

    /// Verify that EVERY domain in `expected` still matches its exact recorded epoch (D5).
    pub fn verify_per_domain_epochs(
        &self,
        expected: &BTreeMap<PhysicalDomainKey, u64>,
    ) -> Result<(), ArbiterError> {
        let guard = self.lock_inner();
        if guard.emergency_latched {
            return Err(ArbiterError::EmergencyStopLatched {
                epoch: guard.emergency_epoch,
            });
        }
        for (key, &expected_epoch) in expected {
            let current_epoch = guard
                .control_by_domain
                .get(key)
                .map(|c| c.epoch)
                .unwrap_or(0);
            if current_epoch != expected_epoch {
                return Err(ArbiterError::EpochRevoked {
                    current_epoch,
                    supplied_epoch: expected_epoch,
                });
            }
        }
        Ok(())
    }

    /// Inspect the current control state for a physical domain.
    #[must_use]
    pub fn control_state(&self, key: &PhysicalDomainKey) -> ControlState {
        let guard = self.lock_inner();
        guard
            .control_by_domain
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// Inspect the aggregated effective control state across ALL domains belonging to a
    /// compound target (e.g. UU `[Remote, Local]`): reflects the strictest active control
    /// state across any constituent domain and reports the aggregate epoch (D5).
    #[must_use]
    pub fn effective_control_state(&self, domains: &[PhysicalDomainKey]) -> ControlState {
        let guard = self.lock_inner();
        Self::effective_control_state_locked(&guard, domains)
    }

    /// Whether a continuous human gesture (`human_preempt_begin` without matching
    /// `human_gesture_end`) is currently active on `key` (H1).
    #[must_use]
    pub fn has_active_human_gesture(&self, key: &PhysicalDomainKey) -> bool {
        self.lock_inner()
            .human_gestures
            .get(key)
            .is_some_and(|s| !s.is_empty())
    }

    /// List active human gesture session IDs currently holding `key` (H1).
    #[must_use]
    pub fn active_human_gesture_sessions(&self, key: &PhysicalDomainKey) -> Vec<String> {
        self.lock_inner()
            .human_gestures
            .get(key)
            .map(|s| s.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Update the configurable coexistence policy (`auto_yield`, `deadband_px`,
    /// `last_actor_wins`) for a domain without triggering takeover or estop.
    pub fn set_policy(&self, key: PhysicalDomainKey, policy: ControlPolicy) -> ControlState {
        let mut guard = self.lock_inner();
        let entry = Self::control_mut(&mut guard.control_by_domain, &key);
        entry.policy = policy;
        entry.clone()
    }

    /// Inspect all domains currently locked by persistent `ManualLock`.
    #[must_use]
    pub fn persistent_manual_locks(&self) -> BTreeMap<PhysicalDomainKey, ControlState> {
        let guard = self.lock_inner();
        guard
            .control_by_domain
            .iter()
            .filter(|(_, st)| st.holder == ControlHolder::Human && st.kind == ControlKind::ManualLock)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Restore persistent manual locks at startup (soft touches never resurrect across restarts).
    pub fn restore_manual_lock(&self, key: PhysicalDomainKey, cause: Option<String>) {
        let mut guard = self.lock_inner();
        let entry = Self::control_mut(&mut guard.control_by_domain, &key);
        entry.holder = ControlHolder::Human;
        entry.kind = ControlKind::ManualLock;
        entry.epoch = entry.epoch.saturating_add(1);
        entry.cause = cause.or_else(|| Some("restored_manual_lock".to_owned()));
        entry.owner_id = Some("human".to_owned());
    }

    fn collect_conflicts(
        inner: &ArbiterInner,
        reservations: &[DomainReservation],
        owner_id: Option<&str>,
        soft_override: Option<bool>,
    ) -> Vec<DomainConflict> {
        let mut conflicts = Vec::new();
        for res in reservations {
            if res.access != DomainAccess::Write {
                continue;
            }
            if inner.emergency_latched {
                conflicts.push(DomainConflict {
                    key: res.key.clone(),
                    holder_id: "emergency_stop".to_owned(),
                    reason: "emergency_stop_latched".to_owned(),
                    epoch: inner.emergency_epoch,
                });
                continue;
            }
            if inner
                .human_gestures
                .get(&res.key)
                .is_some_and(|s| !s.is_empty())
            {
                let (holder_id, epoch) = inner
                    .control_by_domain
                    .get(&res.key)
                    .map(|c| {
                        (
                            c.owner_id.clone().unwrap_or_else(|| "human".to_owned()),
                            c.epoch,
                        )
                    })
                    .unwrap_or_else(|| ("human".to_owned(), 0));
                conflicts.push(DomainConflict {
                    key: res.key.clone(),
                    holder_id,
                    reason: "human_gesture_active".to_owned(),
                    epoch,
                });
                continue;
            }
            if let Some(ctrl) = inner.control_by_domain.get(&res.key) {
                match (ctrl.holder, ctrl.kind) {
                    (ControlHolder::Human, ControlKind::ManualLock) => {
                        conflicts.push(DomainConflict {
                            key: res.key.clone(),
                            holder_id: ctrl
                                .owner_id
                                .clone()
                                .unwrap_or_else(|| "human".to_owned()),
                            reason: "human_manual_lock".to_owned(),
                            epoch: ctrl.epoch,
                        });
                        continue;
                    }
                    (ControlHolder::Human, ControlKind::Soft) => {
                        let allow_soft = soft_override.unwrap_or(ctrl.policy.last_actor_wins);
                        if !allow_soft {
                            conflicts.push(DomainConflict {
                                key: res.key.clone(),
                                holder_id: ctrl
                                    .owner_id
                                    .clone()
                                    .unwrap_or_else(|| "human".to_owned()),
                                reason: "human_soft_takeover".to_owned(),
                                epoch: ctrl.epoch,
                            });
                            continue;
                        }
                    }
                    (ControlHolder::Agent, ControlKind::AgentPause) => {
                        if ctrl.owner_id.as_deref() != owner_id {
                            conflicts.push(DomainConflict {
                                key: res.key.clone(),
                                holder_id: ctrl
                                    .owner_id
                                    .clone()
                                    .unwrap_or_else(|| "agent_pause".to_owned()),
                                reason: "agent_paused".to_owned(),
                                epoch: ctrl.epoch,
                            });
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            for grant in inner.active.values() {
                if grant.write_keys.contains(&res.key) {
                    conflicts.push(DomainConflict {
                        key: res.key.clone(),
                        holder_id: grant.owner_id.clone(),
                        reason: "resource_busy".to_owned(),
                        epoch: grant.epoch,
                    });
                }
            }
            for grant in inner.quarantined.values() {
                if grant.write_keys.contains(&res.key) {
                    conflicts.push(DomainConflict {
                        key: res.key.clone(),
                        holder_id: grant.owner_id.clone(),
                        reason: "quarantined_write".to_owned(),
                        epoch: grant.epoch,
                    });
                }
            }
        }
        conflicts
    }

    fn acquire_lease_internal(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
        borrowable_outer_grant: bool,
        expected_epochs: Option<&BTreeMap<PhysicalDomainKey, u64>>,
    ) -> Result<AcquiredDomainLease, Vec<DomainConflict>> {
        let normalized = normalize_domain_reservations(reservations);
        let mut inner = self.lock_inner();
        if let Some(expected) = expected_epochs {
            for res in &normalized {
                let current = inner.control_by_domain.get(&res.key);
                let epoch = current.map_or(0, |c| c.epoch);
                if expected.get(&res.key) != Some(&epoch) {
                    return Err(vec![DomainConflict {
                        key: res.key.clone(),
                        epoch,
                        holder_id: current.and_then(|c| c.owner_id.clone()).unwrap_or_default(),
                        reason: "epoch_revoked".into(),
                    }]);
                }
            }
        }
        let conflicts = Self::collect_conflicts(&inner, &normalized, Some(owner_id), soft_override);
        if !conflicts.is_empty() {
            return Err(conflicts);
        }
        inner.next_grant_id = inner.next_grant_id.saturating_add(1);
        let grant_id = inner.next_grant_id;
        let write_keys: Vec<PhysicalDomainKey> = normalized
            .iter()
            .filter(|r| r.access == DomainAccess::Write)
            .map(|r| r.key.clone())
            .collect();

        let mut domain_epochs = BTreeMap::new();
        for key in &write_keys {
            let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
            if ctrl.holder == ControlHolder::Human && ctrl.kind == ControlKind::Soft {
                ctrl.epoch = ctrl.epoch.saturating_add(1);
            }
            ctrl.holder = ControlHolder::Agent;
            ctrl.kind = ControlKind::Soft;
            ctrl.owner_id = Some(owner_id.to_owned());
            ctrl.cause = None;
            domain_epochs.insert(key.clone(), ctrl.epoch);
        }
        // Explicit leases are identified by grant_id, with the exact epoch map
        // stored on the grant. Keep their existing summary field wire-compatible.
        let epoch = domain_epochs.values().copied().max().unwrap_or(0);

        let emergency_epoch = inner.emergency_epoch;
        let cancel = ArbiterCancelToken::new();
        if !write_keys.is_empty() {
            inner.active.insert(
                grant_id,
                ActiveWriteGrant {
                    owner_id: owner_id.to_owned(),
                    write_keys,
                    domain_epochs,
                    epoch,
                    emergency_epoch,
                    borrowable_outer_grant,
                    cancel: cancel.clone(),
                },
            );
        }

        Ok(AcquiredDomainLease {
            receipt: ReservationReceipt {
                grant_id,
                epoch,
                domains: normalized,
            },
            emergency_epoch,
            cancel,
        })
    }

    /// Acquire an atomic multi-domain lease using tri-state `soft_override`:
    /// - `None`: follow each domain's `ControlPolicy.last_actor_wins` (default `true`).
    /// - `Some(true)`: reclaim `Soft` takeover regardless of policy.
    /// - `Some(false)`: defer to `Soft` takeover even when `last_actor_wins` is `true`.
    ///
    /// `ManualLock`, active `HumanGesture`, and `EmergencyStop` are NEVER overridden.
    pub fn acquire_lease_with_policy(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
    ) -> Result<AcquiredDomainLease, Vec<DomainConflict>> {
        self.acquire_lease_internal(owner_id, reservations, soft_override, true, None)
    }

    /// Acquire a non-borrowable ephemeral write lease for a single atomic action (D3).
    /// Concurrent standalone calls sharing the same `owner_id` cannot borrow this grant.
    pub fn acquire_ephemeral_lease(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
    ) -> Result<AcquiredDomainLease, Vec<DomainConflict>> {
        self.acquire_lease_internal(owner_id, reservations, soft_override, false, None)
    }

    /// Atomically check each domain captured before a possible async holder reclamation.
    pub fn acquire_ephemeral_lease_at_epochs(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        soft_override: Option<bool>,
        expected_epochs: &BTreeMap<PhysicalDomainKey, u64>,
    ) -> Result<AcquiredDomainLease, Vec<DomainConflict>> {
        self.acquire_lease_internal(owner_id, reservations, soft_override, false, Some(expected_epochs))
    }

    /// Acquire an atomic multi-domain lease with explicit boolean soft-takeover flag
    /// (backward-compatible signature; prefer [`Self::acquire_lease_with_policy`] for
    /// tri-state `Option<bool>` semantics).
    pub fn acquire_lease(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
        override_soft_takeover: bool,
    ) -> Result<AcquiredDomainLease, Vec<DomainConflict>> {
        self.acquire_lease_with_policy(owner_id, reservations, Some(override_soft_takeover))
    }

    /// Look up an already-active write grant owned by `owner_id` that covers ALL
    /// requested `domains`, has not been cancelled or epoch-revoked, and is not
    /// blocked by emergency stop, human takeover, or quarantine.
    ///
    /// Used by sub-executors running inside an outer leased task (such as Operator v2
    /// holding `operator:<task_id>`) so they can borrow the active outer lease without
    /// re-acquiring or prematurely releasing it.
    pub fn active_grant_for_owner(
        &self,
        owner_id: &str,
        domains: &[PhysicalDomainKey],
    ) -> Result<Option<(u64, u64, ArbiterCancelToken)>, ArbiterError> {
        let inner = self.lock_inner();
        if inner.emergency_latched {
            return Err(ArbiterError::EmergencyStopLatched {
                epoch: inner.emergency_epoch,
            });
        }
        if owner_id.trim().is_empty() || domains.is_empty() {
            return Ok(None);
        }
        for key in domains {
            if inner
                .human_gestures
                .get(key)
                .is_some_and(|s| !s.is_empty())
            {
                return Ok(None);
            }
            if let Some(ctrl) = inner.control_by_domain.get(key)
                && ctrl.holder == ControlHolder::Human
            {
                return Ok(None);
            }
            if inner
                .quarantined
                .values()
                .any(|q| q.write_keys.contains(key))
            {
                return Ok(None);
            }
        }
        for (&grant_id, grant) in &inner.active {
            if !grant.borrowable_outer_grant
                || grant.owner_id != owner_id
                || grant.cancel.is_cancelled()
                || grant.emergency_epoch != inner.emergency_epoch
            {
                continue;
            }
            let covers_all = domains.iter().all(|key| {
                if !grant.write_keys.contains(key) {
                    return false;
                }
                let granted_epoch = grant.domain_epochs.get(key).copied().unwrap_or(0);
                match inner.control_by_domain.get(key) {
                    Some(ctrl) => ctrl.epoch == granted_epoch && ctrl.holder != ControlHolder::Human,
                    None => granted_epoch == 0,
                }
            });
            if covers_all {
                return Ok(Some((grant_id, grant.epoch, grant.cancel.clone())));
            }
        }
        Ok(None)
    }

    /// Re-verify right at the dispatch boundary that `lease_id` and `expected_epoch`
    /// cover ALL required `domains` and have not been revoked by takeover,
    /// disconnect, or emergency stop.
    pub fn verify_dispatch_authority(
        &self,
        domains: &[PhysicalDomainKey],
        lease_id: Option<u64>,
        expected_epoch: u64,
        owner_id: &str,
    ) -> Result<Option<ArbiterCancelToken>, ArbiterError> {
        let inner = self.lock_inner();
        if inner.emergency_latched {
            return Err(ArbiterError::EmergencyStopLatched {
                epoch: inner.emergency_epoch,
            });
        }
        if let Some(id) = lease_id {
            let Some(grant) = inner.active.get(&id) else {
                let current_epoch = domains
                    .iter()
                    .filter_map(|k| inner.control_by_domain.get(k).map(|c| c.epoch))
                    .max()
                    .unwrap_or(expected_epoch.saturating_add(1));
                return Err(ArbiterError::EpochRevoked {
                    current_epoch,
                    supplied_epoch: expected_epoch,
                });
            };
            if grant.owner_id != owner_id || grant.cancel.is_cancelled() {
                return Err(ArbiterError::EpochRevoked {
                    current_epoch: grant.epoch.saturating_add(1),
                    supplied_epoch: expected_epoch,
                });
            }
            if grant.emergency_epoch != inner.emergency_epoch {
                return Err(ArbiterError::EpochRevoked {
                    current_epoch: inner.emergency_epoch,
                    supplied_epoch: expected_epoch,
                });
            }
            if grant.epoch != expected_epoch {
                return Err(ArbiterError::EpochRevoked {
                    current_epoch: grant.epoch,
                    supplied_epoch: expected_epoch,
                });
            }
            for key in domains {
                if !grant.write_keys.contains(key) {
                    return Err(ArbiterError::NotPermitted {
                        reason: format!(
                            "lease {id} does not hold write authority for domain {}",
                            key.display_label()
                        ),
                    });
                }
                let granted_epoch = grant.domain_epochs.get(key).copied().unwrap_or(0);
                if let Some(ctrl) = inner.control_by_domain.get(key) {
                    if ctrl.epoch != granted_epoch {
                        return Err(ArbiterError::EpochRevoked {
                            current_epoch: ctrl.epoch,
                            supplied_epoch: expected_epoch,
                        });
                    }
                    if ctrl.holder == ControlHolder::Human {
                        return Err(ArbiterError::HumanTakeoverActive {
                            domain: key.display_label(),
                            reason: ctrl
                                .cause
                                .clone()
                                .unwrap_or_else(|| "human_takeover".to_owned()),
                        });
                    }
                } else if granted_epoch != 0 {
                    return Err(ArbiterError::EpochRevoked {
                        current_epoch: 0,
                        supplied_epoch: expected_epoch,
                    });
                }
            }
            return Ok(Some(grant.cancel.clone()));
        }

        // Ephemeral (lease_id = None): verify each required domain directly.
        let mut current_epoch = 0u64;
        for key in domains {
            if let Some(ctrl) = inner.control_by_domain.get(key) {
                current_epoch += ctrl.epoch;
                if ctrl.holder == ControlHolder::Human {
                    return Err(ArbiterError::HumanTakeoverActive {
                        domain: key.display_label(),
                        reason: ctrl
                            .cause
                            .clone()
                            .unwrap_or_else(|| "human_takeover".to_owned()),
                    });
                }
            }
        }
        if !domains.is_empty() && current_epoch != expected_epoch {
            return Err(ArbiterError::EpochRevoked {
                current_epoch,
                supplied_epoch: expected_epoch,
            });
        }
        Ok(None)
    }

    /// Restore a previously persisted latched emergency stop on daemon startup.
    pub fn restore_emergency_state(&self, latched: bool, epoch: u64, reason: Option<String>) {
        let mut inner = self.lock_inner();
        inner.emergency_latched = latched;
        inner.emergency_epoch = inner.emergency_epoch.max(epoch);
        inner.emergency_reason = reason;
    }

    /// Return current emergency stop reason (if latched).
    #[must_use]
    pub fn emergency_reason(&self) -> Option<String> {
        self.lock_inner().emergency_reason.clone()
    }

    /// Tear down an owner generation without synthesizing a physical emergency stop.
    pub fn revoke_runtime_grants(&self) {
        let domains: Vec<_> = self.lock_inner().control_by_domain.keys().cloned().collect();
        if !domains.is_empty() {
            self.revoke_domains_for_disconnect(&domains, "device_host_disposed");
        }
    }

    /// Revoke all active write grants touching `domains` on target disconnect or
    /// non-emergency stop (never sets human takeover or `emergency_latched`).
    pub fn revoke_domains_for_disconnect(
        &self,
        domains: &[PhysicalDomainKey],
        reason: impl Into<String>,
    ) -> u64 {
        let (epoch, _) = self.revoke_domains_detailed(domains, reason);
        epoch
    }

    /// Same as [`Self::revoke_domains_for_disconnect`], also returning summaries of
    /// every revoked active write grant so callers can flush held inputs per owner/domain.
    pub fn revoke_domains_detailed(
        &self,
        domains: &[PhysicalDomainKey],
        reason: impl Into<String>,
    ) -> (u64, Vec<RevokedGrantSummary>) {
        let reason = reason.into();
        let (revoked_epoch, listeners, cancelled_tokens, revoked_grants) = {
            let mut inner = self.lock_inner();
            let mut max_epoch = 0u64;
            for key in domains {
                inner.human_gestures.remove(key);
                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                ctrl.epoch = ctrl.epoch.saturating_add(1);
                if ctrl.holder == ControlHolder::Agent {
                    ctrl.holder = ControlHolder::Free;
                    ctrl.owner_id = None;
                }
                max_epoch = max_epoch.max(ctrl.epoch);
            }
            let mut tokens = Vec::new();
            let mut revoked = Vec::new();
            let to_remove: Vec<u64> = inner
                .active
                .iter()
                .filter(|(_, grant)| grant.write_keys.iter().any(|k| domains.contains(k)))
                .map(|(id, _)| *id)
                .collect();
            for id in to_remove {
                if let Some(grant) = inner.active.remove(&id) {
                    revoked.push(RevokedGrantSummary {
                        owner_id: grant.owner_id,
                        write_keys: grant.write_keys,
                    });
                    tokens.push(grant.cancel);
                }
            }
            (max_epoch, inner.listeners.clone(), tokens, revoked)
        };
        for token in cancelled_tokens {
            token.cancel();
        }
        let event = DomainRevocationEvent {
            domains: domains.to_vec(),
            epoch: revoked_epoch,
            emergency_stop: false,
            reason,
        };
        for listener in listeners {
            listener(event.clone());
        }
        (revoked_epoch, revoked_grants)
    }

    /// H1: First human DOWN preemption + continuous gesture begin.
    ///
    /// Immediately revokes all in-flight Agent write grants touching `domains`,
    /// bumps domain epochs so stale/queued agent steps cannot race back in, marks
    /// `session_id` as an active continuous human gesture (with NO 10s timeout),
    /// and NEVER downgrades a pre-existing `Human / ManualLock`.
    pub fn human_preempt_begin(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64, Vec<RevokedGrantSummary>), ArbiterError> {
        self.begin_gesture_on_connection(domains, session_id, owner_id, cause, None)
    }

    pub fn begin_gesture_on_connection(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        owner_id: &str,
        cause: Option<String>,
        connection: Option<u64>,
    ) -> Result<(ControlState, u64, Vec<RevokedGrantSummary>), ArbiterError> {
        let session_id = session_id.trim();
        if session_id.is_empty() || owner_id.trim().is_empty() {
            return Err(ArbiterError::NotPermitted {
                reason: "human_preempt_begin requires non-empty session_id and owner_id".to_owned(),
            });
        }
        let (state_out, revoked_epoch, listeners, cancelled_tokens, revoked_grants) = {
            let mut inner = self.lock_inner();
            if inner.emergency_latched {
                return Err(ArbiterError::EmergencyStopLatched {
                    epoch: inner.emergency_epoch,
                });
            }
            let to_remove: Vec<u64> = inner
                .active
                .iter()
                .filter(|(_, grant)| grant.write_keys.iter().any(|k| domains.contains(k)))
                .map(|(id, _)| *id)
                .collect();
            let mut tokens = Vec::new();
            let mut revoked = Vec::new();
            for id in to_remove {
                if let Some(grant) = inner.active.remove(&id) {
                    revoked.push(RevokedGrantSummary {
                        owner_id: grant.owner_id,
                        write_keys: grant.write_keys,
                    });
                    tokens.push(grant.cancel);
                }
            }

            for key in domains {
                let had_revoked = revoked.iter().any(|g| g.write_keys.contains(key));
                let gestures = inner.human_gestures.entry(key.clone()).or_default();
                let was_idle = gestures.is_empty();
                gestures.insert(
                    session_id.to_owned(),
                    HumanGesture {
                        owner: owner_id.to_owned(),
                        connection,
                    },
                );

                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                if ctrl.holder == ControlHolder::Human && ctrl.kind == ControlKind::ManualLock {
                    // Never downgrade an existing ManualLock!
                    if had_revoked {
                        ctrl.epoch = ctrl.epoch.saturating_add(1);
                    }
                } else {
                    if had_revoked || ctrl.holder != ControlHolder::Human || was_idle {
                        ctrl.epoch = ctrl.epoch.saturating_add(1);
                    }
                    ctrl.holder = ControlHolder::Human;
                    ctrl.kind = ControlKind::Soft;
                    ctrl.owner_id = Some(owner_id.to_owned());
                    ctrl.cause = cause.clone().or_else(|| Some("human_preempt_gesture".to_owned()));
                }
            }
            let effective = Self::effective_control_state_locked(&inner, domains);
            let effective_epoch = effective.epoch;
            (effective, effective_epoch, inner.listeners.clone(), tokens, revoked)
        };

        for token in cancelled_tokens {
            token.cancel();
        }
        let event = DomainRevocationEvent {
            domains: domains.to_vec(),
            epoch: revoked_epoch,
            emergency_stop: false,
            reason: cause.unwrap_or_else(|| "human_preempt_gesture".to_owned()),
        };
        for listener in listeners {
            listener(event.clone());
        }
        Ok((state_out, revoked_epoch, revoked_grants))
    }

    /// H1: Explicitly end a continuous human gesture (`UP` / `CANCEL` / `blur` /
    /// stream close / target disconnect).
    ///
    /// Preserves `ManualLock` if active; otherwise settles cleanly into `Soft` once
    /// the last overlapping human gesture session on that domain finishes so new
    /// intents can naturally reclaim control via `policy.last_actor_wins`.
    pub fn human_gesture_end(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        cause: Option<String>,
    ) -> (ControlState, u64, bool) {
        let (control, epoch, ended, _) = self.end_gesture_with_owner(domains, session_id, cause, None);
        (control, epoch, ended)
    }

    /// Return a release owner only on its last UP. Other panels may still hold
    /// keys on the same physical device, including under ManualLock.
    pub fn end_gesture_with_owner(
        &self,
        domains: &[PhysicalDomainKey],
        session_id: &str,
        cause: Option<String>,
        expected_connection: Option<u64>,
    ) -> (ControlState, u64, bool, Option<String>) {
        let session_id = session_id.trim();
        let mut inner = self.lock_inner();
        let mut ended_any = false;
        let mut owner = None;
        for key in domains {
            let mut removed_here = false;
            if let Some(set) = inner.human_gestures.get_mut(key) {
                if expected_connection.is_some()
                    && set.get(session_id).is_none_or(|g| g.connection != expected_connection)
                {
                    continue;
                }
                if let Some(ended) = set.remove(session_id) {
                    owner = Some(ended.owner);
                    removed_here = true;
                    ended_any = true;
                }
                if set.is_empty() {
                    inner.human_gestures.remove(key);
                }
            }
            let still_active = inner
                .human_gestures
                .get(key)
                .is_some_and(|s| !s.is_empty());
            if removed_here && !still_active {
                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                if !(ctrl.holder == ControlHolder::Human && ctrl.kind == ControlKind::ManualLock) {
                    ctrl.holder = ControlHolder::Human;
                    ctrl.kind = ControlKind::Soft;
                    if let Some(ref c) = cause {
                        ctrl.cause = Some(c.clone());
                    }
                }
            }
        }
        let effective = Self::effective_control_state_locked(&inner, domains);
        let epoch = effective.epoch;
        let release_owner = owner.filter(|id| {
            !domains.iter().any(|key| {
                inner
                    .human_gestures
                    .get(key)
                    .is_some_and(|sessions| sessions.values().any(|v| &v.owner == id))
            })
        });
        (effective, epoch, ended_any, release_owner)
    }

    /// Linearized high-priority takeover (human manual lock, human soft touch, or
    /// agent pause), returning `(ControlState, epoch)`.
    pub fn engage_takeover(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), ArbiterError> {
        let (state, epoch, _) =
            self.engage_takeover_detailed(domains, actor, kind, owner_id, cause)?;
        Ok((state, epoch))
    }

    /// Linearized high-priority takeover that also returns every revoked active
    /// write grant so callers can release held inputs on ALL affected domains/owners.
    pub fn engage_takeover_detailed(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: &str,
        cause: Option<String>,
    ) -> Result<(ControlState, u64, Vec<RevokedGrantSummary>), ArbiterError> {
        if actor == ActorOrigin::Agent && kind != ControlKind::AgentPause {
            return Err(ArbiterError::NotPermitted {
                reason: "agent callers may only set agent_pause, never human takeover".to_owned(),
            });
        }
        let holder = match actor {
            ActorOrigin::Human | ActorOrigin::System => ControlHolder::Human,
            ActorOrigin::Agent => ControlHolder::Agent,
        };
        let (state_out, revoked_epoch, listeners, cancelled_tokens, revoked_grants) = {
            let mut inner = self.lock_inner();
            if actor == ActorOrigin::Agent {
                for key in domains {
                    if let Some(ctrl) = inner.control_by_domain.get(key)
                        && ctrl.holder == ControlHolder::Human
                    {
                        return Err(ArbiterError::NotPermitted {
                            reason: format!(
                                "agent cannot overwrite human takeover lock on {}",
                                key.display_label()
                            ),
                        });
                    }
                }
            }

            for key in domains {
                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                ctrl.epoch = ctrl.epoch.saturating_add(1);
                ctrl.holder = holder;
                ctrl.kind = kind;
                ctrl.owner_id = Some(owner_id.to_owned());
                ctrl.cause = cause.clone();
            }
            let mut tokens = Vec::new();
            let mut revoked = Vec::new();
            let to_remove: Vec<u64> = inner
                .active
                .iter()
                .filter(|(_, grant)| grant.write_keys.iter().any(|k| domains.contains(k)))
                .map(|(id, _)| *id)
                .collect();
            for id in to_remove {
                if let Some(grant) = inner.active.remove(&id) {
                    revoked.push(RevokedGrantSummary {
                        owner_id: grant.owner_id,
                        write_keys: grant.write_keys,
                    });
                    tokens.push(grant.cancel);
                }
            }
            let control = Self::effective_control_state_locked(&inner, domains);
            (control.clone(), control.epoch, inner.listeners.clone(), tokens, revoked)
        };

        for token in cancelled_tokens {
            token.cancel();
        }
        let event = DomainRevocationEvent {
            domains: domains.to_vec(),
            epoch: revoked_epoch,
            emergency_stop: false,
            reason: cause.unwrap_or_else(|| "takeover".to_owned()),
        };
        for listener in listeners {
            listener(event.clone());
        }
        Ok((state_out, revoked_epoch, revoked_grants))
    }

    /// Engage a host-owned `Soft` pause (`host_session_paused`) without EVER
    /// overwriting a pre-existing `Human / ManualLock` (or needlessly double-bumping
    /// epoch on duplicate `Paused` notifications when already soft-paused by `owner_id`).
    ///
    /// Returns `Some(...)` when state transitioned or active grants were revoked;
    /// returns `None` when a stronger `Human / ManualLock` is preserved or an
    /// identical soft pause is already active with no grants to cancel.
    pub fn engage_host_soft_pause(
        &self,
        domains: &[PhysicalDomainKey],
        owner_id: &str,
        cause: Option<String>,
    ) -> Option<(ControlState, u64, Vec<RevokedGrantSummary>)> {
        let (state_out, revoked_epoch, listeners, cancelled_tokens, revoked_grants) = {
            let mut inner = self.lock_inner();
            let mut has_manual_lock = false;
            let mut already_same_soft = !domains.is_empty();
            for key in domains {
                match inner.control_by_domain.get(key) {
                    Some(ctrl)
                        if ctrl.holder == ControlHolder::Human
                            && ctrl.kind == ControlKind::ManualLock =>
                    {
                        has_manual_lock = true;
                        already_same_soft = false;
                    }
                    Some(ctrl)
                        if ctrl.holder == ControlHolder::Human
                            && ctrl.kind == ControlKind::Soft
                            && ctrl.owner_id.as_deref() == Some(owner_id) => {}
                    _ => {
                        already_same_soft = false;
                    }
                }
            }
            let to_remove: Vec<u64> = inner
                .active
                .iter()
                .filter(|(_, grant)| grant.write_keys.iter().any(|k| domains.contains(k)))
                .map(|(id, _)| *id)
                .collect();
            if has_manual_lock {
                // Preserve pre-existing Human/ManualLock untouched; only cancel any
                // stray active grants on those domains.
                let mut tokens = Vec::new();
                for id in to_remove {
                    if let Some(grant) = inner.active.remove(&id) {
                        tokens.push(grant.cancel);
                    }
                }
                drop(inner);
                for token in tokens {
                    token.cancel();
                }
                return None;
            }
            if already_same_soft && to_remove.is_empty() {
                return None;
            }

            for key in domains {
                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                ctrl.epoch = ctrl.epoch.saturating_add(1);
                ctrl.holder = ControlHolder::Human;
                ctrl.kind = ControlKind::Soft;
                ctrl.owner_id = Some(owner_id.to_owned());
                ctrl.cause = cause.clone();
            }
            let mut tokens = Vec::new();
            let mut revoked = Vec::new();
            for id in to_remove {
                if let Some(grant) = inner.active.remove(&id) {
                    revoked.push(RevokedGrantSummary {
                        owner_id: grant.owner_id,
                        write_keys: grant.write_keys,
                    });
                    tokens.push(grant.cancel);
                }
            }
            let control = Self::effective_control_state_locked(&inner, domains);
            (control.clone(), control.epoch, inner.listeners.clone(), tokens, revoked)
        };

        for token in cancelled_tokens {
            token.cancel();
        }
        let event = DomainRevocationEvent {
            domains: domains.to_vec(),
            epoch: revoked_epoch,
            emergency_stop: false,
            reason: cause.unwrap_or_else(|| "host_paused".to_owned()),
        };
        for listener in listeners {
            listener(event.clone());
        }
        Some((state_out, revoked_epoch, revoked_grants))
    }

    /// Release a takeover lock or agent pause.
    pub fn release_takeover(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), ArbiterError> {
        self.release_takeover_for_owner(domains, actor, None, cause)
    }

    /// Owner-checked variant of [`Self::release_takeover`].
    ///
    /// F03: When `actor == ActorOrigin::Agent`, releasing an `AgentPause` lock
    /// REQUIRES a non-empty `owner_id` that matches the lock's recorded owner.
    pub fn release_takeover_for_owner(
        &self,
        domains: &[PhysicalDomainKey],
        actor: ActorOrigin,
        owner_id: Option<&str>,
        cause: Option<String>,
    ) -> Result<(ControlState, u64), ArbiterError> {
        let mut inner = self.lock_inner();
        let req_owner = owner_id.map(str::trim).filter(|s| !s.is_empty());
        for key in domains {
            if let Some(ctrl) = inner.control_by_domain.get(key)
                && actor == ActorOrigin::Agent
            {
                if ctrl.holder == ControlHolder::Human {
                    return Err(ArbiterError::NotPermitted {
                        reason: format!(
                            "agent cannot release human takeover lock on {}",
                            key.display_label()
                        ),
                    });
                }
                if ctrl.holder == ControlHolder::Agent && ctrl.kind == ControlKind::AgentPause {
                    match (req_owner, ctrl.owner_id.as_deref()) {
                        (Some(req), Some(lock_owner)) if req == lock_owner => {}
                        (None, Some(lock_owner)) => {
                            return Err(ArbiterError::NotPermitted {
                                reason: format!(
                                    "agent release of agent_pause owned by '{lock_owner}' requires matching owner_id"
                                ),
                            });
                        }
                        (Some(req), Some(lock_owner)) => {
                            return Err(ArbiterError::NotPermitted {
                                reason: format!(
                                    "agent '{req}' cannot release agent_pause owned by '{lock_owner}'"
                                ),
                            });
                        }
                        (None, None) => {
                            return Err(ArbiterError::NotPermitted {
                                reason: "agent release of agent_pause requires non-empty owner_id"
                                    .to_owned(),
                            });
                        }
                        (Some(_), None) => {}
                    }
                }
            }
        }
        for key in domains {
            inner.human_gestures.remove(key);
            let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
            ctrl.epoch = ctrl.epoch.saturating_add(1);
            ctrl.holder = ControlHolder::Free;
            ctrl.kind = ControlKind::Soft;
            ctrl.owner_id = None;
            ctrl.cause = cause.clone();
        }
        let control = Self::effective_control_state_locked(&inner, domains);
        Ok((control.clone(), control.epoch))
    }

    /// Release a soft takeover lock ONLY if it is currently owned by `expected_owner_id`.
    ///
    /// Used by host `Resume` to symmetrically clear `"host_session_paused"` without
    /// ever disturbing an explicit `Human / ManualLock` or another owner's lock.
    pub fn release_soft_takeover_if_owner(
        &self,
        domains: &[PhysicalDomainKey],
        expected_owner_id: &str,
        cause: Option<String>,
    ) -> Option<(ControlState, u64)> {
        let mut inner = self.lock_inner();
        let mut changed = false;
        for key in domains {
            if let Some(ctrl) = inner.control_by_domain.get_mut(key)
                && ctrl.holder == ControlHolder::Human
                && ctrl.kind == ControlKind::Soft
                && ctrl.owner_id.as_deref() == Some(expected_owner_id)
            {
                ctrl.epoch = ctrl.epoch.saturating_add(1);
                ctrl.holder = ControlHolder::Free;
                ctrl.kind = ControlKind::Soft;
                ctrl.owner_id = None;
                ctrl.cause = cause.clone();
                changed = true;
            }
        }
        changed.then(|| {
            let control = Self::effective_control_state_locked(&inner, domains);
            let epoch = control.epoch;
            (control, epoch)
        })
    }

    /// Evaluate physical human pointer motion against the domain's configurable
    /// `auto_yield` & `deadband_px` policy.
    pub fn record_pointer_motion(
        &self,
        key: &PhysicalDomainKey,
        displacement_px: u32,
    ) -> Result<bool, ArbiterError> {
        let policy = self.control_state(key).policy;
        if !policy.auto_yield {
            return Ok(false);
        }
        if policy.deadband_px > 0 && displacement_px < policy.deadband_px {
            return Ok(false);
        }
        self.engage_takeover(
            std::slice::from_ref(key),
            ActorOrigin::Human,
            ControlKind::Soft,
            "human_pointer",
            Some(format!("auto_yield_motion_{displacement_px}px")),
        )?;
        Ok(true)
    }

    /// Global high-priority emergency stop: latches `emergency_latched = true`,
    /// increments `emergency_epoch` and EVERY tracked domain epoch ONCE,
    /// immediately cancels all active grants, and notifies listeners non-blockingly.
    pub fn engage_emergency_stop(&self, reason: String) -> (u64, Vec<PhysicalDomainKey>) {
        let (estop_epoch, affected_domains, listeners, cancelled_tokens) = {
            let mut inner = self.lock_inner();
            inner.emergency_latched = true;
            inner.emergency_epoch = inner.emergency_epoch.saturating_add(1);
            inner.emergency_reason = Some(reason.clone());
            inner.human_gestures.clear();
            let mut domains: Vec<PhysicalDomainKey> =
                inner.control_by_domain.keys().cloned().collect();
            if !domains.contains(&PhysicalDomainKey::Local) {
                domains.push(PhysicalDomainKey::Local);
            }
            for key in &domains {
                let ctrl = Self::control_mut(&mut inner.control_by_domain, key);
                ctrl.epoch = ctrl.epoch.saturating_add(1);
            }
            let tokens: Vec<ArbiterCancelToken> = inner
                .active
                .drain()
                .map(|(_, grant)| grant.cancel)
                .collect();
            (inner.emergency_epoch, domains, inner.listeners.clone(), tokens)
        };

        for token in cancelled_tokens {
            token.cancel();
        }
        let event = DomainRevocationEvent {
            domains: Vec::new(),
            epoch: estop_epoch,
            emergency_stop: true,
            reason,
        };
        for listener in listeners {
            listener(event.clone());
        }
        (estop_epoch, affected_domains)
    }

    /// Explicitly clear the latched emergency stop (requires Human/System origin).
    pub fn clear_emergency_stop(&self, actor: ActorOrigin) -> Result<u64, ArbiterError> {
        if actor == ActorOrigin::Agent {
            return Err(ArbiterError::NotPermitted {
                reason: "agent cannot clear latched emergency stop".to_owned(),
            });
        }
        let mut inner = self.lock_inner();
        inner.emergency_latched = false;
        inner.emergency_reason = None;
        inner.emergency_epoch = inner.emergency_epoch.saturating_add(1);
        Ok(inner.emergency_epoch)
    }

    /// Atomically move `grant_id` into quarantine, cancel its token, and return
    /// `(quarantine_id, owner_id, write_domains)` so callers can flush hardware inputs
    /// before releasing the domain lock to subsequent owners.
    pub fn quarantine_for_release(
        &self,
        grant_id: u64,
    ) -> Option<(u64, String, Vec<PhysicalDomainKey>)> {
        self.quarantine_for_release_checked(grant_id, None)
            .ok()
            .flatten()
    }

    /// Owner-checked variant of [`Self::quarantine_for_release`] (R6-02).
    ///
    /// When `expected_owner_id` is `Some(req)` and the active grant `grant_id` is owned
    /// by a different owner, returns `Err(ArbiterError::NotPermitted)` WITHOUT removing
    /// or cancelling the active grant.
    pub fn quarantine_for_release_checked(
        &self,
        grant_id: u64,
        expected_owner_id: Option<&str>,
    ) -> Result<Option<(u64, String, Vec<PhysicalDomainKey>)>, ArbiterError> {
        let req_owner = expected_owner_id;
        let (qid, owner_id, domains, tok) = {
            let mut inner = self.lock_inner();
            if let Some(req) = req_owner
                && let Some(active_grant) = inner.active.get(&grant_id)
                && active_grant.owner_id != req
            {
                return Err(ArbiterError::NotPermitted {
                    reason: format!(
                        "lease {grant_id} is owned by '{}', not '{req}'",
                        active_grant.owner_id
                    ),
                });
            }
            let Some(grant) = inner.active.remove(&grant_id) else {
                return Ok(None);
            };
            let tok = grant.cancel.clone();
            let owner_id = grant.owner_id.clone();
            let domains = grant.write_keys.clone();
            if domains.is_empty() {
                drop(inner);
                tok.cancel();
                return Ok(None);
            }
            inner.quarantined.insert(grant_id, grant);
            (grant_id, owner_id, domains, tok)
        };
        tok.cancel();
        Ok(Some((qid, owner_id, domains)))
    }
}

impl DomainArbiter for UnifiedDomainArbiter {
    fn try_acquire(
        &self,
        owner_id: &str,
        reservations: &[DomainReservation],
    ) -> Result<ReservationReceipt, Vec<DomainConflict>> {
        self.acquire_lease_with_policy(owner_id, reservations, None)
            .map(|acquired| acquired.receipt)
    }

    fn release(&self, grant_id: u64) {
        let cancelled = {
            let mut inner = self.lock_inner();
            if let Some(grant) = inner.active.remove(&grant_id) {
                for key in &grant.write_keys {
                    if let Some(ctrl) = inner.control_by_domain.get_mut(key)
                        && ctrl.holder == ControlHolder::Agent
                        && ctrl.owner_id.as_deref() == Some(grant.owner_id.as_str())
                        && ctrl.kind != ControlKind::AgentPause
                    {
                        ctrl.holder = ControlHolder::Free;
                        ctrl.owner_id = None;
                    }
                }
                Some(grant.cancel)
            } else {
                None
            }
        };
        if let Some(token) = cancelled {
            token.cancel();
        }
    }

    fn quarantine(&self, grant_id: u64) -> Option<u64> {
        let (qid, tok) = {
            let mut inner = self.lock_inner();
            let grant = inner.active.remove(&grant_id)?;
            let tok = grant.cancel.clone();
            if grant.write_keys.is_empty() {
                drop(inner);
                tok.cancel();
                return None;
            }
            inner.quarantined.insert(grant_id, grant);
            (grant_id, tok)
        };
        tok.cancel();
        Some(qid)
    }

    fn quarantine_domains(
        &self,
        holder_id: &str,
        domains: &[PhysicalDomainKey],
    ) -> Option<u64> {
        if domains.is_empty() {
            return None;
        }
        let mut inner = self.lock_inner();
        inner.next_grant_id = inner.next_grant_id.saturating_add(1);
        let qid = inner.next_grant_id;
        let mut domain_epochs = BTreeMap::new();
        let mut epoch = 0u64;
        for k in domains {
            let e = inner.control_by_domain.get(k).map(|c| c.epoch).unwrap_or(0);
            domain_epochs.insert(k.clone(), e);
            epoch = epoch.max(e);
        }
        let emergency_epoch = inner.emergency_epoch;
        inner.quarantined.insert(
            qid,
            ActiveWriteGrant {
                owner_id: holder_id.to_owned(),
                write_keys: domains.to_vec(),
                domain_epochs,
                epoch,
                emergency_epoch,
                borrowable_outer_grant: false,
                cancel: ArbiterCancelToken::new(),
            },
        );
        Some(qid)
    }

    fn release_quarantine(&self, quarantine_id: u64) {
        let mut inner = self.lock_inner();
        if let Some(grant) = inner.quarantined.remove(&quarantine_id) {
            for key in &grant.write_keys {
                if let Some(ctrl) = inner.control_by_domain.get_mut(key)
                    && ctrl.holder == ControlHolder::Agent
                    && ctrl.owner_id.as_deref() == Some(grant.owner_id.as_str())
                {
                    ctrl.holder = ControlHolder::Free;
                    ctrl.owner_id = None;
                }
            }
        }
    }

    fn epoch_for(&self, key: &PhysicalDomainKey) -> u64 {
        self.lock_inner()
            .control_by_domain
            .get(key)
            .map(|c| c.epoch)
            .unwrap_or(0)
    }

    fn is_emergency_latched(&self) -> bool {
        self.lock_inner().emergency_latched
    }

    fn has_active_write(&self, key: &PhysicalDomainKey) -> bool {
        self.lock_inner()
            .active
            .values()
            .any(|g| g.write_keys.contains(key))
    }

    fn subscribe_revocations(&self, listener: DomainRevocationListener) {
        self.lock_inner().listeners.push(listener);
    }
}

/// Safe UTF-8 ASCII case-insensitive prefix strip that NEVER slices mid-codepoint.
#[must_use]
pub fn strip_prefix_ascii_ci<'a>(input: &'a str, ascii_prefix: &str) -> Option<&'a str> {
    let prefix_len = ascii_prefix.len();
    let head = input.get(..prefix_len)?;
    if head.eq_ignore_ascii_case(ascii_prefix) {
        input.get(prefix_len..)
    } else {
        None
    }
}

/// Canonicalize an external target key or alias into its canonical identity string.
///
/// Safe for arbitrary UTF-8 (including non-ASCII host/VM/device names like `"pve:校园:103"`).
#[must_use]
pub fn canonicalize_target_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.eq_ignore_ascii_case("local:desktop")
        || trimmed.eq_ignore_ascii_case("local:primary")
        || trimmed.eq_ignore_ascii_case("local")
        || trimmed.eq_ignore_ascii_case("desktop")
    {
        return "local:primary".to_owned();
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "local:monitor-") {
        let idx = rest.trim();
        if !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()) {
            return format!("local:monitor-{idx}");
        }
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "local:window:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("local:window:{id}");
        }
    }

    if let Some(rest) = strip_prefix_ascii_ci(trimmed, "display:") {
        let name = rest.trim();
        if name.eq_ignore_ascii_case("primary") || name.eq_ignore_ascii_case("desktop") {
            return "local:primary".to_owned();
        }
        return format!("local:{name}");
    }

    // Unwrap optional `remote:` prefix safely on UTF-8 boundaries.
    let inner = strip_prefix_ascii_ci(trimmed, "remote:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed);

    if let Some(rest) = strip_prefix_ascii_ci(inner, "uu-device:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("uu-device:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "uuyc:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("uu-device:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "uu:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("uu:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "pve:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("pve:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "vnc:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("vnc:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "v42:") {
        let id = rest.trim();
        if !id.is_empty() {
            return format!("v42:{id}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "phone:") {
        let serial = rest.trim();
        if !serial.is_empty() {
            return format!("phone:{serial}");
        }
    }
    if let Some(rest) = strip_prefix_ascii_ci(inner, "android:") {
        let serial = rest.trim();
        if !serial.is_empty() {
            return format!("phone:{serial}");
        }
    }

    trimmed.to_owned()
}

/// Resolve every physical input domain touched when writing to `target_key`.
///
/// Key rule (63A §4.2):
/// - Local displays/windows (`local:*`, `\\.\DISPLAY*`, `display:*`) -> `[Local]`
/// - UU Remote Win32 foreground (`uu:*`, `uu-device:*`, `uuyc:*`, `remote:uu*`)
///   -> `[Remote(canonical), Local]` (atomically acquires both!)
/// - Non-UU remotes (`pve:*`, `vnc:*`, `v42:*`, `remote:*`) -> `[Remote(canonical)]`
/// - Android phones (`phone:*`, `android:*`) -> `[Phone(serial)]`
/// - Other opaque targets (`camera:*`, `ego:*`, etc.) -> `[Opaque(canonical)]`
#[must_use]
pub fn canonical_domains_for_target(target_key: &str) -> Vec<PhysicalDomainKey> {
    let canonical = canonicalize_target_key(target_key);
    if canonical.is_empty() {
        return Vec::new();
    }

    if canonical == "local:primary"
        || strip_prefix_ascii_ci(&canonical, "local:").is_some()
        || strip_prefix_ascii_ci(&canonical, r"\\.\DISPLAY").is_some()
        || strip_prefix_ascii_ci(&canonical, "display:").is_some()
    {
        return vec![PhysicalDomainKey::Local];
    }

    if let Some(serial) = strip_prefix_ascii_ci(&canonical, "phone:") {
        return vec![PhysicalDomainKey::Phone(serial.to_owned())];
    }

    // UU Remote Win32 foreground targets share the local physical cursor/keyboard!
    if strip_prefix_ascii_ci(&canonical, "uu-device:").is_some()
        || strip_prefix_ascii_ci(&canonical, "uu:").is_some()
    {
        return vec![
            PhysicalDomainKey::Remote(canonical),
            PhysicalDomainKey::Local,
        ];
    }

    if strip_prefix_ascii_ci(&canonical, "pve:").is_some()
        || strip_prefix_ascii_ci(&canonical, "vnc:").is_some()
        || strip_prefix_ascii_ci(&canonical, "v42:").is_some()
    {
        return vec![PhysicalDomainKey::Remote(canonical)];
    }

    if let Some(rest) = strip_prefix_ascii_ci(&canonical, "remote:") {
        let rest_trimmed = rest.trim();
        if !rest_trimmed.is_empty() {
            return vec![PhysicalDomainKey::Remote(rest_trimmed.to_owned())];
        }
    }

    vec![PhysicalDomainKey::Opaque(canonical)]
}

/// Normalize a reservation slice into deterministic sorted order with `Write`
/// superseding `PassiveRead` on duplicate keys.
#[must_use]
pub fn normalize_domain_reservations(
    reservations: &[DomainReservation],
) -> Vec<DomainReservation> {
    let mut merged: BTreeMap<PhysicalDomainKey, DomainAccess> = BTreeMap::new();
    for res in reservations {
        merged
            .entry(res.key.clone())
            .and_modify(|existing| {
                if res.access == DomainAccess::Write {
                    *existing = DomainAccess::Write;
                }
            })
            .or_insert(res.access);
    }
    merged
        .into_iter()
        .map(|(key, access)| DomainReservation { key, access })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uu_targets_require_both_remote_and_local_domains() {
        for alias in [
            "uu:5900566",
            "remote:uu:5900566",
            "uu-device:5900566",
            "uuyc:5900566",
            "remote:uu-device:5900566",
            "UU-DEVICE:5900566",
        ] {
            let domains = canonical_domains_for_target(alias);
            assert_eq!(domains.len(), 2, "alias {alias} must map to [Remote, Local]");
            assert!(
                domains.contains(&PhysicalDomainKey::Local),
                "alias {alias} must include Local"
            );
            assert!(
                matches!(domains[0], PhysicalDomainKey::Remote(_)),
                "alias {alias} first domain must be Remote"
            );
        }
    }

    #[test]
    fn non_uu_remotes_and_phones_do_not_claim_local() {
        assert_eq!(
            canonical_domains_for_target("pve:pve-lab:103"),
            vec![PhysicalDomainKey::Remote("pve:pve-lab:103".into())]
        );
        assert_eq!(
            canonical_domains_for_target("vnc:10.0.0.2:5900"),
            vec![PhysicalDomainKey::Remote("vnc:10.0.0.2:5900".into())]
        );
        assert_eq!(
            canonical_domains_for_target("v42:i-abc:desktop"),
            vec![PhysicalDomainKey::Remote("v42:i-abc:desktop".into())]
        );
        assert_eq!(
            canonical_domains_for_target("android:DEMO_PHONE_01"),
            vec![PhysicalDomainKey::Phone("DEMO_PHONE_01".into())]
        );
        assert_eq!(
            canonical_domains_for_target("phone:DEMO_PHONE_01"),
            vec![PhysicalDomainKey::Phone("DEMO_PHONE_01".into())]
        );
    }

    #[test]
    fn utf8_non_ascii_target_keys_never_panic() {
        assert_eq!(canonicalize_target_key("pve:校园:103"), "pve:校园:103");
        assert_eq!(
            canonicalize_target_key("PVE:校园:103"),
            "pve:校园:103"
        );
        assert_eq!(
            canonicalize_target_key("remote:uuyc:Demo MacBook"),
            "uu-device:Demo MacBook"
        );
        assert_eq!(
            canonicalize_target_key("local:window:窗口1"),
            "local:window:窗口1"
        );
        assert_eq!(
            canonical_domains_for_target("pve:校园:103"),
            vec![PhysicalDomainKey::Remote("pve:校园:103".into())]
        );
        assert_eq!(
            canonical_domains_for_target("uu-device:demo-mac"),
            vec![
                PhysicalDomainKey::Remote("uu-device:demo-mac".into()),
                PhysicalDomainKey::Local,
            ]
        );
    }

    #[test]
    fn normalize_upgrades_passive_read_to_write_and_sorts() {
        let out = normalize_domain_reservations(&[
            DomainReservation::passive_read(PhysicalDomainKey::Local),
            DomainReservation::write(PhysicalDomainKey::Phone("a".into())),
            DomainReservation::write(PhysicalDomainKey::Local),
        ]);
        assert_eq!(
            out,
            vec![
                DomainReservation::write(PhysicalDomainKey::Local),
                DomainReservation::write(PhysicalDomainKey::Phone("a".into())),
            ]
        );
    }

    #[test]
    fn active_grant_for_owner_borrows_matching_grant_and_honors_revocations() {
        let arbiter = UnifiedDomainArbiter::new();
        let phone = PhysicalDomainKey::Phone("ca03b197".into());
        let remote = PhysicalDomainKey::Remote("pve:lab:103".into());
        let owner = "operator:61b569ff-e144-4802-aa73-1361ef7facb2";

        // No grant yet -> None.
        assert!(
            arbiter
                .active_grant_for_owner(owner, std::slice::from_ref(&phone))
                .expect("query empty")
                .is_none()
        );

        // Operator acquires write grant on phone + remote.
        let receipt = arbiter
            .try_acquire(
                owner,
                &[
                    DomainReservation::write(phone.clone()),
                    DomainReservation::write(remote.clone()),
                ],
            )
            .expect("operator acquires outer write grant");

        // Same owner covering single subset domain or full set -> Some((grant_id, epoch, token)).
        let (gid, gep, tok) = arbiter
            .active_grant_for_owner(owner, std::slice::from_ref(&phone))
            .expect("borrow phone")
            .expect("must find active grant for phone");
        assert_eq!(gid, receipt.grant_id);
        assert_eq!(gep, receipt.epoch);
        assert!(!tok.is_cancelled());

        let (gid2, _, _) = arbiter
            .active_grant_for_owner(owner, &[phone.clone(), remote.clone()])
            .expect("borrow both")
            .expect("must find active grant for both domains");
        assert_eq!(gid2, receipt.grant_id);

        // Different owner, uncovered domain, or empty domain slice -> None.
        assert!(
            arbiter
                .active_grant_for_owner("operator:other-task", std::slice::from_ref(&phone))
                .expect("other owner")
                .is_none()
        );
        assert!(
            arbiter
                .active_grant_for_owner(owner, &[phone.clone(), PhysicalDomainKey::Local])
                .expect("uncovered domain")
                .is_none()
        );
        assert!(
            arbiter
                .active_grant_for_owner(owner, &[])
                .expect("empty domains")
                .is_none()
        );

        // Quarantined domain -> None.
        let qid = arbiter.quarantine(receipt.grant_id).expect("quarantine");
        assert!(tok.is_cancelled());
        assert!(
            arbiter
                .active_grant_for_owner(owner, std::slice::from_ref(&phone))
                .expect("quarantined query")
                .is_none()
        );
        arbiter.release_quarantine(qid);

        // Re-acquire and verify HumanTakeover immediately invalidates lookup.
        let receipt2 = arbiter
            .try_acquire(owner, &[DomainReservation::write(phone.clone())])
            .expect("reacquire after quarantine");
        assert!(
            arbiter
                .active_grant_for_owner(owner, std::slice::from_ref(&phone))
                .expect("active before takeover")
                .is_some()
        );
        arbiter
            .engage_takeover(
                std::slice::from_ref(&phone),
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human",
                Some("user_touch".into()),
            )
            .expect("human takeover");
        assert!(
            arbiter
                .active_grant_for_owner(owner, std::slice::from_ref(&phone))
                .expect("takeover invalidates grant")
                .is_none()
        );
        arbiter.release(receipt2.grant_id);
        arbiter
            .release_takeover(std::slice::from_ref(&phone), ActorOrigin::Human, None)
            .expect("release takeover");

        // Re-acquire and verify EmergencyStopLatched returns Err(EmergencyStopLatched).
        let _receipt3 = arbiter
            .try_acquire(owner, &[DomainReservation::write(phone.clone())])
            .expect("reacquire after takeover release");
        let (estop_epoch, _) = arbiter.engage_emergency_stop("panic".into());
        assert_eq!(
            arbiter
                .active_grant_for_owner(owner, std::slice::from_ref(&phone))
                .expect_err("estop must error"),
            ArbiterError::EmergencyStopLatched { epoch: estop_epoch }
        );
    }

    #[test]
    fn v2_tri_state_soft_override_defaults_and_manual_estop_floors() {
        let arbiter = UnifiedDomainArbiter::new();
        let local = PhysicalDomainKey::Local;
        let phone = PhysicalDomainKey::Phone("dev-1".into());
        let remote = PhysicalDomainKey::Remote("vnc:10.0.0.1:5900".into());

        // All device families default to last_actor_wins = true, auto_yield = false, deadband_px = 48.
        for key in [&local, &phone, &remote] {
            let policy = arbiter.control_state(key).policy;
            assert!(policy.last_actor_wins, "{key:?} must default last_actor_wins=true");
            assert!(!policy.auto_yield, "{key:?} must default auto_yield=false");
            assert_eq!(policy.deadband_px, crate::policy::DEFAULT_DEADBAND_PX);
        }

        // Engage Soft takeover on Local.
        arbiter
            .engage_takeover(
                std::slice::from_ref(&local),
                ActorOrigin::Human,
                ControlKind::Soft,
                "human",
                Some("soft_touch".into()),
            )
            .expect("soft takeover");

        // Explicit Some(false) / acquire_lease(..., false) yields to Soft.
        let deferred = arbiter
            .acquire_lease("agent-defer", &[DomainReservation::write(local.clone())], false)
            .expect_err("explicit false must yield to Soft");
        assert_eq!(deferred[0].reason, "human_soft_takeover");

        // None (try_acquire / acquire_lease_with_policy(..., None)) follows policy.last_actor_wins = true.
        let reclaimed = arbiter
            .try_acquire("agent-new", &[DomainReservation::write(local.clone())])
            .expect("try_acquire with default last_actor_wins=true must reclaim Soft");
        arbiter.release(reclaimed.grant_id);

        // When user explicitly sets policy.last_actor_wins = false, None yields while Some(true) overrides Soft.
        arbiter.set_policy(
            local.clone(),
            ControlPolicy {
                auto_yield: false,
                deadband_px: 48,
                last_actor_wins: false,
            },
        );
        arbiter
            .engage_takeover(
                std::slice::from_ref(&local),
                ActorOrigin::Human,
                ControlKind::Soft,
                "human",
                Some("soft_touch_2".into()),
            )
            .expect("soft takeover 2");
        let yielded = arbiter
            .try_acquire("agent-policy-defer", &[DomainReservation::write(local.clone())])
            .expect_err("policy last_actor_wins=false must block None override");
        assert_eq!(yielded[0].reason, "human_soft_takeover");
        let forced = arbiter
            .acquire_lease_with_policy(
                "agent-force",
                &[DomainReservation::write(local.clone())],
                Some(true),
            )
            .expect("explicit Some(true) reclaims Soft");
        arbiter.release(forced.receipt.grant_id);

        // ManualLock and EmergencyStop are NEVER penetrated even by Some(true).
        arbiter
            .engage_takeover(
                std::slice::from_ref(&local),
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human",
                Some("manual_lock".into()),
            )
            .expect("manual lock");
        let blocked_manual = arbiter
            .acquire_lease_with_policy(
                "agent-force",
                &[DomainReservation::write(local.clone())],
                Some(true),
            )
            .expect_err("ManualLock must never be penetrated");
        assert_eq!(blocked_manual[0].reason, "human_manual_lock");

        arbiter.engage_emergency_stop("physical_hotkey".into());
        let blocked_estop = arbiter
            .acquire_lease_with_policy(
                "agent-force",
                &[DomainReservation::write(phone.clone())],
                Some(true),
            )
            .expect_err("EmergencyStop must never be penetrated");
        assert_eq!(blocked_estop[0].reason, "emergency_stop_latched");
    }

    #[test]
    fn h1_human_preempt_begin_and_gesture_end_preserve_manual_lock_and_block_agent() {
        let arbiter = UnifiedDomainArbiter::new();
        let phone = PhysicalDomainKey::Phone("p-a".into());

        // Agent holds active write lease.
        let agent_lease = arbiter
            .acquire_lease_with_policy("agent-1", &[DomainReservation::write(phone.clone())], None)
            .expect("agent acquires");
        assert!(!agent_lease.cancel.is_cancelled());

        // First human DOWN immediately revokes in-flight agent grant and starts continuous gesture.
        let (st, epoch, revoked) = arbiter
            .human_preempt_begin(
                std::slice::from_ref(&phone),
                "panel-session-1",
                "human-panel",
                Some("pointer_down".into()),
            )
            .expect("preempt begin");
        assert!(agent_lease.cancel.is_cancelled());
        assert_eq!(revoked.len(), 1);
        assert_eq!(revoked[0].owner_id, "agent-1");
        assert_eq!(st.holder, ControlHolder::Human);
        assert_eq!(st.kind, ControlKind::Soft);
        assert!(epoch > agent_lease.receipt.epoch);
        assert!(arbiter.has_active_human_gesture(&phone));

        // During continuous gesture, even explicit Some(true) is blocked by human_gesture_active.
        let during = arbiter
            .acquire_lease_with_policy(
                "agent-2",
                &[DomainReservation::write(phone.clone())],
                Some(true),
            )
            .expect_err("active human gesture must block agent");
        assert_eq!(during[0].reason, "human_gesture_active");

        // Overlapping second session keeps gesture active after first ends.
        arbiter
            .human_preempt_begin(
                std::slice::from_ref(&phone),
                "panel-session-2",
                "human-panel",
                Some("second_finger".into()),
            )
            .expect("overlap begin");
        let (_, _, ended1) =
            arbiter.human_gesture_end(std::slice::from_ref(&phone), "panel-session-1", None);
        assert!(ended1);
        assert!(arbiter.has_active_human_gesture(&phone));

        // Ending last session settles into Soft; new intent reclaims cleanly via last_actor_wins.
        let (after_end, _, ended2) = arbiter.human_gesture_end(
            std::slice::from_ref(&phone),
            "panel-session-2",
            Some("pointer_up".into()),
        );
        assert!(ended2);
        assert!(!arbiter.has_active_human_gesture(&phone));
        assert_eq!(after_end.holder, ControlHolder::Human);
        assert_eq!(after_end.kind, ControlKind::Soft);

        let reclaimed = arbiter
            .try_acquire("agent-new", &[DomainReservation::write(phone.clone())])
            .expect("new intent reclaims Soft after gesture end");
        arbiter.release(reclaimed.grant_id);

        // Pre-existing ManualLock is NEVER downgraded by human_preempt_begin / human_gesture_end.
        arbiter
            .engage_takeover(
                std::slice::from_ref(&phone),
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human",
                Some("locked".into()),
            )
            .expect("manual lock");
        let (st_ml, _, _) = arbiter
            .human_preempt_begin(
                std::slice::from_ref(&phone),
                "panel-ml",
                "human-panel",
                None,
            )
            .expect("preempt under manual lock");
        assert_eq!(st_ml.kind, ControlKind::ManualLock);
        let (st_ml_end, _, _) =
            arbiter.human_gesture_end(std::slice::from_ref(&phone), "panel-ml", None);
        assert_eq!(st_ml_end.kind, ControlKind::ManualLock);
    }

    #[test]
    fn d3_ephemeral_grant_is_not_borrowable_while_outer_grant_is() {
        let arbiter = UnifiedDomainArbiter::new();
        let phone = PhysicalDomainKey::Phone("p-d3".into());

        let eph = arbiter
            .acquire_ephemeral_lease("shared-agent", &[DomainReservation::write(phone.clone())], None)
            .expect("acquire ephemeral");
        assert!(
            arbiter
                .active_grant_for_owner("shared-agent", std::slice::from_ref(&phone))
                .expect("lookup")
                .is_none(),
            "D3: ephemeral atomic lease must NOT be borrowable by another call with same owner_id"
        );
        arbiter.release(eph.receipt.grant_id);

        let outer = arbiter
            .acquire_lease_with_policy("operator:task-1", &[DomainReservation::write(phone.clone())], None)
            .expect("acquire outer");
        let borrowed = arbiter
            .active_grant_for_owner("operator:task-1", std::slice::from_ref(&phone))
            .expect("lookup")
            .expect("outer grant remains borrowable");
        assert_eq!(borrowed.0, outer.receipt.grant_id);
        arbiter.release(outer.receipt.grant_id);
    }

    #[test]
    fn d5_effective_control_state_aggregates_uu_compound_domains_and_checks_per_domain_epochs() {
        let arbiter = UnifiedDomainArbiter::new();
        let uu_domains = canonical_domains_for_target("uu-device:demo-1");
        assert_eq!(uu_domains.len(), 2);

        // Lock ONLY Local -> UU effective control state MUST report ManualLock & Local epoch!
        arbiter
            .engage_takeover(
                &[PhysicalDomainKey::Local],
                ActorOrigin::Human,
                ControlKind::ManualLock,
                "human",
                Some("local_lock".into()),
            )
            .expect("lock local");
        let eff_locked = arbiter.effective_control_state(&uu_domains);
        assert_eq!(eff_locked.holder, ControlHolder::Human);
        assert_eq!(eff_locked.kind, ControlKind::ManualLock);
        assert_eq!(eff_locked.epoch, 1);

        // Release Local -> Local epoch advances to 2 while Remote stays 0.
        arbiter
            .release_takeover(&[PhysicalDomainKey::Local], ActorOrigin::Human, None)
            .expect("release local");
        let eff_free = arbiter.effective_control_state(&uu_domains);
        assert_eq!(eff_free.holder, ControlHolder::Free);
        assert_eq!(eff_free.epoch, 2);

        // Per-domain epochs catch smaller component (Remote 0 -> 1) advancing even while max is 2!
        let snapshot_epochs = arbiter.domain_epochs(&uu_domains);
        assert_eq!(snapshot_epochs[&PhysicalDomainKey::Local], 2);
        assert_eq!(snapshot_epochs[&uu_domains[0]], 0);
        arbiter.verify_per_domain_epochs(&snapshot_epochs).expect("fresh match");

        arbiter.revoke_domains_for_disconnect(std::slice::from_ref(&uu_domains[0]), "remote_reset");
        assert!(matches!(
            arbiter.verify_per_domain_epochs(&snapshot_epochs),
            Err(ArbiterError::EpochRevoked {
                current_epoch: 1,
                supplied_epoch: 0
            })
        ));
    }

    #[test]
    fn r6_02_checked_quarantine_for_release_rejects_mismatched_owner_without_dropping_grant() {
        let arbiter = UnifiedDomainArbiter::new();
        let phone = PhysicalDomainKey::Phone("p-r6".into());
        let lease = arbiter
            .acquire_lease_with_policy("new-owner", &[DomainReservation::write(phone.clone())], None)
            .expect("acquire");

        let err = arbiter
            .quarantine_for_release_checked(lease.receipt.grant_id, Some("stale-owner"))
            .expect_err("wrong owner must be rejected");
        assert!(matches!(err, ArbiterError::NotPermitted { .. }));
        assert!(
            arbiter.has_active_write(&phone),
            "rejected release must leave active grant untouched"
        );
        assert!(!lease.cancel.is_cancelled());

        let (qid, owner, domains) = arbiter
            .quarantine_for_release_checked(lease.receipt.grant_id, Some("new-owner"))
            .expect("matching owner")
            .expect("quarantined");
        assert_eq!(qid, lease.receipt.grant_id);
        assert_eq!(owner, "new-owner");
        assert_eq!(domains, vec![phone]);
        arbiter.release_quarantine(qid);
    }
}
