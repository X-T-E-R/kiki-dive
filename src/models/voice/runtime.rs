//! Resident lazy `VoiceRuntime` — single owner of local/custom voice execution per config dir.
//!
//! Strict invariants (`DESIGN_LOCAL_VOICE_HUB_63A.md` §1.1, §2.4):
//! - Construction reads ONLY config/receipt metadata: ZERO model loading, ZERO ORT sessions,
//!   ZERO GPU worker probes, ZERO subprocesses, ZERO mic capture, ZERO network traffic.
//! - Idle TTL counts strictly via monotonic `Instant` starting when the LAST active lease returns;
//!   `idle_unload_secs == 0` disables idle unloading during `On`, NEVER overriding manual unload,
//!   cancel, or shutdown.
//! - Manual unload cancels active streams and preserves user config & installed packages. It lasts
//!   until the slot is used again or the assistant is powered on again.
//! - `transcribe-cpp` and `audio.cpp` run one process for all slots. Hot-switch, idle sweep and
//!   manual unload release that process only once no other slot is using it.
//! - Hot-switching verifies candidate receipt/load before publishing; on failure, previous binding
//!   is retained and returned cleanly.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use kiki_dive_contract::voice_hub::{
    CustomProviderKind, DaemonVoiceApplyPayload, DaemonVoiceSelfTestPayload, MicRoute,
    PackageRef, SelectVoiceResult, SelectVoiceStatus, SetVoiceResidencyRequest,
    SetVoiceResidencyResult, VoiceBinding, VoiceDefinitionKind, VoiceError, VoiceHostCapabilities,
    VoiceHostKind, VoiceOperation, VoiceOperationKind, VoiceOperationPhase,
    VoiceProviderDefinition, VoiceResidencyAction, VoiceScope, VoiceSlot, VoiceSlotPhase,
    VoiceSlotState, VoiceState, VoiceTestReceipt,
};
use futures::stream;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::config::VoiceConfig;
use crate::models::tts::{Synthesize, TtsSynthesisRequest};
use crate::models::{Ctx, Input, ModelError, Output, Pcm, Speech, SpeechEvent};

use super::capabilities::{
    probe_host_capabilities, require_system_voice, require_transcribe_worker,
};
use super::definitions::VoiceDefinitionStore;
use super::receipts::{PackageLeaseLock, load_receipt, resolve_layout_files};

/// Finalized speech-to-text utterance emitted when `MicRoute::SpeechText` is active.
/// Consumers (desktop shell / active Chat or SkyDive session) deduplicate by
/// `(session_epoch, utterance_id)` and drop stale epochs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSpeechFinal {
    pub session_epoch: u64,
    pub scope: VoiceScope,
    pub utterance_id: String,
    pub text: String,
}

const WAKE_CONFLICT: &str = "wake_requires_local_asr";

/// Optional callback registered by the daemon host so slot unload immediately interrupts
/// downstream consumers (such as active TTS playback in `UserMessageDeliveryService`).
pub type SlotUnloadHook = Arc<dyn Fn(VoiceScope, VoiceSlot) + Send + Sync>;

struct CachedWorkerEntry {
    fingerprint: String,
    handle: Arc<dyn Any + Send + Sync>,
    package_leases: Vec<PackageLeaseLock>,
    shutdown: Box<dyn Fn() + Send + Sync>,
}

/// RAII lease guard tracking an active in-flight voice execution on a slot.
/// Dropping the guard decrements `active_leases`, starts the monotonic idle-TTL clock
/// when the last lease returns, and wakes any pending `set_residency(Unload)` waiter.
pub struct SlotLeaseGuard {
    runtime: Arc<VoiceRuntime>,
    key: SlotKey,
    slot_cancel: CancellationToken,
    _package_leases: Vec<PackageLeaseLock>,
}

impl SlotLeaseGuard {
    /// Record exactly what the engine reported for this lease; unreported fields are cleared.
    /// Ignored once the slot was unloaded, rebound or powered off, so a load finishing late
    /// cannot claim residency for a model the slot no longer owns.
    pub(crate) fn mark_resident(
        &self,
        resident: bool,
        backend: Option<&str>,
        device: Option<&str>,
    ) {
        let mut inner = self.runtime.inner.lock().unwrap_or_else(|e| e.into_inner());
        if self.slot_cancel.is_cancelled() {
            return;
        }
        if resident {
            inner.evict_displaced_models(self.key);
        }
        let Some(entry) = inner.slots.get_mut(&self.key) else {
            return;
        };
        let unchanged = entry.state.resident == resident
            && entry.state.actual_backend.as_deref() == backend
            && entry.state.device.as_deref() == device;
        if unchanged {
            return;
        }
        entry.state.resident = resident;
        if resident {
            entry.state.phase = VoiceSlotPhase::Active;
        }
        entry.state.actual_backend = backend.map(str::to_owned);
        entry.state.device = device.map(str::to_owned);
        self.runtime.emit_state_locked(&mut inner);
    }
}

impl Drop for SlotLeaseGuard {
    fn drop(&mut self) {
        self.runtime.end_lease(self.key.scope, self.key.slot);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SlotKey {
    scope: VoiceScope,
    slot: VoiceSlot,
}

/// Engine process serving every slot of its kind, holding one model at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedEngine {
    TranscribeCpp,
    AudioCpp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SharedClaim {
    engine: SharedEngine,
    package: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SlotPause {
    #[default]
    None,
    /// `set_residency(Unload)` is still draining this slot.
    Unloading,
    /// Manually unloaded, until the next use, resume, rebind or power cycle.
    Unloaded,
}

struct SlotEntry {
    state: VoiceSlotState,
    active_leases: usize,
    last_lease_returned: Option<Instant>,
    slot_cancel: CancellationToken,
    package_leases: Vec<PackageLeaseLock>,
    pause: SlotPause,
    /// Shared engine this slot last leased; cleared when the slot lets go of it.
    shared: Option<SharedClaim>,
}

impl SlotEntry {
    fn claims(&self, engine: SharedEngine) -> bool {
        self.shared.as_ref().is_some_and(|claim| claim.engine == engine)
    }

    fn is_using(&self, engine: SharedEngine) -> bool {
        self.claims(engine)
            && self.pause == SlotPause::None
            && (self.state.resident || self.active_leases > 0)
    }

    fn configured_binding(&self) -> &VoiceBinding {
        if matches!(self.state.active, VoiceBinding::Disabled) {
            &self.state.desired
        } else {
            &self.state.active
        }
    }

    fn resume(&mut self, power_on: bool) {
        self.pause = SlotPause::None;
        self.state.error = None;
        self.state.phase =
            if power_on && !matches!(self.state.desired, VoiceBinding::Disabled) {
                self.state.active = self.state.desired.clone();
                VoiceSlotPhase::Active
            } else {
                VoiceSlotPhase::Unloaded
            };
    }

    fn clear_residency(&mut self, phase: VoiceSlotPhase) {
        self.shared = None;
        self.last_lease_returned = None;
        self.package_leases.clear();
        self.state.resident = false;
        self.state.phase = phase;
        self.state.actual_backend = None;
        self.state.device = None;
    }
}

struct OperationEntry {
    operation: VoiceOperation,
    started_at: Instant,
    cancel: CancellationToken,
}

struct RuntimeInner {
    host_id: String,
    revision: u64,
    session_epoch: u64,
    selection_revision: u64,
    power_on: bool,
    active_scope: VoiceScope,
    capabilities: VoiceHostCapabilities,
    slots: BTreeMap<SlotKey, SlotEntry>,
    operations: BTreeMap<String, OperationEntry>,
    /// Deduplication map `requestId -> operationId`.
    request_index: BTreeMap<String, String>,
    /// Deduplication ring for emitted `VoiceSpeechFinal` `(session_epoch, utterance_id)`.
    recent_utterances: VecDeque<(u64, String)>,
    /// Persistent resident native workers (e.g. Sherpa ASR / TTS threads) keyed by `(scope, slot)`
    /// so unloading one scope's slot never tears down another scope's active cached worker (`B0-1/B0-3`).
    cached_workers: BTreeMap<SlotKey, CachedWorkerEntry>,
    /// Optional shared `transcribe-cpp` supervisor handle (lazy, spawned only on first TC use).
    tc_supervisor: Option<Arc<super::transcribe_supervisor::TranscribeSupervisor>>,
    /// Optional shared `audio.cpp` server handle (lazy, spawned only on first AC use).
    ac_server: Option<Arc<super::audiocpp_server::AudioCppServerManager>>,
    /// Optional daemon hook notified on slot unload (e.g. barge-in active TTS playback).
    slot_unload_hook: Option<SlotUnloadHook>,
    /// The user turned wake words on; see [`VoiceRuntime::set_wake_required`].
    wake_required: bool,
}

impl RuntimeInner {
    /// Shared engines claimed by `leaving` that no other slot is using.
    fn releasable_engines(&self, leaving: &[SlotKey]) -> Vec<SharedEngine> {
        [SharedEngine::TranscribeCpp, SharedEngine::AudioCpp]
            .into_iter()
            .filter(|engine| {
                self.slots
                    .iter()
                    .any(|(key, entry)| leaving.contains(key) && entry.claims(*engine))
                    && !self
                        .slots
                        .iter()
                        .any(|(key, entry)| !leaving.contains(key) && entry.is_using(*engine))
            })
            .collect()
    }

    /// Queue the unload of every engine only `leaving` still uses. The caller holds the runtime
    /// lock, so a lease taken afterwards queues its load behind this unload.
    fn begin_engine_unload(&self, leaving: &[SlotKey]) -> EngineUnload {
        let engines = self.releasable_engines(leaving);
        EngineUnload {
            tc: self
                .tc_supervisor
                .as_ref()
                .filter(|_| engines.contains(&SharedEngine::TranscribeCpp))
                .map(|tc| tc.unload()),
            ac: self
                .ac_server
                .clone()
                .filter(|_| engines.contains(&SharedEngine::AudioCpp)),
        }
    }

    /// Loading `holder`'s model replaced whatever model the shared engine held for other slots.
    fn evict_displaced_models(&mut self, holder: SlotKey) {
        let Some(claim) = self.slots.get(&holder).and_then(|entry| entry.shared.clone()) else {
            return;
        };
        for (key, entry) in &mut self.slots {
            if *key != holder
                && entry.active_leases == 0
                && entry.state.resident
                && entry.claims(claim.engine)
                && entry.shared.as_ref() != Some(&claim)
            {
                entry.clear_residency(VoiceSlotPhase::Unloaded);
            }
        }
    }
}

/// Unload of shared engines started by [`RuntimeInner::begin_engine_unload`].
struct EngineUnload {
    tc: Option<super::transcribe_supervisor::Unloading>,
    ac: Option<Arc<super::audiocpp_server::AudioCppServerManager>>,
}

impl EngineUnload {
    /// Wait for the engines outside the runtime lock and return those that did not confirm.
    fn wait(self) -> Vec<(SharedEngine, String)> {
        let mut failures = Vec::new();
        if self.tc.is_some_and(|unloading| !unloading.wait()) {
            failures.push((
                SharedEngine::TranscribeCpp,
                "transcribe-cpp worker did not exit after unload".to_owned(),
            ));
        }
        if let Some(ac) = self.ac
            && let Err(err) = ac.unload_models_blocking()
        {
            failures.push((
                SharedEngine::AudioCpp,
                format!("audio.cpp unload failed: {err}"),
            ));
        }
        failures
    }
}

/// Lightweight activation check run on cold-On and Off->On transitions (ZERO ONNX loading).
/// Ensures a pre-existing legacy/incompatible Sherpa TTS package on disk is never falsely
/// promoted to `Active`, while preserving the user's saved `desired` binding and disk files.
fn check_slot_activation_compatibility(
    config_dir: &Path,
    slot: VoiceSlot,
    binding: &VoiceBinding,
) -> Result<(), VoiceError> {
    if slot != VoiceSlot::Tts {
        return Ok(());
    }
    let VoiceBinding::Package {
        package, options, ..
    } = binding
    else {
        return Ok(());
    };
    let receipt = load_receipt(config_dir, package)?;
    if receipt.engine != "sherpa" {
        return Ok(());
    }
    super::sherpa_tts::validate_tts_recipe_for_selection(&receipt, options)?;
    Ok(())
}

/// Unique per-config-dir lazy voice runtime shared across daemon IPC, `RoutePlan` ASR binding,
/// `build_tts_backend`, and silent self-testing.
pub struct VoiceRuntime {
    config_dir: PathBuf,
    inner: Mutex<RuntimeInner>,
    lease_cv: Condvar,
    state_tx: broadcast::Sender<VoiceState>,
    speech_tx: broadcast::Sender<VoiceSpeechFinal>,
    utterance_seq: AtomicU64,
}

impl VoiceRuntime {
    /// Create a completely lazy `VoiceRuntime` seeded from `[voice]` config with `power_on = false`.
    /// Does ZERO model loading, ZERO GPU probing, ZERO subprocess spawning, ZERO mic capture.
    pub fn new(config_dir: PathBuf, voice_cfg: &VoiceConfig, host_kind: VoiceHostKind) -> Arc<Self> {
        Self::new_with_power(config_dir, voice_cfg, host_kind, false)
    }

    /// Create a completely lazy `VoiceRuntime` seeded from `[voice]` config and the daemon's
    /// authoritative initial power state (`initial_power_on = !embedded` for standalone daemons).
    /// Even when `initial_power_on == true`, residency remains strictly lazy (`resident = false`)
    /// with ZERO model loading, ZERO subprocess spawning, and ZERO mic capture during startup.
    pub fn new_with_power(
        config_dir: PathBuf,
        voice_cfg: &VoiceConfig,
        host_kind: VoiceHostKind,
        initial_power_on: bool,
    ) -> Arc<Self> {
        let host_id = format!("voice-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple());
        let capabilities = probe_host_capabilities(&config_dir, host_kind);

        let mut slots = BTreeMap::new();
        for scope in [VoiceScope::All, VoiceScope::Chat, VoiceScope::Skydive] {
            for slot in [VoiceSlot::Asr, VoiceSlot::Refiner, VoiceSlot::Tts] {
                let desired = voice_cfg.desired_binding(scope, slot);
                let idle_unload_secs = voice_cfg.idle_unload_secs_for(scope, slot);
                let mic_route = if slot == VoiceSlot::Asr {
                    Some(voice_cfg.mic_route_for(scope))
                } else {
                    None
                };
                let (active, phase, error) =
                    if initial_power_on && !matches!(desired, VoiceBinding::Disabled) {
                        match check_slot_activation_compatibility(&config_dir, slot, &desired) {
                            Ok(()) => (desired.clone(), VoiceSlotPhase::Active, None),
                            Err(err) => (VoiceBinding::Disabled, VoiceSlotPhase::Error, Some(err)),
                        }
                    } else {
                        (VoiceBinding::Disabled, VoiceSlotPhase::Unloaded, None)
                    };
                slots.insert(
                    SlotKey { scope, slot },
                    SlotEntry {
                        state: VoiceSlotState {
                            scope,
                            slot,
                            desired,
                            active,
                            resident: false,
                            phase,
                            actual_backend: None,
                            device: None,
                            idle_unload_secs,
                            mic_route,
                            error,
                        },
                        active_leases: 0,
                        last_lease_returned: None,
                        slot_cancel: CancellationToken::new(),
                        package_leases: Vec::new(),
                        pause: SlotPause::None,
                        shared: None,
                    },
                );
            }
        }

        let (state_tx, _) = broadcast::channel(64);
        let (speech_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            config_dir,
            inner: Mutex::new(RuntimeInner {
                host_id,
                revision: 1,
                session_epoch: u64::from(initial_power_on),
                selection_revision: voice_cfg.selection_revision,
                power_on: initial_power_on,
                active_scope: VoiceScope::All,
                capabilities,
                slots,
                operations: BTreeMap::new(),
                request_index: BTreeMap::new(),
                recent_utterances: VecDeque::new(),
                cached_workers: BTreeMap::new(),
                tc_supervisor: None,
                ac_server: None,
                slot_unload_hook: None,
                wake_required: false,
            }),
            lease_cv: Condvar::new(),
            state_tx,
            speech_tx,
            utterance_seq: AtomicU64::new(1),
        })
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn subscribe_state(&self) -> broadcast::Receiver<VoiceState> {
        self.state_tx.subscribe()
    }

    pub fn subscribe_speech_final(&self) -> broadcast::Receiver<VoiceSpeechFinal> {
        self.speech_tx.subscribe()
    }

    /// Number of active downstream subscribers listening for `VoiceSpeechFinal`
    /// (e.g. desktop shell Chat / SkyDive session bridge).
    pub fn speech_subscriber_count(&self) -> usize {
        self.speech_tx.receiver_count()
    }

    pub fn set_slot_unload_hook(&self, hook: SlotUnloadHook) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.slot_unload_hook = Some(hook);
    }

    /// Tell the runtime whether `control.wake_enabled` is set. An ASR provider that sends audio
    /// off this machine cannot be combined with wake words: selecting one is then refused, and one
    /// that is already selected reports the conflict on its slot.
    pub fn set_wake_required(&self, wake_required: bool) {
        let asr: Vec<(SlotKey, VoiceBinding)> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.wake_required = wake_required;
            inner
                .slots
                .iter()
                .filter(|(key, _)| key.slot == VoiceSlot::Asr)
                .map(|(key, entry)| (*key, entry.configured_binding().clone()))
                .collect()
        };
        let conflicts: Vec<(SlotKey, VoiceBinding, Option<VoiceError>)> = asr
            .into_iter()
            .map(|(key, binding)| {
                let conflict = if wake_required {
                    self.wake_conflict(&binding)
                } else {
                    None
                };
                (key, binding, conflict)
            })
            .collect();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for (key, binding, conflict) in conflicts {
            let Some(entry) = inner.slots.get_mut(&key) else {
                continue;
            };
            let reported = entry
                .state
                .error
                .as_ref()
                .is_some_and(|err| err.code == WAKE_CONFLICT);
            if *entry.configured_binding() == binding && (conflict.is_some() || reported) {
                changed |= conflict.is_some() != reported;
                entry.state.error = conflict;
            }
        }
        if changed {
            self.emit_state_locked(&mut inner);
        }
    }

    fn wake_conflict(&self, binding: &VoiceBinding) -> Option<VoiceError> {
        let VoiceBinding::Profile { profile_id } = binding else {
            return None;
        };
        let definition = VoiceDefinitionStore::for_config_dir(&self.config_dir)
            .get(VoiceDefinitionKind::Provider, profile_id, None)
            .ok()?
            .provider?;
        let remote = definition.kind == CustomProviderKind::Http
            && definition
                .http
                .is_some_and(|spec| !super::custom_http::is_local(&spec));
        remote.then(|| {
            VoiceError::new(
                WAKE_CONFLICT,
                "select",
                crate::models::speech::WAKE_NEEDS_LOCAL_ASR,
                false,
            )
        })
    }

    pub fn set_active_scope(&self, scope: VoiceScope) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_scope = scope;
    }

    pub fn active_scope(&self) -> VoiceScope {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_scope
    }

    pub fn is_powered_on(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .power_on
    }

    /// Resolve effective microphone route for `scope` (`scope` override > `All`).
    pub fn effective_mic_route(&self, scope: VoiceScope) -> MicRoute {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let resolved_scope = if scope == VoiceScope::All {
            inner.active_scope
        } else {
            scope
        };
        if resolved_scope != VoiceScope::All
            && let Some(entry) = inner.slots.get(&SlotKey {
                scope: resolved_scope,
                slot: VoiceSlot::Asr,
            })
        {
            let has_override = !matches!(entry.state.active, VoiceBinding::Disabled)
                || !matches!(entry.state.desired, VoiceBinding::Disabled);
            if has_override && let Some(route) = entry.state.mic_route {
                return route;
            }
        }
        inner
            .slots
            .get(&SlotKey {
                scope: VoiceScope::All,
                slot: VoiceSlot::Asr,
            })
            .and_then(|e| e.state.mic_route)
            .unwrap_or(MicRoute::EngineAudio)
    }

    /// Resolve the user-configured binding for `(scope, slot)`, ignoring a temporary manual
    /// unload: `MicRoute::SpeechText` routing must not fall back to raw SkyDive mic capture
    /// while ASR is unloaded, and the next use of the slot loads this binding again.
    fn configured_binding(&self, scope: VoiceScope, slot: VoiceSlot) -> VoiceBinding {
        let resolved_scope = self.resolve_slot_scope(scope, slot);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .slots
            .get(&SlotKey {
                scope: resolved_scope,
                slot,
            })
            .map(|entry| entry.configured_binding().clone())
            .unwrap_or(VoiceBinding::Disabled)
    }

    /// True when the active scope has a concrete local/custom ASR binding paired with
    /// `MicRoute::SpeechText` (used to block SkyDive raw mic uplink and route speech text).
    /// Intentionally independent of a manual unload: pausing/unloading ASR suspends local
    /// capture without re-opening raw SkyDive microphone uplink; only explicitly switching back
    /// to `MicRoute::EngineAudio` (or `NativeEngine`/`Disabled`) re-enables raw mic uplink.
    pub fn is_speech_text_routed(&self, scope: VoiceScope) -> bool {
        if self.effective_mic_route(scope) != MicRoute::SpeechText {
            return false;
        }
        matches!(
            self.configured_binding(scope, VoiceSlot::Asr),
            VoiceBinding::Package { .. } | VoiceBinding::Profile { .. }
        )
    }

    /// Publish a finalized speech-to-text utterance on the runtime broadcast channel,
    /// deduplicated by `(session_epoch, utterance_id)`.
    pub fn publish_speech_final(
        &self,
        scope: Option<VoiceScope>,
        utterance_id: Option<String>,
        text: String,
    ) -> Option<VoiceSpeechFinal> {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.power_on {
            return None;
        }
        let epoch = inner.session_epoch;
        let resolved_scope = scope.unwrap_or(inner.active_scope);
        let id = utterance_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let seq = self.utterance_seq.fetch_add(1, Ordering::Relaxed);
                format!("u-{epoch}-{seq}")
            });
        let key = (epoch, id.clone());
        if inner.recent_utterances.iter().any(|existing| existing == &key) {
            return None;
        }
        inner.recent_utterances.push_back(key);
        while inner.recent_utterances.len() > 64 {
            inner.recent_utterances.pop_front();
        }
        let event = VoiceSpeechFinal {
            session_epoch: epoch,
            scope: resolved_scope,
            utterance_id: id,
            text: trimmed,
        };
        let _ = self.speech_tx.send(event.clone());
        Some(event)
    }

    pub fn snapshot(&self) -> VoiceState {
        let host_kind = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.capabilities.host_kind
        };
        let capabilities = probe_host_capabilities(&self.config_dir, host_kind);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.capabilities != capabilities {
            inner.capabilities = capabilities;
            return self.emit_state_locked(&mut inner);
        }
        Self::snapshot_locked(&inner)
    }

    /// Public state projection (`voice_get_state` / `VoiceInspect` / `VoiceSubscribeEvents`).
    /// Never exposes raw `test_receipt`, `receipt`, transcript text, or upstream error details;
    /// full receipts are strictly served via targeted `get_operation(operation_id)`.
    fn snapshot_locked(inner: &RuntimeInner) -> VoiceState {
        VoiceState {
            host_id: inner.host_id.clone(),
            revision: inner.revision,
            session_epoch: inner.session_epoch,
            selection_revision: inner.selection_revision,
            capabilities: inner.capabilities.clone(),
            bindings: inner.slots.values().map(|e| e.state.clone()).collect(),
            operations: inner
                .operations
                .values()
                .map(|o| {
                    let mut op = o.operation.clone();
                    if !op.phase.is_terminal() {
                        op.elapsed_ms = o.started_at.elapsed().as_millis() as u64;
                    }
                    op.test_receipt = None;
                    op.receipt = None;
                    op.error = op.error.as_ref().map(sanitize_public_voice_error);
                    op
                })
                .collect(),
        }
    }

    fn emit_state_locked(&self, inner: &mut RuntimeInner) -> VoiceState {
        inner.revision = inner.revision.saturating_add(1);
        let snap = Self::snapshot_locked(inner);
        let _ = self.state_tx.send(snap.clone());
        snap
    }

    /// Synchronize Wave 2 assistant power transitions (`Off` / `On`).
    /// Turning `Off` immediately cancels in-flight voice work, tears down resident engines/subprocesses,
    /// releases cached persistent workers and package locks, and clears active bindings without losing
    /// `desired` user preferences. Turning `On` activates saved `desired` bindings lazily (`resident = false`).
    pub fn set_power_state(&self, power_on: bool, session_epoch: u64) -> VoiceState {
        let (tc_to_stop, ac_to_stop, cached_to_stop, hook_to_call, snap) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.power_on != power_on {
                for entry in inner.slots.values_mut() {
                    entry.pause = SlotPause::None;
                }
            }
            inner.power_on = power_on;
            inner.session_epoch = session_epoch;
            let mut tc_stop = None;
            let mut ac_stop = None;
            let mut cached_stop = Vec::new();
            let mut hook = None;
            if !power_on {
                hook = inner.slot_unload_hook.clone();
                for entry in inner.slots.values_mut() {
                    entry.slot_cancel.cancel();
                    entry.slot_cancel = CancellationToken::new();
                    entry.clear_residency(VoiceSlotPhase::Unloaded);
                    entry.state.active = VoiceBinding::Disabled;
                }
                for op in inner.operations.values_mut() {
                    if !op.operation.phase.is_terminal() {
                        op.cancel.cancel();
                        op.operation.phase = VoiceOperationPhase::Cancelled;
                        op.operation.elapsed_ms = op.started_at.elapsed().as_millis() as u64;
                    }
                }
                cached_stop = std::mem::take(&mut inner.cached_workers)
                    .into_values()
                    .collect();
                tc_stop = inner.tc_supervisor.take();
                ac_stop = inner.ac_server.take();
            } else {
                for entry in inner.slots.values_mut() {
                    if entry.pause == SlotPause::None
                        && !matches!(entry.state.desired, VoiceBinding::Disabled)
                    {
                        match check_slot_activation_compatibility(
                            &self.config_dir,
                            entry.state.slot,
                            &entry.state.desired,
                        ) {
                            Ok(()) => {
                                entry.state.active = entry.state.desired.clone();
                                entry.state.phase = VoiceSlotPhase::Active;
                                entry.state.error = None;
                            }
                            Err(err) => {
                                entry.state.active = VoiceBinding::Disabled;
                                entry.state.phase = VoiceSlotPhase::Error;
                                entry.state.error = Some(err);
                            }
                        }
                    }
                }
            }
            let snap = self.emit_state_locked(&mut inner);
            (tc_stop, ac_stop, cached_stop, hook, snap)
        };
        if let Some(h) = hook_to_call {
            h(VoiceScope::All, VoiceSlot::Tts);
            h(VoiceScope::All, VoiceSlot::Asr);
        }
        for worker in cached_to_stop {
            (worker.shutdown)();
            drop(worker.package_leases);
        }
        if let Some(tc) = tc_to_stop {
            tc.shutdown();
        }
        if let Some(ac) = ac_to_stop {
            ac.shutdown_blocking();
        }
        snap
    }

    /// Apply a binding change (`select_voice_model` / daemon `VoiceApply`).
    ///
    /// - Rejects stale `selection_revision < inner.selection_revision` with `selection_conflict`.
    /// - When `power_on == false`: validates receipt/definition existence with ZERO model loading,
    ///   saves `desired`, and returns `SavedForNextUse`.
    /// - When `power_on == true`: validates candidate receipt/files/integrity (and trial-validates
    ///   built-in packages without pre-calling custom HTTP/script providers); on failure keeps
    ///   previous `active` binding intact and returns `Reverted` + structured `VoiceError`.
    pub fn apply_selection(
        &self,
        payload: DaemonVoiceApplyPayload,
    ) -> Result<SelectVoiceResult, VoiceError> {
        self.apply_selection_cancellable(payload, &CancellationToken::new())
    }

    /// Cancellation-aware `apply_selection` (`B0-3`): aborts in-flight On-state trial-loads when
    /// the caller disconnects or cancels, and refuses late commit inside the critical section so
    /// desktop disk state and live daemon state can never diverge.
    pub fn apply_selection_cancellable(
        &self,
        payload: DaemonVoiceApplyPayload,
        cancel: &CancellationToken,
    ) -> Result<SelectVoiceResult, VoiceError> {
        if cancel.is_cancelled() {
            return Err(VoiceError::new(
                "cancelled",
                "select",
                "语音切换请求已取消，未提交变更。",
                true,
            ));
        }
        let power_on = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if payload.selection_revision < inner.selection_revision {
                return Err(VoiceError::new(
                    "selection_conflict",
                    "select",
                    format!(
                        "stale selectionRevision {} < current {}",
                        payload.selection_revision, inner.selection_revision
                    ),
                    true,
                ));
            }
            inner.power_on
        };

        // Validate package/profile candidate BEFORE mutating active slot (and acquire shared
        // package leases when assistant power is On so lock failures revert cleanly instead of
        // silently activating an unlocked/deleting package).
        if let Err(err) = self.validate_binding_candidate(
            payload.slot,
            &payload.binding,
            power_on,
            cancel,
        ) {
            if err.code == "cancelled" || cancel.is_cancelled() {
                return Err(VoiceError::new(
                    "cancelled",
                    "select",
                    "语音切换请求已取消，未提交变更。",
                    true,
                ));
            }
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let active = inner
                .slots
                .get(&SlotKey {
                    scope: payload.scope,
                    slot: payload.slot,
                })
                .map(|e| e.state.active.clone())
                .unwrap_or(VoiceBinding::Disabled);
            return Ok(SelectVoiceResult {
                selection_revision: inner.selection_revision,
                status: SelectVoiceStatus::Reverted,
                active_binding: active,
                desired_binding: payload.binding,
                operation_id: Some(payload.operation_id),
                error: Some(err),
            });
        }

        let acquired_leases = if power_on {
            match &payload.binding {
                VoiceBinding::Package {
                    package, runtime, ..
                } => {
                    let mut refs = vec![package.clone()];
                    if let Ok(receipt) = load_receipt(&self.config_dir, package) {
                        refs.extend(receipt.dependencies);
                        if let Some(rt) = runtime.as_ref().or(receipt.runtime_ref.as_ref()) {
                            refs.push(rt.clone());
                        }
                    } else if let Some(rt) = runtime {
                        refs.push(rt.clone());
                    }
                    match self.acquire_package_leases(&refs) {
                        Ok(leases) => leases,
                        Err(err) => {
                            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            let active = inner
                                .slots
                                .get(&SlotKey {
                                    scope: payload.scope,
                                    slot: payload.slot,
                                })
                                .map(|e| e.state.active.clone())
                                .unwrap_or(VoiceBinding::Disabled);
                            return Ok(SelectVoiceResult {
                                selection_revision: inner.selection_revision,
                                status: SelectVoiceStatus::Reverted,
                                active_binding: active,
                                desired_binding: payload.binding,
                                operation_id: Some(payload.operation_id),
                                error: Some(err),
                            });
                        }
                    }
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };

        let (replaced_worker, replaced_tc, replaced_ac, result) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() {
                return Err(VoiceError::new(
                    "cancelled",
                    "select",
                    "语音切换请求已取消，未提交变更。",
                    true,
                ));
            }
            if payload.selection_revision < inner.selection_revision {
                return Err(VoiceError::new(
                    "selection_conflict",
                    "select",
                    format!(
                        "stale selectionRevision {} < current {}",
                        payload.selection_revision, inner.selection_revision
                    ),
                    true,
                ));
            }
            inner.selection_revision = payload.selection_revision.max(inner.selection_revision);
            let key = SlotKey {
                scope: payload.scope,
                slot: payload.slot,
            };
            let power_on = inner.power_on;
            let binding_changed = inner
                .slots
                .get(&key)
                .is_none_or(|entry| entry.state.active != payload.binding);
            // Detach the engine rather than unloading it: a cancel still coming from the
            // replaced stream must not reach the engine the next stream starts.
            let released = if binding_changed {
                inner.releasable_engines(&[key])
            } else {
                Vec::new()
            };
            let replaced_tc = released
                .contains(&SharedEngine::TranscribeCpp)
                .then(|| inner.tc_supervisor.take())
                .flatten();
            let replaced_ac = released
                .contains(&SharedEngine::AudioCpp)
                .then(|| inner.ac_server.take())
                .flatten();
            let entry = inner.slots.entry(key).or_insert_with(|| SlotEntry {
                state: VoiceSlotState {
                    scope: payload.scope,
                    slot: payload.slot,
                    desired: VoiceBinding::Disabled,
                    active: VoiceBinding::Disabled,
                    resident: false,
                    phase: VoiceSlotPhase::Unloaded,
                    actual_backend: None,
                    device: None,
                    idle_unload_secs: 300,
                    mic_route: None,
                    error: None,
                },
                active_leases: 0,
                last_lease_returned: None,
                slot_cancel: CancellationToken::new(),
                package_leases: Vec::new(),
                pause: SlotPause::None,
                shared: None,
            });

            entry.state.desired = payload.binding.clone();
            entry.state.error = None;
            entry.pause = SlotPause::None;
            if let Some(route) = payload.mic_route {
                entry.state.mic_route = Some(route);
            } else if payload.slot == VoiceSlot::Asr {
                entry.state.mic_route = Some(match &payload.binding {
                    VoiceBinding::NativeEngine | VoiceBinding::Disabled => MicRoute::EngineAudio,
                    VoiceBinding::Package { .. }
                    | VoiceBinding::Profile { .. }
                    | VoiceBinding::SystemVoice { .. } => MicRoute::SpeechText,
                });
            }

            let status = if !power_on {
                // Off: zero loading, saved for next use.
                SelectVoiceStatus::SavedForNextUse
            } else {
                entry.package_leases = acquired_leases;
                if binding_changed {
                    entry.slot_cancel.cancel();
                    entry.slot_cancel = CancellationToken::new();
                    entry.shared = None;
                    entry.state.resident = false;
                    entry.state.actual_backend = None;
                    entry.state.device = None;
                }
                entry.state.active = payload.binding.clone();
                entry.state.phase = if matches!(payload.binding, VoiceBinding::Disabled) {
                    VoiceSlotPhase::Unloaded
                } else {
                    VoiceSlotPhase::Active
                };
                SelectVoiceStatus::Active
            };

            let active_binding = entry.state.active.clone();
            let desired_binding = entry.state.desired.clone();
            let sel_rev = inner.selection_revision;
            let replaced = if binding_changed {
                inner.cached_workers.remove(&key)
            } else {
                None
            };
            self.emit_state_locked(&mut inner);
            (
                replaced,
                replaced_tc,
                replaced_ac,
                SelectVoiceResult {
                    selection_revision: sel_rev,
                    status,
                    active_binding,
                    desired_binding,
                    operation_id: Some(payload.operation_id),
                    error: None,
                },
            )
        };

        if let Some(worker) = replaced_worker {
            (worker.shutdown)();
            drop(worker.package_leases);
        }
        if let Some(tc) = replaced_tc {
            tc.shutdown();
        }
        if let Some(ac) = replaced_ac {
            ac.shutdown_blocking();
        }

        Ok(result)
    }

    fn validate_binding_candidate(
        &self,
        slot: VoiceSlot,
        binding: &VoiceBinding,
        power_on: bool,
        cancel: &CancellationToken,
    ) -> Result<(), VoiceError> {
        match binding {
            VoiceBinding::Disabled | VoiceBinding::NativeEngine => Ok(()),
            VoiceBinding::SystemVoice { .. } => {
                if slot != VoiceSlot::Tts {
                    return Err(VoiceError::new(
                        "unsupported_engine",
                        "select",
                        "系统语音只能用于朗读",
                        false,
                    ));
                }
                require_system_voice()
            }
            VoiceBinding::Package {
                package,
                runtime,
                options,
            } => {
                let receipt = load_receipt(&self.config_dir, package)?;
                match (slot, receipt.engine.as_str()) {
                    (_, "sherpa") | (VoiceSlot::Tts, "audio_cpp") => {}
                    (VoiceSlot::Asr | VoiceSlot::Refiner, "transcribe_cpp") => {
                        require_transcribe_worker(&self.config_dir)?;
                    }
                    (_, engine) => {
                        return Err(VoiceError::new(
                            "unsupported_engine",
                            "select",
                            format!("{engine} 引擎不能用在这个位置（{}）", package.id),
                            false,
                        ));
                    }
                }
                // Verify all declared layout files exist and are non-empty. Historical `espeak*`
                // directory roles on pre-existing Sherpa receipts are no longer runtime
                // dependencies and must not break Kokoro/MeloTTS if cleaned up on disk.
                for role in receipt.layout.keys() {
                    if receipt.engine == "sherpa"
                        && role.to_ascii_lowercase().contains("espeak")
                    {
                        continue;
                    }
                    let files = resolve_layout_files(&receipt, role);
                    if files.is_empty() {
                        return Err(VoiceError::new(
                            "missing_files",
                            "select",
                            format!(
                                "package {} has invalid layout path for role '{role}'",
                                package.id
                            ),
                            false,
                        ));
                    }
                    for path in files {
                        let meta = std::fs::metadata(&path).map_err(|_| {
                            VoiceError::new(
                                "missing_files",
                                "select",
                                format!(
                                    "package {} missing file for role '{role}': {}",
                                    package.id,
                                    path.display()
                                ),
                                false,
                            )
                        })?;
                        if meta.is_file() && meta.len() == 0 {
                            return Err(VoiceError::new(
                                "corrupt_package",
                                "select",
                                format!(
                                    "package {} has empty file for role '{role}': {}",
                                    package.id,
                                    path.display()
                                ),
                                false,
                            ));
                        }
                    }
                }
                let sherpa_tts_recipe = if receipt.engine == "sherpa" && slot == VoiceSlot::Tts {
                    // Reject unsupported recipes (e.g. legacy espeak-only Piper without lexicon)
                    // even when assistant power is Off so the UI never marks them fake-usable, and
                    // reuse the resolved recipe below when power_on == true.
                    Some(super::sherpa_tts::validate_tts_recipe_for_selection(
                        &receipt, options,
                    )?)
                } else {
                    None
                };
                if receipt.engine == "audio_cpp" {
                    let rt_ref = runtime.as_ref().or(receipt.runtime_ref.as_ref());
                    if let Some(rt) = rt_ref {
                        let rt_receipt = load_receipt(&self.config_dir, rt)?;
                        for role in rt_receipt.layout.keys() {
                            for path in resolve_layout_files(&rt_receipt, role) {
                                let meta = std::fs::metadata(&path).map_err(|_| {
                                    VoiceError::new(
                                        "runtime_missing",
                                        "select",
                                        format!(
                                            "audio.cpp runtime {} missing file {}",
                                            rt.id,
                                            path.display()
                                        ),
                                        false,
                                    )
                                })?;
                                if meta.is_file() && meta.len() == 0 {
                                    return Err(VoiceError::new(
                                        "corrupt_package",
                                        "select",
                                        format!(
                                            "audio.cpp runtime {} has empty file {}",
                                            rt.id,
                                            path.display()
                                        ),
                                        false,
                                    ));
                                }
                            }
                        }
                    } else if receipt.missing_runtime {
                        return Err(VoiceError::new(
                            "runtime_missing",
                            "select",
                            format!("package {} requires an audio.cpp runtime package", package.id),
                            false,
                        ));
                    }
                    super::audiocpp_server::locate_server_exe(&self.config_dir, rt_ref).map_err(
                        |err| VoiceError::new("runtime_missing", "select", err.to_string(), false),
                    )?;
                }
                if power_on {
                    // When assistant power is On, perform a real engine trial-load on built-in
                    // packages before promoting them to `Active` (`B0-3`): corrupt GGUF/ONNX
                    // files fail cleanly and keep the previous `Active` binding intact.
                    let mut model_refs = vec![package.clone()];
                    model_refs.extend(receipt.dependencies.iter().cloned());
                    let rt_ref = runtime.clone().or_else(|| receipt.runtime_ref.clone());
                    let runtime_refs: Vec<PackageRef> = rt_ref.clone().into_iter().collect();
                    let mut all_refs = model_refs.clone();
                    all_refs.extend(runtime_refs.iter().cloned());

                    match receipt.engine.as_str() {
                        "transcribe_cpp" => {
                            let trial_leases = self.acquire_package_leases(&all_refs)?;
                            super::transcribe_asr::trial_load_package(
                                &self.config_dir,
                                &receipt,
                                options,
                                trial_leases,
                                cancel,
                            )?;
                        }
                        "sherpa" => {
                            let _trial_leases = self.acquire_package_leases(&all_refs)?;
                            if let Some(recipe) = sherpa_tts_recipe.as_ref() {
                                super::sherpa_tts::trial_load_recipe(&receipt.package.id, recipe)?;
                            } else {
                                super::sherpa_asr::trial_load_package(
                                    &self.config_dir,
                                    &receipt,
                                    options,
                                )?;
                            }
                        }
                        "audio_cpp" => {
                            let model_leases = self.acquire_package_leases(&model_refs)?;
                            let runtime_leases = self.acquire_package_leases(&runtime_refs)?;
                            super::audiocpp_tts::trial_load_package(
                                &self.config_dir,
                                &receipt,
                                rt_ref,
                                options,
                                model_leases,
                                runtime_leases,
                                cancel,
                            )?;
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            VoiceBinding::Profile { profile_id } => {
                // Custom providers are validated only against saved definition metadata;
                // never pre-fire HTTP requests or user scripts on select.
                let store = VoiceDefinitionStore::for_config_dir(&self.config_dir);
                let _ = store.get(VoiceDefinitionKind::Provider, profile_id, None)?;
                let wake_required = self
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .wake_required;
                match self.wake_conflict(binding) {
                    Some(conflict) if wake_required && slot == VoiceSlot::Asr => Err(conflict),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Handle `set_voice_residency` (`unload | resume | setTtl`).
    ///
    /// For `Unload`: cancels active slot streams and invokes the host playback/barge-in hook,
    /// waits boundedly for active leases to drain, shuts down persistent cached workers and
    /// subprocess models, and returns `confirmed = false` with an explicit `VoiceError` if
    /// leases failed to drain or backend unload reported an error.
    pub fn set_residency(
        &self,
        req: SetVoiceResidencyRequest,
    ) -> Result<SetVoiceResidencyResult, VoiceError> {
        let key = SlotKey {
            scope: req.scope,
            slot: req.slot,
        };
        if !matches!(req.action, VoiceResidencyAction::Unload) {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let power_on = inner.power_on;
            let Some(entry) = inner.slots.get_mut(&key) else {
                return Err(VoiceError::new(
                    "not_found",
                    "residency",
                    "unknown voice slot",
                    false,
                ));
            };
            match req.action {
                VoiceResidencyAction::SetTtl => {
                    if let Some(secs) = req.idle_unload_secs {
                        entry.state.idle_unload_secs = secs;
                    }
                }
                VoiceResidencyAction::Resume => entry.resume(power_on),
                VoiceResidencyAction::Unload => unreachable!(),
            }
            let st = entry.state.clone();
            self.emit_state_locked(&mut inner);
            return Ok(SetVoiceResidencyResult {
                confirmed: true,
                slot_state: st,
                error: None,
            });
        }

        // Phase 1: signal cancellation on matching slot(s) and notify host playback hook.
        let (cached_worker, hook) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = inner.slots.get_mut(&key) else {
                return Err(VoiceError::new(
                    "not_found",
                    "residency",
                    "unknown voice slot",
                    false,
                ));
            };
            entry.slot_cancel.cancel();
            entry.slot_cancel = CancellationToken::new();
            entry.pause = SlotPause::Unloading;
            (
                inner.cached_workers.remove(&key),
                inner.slot_unload_hook.clone(),
            )
        };

        if let Some(h) = hook {
            h(req.scope, req.slot);
        }

        // Phase 2: wait boundedly for active leases on this slot to drain after cancellation.
        let deadline = Instant::now() + Duration::from_secs(5);
        let remaining_leases = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let active = inner
                    .slots
                    .get(&key)
                    .map(|e| e.active_leases)
                    .unwrap_or(0);
                if active == 0 {
                    break 0;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break active;
                };
                let (guard, timeout) = self
                    .lease_cv
                    .wait_timeout(inner, rem)
                    .unwrap_or_else(|e| e.into_inner());
                inner = guard;
                if timeout.timed_out() {
                    break inner
                        .slots
                        .get(&key)
                        .map(|e| e.active_leases)
                        .unwrap_or(0);
                }
            }
        };

        // Phase 3: shut down persistent workers and backend models, propagating failures honestly.
        let mut unload_errors: Vec<String> = Vec::new();
        if remaining_leases > 0 {
            unload_errors.push(format!(
                "{remaining_leases} active voice lease(s) did not drain within 5s"
            ));
        }
        if let Some(worker) = cached_worker {
            (worker.shutdown)();
            drop(worker.package_leases);
        }
        let unloading = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.begin_engine_unload(&[key])
        };
        unload_errors.extend(unloading.wait().into_iter().map(|(_, reason)| reason));

        // Phase 4: commit confirmed or unconfirmed state honestly.
        let (confirmed, slot_state, error) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = inner.slots.get_mut(&key).expect("slot checked above");
            if entry.pause == SlotPause::Unloading {
                entry.pause = SlotPause::Unloaded;
            }
            if unload_errors.is_empty() {
                entry.clear_residency(VoiceSlotPhase::Paused);
                entry.state.error = None;
                let st = entry.state.clone();
                self.emit_state_locked(&mut inner);
                (true, st, None)
            } else {
                let err = VoiceError::new(
                    "unload_unconfirmed",
                    "residency",
                    unload_errors.join("; "),
                    true,
                );
                entry.state.error = Some(err.clone());
                let st = entry.state.clone();
                self.emit_state_locked(&mut inner);
                (false, st, Some(err))
            }
        };

        Ok(SetVoiceResidencyResult {
            confirmed,
            slot_state,
            error,
        })
    }

    /// Periodic idle-TTL sweep driven by daemon tick (uses monotonic `Instant`,
    /// counting strictly from when the LAST lease returned).
    ///
    /// Only transitions a slot to `Unloaded` / `resident = false` AFTER the underlying
    /// worker/server unload is genuinely confirmed (`B4-2`); unload failures preserve actual
    /// residency and record a structured `VoiceError` on the slot.
    pub fn sweep_idle_unloads(&self, now: Instant) -> Vec<VoiceSlot> {
        let (candidates, unloading, cached_to_stop) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.power_on {
                return Vec::new();
            }
            let candidates: Vec<SlotKey> = inner
                .slots
                .iter()
                .filter(|(_, entry)| {
                    let ttl = entry.state.idle_unload_secs;
                    // `0` disables idle unloading while power is On.
                    entry.state.resident
                        && entry.active_leases == 0
                        && ttl != 0
                        && entry.last_lease_returned.is_some_and(|returned_at| {
                            now.saturating_duration_since(returned_at) >= Duration::from_secs(ttl)
                        })
                })
                .map(|(key, _)| *key)
                .collect();
            if candidates.is_empty() {
                return Vec::new();
            }
            let cached: Vec<CachedWorkerEntry> = candidates
                .iter()
                .filter_map(|key| inner.cached_workers.remove(key))
                .collect();
            let unloading = inner.begin_engine_unload(&candidates);
            (candidates, unloading, cached)
        };

        // Phase 2: execute real backend unloads outside the runtime mutex and record real results.
        for worker in cached_to_stop {
            (worker.shutdown)();
            drop(worker.package_leases);
        }
        let failures = unloading.wait();

        // Phase 3: commit only confirmed unloads; preserve actual residency and record error on failure.
        let mut unloaded = Vec::new();
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            for key in candidates {
                let Some(entry) = inner.slots.get_mut(&key) else {
                    continue;
                };
                if entry.active_leases > 0 || !entry.state.resident {
                    // Used, unloaded or rebound while we were unloading; keep the live state.
                    continue;
                }
                let failure = failures
                    .iter()
                    .find(|(engine, _)| entry.claims(*engine))
                    .map(|(_, reason)| reason.clone());
                if let Some(reason) = failure {
                    entry.state.error =
                        Some(VoiceError::new("unload_unconfirmed", "ttl", reason, true));
                } else {
                    entry.clear_residency(VoiceSlotPhase::Unloaded);
                    entry.state.error = None;
                    unloaded.push(key.slot);
                }
                changed = true;
            }
            if changed {
                self.emit_state_locked(&mut inner);
            }
        }
        unloaded
    }

    /// Acquire shared cross-process read leases on `packages` (model + dependencies + runtime).
    pub fn acquire_package_leases(
        &self,
        packages: &[PackageRef],
    ) -> Result<Vec<PackageLeaseLock>, VoiceError> {
        let mut locks = Vec::with_capacity(packages.len());
        let mut seen = std::collections::BTreeSet::new();
        for pkg in packages {
            if !seen.insert(pkg.canonical_key()) {
                continue;
            }
            let lock = PackageLeaseLock::acquire_shared(&self.config_dir, pkg).map_err(|e| {
                VoiceError::new(
                    "package_locked",
                    "load",
                    format!("failed to acquire shared lease for {}: {e}", pkg.id),
                    true,
                )
            })?;
            locks.push(lock);
        }
        Ok(locks)
    }

    /// Increment `active_leases` on `(scope, slot)` WITHOUT claiming `resident = true`.
    /// Call [`SlotLeaseGuard::mark_resident`] only after the underlying model/worker has actually
    /// loaded. `scope` is the exact slot scope, already resolved via `resolve_slot_scope`.
    pub fn begin_lease_guard(
        self: &Arc<Self>,
        scope: VoiceScope,
        slot: VoiceSlot,
        package_leases: Vec<PackageLeaseLock>,
    ) -> SlotLeaseGuard {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.lease_locked(&mut inner, SlotKey { scope, slot }, None, package_leases)
    }

    /// Lease the shared `transcribe-cpp` supervisor for `package`. The claim is in place before
    /// the caller loads anything, so no other slot's unload can take the model away in between.
    pub(crate) fn begin_tc_lease(
        self: &Arc<Self>,
        scope: VoiceScope,
        slot: VoiceSlot,
        package: &PackageRef,
        package_leases: Vec<PackageLeaseLock>,
    ) -> (
        SlotLeaseGuard,
        Arc<super::transcribe_supervisor::TranscribeSupervisor>,
    ) {
        let claim = SharedClaim {
            engine: SharedEngine::TranscribeCpp,
            package: package.canonical_key(),
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.lease_locked(
            &mut inner,
            SlotKey { scope, slot },
            Some(claim),
            package_leases,
        );
        (guard, self.tc_supervisor_locked(&mut inner))
    }

    /// [`Self::begin_tc_lease`] for the shared `audio.cpp` server.
    pub(crate) fn begin_ac_lease(
        self: &Arc<Self>,
        scope: VoiceScope,
        slot: VoiceSlot,
        package: &PackageRef,
        package_leases: Vec<PackageLeaseLock>,
    ) -> (
        SlotLeaseGuard,
        Arc<super::audiocpp_server::AudioCppServerManager>,
    ) {
        let claim = SharedClaim {
            engine: SharedEngine::AudioCpp,
            package: package.canonical_key(),
        };
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let guard = self.lease_locked(
            &mut inner,
            SlotKey { scope, slot },
            Some(claim),
            package_leases,
        );
        (guard, self.ac_server_locked(&mut inner))
    }

    fn lease_locked(
        self: &Arc<Self>,
        inner: &mut RuntimeInner,
        key: SlotKey,
        claim: Option<SharedClaim>,
        package_leases: Vec<PackageLeaseLock>,
    ) -> SlotLeaseGuard {
        let mut slot_cancel = CancellationToken::new();
        if let Some(entry) = inner.slots.get_mut(&key) {
            entry.active_leases = entry.active_leases.saturating_add(1);
            entry.last_lease_returned = None;
            if claim.is_some() {
                entry.shared = claim;
            }
            slot_cancel = entry.slot_cancel.clone();
        }
        SlotLeaseGuard {
            runtime: Arc::clone(self),
            key,
            slot_cancel,
            _package_leases: package_leases,
        }
    }

    /// Update slot residency / actual backend / device strictly after confirmed model load or unload.
    /// Like every lease function, takes the exact slot scope: resolving it again here could hit
    /// another slot when the active scope changed since the lease began.
    pub fn mark_slot_resident(
        &self,
        scope: VoiceScope,
        slot: VoiceSlot,
        resident: bool,
        backend: Option<&str>,
        device: Option<&str>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.slots.get_mut(&SlotKey { scope, slot }) {
            entry.state.resident = resident;
            if resident {
                entry.state.phase = VoiceSlotPhase::Active;
            }
            if let Some(b) = backend {
                entry.state.actual_backend = Some(b.to_owned());
            } else if !resident {
                entry.state.actual_backend = None;
            }
            if let Some(dev) = device {
                entry.state.device = Some(dev.to_owned());
            } else if !resident {
                entry.state.device = None;
            }
            self.emit_state_locked(&mut inner);
        }
    }

    /// Record lease acquisition on a slot and mark it resident (for engines that have already
    /// verified/loaded their backing session).
    pub fn begin_lease(&self, scope: VoiceScope, slot: VoiceSlot, backend: &str, device: Option<&str>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.slots.get_mut(&SlotKey { scope, slot }) {
            entry.active_leases = entry.active_leases.saturating_add(1);
            entry.last_lease_returned = None;
            entry.state.resident = true;
            entry.state.phase = VoiceSlotPhase::Active;
            entry.state.actual_backend = Some(backend.to_owned());
            if let Some(dev) = device {
                entry.state.device = Some(dev.to_owned());
            }
            self.emit_state_locked(&mut inner);
        }
    }

    /// Return a lease on a slot; monotonic idle countdown begins only when `active_leases == 0`.
    pub fn end_lease(&self, scope: VoiceScope, slot: VoiceSlot) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.slots.get_mut(&SlotKey { scope, slot }) {
            entry.active_leases = entry.active_leases.saturating_sub(1);
            if entry.active_leases == 0 {
                entry.last_lease_returned = Some(Instant::now());
                self.lease_cv.notify_all();
            }
        }
    }

    /// Retrieve a cached persistent worker handle for `(scope, slot)` if its fingerprint matches.
    pub fn get_cached_worker<T: Send + Sync + 'static>(
        &self,
        scope: VoiceScope,
        slot: VoiceSlot,
        fingerprint: &str,
    ) -> Option<Arc<T>> {
        let key = SlotKey { scope, slot };
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.cached_workers.get(&key)?;
        if entry.fingerprint != fingerprint {
            return None;
        }
        Arc::clone(&entry.handle).downcast::<T>().ok()
    }

    /// Store a persistent resident worker handle (and its package read locks) for `(scope, slot)`.
    /// Any previous worker for that `(scope, slot)` is shut down outside the runtime lock.
    pub fn put_cached_worker<T: Send + Sync + 'static>(
        &self,
        scope: VoiceScope,
        slot: VoiceSlot,
        fingerprint: String,
        handle: Arc<T>,
        package_leases: Vec<PackageLeaseLock>,
        shutdown: Box<dyn Fn() + Send + Sync>,
    ) {
        let key = SlotKey { scope, slot };
        let replaced = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cached_workers.insert(
                key,
                CachedWorkerEntry {
                    fingerprint,
                    handle,
                    package_leases,
                    shutdown,
                },
            )
        };
        if let Some(old) = replaced {
            (old.shutdown)();
            drop(old.package_leases);
        }
    }

    /// Remove and shut down any persistent cached worker for `(scope, slot)`.
    pub fn clear_cached_worker(&self, scope: VoiceScope, slot: VoiceSlot) {
        let key = SlotKey { scope, slot };
        let removed = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.cached_workers.remove(&key)
        };
        if let Some(old) = removed {
            (old.shutdown)();
            drop(old.package_leases);
        }
    }

    /// Obtain a child cancellation token bound to the slot's unload/power-off token.
    pub fn slot_cancel_token(&self, scope: VoiceScope, slot: VoiceSlot) -> CancellationToken {
        let resolved_scope = self.resolve_slot_scope(scope, slot);
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .slots
            .get(&SlotKey {
                scope: resolved_scope,
                slot,
            })
            .map(|e| e.slot_cancel.child_token())
            .unwrap_or_default()
    }

    pub(crate) fn resolve_slot_scope(&self, requested: VoiceScope, slot: VoiceSlot) -> VoiceScope {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let candidate = if requested == VoiceScope::All {
            inner.active_scope
        } else {
            requested
        };
        if candidate != VoiceScope::All
            && let Some(entry) = inner.slots.get(&SlotKey {
                scope: candidate,
                slot,
            })
        {
            if !matches!(entry.configured_binding(), VoiceBinding::Disabled) {
                return candidate;
            }
        }
        VoiceScope::All
    }

    /// Resolve effective binding for `(scope, slot)`, preferring `scope` (or `active_scope` when
    /// `scope == All`) over `All` fallback. `Disabled` while the slot is manually unloaded.
    pub fn effective_binding(&self, scope: VoiceScope, slot: VoiceSlot) -> VoiceBinding {
        let key = SlotKey {
            scope: self.resolve_slot_scope(scope, slot),
            slot,
        };
        {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.power_on
                && inner
                    .slots
                    .get(&key)
                    .is_some_and(|entry| entry.pause != SlotPause::None)
            {
                return VoiceBinding::Disabled;
            }
        }
        self.configured_binding(key.scope, slot)
    }

    /// Lift a manual unload because the slot is being used again. `scope` is the exact slot scope.
    pub(crate) fn resume_for_use(
        &self,
        scope: VoiceScope,
        slot: VoiceSlot,
    ) -> Result<(), ModelError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let power_on = inner.power_on;
        let Some(entry) = inner.slots.get_mut(&SlotKey { scope, slot }) else {
            return Ok(());
        };
        match entry.pause {
            SlotPause::None => return Ok(()),
            SlotPause::Unloading => {
                return Err(ModelError::Unavailable(
                    "语音模型正在卸载，请稍后再试".into(),
                ));
            }
            SlotPause::Unloaded => entry.resume(power_on),
        }
        self.emit_state_locked(&mut inner);
        Ok(())
    }

    /// Return (or lazily create) the shared `TranscribeSupervisor` only when a TC model is actually used.
    pub fn get_or_init_tc_supervisor(&self) -> Arc<super::transcribe_supervisor::TranscribeSupervisor> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.tc_supervisor_locked(&mut inner)
    }

    fn tc_supervisor_locked(
        &self,
        inner: &mut RuntimeInner,
    ) -> Arc<super::transcribe_supervisor::TranscribeSupervisor> {
        Arc::clone(inner.tc_supervisor.get_or_insert_with(|| {
            Arc::new(super::transcribe_supervisor::TranscribeSupervisor::new(
                self.config_dir.clone(),
            ))
        }))
    }

    /// Return (or lazily create) the shared `AudioCppServerManager` only when an AC model is actually used.
    pub fn get_or_init_ac_server(&self) -> Arc<super::audiocpp_server::AudioCppServerManager> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.ac_server_locked(&mut inner)
    }

    fn ac_server_locked(
        &self,
        inner: &mut RuntimeInner,
    ) -> Arc<super::audiocpp_server::AudioCppServerManager> {
        Arc::clone(inner.ac_server.get_or_insert_with(|| {
            Arc::new(super::audiocpp_server::AudioCppServerManager::new(
                self.config_dir.clone(),
            ))
        }))
    }

    /// Register or deduplicate an operation by `request_id`.
    pub fn register_operation(
        &self,
        request_id: Option<&str>,
        kind: VoiceOperationKind,
    ) -> (VoiceOperation, CancellationToken, bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(req_id) = request_id
            && !req_id.is_empty()
            && let Some(existing_op_id) = inner.request_index.get(req_id).cloned()
            && let Some(existing) = inner.operations.get(&existing_op_id)
        {
            return (
                existing.operation.clone(),
                existing.cancel.clone(),
                true,
            );
        }
        let op_id = format!("vop-{}", uuid::Uuid::new_v4().simple());
        let op = VoiceOperation {
            operation_id: op_id.clone(),
            kind,
            phase: VoiceOperationPhase::Running,
            revision: 1,
            elapsed_ms: 0,
            stage: Some("init".to_owned()),
            test_receipt: None,
            receipt: None,
            error: None,
        };
        let cancel = CancellationToken::new();
        if let Some(req_id) = request_id
            && !req_id.is_empty()
        {
            inner.request_index.insert(req_id.to_owned(), op_id.clone());
        }
        inner.operations.insert(
            op_id,
            OperationEntry {
                operation: op.clone(),
                started_at: Instant::now(),
                cancel: cancel.clone(),
            },
        );
        self.emit_state_locked(&mut inner);
        (op, cancel, false)
    }

    pub fn update_operation_stage(&self, operation_id: &str, stage: &str) -> Option<VoiceOperation> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.operations.get_mut(operation_id)?;
        if entry.operation.phase.is_terminal() {
            return Some(entry.operation.clone());
        }
        entry.operation.stage = Some(stage.to_owned());
        entry.operation.revision = entry.operation.revision.saturating_add(1);
        entry.operation.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
        Some(entry.operation.clone())
    }

    pub fn finish_operation(
        &self,
        operation_id: &str,
        phase: VoiceOperationPhase,
        stage: Option<String>,
        test_receipt: Option<VoiceTestReceipt>,
        receipt: Option<serde_json::Value>,
        error: Option<VoiceError>,
    ) -> Option<VoiceOperation> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let op = {
            let entry = inner.operations.get_mut(operation_id)?;
            entry.operation.phase = phase;
            entry.operation.stage = stage.or(entry.operation.stage.clone());
            entry.operation.revision = entry.operation.revision.saturating_add(1);
            entry.operation.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
            entry.operation.test_receipt = test_receipt;
            entry.operation.receipt = receipt;
            entry.operation.error = error;
            entry.operation.clone()
        };
        self.emit_state_locked(&mut inner);
        Some(op)
    }

    pub fn cancel_operation(&self, operation_id: &str) -> Result<VoiceOperation, VoiceError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let op = {
            let entry = inner.operations.get_mut(operation_id).ok_or_else(|| {
                VoiceError::new(
                    "not_found",
                    "cancel",
                    format!("operation '{operation_id}' not found"),
                    false,
                )
            })?;
            if !entry.operation.phase.is_terminal() {
                entry.cancel.cancel();
                entry.operation.phase = VoiceOperationPhase::Cancelling;
                entry.operation.revision = entry.operation.revision.saturating_add(1);
                entry.operation.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
            }
            entry.operation.clone()
        };
        self.emit_state_locked(&mut inner);
        Ok(op)
    }

    pub fn get_operation(&self, operation_id: &str) -> Result<VoiceOperation, VoiceError> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.operations.get(operation_id).ok_or_else(|| {
            VoiceError::new(
                "not_found",
                "inspect",
                format!("operation '{operation_id}' not found"),
                false,
            )
        })?;
        let mut op = entry.operation.clone();
        if !op.phase.is_terminal() {
            op.elapsed_ms = entry.started_at.elapsed().as_millis() as u64;
        }
        Ok(op)
    }

    /// Spawn a silent self-test asynchronously inside this runtime and return its running
    /// `VoiceOperation` immediately so callers can observe/cancel even long `timeoutMs=0` runs.
    pub fn start_silent_self_test(
        self: &Arc<Self>,
        payload: DaemonVoiceSelfTestPayload,
    ) -> VoiceOperation {
        let (op, cancel, reused) = self.register_operation(
            Some(&payload.operation_id),
            VoiceOperationKind::Test,
        );
        if reused {
            return op;
        }
        let rt = Arc::clone(self);
        let op_id = op.operation_id.clone();
        tokio::spawn(async move {
            let receipt = super::self_test::execute_daemon_self_test(
                Arc::clone(&rt),
                payload,
                cancel,
            )
            .await;
            let phase = if receipt.ok {
                VoiceOperationPhase::Succeeded
            } else if receipt
                .error
                .as_ref()
                .is_some_and(|e| e.code == "cancelled")
            {
                VoiceOperationPhase::Cancelled
            } else {
                VoiceOperationPhase::Failed
            };
            let err = receipt.error.clone();
            let stage = Some(receipt.stage.clone());
            let _ = rt.finish_operation(&op_id, phase, stage, Some(receipt), None, err);
        });
        op
    }

    /// Execute a silent self-test inside this runtime (used for installed models and saved profiles).
    pub async fn run_silent_self_test(
        self: &Arc<Self>,
        payload: DaemonVoiceSelfTestPayload,
    ) -> VoiceOperation {
        let (op, cancel, reused) = self.register_operation(
            Some(&payload.operation_id),
            VoiceOperationKind::Test,
        );
        if reused {
            return op;
        }
        let op_id = op.operation_id.clone();
        let receipt = super::self_test::execute_daemon_self_test(
            Arc::clone(self),
            payload,
            cancel,
        )
        .await;
        let phase = if receipt.ok {
            VoiceOperationPhase::Succeeded
        } else if receipt
            .error
            .as_ref()
            .is_some_and(|e| e.code == "cancelled")
        {
            VoiceOperationPhase::Cancelled
        } else {
            VoiceOperationPhase::Failed
        };
        let err = receipt.error.clone();
        let stage = Some(receipt.stage.clone());
        self.finish_operation(&op_id, phase, stage, Some(receipt), None, err)
            .unwrap_or(op)
    }

    /// Resolve a `Speech` adapter for the active binding on `scope`.
    pub fn speech_adapter(self: &Arc<Self>, scope: VoiceScope) -> Arc<dyn Speech> {
        Arc::new(VoiceHubSpeech {
            runtime: Arc::clone(self),
            scope,
        })
    }

    /// Resolve a `Synthesize` adapter for the active binding on `scope`.
    pub fn tts_adapter(self: &Arc<Self>, scope: VoiceScope) -> Arc<dyn Synthesize> {
        Arc::new(VoiceHubTts {
            runtime: Arc::clone(self),
            scope,
        })
    }
}

struct VoiceHubSpeech {
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
}

impl Speech for VoiceHubSpeech {
    fn open(&self, mut ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let effective_scope = if self.scope == VoiceScope::All {
            self.runtime.active_scope()
        } else {
            self.scope
        };
        let resolved_scope = self
            .runtime
            .resolve_slot_scope(effective_scope, VoiceSlot::Asr);
        if let Err(err) = self.runtime.resume_for_use(resolved_scope, VoiceSlot::Asr) {
            return Box::pin(stream::once(async move { Err(err) }));
        }
        let binding = self.runtime.effective_binding(resolved_scope, VoiceSlot::Asr);
        let refiner = self.runtime.configured_binding(resolved_scope, VoiceSlot::Refiner);
        let config_dir = self.runtime.config_dir().to_path_buf();
        let slot_cancel = self.runtime.slot_cancel_token(resolved_scope, VoiceSlot::Asr);
        ctx.cancellation_token = link_cancel_tokens(&ctx.cancellation_token, &slot_cancel);
        match binding {
            VoiceBinding::Disabled => Box::pin(stream::empty()),
            VoiceBinding::NativeEngine => {
                // Passthrough to realtime brain engine.
                Box::pin(futures::StreamExt::map(pcm, |chunk| {
                    Ok(SpeechEvent::Audio(chunk))
                }))
            }
            VoiceBinding::SystemVoice { .. } => Box::pin(stream::once(async {
                Err(ModelError::Config(
                    "systemVoice is a TTS binding, not an ASR provider".into(),
                ))
            })),
            VoiceBinding::Profile { profile_id } => {
                let store = VoiceDefinitionStore::for_config_dir(&config_dir);
                match store.get(VoiceDefinitionKind::Provider, &profile_id, None) {
                    Ok(rec) => match rec.provider {
                        Some(def) => {
                            let guard = self.runtime.begin_lease_guard(
                                resolved_scope,
                                VoiceSlot::Asr,
                                Vec::new(),
                            );
                            let inner_stream = dispatch_custom_asr(def, config_dir, ctx, pcm);
                            wrap_stream_with_guard(inner_stream, guard)
                        }
                        None => Box::pin(stream::once(async move {
                            Err(ModelError::Config(format!(
                                "custom ASR profile '{profile_id}' has no provider definition"
                            )))
                        })),
                    },
                    Err(err) => Box::pin(stream::once(async move {
                        Err(ModelError::Config(err.message))
                    })),
                }
            }
            VoiceBinding::Package {
                package,
                options,
                ..
            } => match load_receipt(&config_dir, &package) {
                Ok(receipt) => match receipt.engine.clone().as_str() {
                    "sherpa" => super::sherpa_asr::open_sherpa_asr(
                        Arc::clone(&self.runtime),
                        resolved_scope,
                        receipt,
                        refiner,
                        options,
                        ctx,
                        pcm,
                    ),
                    "transcribe_cpp" => super::transcribe_asr::open_transcribe_asr(
                        Arc::clone(&self.runtime),
                        resolved_scope,
                        receipt,
                        options,
                        ctx,
                        pcm,
                    ),
                    other => {
                        let msg = format!("unsupported local ASR package engine: {other}");
                        Box::pin(stream::once(async move { Err(ModelError::Config(msg)) }))
                    }
                },
                Err(err) => Box::pin(stream::once(async move {
                    Err(ModelError::Unavailable(err.message))
                })),
            },
        }
    }
}

fn dispatch_custom_asr(
    def: VoiceProviderDefinition,
    config_dir: PathBuf,
    ctx: Ctx,
    pcm: Input<Pcm>,
) -> Output<SpeechEvent> {
    match def.kind {
        CustomProviderKind::Script => match def.script {
            Some(spec) => super::custom_script::open_script_asr(spec, config_dir, ctx, pcm),
            None => Box::pin(stream::once(async {
                Err(ModelError::Config("script ASR provider missing script spec".into()))
            })),
        },
        CustomProviderKind::Http => {
            let secrets = VoiceDefinitionStore::extract_secrets_for_redaction(&def);
            match def.http {
                Some(spec) => super::custom_http::open_http_asr(spec, secrets, ctx, pcm),
                None => Box::pin(stream::once(async {
                    Err(ModelError::Config("http ASR provider missing http spec".into()))
                })),
            }
        }
    }
}

struct VoiceHubTts {
    runtime: Arc<VoiceRuntime>,
    scope: VoiceScope,
}

impl Synthesize for VoiceHubTts {
    fn open(&self, mut ctx: Ctx, safe_text: String, profile: TtsSynthesisRequest) -> Output<Pcm> {
        let effective_scope = if self.scope == VoiceScope::All {
            self.runtime.active_scope()
        } else {
            self.scope
        };
        let resolved_scope = self
            .runtime
            .resolve_slot_scope(effective_scope, VoiceSlot::Tts);
        if let Err(err) = self.runtime.resume_for_use(resolved_scope, VoiceSlot::Tts) {
            return Box::pin(stream::once(async move { Err(err) }));
        }
        let binding = self.runtime.effective_binding(resolved_scope, VoiceSlot::Tts);
        let config_dir = self.runtime.config_dir().to_path_buf();
        let slot_cancel = self.runtime.slot_cancel_token(resolved_scope, VoiceSlot::Tts);
        ctx.cancellation_token = link_cancel_tokens(&ctx.cancellation_token, &slot_cancel);
        match binding {
            VoiceBinding::Disabled | VoiceBinding::NativeEngine => Box::pin(stream::empty()),
            VoiceBinding::SystemVoice { voice } => {
                let mut req = profile;
                if let Some(v) = voice {
                    req.voice = v;
                }
                let guard = self.runtime.begin_lease_guard(
                    resolved_scope,
                    VoiceSlot::Tts,
                    Vec::new(),
                );
                let inner_stream = crate::models::tts::WinRtTts::new().open(ctx, safe_text, req);
                wrap_stream_with_guard(inner_stream, guard)
            }
            VoiceBinding::Profile { profile_id } => {
                let store = VoiceDefinitionStore::for_config_dir(&config_dir);
                match store.get(VoiceDefinitionKind::Provider, &profile_id, None) {
                    Ok(rec) => match rec.provider {
                        Some(def) => {
                            let guard = self.runtime.begin_lease_guard(
                                resolved_scope,
                                VoiceSlot::Tts,
                                Vec::new(),
                            );
                            let inner_stream =
                                dispatch_custom_tts(def, config_dir, ctx, safe_text, profile);
                            wrap_stream_with_guard(inner_stream, guard)
                        }
                        None => Box::pin(stream::once(async move {
                            Err(ModelError::Config(format!(
                                "custom TTS profile '{profile_id}' has no provider definition"
                            )))
                        })),
                    },
                    Err(err) => Box::pin(stream::once(async move {
                        Err(ModelError::Config(err.message))
                    })),
                }
            }
            VoiceBinding::Package {
                package,
                runtime,
                options,
            } => match load_receipt(&config_dir, &package) {
                Ok(receipt) => match receipt.engine.clone().as_str() {
                    "sherpa" => super::sherpa_tts::open_sherpa_tts(
                        Arc::clone(&self.runtime),
                        resolved_scope,
                        receipt,
                        options,
                        ctx,
                        safe_text,
                        profile,
                    ),
                    "audio_cpp" => super::audiocpp_tts::open_audiocpp_tts(
                        Arc::clone(&self.runtime),
                        resolved_scope,
                        receipt,
                        runtime,
                        options,
                        ctx,
                        safe_text,
                        profile,
                    ),
                    other => {
                        let msg = format!("unsupported local TTS package engine: {other}");
                        Box::pin(stream::once(async move { Err(ModelError::Config(msg)) }))
                    }
                },
                Err(err) => Box::pin(stream::once(async move {
                    Err(ModelError::Unavailable(err.message))
                })),
            },
        }
    }
}

fn sanitize_public_voice_error(err: &VoiceError) -> VoiceError {
    VoiceError {
        code: err.code.clone(),
        stage: err.stage.clone(),
        message: format!("{} ({})", err.code, err.stage),
        retryable: err.retryable,
        field: err.field.clone(),
        operation_id: err.operation_id.clone(),
    }
}

fn link_cancel_tokens(a: &CancellationToken, b: &CancellationToken) -> CancellationToken {
    let combined = CancellationToken::new();
    if a.is_cancelled() || b.is_cancelled() {
        combined.cancel();
        return combined;
    }
    let a = a.clone();
    let b = b.clone();
    let out = combined.clone();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            tokio::select! {
                _ = a.cancelled() => out.cancel(),
                _ = b.cancelled() => out.cancel(),
                _ = out.cancelled() => {}
            }
        });
    }
    combined
}

fn wrap_stream_with_guard<T: Send + 'static>(
    inner: Output<T>,
    guard: SlotLeaseGuard,
) -> Output<T> {
    struct GuardedStream<T> {
        inner: Output<T>,
        _guard: SlotLeaseGuard,
    }
    impl<T> futures::Stream for GuardedStream<T> {
        type Item = Result<T, ModelError>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.inner.as_mut().poll_next(cx)
        }
    }
    Box::pin(GuardedStream {
        inner,
        _guard: guard,
    })
}

fn dispatch_custom_tts(
    def: VoiceProviderDefinition,
    config_dir: PathBuf,
    ctx: Ctx,
    safe_text: String,
    profile: TtsSynthesisRequest,
) -> Output<Pcm> {
    match def.kind {
        CustomProviderKind::Script => match def.script {
            Some(spec) => super::custom_script::open_script_tts(spec, config_dir, ctx, safe_text, profile),
            None => Box::pin(stream::once(async {
                Err(ModelError::Config("script TTS provider missing script spec".into()))
            })),
        },
        CustomProviderKind::Http => {
            let secrets = VoiceDefinitionStore::extract_secrets_for_redaction(&def);
            match def.http {
                Some(spec) => super::custom_http::open_http_tts(spec, secrets, ctx, safe_text, profile),
                None => Box::pin(stream::once(async {
                    Err(ModelError::Config("http TTS provider missing http spec".into()))
                })),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_runtime_starts_lazy_and_idle_ttl_counts_from_last_lease_return() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = VoiceConfig::default();
        cfg.default_idle_unload_secs = 2;
        let rt = VoiceRuntime::new(tmp.path().to_path_buf(), &cfg, VoiceHostKind::Embedded);

        // Cold startup: zero resident models, zero subprocesses, power off.
        let snap = rt.snapshot();
        assert!(snap.bindings.iter().all(|b| !b.resident));

        // Power on and acquire two overlapping leases on ASR.
        rt.set_power_state(true, 1);
        rt.begin_lease(VoiceScope::All, VoiceSlot::Asr, "sherpa", Some("CPU"));
        rt.begin_lease(VoiceScope::All, VoiceSlot::Asr, "sherpa", Some("CPU"));
        assert!(rt.snapshot().bindings.iter().any(|b| b.slot == VoiceSlot::Asr && b.resident));

        // Return first lease — second lease still active, idle sweep must NOT unload.
        rt.end_lease(VoiceScope::All, VoiceSlot::Asr);
        let far_future = Instant::now() + Duration::from_secs(600);
        assert!(rt.sweep_idle_unloads(far_future).is_empty());

        // Return last lease — monotonic clock begins now; future sweep unloads slot.
        rt.end_lease(VoiceScope::All, VoiceSlot::Asr);
        let unloaded = rt.sweep_idle_unloads(far_future);
        assert_eq!(unloaded, vec![VoiceSlot::Asr]);
    }

    #[test]
    fn manual_unload_pauses_slot_and_zero_ttl_never_blocks_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = VoiceConfig::default();
        cfg.default_idle_unload_secs = 0; // disable idle unload while On
        let rt = VoiceRuntime::new(tmp.path().to_path_buf(), &cfg, VoiceHostKind::Embedded);
        rt.set_power_state(true, 1);
        rt.begin_lease(VoiceScope::All, VoiceSlot::Tts, "sherpa", Some("CPU"));
        rt.end_lease(VoiceScope::All, VoiceSlot::Tts);

        // With idle_unload_secs=0, idle sweep must keep it resident during On.
        assert!(rt.sweep_idle_unloads(Instant::now() + Duration::from_secs(3600)).is_empty());

        // Manual unload pauses the slot even when TTL=0.
        let res = rt
            .set_residency(SetVoiceResidencyRequest {
                scope: VoiceScope::All,
                slot: VoiceSlot::Tts,
                action: VoiceResidencyAction::Unload,
                idle_unload_secs: None,
            })
            .unwrap();
        assert!(res.confirmed);
        assert_eq!(res.slot_state.phase, VoiceSlotPhase::Paused);
        assert!(!res.slot_state.resident);

        // Power Off always clears residency even when TTL=0.
        rt.begin_lease(VoiceScope::All, VoiceSlot::Asr, "sherpa", Some("CPU"));
        let off_snap = rt.set_power_state(false, 2);
        assert!(off_snap.bindings.iter().all(|b| !b.resident));
    }
}
