//! Resident Form B `UserMessageDeliveryService` (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §2–§4).
//!
//! Architecture:
//! - Linearization point is the local SQLite commit (`DeliveryStore::admit`),
//!   with 0 ms causal wait on TTS synthesis, audio playback, WS subscribers, or
//!   external sinks.
//! - Two independent ordered projections driven in-memory on a monotonic clock:
//!   1. **Display Gate** (per-session numeric `id` order, prefix release,
//!      `sync_hold_timeout_ms` downgrade without double-show, `audio_only`
//!      protected fallback);
//!   2. **Playback Gate** (single arbiter per output device, bounded synthesis
//!      parallelism, `supersede_progress` / `queue`, `progress_ttl_ms`, 4 audio
//!      timeouts, anti-self-excitation `AudioDuplexGate`, synchronous playback
//!      generation bump on E-stop & barge-in).

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use cua_brain::catalog::{
    AcceptedDelivery, DeliveryPort, InvocationScope, SendArtifactArgs, SendUserMessageArgs,
    ToolError,
};
use divekit_contract::ExecutionEpoch;
use kiki_dive_contract::{BacklogPolicy, DeliveryMode, DeliverySeverity, EffectiveDelivery, TtsBackendKind, UserMessageItem, UserMessageWindow, sanitize_preserving_whitespace};
use futures::{StreamExt, future::BoxFuture};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

#[cfg(feature = "audio")]
use crate::audio::{
    AUDIBLE_SAMPLE_THRESHOLD, AudioBackend, AudioDuplexGate, FirstAudibleFrame, FirstAudibleSlot,
    PlaybackStopReason, SpeechGateLease,
};
use crate::models::{
    BudgetGuard, Ctx, ModelError, OutputId, Pcm, PlaybackKey,
    brain::history::EpochId,
    tts::{
        DisabledSynthesizer, Synthesize, TTS_SAMPLES_PER_MS, TtsSynthesisRequest, WinRtTts,
    },
};

use super::{
    clock::{DeliveryClock, SystemDeliveryClock},
    event_bus::RuntimeEventHub,
    store::{
        AdmitOutcome, AdmitRequest, ArtifactRecord, DeliveryStore, PersistedVisibility, StoreError,
        StoredEntryKind, StoredMessageRecord, payload_fingerprint,
    },
};

/// Independent text projection state (never rolls back from `Visible`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextGateState {
    Held,
    Visible,
    HistoryOnly,
}

/// Independent audio projection stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioStage {
    Pending,
    Synthesizing,
    Ready,
    Starting,
    Playing,
    Terminal(AudioTerminalReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioTerminalReason {
    Disabled,
    Completed,
    Superseded,
    Expired,
    StartDeadlineExceeded,
    FirstPcmTimeout,
    StreamIdleTimeout,
    MaxAudioExceeded,
    EmptyOrSilent,
    GateDenied,
    DeviceUnavailable,
    SynthesisFailed,
    Interrupted,
    SessionClosed,
}

impl AudioTerminalReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Completed => "completed",
            Self::Superseded => "superseded",
            Self::Expired => "expired",
            Self::StartDeadlineExceeded => "start_deadline_exceeded",
            Self::FirstPcmTimeout => "first_pcm_timeout",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::MaxAudioExceeded => "max_audio_exceeded",
            Self::EmptyOrSilent => "empty_or_silent",
            Self::GateDenied => "gate_denied",
            Self::DeviceUnavailable => "device_unavailable",
            Self::SynthesisFailed => "synthesis_failed",
            Self::Interrupted => "interrupted",
            Self::SessionClosed => "session_closed",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "disabled" => Some(Self::Disabled),
            "completed" => Some(Self::Completed),
            "superseded" => Some(Self::Superseded),
            "expired" => Some(Self::Expired),
            "start_deadline_exceeded" => Some(Self::StartDeadlineExceeded),
            "first_pcm_timeout" => Some(Self::FirstPcmTimeout),
            "stream_idle_timeout" => Some(Self::StreamIdleTimeout),
            "max_audio_exceeded" => Some(Self::MaxAudioExceeded),
            "empty_or_silent" => Some(Self::EmptyOrSilent),
            "gate_denied" => Some(Self::GateDenied),
            "device_unavailable" => Some(Self::DeviceUnavailable),
            "synthesis_failed" => Some(Self::SynthesisFailed),
            "interrupted" => Some(Self::Interrupted),
            "session_closed" => Some(Self::SessionClosed),
            _ => None,
        }
    }
}

/// Snapshot of a tracked delivery entry for diagnostics and deterministic tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntrySnapshot {
    pub session_id: String,
    pub id: u64,
    pub kind: StoredEntryKind,
    pub protected: bool,
    pub text_state: TextGateState,
    pub audio_stage: AudioStage,
    pub shown_count: u32,
    pub play_count: u32,
    pub backpressured: bool,
}

/// Direct submission request usable both from `DeliveryPort` (in-process) and
/// from Form B local IPC (`IpcRequest::DeliverySubmit`).
#[derive(Clone, Debug)]
pub struct DeliverySubmitRequest {
    pub session_id: String,
    pub task_id: String,
    pub input_segment_id: String,
    pub call_key: String,
    pub payload: DeliverySubmitPayload,
}

#[derive(Clone, Debug)]
pub enum DeliverySubmitPayload {
    Message(SendUserMessageArgs),
    Artifact(SendArtifactArgs),
}

struct TrackedEntry {
    session_id: String,
    id: u64,
    task_id: String,
    input_segment_id: String,
    kind: StoredEntryKind,
    protected: bool,
    mode: DeliveryMode,
    text: String,
    title: Option<String>,
    accepted_at_ms: u64,
    sync_hold_timeout_ms: u64,
    progress_ttl_ms: u64,
    first_pcm_timeout_ms: u64,
    stream_idle_timeout_ms: u64,
    start_deadline_ms: u64,
    max_audio_ms: u64,
    prebuffer_samples: usize,
    max_buffer_samples: usize,
    playback_generation: u64,
    playback_key: PlaybackKey,

    text_state: TextGateState,
    shown_count: u32,
    audio_stage: AudioStage,
    audio_terminal_emitted: bool,
    play_count: u32,
    synth_started_at_ms: Option<u64>,
    last_pcm_at_ms: Option<u64>,
    synth_eof: bool,
    synth_has_audible: bool,
    synth_total_samples: usize,
    buffered_pcm: VecDeque<Pcm>,
    buffered_samples: usize,
    backpressured: bool,
    playback_pump_done: bool,
    scheduled_audible_at_ms: Option<u64>,
    cancel: CancellationToken,
    buffer_space_notify: Arc<Notify>,
    pcm_available_notify: Arc<Notify>,
    #[cfg(feature = "audio")]
    first_audible_slot: Option<Arc<FirstAudibleSlot>>,
    #[cfg(feature = "audio")]
    gate_lease: Option<SpeechGateLease>,
}

impl TrackedEntry {
    fn is_audio_active(&self) -> bool {
        !matches!(self.audio_stage, AudioStage::Terminal(_))
    }

    fn is_unstarted_progress(&self) -> bool {
        !self.protected
            && matches!(
                self.audio_stage,
                AudioStage::Pending
                    | AudioStage::Synthesizing
                    | AudioStage::Ready
                    | AudioStage::Starting
            )
    }

    fn is_ready_to_play(&self) -> bool {
        if matches!(self.audio_stage, AudioStage::Ready) {
            return true;
        }
        if matches!(self.audio_stage, AudioStage::Synthesizing) {
            let met_prebuffer = self.buffered_samples >= self.prebuffer_samples;
            let short_eof = self.synth_eof && self.synth_total_samples > 0;
            return met_prebuffer || short_eof;
        }
        false
    }

    fn to_snapshot(&self) -> EntrySnapshot {
        EntrySnapshot {
            session_id: self.session_id.clone(),
            id: self.id,
            kind: self.kind,
            protected: self.protected,
            text_state: self.text_state,
            audio_stage: self.audio_stage,
            shown_count: self.shown_count,
            play_count: self.play_count,
            backpressured: self.backpressured,
        }
    }
}

struct CoordinatorState {
    /// Ordered delivery queue across sessions (entries within a session have monotonic `id`).
    entries: Vec<TrackedEntry>,
    /// Currently active `(session_id, id)` holding the single output device playback gate.
    active_playback: Option<(String, u64)>,
    /// Sessions currently open for admission.
    closed_sessions: std::collections::BTreeSet<String>,
    /// Monotonic counter for `PlaybackKey.output_id`.
    next_output_id: u64,
    /// Per-session visible window cache synchronized with Display Gate releases.
    visible_windows: BTreeMap<String, Vec<UserMessageItem>>,
}

impl Default for CoordinatorState {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            active_playback: None,
            closed_sessions: std::collections::BTreeSet::new(),
            next_output_id: 1,
            visible_windows: BTreeMap::new(),
        }
    }
}

#[cfg(feature = "audio")]
pub type AudioBackendFactory =
    Arc<dyn Fn() -> Result<Arc<dyn AudioBackend>, String> + Send + Sync>;

/// Resident Form B user-message delivery & TTS scheduler.
pub struct UserMessageDeliveryService {
    store: DeliveryStore,
    event_hub: RuntimeEventHub,
    #[cfg(feature = "audio")]
    audio: RwLock<Option<Arc<dyn AudioBackend>>>,
    #[cfg(feature = "audio")]
    audio_factory: RwLock<Option<AudioBackendFactory>>,
    #[cfg(feature = "audio")]
    duplex_gate: Arc<AudioDuplexGate>,
    synthesizer: RwLock<Arc<dyn Synthesize>>,
    clock: Arc<dyn DeliveryClock>,
    config: RwLock<EffectiveDelivery>,
    tts_request: RwLock<TtsSynthesisRequest>,
    budget: RwLock<Option<BudgetGuard>>,
    session_meter: RwLock<Option<crate::models::SessionMeter>>,
    gate_timeout_ms: AtomicU64,
    echo_tail_ms: AtomicU64,
    authority_epoch: AtomicU64,
    stopped_latched: AtomicBool,
    speech_muted: AtomicBool,
    synth_semaphore: RwLock<Arc<Semaphore>>,
    admission_lock: tokio::sync::Mutex<()>,
    state: Mutex<CoordinatorState>,
    #[cfg(not(feature = "audio"))]
    local_generation: AtomicU64,
}

impl UserMessageDeliveryService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: DeliveryStore,
        event_hub: RuntimeEventHub,
        #[cfg(feature = "audio")] audio: Option<Arc<dyn AudioBackend>>,
        #[cfg(feature = "audio")] duplex_gate: Arc<AudioDuplexGate>,
        synthesizer: Option<Arc<dyn Synthesize>>,
        clock: Option<Arc<dyn DeliveryClock>>,
        config: EffectiveDelivery,
        tts_request: TtsSynthesisRequest,
    ) -> Arc<Self> {
        let parallelism = config.tts.synthesis_parallelism.max(1);
        let service = Arc::new(Self {
            store,
            event_hub,
            #[cfg(feature = "audio")]
            audio: RwLock::new(audio),
            #[cfg(feature = "audio")]
            audio_factory: RwLock::new(None),
            #[cfg(feature = "audio")]
            duplex_gate: Arc::clone(&duplex_gate),
            synthesizer: RwLock::new(
                synthesizer.unwrap_or_else(|| Arc::new(DisabledSynthesizer)),
            ),
            clock: clock.unwrap_or_else(|| Arc::new(SystemDeliveryClock::new())),
            config: RwLock::new(config),
            tts_request: RwLock::new(tts_request),
            budget: RwLock::new(None),
            session_meter: RwLock::new(None),
            gate_timeout_ms: AtomicU64::new(0),
            echo_tail_ms: AtomicU64::new(0),
            authority_epoch: AtomicU64::new(1),
            stopped_latched: AtomicBool::new(false),
            speech_muted: AtomicBool::new(false),
            synth_semaphore: RwLock::new(Arc::new(Semaphore::new(parallelism))),
            admission_lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(CoordinatorState::default()),
            #[cfg(not(feature = "audio"))]
            local_generation: AtomicU64::new(1),
        });

        #[cfg(feature = "audio")]
        {
            let weak = Arc::downgrade(&service);
            duplex_gate.register_stop_listener(Arc::new(move |new_gen, reason| {
                if let Some(svc) = weak.upgrade() {
                    svc.on_duplex_stop_signal(new_gen, reason);
                }
            }));
        }

        service
    }

    pub fn event_hub(&self) -> &RuntimeEventHub {
        &self.event_hub
    }

    pub fn store(&self) -> &DeliveryStore {
        &self.store
    }

    #[cfg(feature = "audio")]
    pub fn duplex_gate(&self) -> &Arc<AudioDuplexGate> {
        &self.duplex_gate
    }

    #[cfg(feature = "audio")]
    pub fn set_audio_factory(&self, factory: AudioBackendFactory) {
        *self.audio_factory.write().unwrap_or_else(|e| e.into_inner()) = Some(factory);
    }

    #[cfg(feature = "audio")]
    fn current_audio(&self) -> Option<Arc<dyn AudioBackend>> {
        self.audio
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Return the shared audio backend, lazily creating it via the registered factory
    /// on first audio-output demand (e.g. hot-switching from `text_only` + `mic=Off`
    /// to WinRT/TTS without restarting the resident daemon or opening a microphone).
    #[cfg(feature = "audio")]
    pub fn ensure_audio_backend(&self) -> Option<Arc<dyn AudioBackend>> {
        if let Some(existing) = self.current_audio() {
            return Some(existing);
        }
        let factory = self
            .audio_factory
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        let mut guard = self.audio.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.clone() {
            return Some(existing);
        }
        match factory() {
            Ok(device) => {
                *guard = Some(Arc::clone(&device));
                Some(device)
            }
            Err(err) => {
                tracing::warn!("Lazy audio output backend unavailable: {err}");
                None
            }
        }
    }

    pub fn bind_session_budget(&self, budget: Option<BudgetGuard>) {
        *self.budget.write().unwrap_or_else(|e| e.into_inner()) = budget;
    }

    pub fn bind_session_meter(&self, meter: Option<crate::models::SessionMeter>) {
        let guard = meter.as_ref().map(|m| m.budget_guard());
        *self
            .session_meter
            .write()
            .unwrap_or_else(|e| e.into_inner()) = meter;
        if guard.is_some() {
            *self.budget.write().unwrap_or_else(|e| e.into_inner()) = guard;
        }
    }

    pub fn authority_epoch(&self) -> ExecutionEpoch {
        ExecutionEpoch(self.authority_epoch.load(Ordering::Acquire))
    }

    pub fn is_stopped_latched(&self) -> bool {
        self.stopped_latched.load(Ordering::Acquire)
    }

    /// Synchronous, non-blocking host stop/reset hook wired into `BrowserStopHub`
    /// (`CoreIpcRequest::Stop`, `IpcRequest::Stop`, double-Esc, voice emergency stop,
    /// and `ResetSession`). Immediately revokes authority epoch, silences audio
    /// lock-free, cancels all active synthesis/playback keys, and detaches stream
    /// teardown so E1 Stop NEVER blocks waiting for audio device destruction.
    ///
    /// When `latched == true` (true emergency stop), latches `stopped_latched` and
    /// `AudioDuplexGate::trigger_emergency_stop`, and publishes `SessionState::Stopped`
    /// so external readonly consoles revoke immediately.
    /// When `latched == false` (normal epoch rotation / reset), bumps playback generation
    /// without latching the duplex gate into permanent `EmergencyStopped`.
    pub fn latch_host_stop(&self, new_epoch: ExecutionEpoch, latched: bool) {
        let now_ms = self.clock.now_ms();
        let prev = self.authority_epoch.load(Ordering::Acquire);
        if new_epoch.0 > prev {
            self.authority_epoch.store(new_epoch.0, Ordering::Release);
        } else {
            self.authority_epoch.fetch_add(1, Ordering::AcqRel);
        }
        if latched {
            self.stopped_latched.store(true, Ordering::Release);
        }
        #[cfg(feature = "audio")]
        {
            if let Some(audio) = self.current_audio() {
                audio.mute_immediately();
            }
            if latched {
                self.duplex_gate.trigger_emergency_stop(now_ms);
            } else {
                self.duplex_gate
                    .bump_playback_generation(PlaybackStopReason::SessionClosed);
            }
            if let Some(audio) = self.current_audio() {
                // Tear down stream asynchronously so E1 key/mouse release is never blocked.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = audio.flush_playback().await;
                    });
                }
            }
        }
        #[cfg(not(feature = "audio"))]
        {
            self.local_generation.fetch_add(1, Ordering::AcqRel);
            self.stop_all_audio_preserving_protected(now_ms, AudioTerminalReason::Interrupted);
        }
        if latched {
            let _ = self.event_hub.publish(
                "host",
                None,
                kiki_dive_contract::RuntimeEventPayload::SessionState {
                    state: divekit_contract::OverlaySessionState::Stopped,
                    reason: Some("host_emergency_stop".into()),
                },
            );
        }
    }

    /// Re-open delivery admission when the host resumes or starts a new session.
    /// Unlocks both the delivery stopped latch and the shared `AudioDuplexGate` so
    /// newly admitted utterances in the recovered epoch can speak normally while
    /// earlier revoked epochs remain rejected.
    pub fn resume_host_authority(&self, epoch: ExecutionEpoch) {
        self.authority_epoch.store(epoch.0.max(1), Ordering::Release);
        self.stopped_latched.store(false, Ordering::Release);
        #[cfg(feature = "audio")]
        {
            self.duplex_gate.clear_emergency_stop_at(self.clock.now_ms());
        }
    }

    /// Runtime speech mute toggle (separate from microphone mute).
    /// Muting immediately downgrades effective delivery to `TextOnly` and cancels
    /// in-flight TTS synthesis & playback while preserving protected text.
    pub fn set_speech_muted(&self, muted: bool) {
        self.speech_muted.store(muted, Ordering::Release);
        if muted {
            let now_ms = self.clock.now_ms();
            #[cfg(feature = "audio")]
            {
                if let Some(audio) = self.current_audio() {
                    audio.mute_immediately();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn(async move {
                            let _ = audio.flush_playback().await;
                        });
                    }
                }
            }
            self.stop_all_audio_preserving_protected(now_ms, AudioTerminalReason::Disabled);
        }
    }

    pub fn is_speech_muted(&self) -> bool {
        self.speech_muted.load(Ordering::Acquire)
    }

    pub fn set_duplex_timings(&self, gate_timeout_ms: u64, echo_tail_ms: u64) {
        self.gate_timeout_ms
            .store(gate_timeout_ms, Ordering::Release);
        self.echo_tail_ms
            .store(echo_tail_ms, Ordering::Release);
    }

    pub fn update_config(
        &self,
        config: EffectiveDelivery,
        tts_request: TtsSynthesisRequest,
        synthesizer: Option<Arc<dyn Synthesize>>,
    ) {
        let parallelism = config.tts.synthesis_parallelism.max(1);
        #[cfg(feature = "audio")]
        let output_dev_ok = {
            let wants_audio = config.mode != DeliveryMode::TextOnly
                && config.tts.backend != TtsBackendKind::Disabled;
            let audio_opt = if wants_audio {
                self.ensure_audio_backend()
            } else {
                self.current_audio()
            };
            if let Some(audio) = &audio_opt {
                let explicit = Some(config.tts.output_device.clone())
                    .filter(|d| !d.trim().is_empty() && d.trim() != "default");
                audio.set_output_device(explicit).is_ok()
            } else if wants_audio {
                // If a lazy factory was registered and failed, report output device
                // unavailable immediately; if constructed without a factory (e.g. unit
                // tests with `audio: None`), keep config and fail honestly at playback.
                self.audio_factory
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            } else {
                true
            }
        };
        #[cfg(not(feature = "audio"))]
        let output_dev_ok = true;

        let mut effective = config;
        if !output_dev_ok {
            effective.mode = DeliveryMode::TextOnly;
            effective.mode_downgrade_reason = Some("output_device_unavailable".to_owned());
        }
        let should_cancel_in_flight = effective.mode == DeliveryMode::TextOnly
            || effective.tts.backend == TtsBackendKind::Disabled
            || self.speech_muted.load(Ordering::Acquire);
        *self.config.write().unwrap_or_else(|e| e.into_inner()) = effective;
        *self.tts_request.write().unwrap_or_else(|e| e.into_inner()) = tts_request;
        *self
            .synth_semaphore
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(Semaphore::new(parallelism));
        if let Some(synth) = synthesizer {
            *self.synthesizer.write().unwrap_or_else(|e| e.into_inner()) = synth;
        }
        if should_cancel_in_flight {
            let now_ms = self.clock.now_ms();
            self.stop_all_audio_preserving_protected(now_ms, AudioTerminalReason::Disabled);
        }
    }

    pub fn effective_config(&self) -> EffectiveDelivery {
        let mut cfg = self
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.speech_muted.load(Ordering::Acquire) {
            cfg.mode = DeliveryMode::TextOnly;
            cfg.mode_downgrade_reason = Some("muted".to_owned());
        }
        cfg
    }

    fn current_playback_generation(&self) -> u64 {
        #[cfg(feature = "audio")]
        {
            self.duplex_gate.playback_generation()
        }
        #[cfg(not(feature = "audio"))]
        {
            self.local_generation.load(Ordering::Acquire)
        }
    }

    /// Run crash recovery on startup: promotes persisted unshown protected
    /// items to visible text and publishes each recovered window WITHOUT
    /// replaying any old audio.
    pub async fn recover_after_restart(&self) -> Result<(), StoreError> {
        let cfg = self.effective_config();
        let windows = self
            .store
            .recover_after_restart(cfg.visible_items, cfg.visible_bytes)
            .await?;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (sid, win) in windows {
            s.visible_windows.insert(sid.clone(), win.items.clone());
            self.event_hub.publish_user_message_window(sid, win);
        }
        Ok(())
    }

    /// Snapshot of all tracked in-memory entries (for diagnostics & tests).
    pub fn tracked_snapshots(&self) -> Vec<EntrySnapshot> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(TrackedEntry::to_snapshot)
            .collect()
    }

    pub fn visible_window(&self, session_id: &str) -> UserMessageWindow {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        UserMessageWindow {
            items: s
                .visible_windows
                .get(session_id)
                .cloned()
                .unwrap_or_default(),
        }
    }

    pub async fn get_artifact(
        &self,
        session_id: String,
        id: u64,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        self.store.get_artifact(session_id, id).await
    }

    pub async fn list_history(
        &self,
        session_id: String,
        limit: usize,
    ) -> Result<Vec<StoredMessageRecord>, StoreError> {
        self.store.list_history(session_id, limit).await
    }

    pub async fn list_history_before(
        &self,
        session_id: String,
        before_id: Option<u64>,
        limit: usize,
    ) -> Result<Vec<StoredMessageRecord>, StoreError> {
        self.store
            .list_history_before(session_id, before_id, limit)
            .await
    }

    /// 0 ms non-blocking admission entrypoint (`send_user_message` / `send_artifact`).
    ///
    /// Serializes replay/conflict check -> capacity check -> SQLite commit ->
    /// coordinator registration under `admission_lock` so concurrent submissions
    /// never breach `pending_limit` and retrying an already-accepted `call_key`
    /// always succeeds idempotently even when the queue is full.
    pub async fn submit(
        self: &Arc<Self>,
        req: DeliverySubmitRequest,
    ) -> Result<AcceptedDelivery, ToolError> {
        self.submit_with_guard(req, None, None).await
    }

    pub(crate) async fn submit_with_guard(
        self: &Arc<Self>,
        req: DeliverySubmitRequest,
        scope_epoch: Option<ExecutionEpoch>,
        revoked_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Result<AcceptedDelivery, ToolError> {
        let _admit_guard = self.admission_lock.lock().await;

        let entered_epoch = scope_epoch.unwrap_or_else(|| self.authority_epoch());
        let is_revoked_now = || {
            self.stopped_latched.load(Ordering::Acquire)
                || self.authority_epoch() != entered_epoch
                || revoked_check.as_ref().is_some_and(|check| (check)())
        };

        if is_revoked_now() {
            return Err(ToolError::Closed(
                "delivery revoked by host emergency stop or epoch rotation".into(),
            ));
        }

        // Snapshot effective config, playback generation, and TTS target at admission
        // entry so queued items NEVER silently re-target to a later synthesizer switch.
        let entered_pb_gen = self.current_playback_generation();
        let cfg = self.effective_config();
        let frozen_synth = self
            .synthesizer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let frozen_tts_req = self
            .tts_request
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let frozen_local_fallback = cfg.tts.local_fallback;
        let now_ms = self.clock.now_ms();

        // 1. Validate request payload and compute canonical fingerprint.
        let (entry_kind, continue_work, severity, title, artifact_kind, language, body, fp) =
            match &req.payload {
                DeliverySubmitPayload::Message(args) => {
                    args.validate(cfg.max_text_bytes)?;
                    let kind = if args.severity == DeliverySeverity::Alert {
                        StoredEntryKind::Alert
                    } else if args.continue_work {
                        StoredEntryKind::Progress
                    } else {
                        StoredEntryKind::Final
                    };
                    let fp = payload_fingerprint(&[
                        b"msg",
                        args.text.as_bytes(),
                        &[u8::from(args.continue_work)],
                        &[u8::from(args.severity == DeliverySeverity::Alert)],
                    ]);
                    (
                        kind,
                        args.continue_work,
                        args.severity,
                        None,
                        None,
                        None,
                        args.text.clone(),
                        fp,
                    )
                }
                DeliverySubmitPayload::Artifact(args) => {
                    args.validate(cfg.max_text_bytes, cfg.max_artifact_bytes)?;
                    let kind_tag = match args.kind {
                        kiki_dive_contract::ArtifactKind::Code => b"code".as_slice(),
                        kiki_dive_contract::ArtifactKind::Markdown => b"markdown".as_slice(),
                        kiki_dive_contract::ArtifactKind::Diff => b"diff".as_slice(),
                        kiki_dive_contract::ArtifactKind::Table => b"table".as_slice(),
                    };
                    let fp = payload_fingerprint(&[
                        b"artifact",
                        args.title.as_bytes(),
                        kind_tag,
                        args.language.as_deref().unwrap_or("").as_bytes(),
                        args.content.as_bytes(),
                    ]);
                    (
                        StoredEntryKind::Artifact,
                        false,
                        DeliverySeverity::Normal,
                        Some(args.title.clone()),
                        Some(args.kind),
                        args.language.clone(),
                        args.content.clone(),
                        fp,
                    )
                }
            };

        let protected = entry_kind != StoredEntryKind::Progress;
        let is_artifact = entry_kind == StoredEntryKind::Artifact;
        let effective_mode = if is_artifact {
            DeliveryMode::TextOnly
        } else {
            cfg.mode
        };

        // 2. Check session open status.
        {
            let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.closed_sessions.contains(&req.session_id) {
                return Err(ToolError::Closed(format!(
                    "session '{}' is closed for delivery",
                    req.session_id
                )));
            }
        }

        // 3. Idempotent replay / `id_conflict` pre-check BEFORE capacity check!
        //    Retrying an already-accepted call_key succeeds even when the queue is full.
        if let Some(AdmitOutcome::Replay { id, wants_stop }) = self
            .store
            .lookup_call_key(req.session_id.clone(), req.call_key.clone(), fp)
            .await
            .map_err(|err| match err {
                StoreError::IdConflict => ToolError::IdConflict(format!(
                    "call_key '{}' reused with different arguments",
                    req.call_key
                )),
                StoreError::Busy => ToolError::QueueFull("delivery store busy".into()),
                StoreError::Unavailable(msg) => ToolError::StoreUnavailable(msg),
            })?
        {
            return Ok(AcceptedDelivery {
                id: id.to_string(),
                wants_stop,
            });
        }

        // Re-check revocation after awaiting `lookup_call_key` before touching queue or store.
        if is_revoked_now() {
            return Err(ToolError::Closed(
                "delivery revoked before store admission".into(),
            ));
        }

        // Re-evaluate mute state in case `set_speech_muted(true)` fired while awaiting store lookup.
        let effective_mode = if is_artifact || self.speech_muted.load(Ordering::Acquire) {
            DeliveryMode::TextOnly
        } else {
            effective_mode
        };

        // 4. Bounded pending capacity check (serialized under `admission_lock`,
        //    reserving `protected_reserve` exclusively for final/alert/artifact).
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.entries.retain(|e| {
                e.is_audio_active() || matches!(e.text_state, TextGateState::Held)
            });

            let pending_count = s.entries.len();
            let non_protected_cap = cfg.pending_limit.saturating_sub(cfg.protected_reserve);
            let non_protected_count = s.entries.iter().filter(|e| !e.protected).count();
            let need_room = pending_count >= cfg.pending_limit
                || (!protected && non_protected_count >= non_protected_cap);
            if need_room {
                for e in &mut s.entries {
                    let expired = e.progress_ttl_ms > 0
                        && !e.protected
                        && now_ms >= e.accepted_at_ms.saturating_add(e.progress_ttl_ms);
                    if expired && e.is_unstarted_progress() {
                        e.cancel.cancel();
                        #[cfg(feature = "audio")]
                        if let Some(audio) = self.current_audio() {
                            audio.cancel_playback_key(e.playback_key);
                        }
                        #[cfg(feature = "audio")]
                        if let Some(lease) = e.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                        e.audio_stage = AudioStage::Terminal(AudioTerminalReason::Expired);
                        if e.text_state == TextGateState::Held {
                            e.text_state = TextGateState::HistoryOnly;
                        }
                    }
                }
                s.entries.retain(|e| {
                    e.is_audio_active() || matches!(e.text_state, TextGateState::Held)
                });
            }

            // Under `supersede_progress`, if the non-protected slots are full because
            // unstarted progress in the SAME `(session_id, task_id, input_segment_id)`
            // is occupying them, supersede those replaceable progress entries BEFORE
            // rejecting with `QueueFull` (never touching protected reserve, playing
            // items, or other sessions/segments).
            let still_need_room = s.entries.len() >= cfg.pending_limit
                || (!protected
                    && s.entries.iter().filter(|e| !e.protected).count() >= non_protected_cap);
            if still_need_room
                && cfg.backlog == BacklogPolicy::SupersedeProgress
                && matches!(entry_kind, StoredEntryKind::Progress | StoredEntryKind::Final)
            {
                let active_snapshot = s.active_playback.clone();
                let mut cleared_active = false;
                for existing in &mut s.entries {
                    if existing.session_id == req.session_id
                        && existing.task_id == req.task_id
                        && existing.input_segment_id == req.input_segment_id
                        && existing.is_unstarted_progress()
                    {
                        existing.cancel.cancel();
                        #[cfg(feature = "audio")]
                        if let Some(audio) = self.current_audio() {
                            audio.cancel_playback_key(existing.playback_key);
                        }
                        #[cfg(feature = "audio")]
                        if let Some(lease) = existing.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                        existing.audio_stage = AudioStage::Terminal(AudioTerminalReason::Superseded);
                        if existing.text_state == TextGateState::Held {
                            existing.text_state = TextGateState::HistoryOnly;
                        }
                        if active_snapshot.as_ref().is_some_and(|(sid, eid)| {
                            *sid == existing.session_id && *eid == existing.id
                        }) {
                            cleared_active = true;
                        }
                    }
                }
                if cleared_active {
                    s.active_playback = None;
                }
                s.entries.retain(|e| {
                    e.is_audio_active() || matches!(e.text_state, TextGateState::Held)
                });
            }

            let pending_after = s.entries.len();
            let non_protected_after = s.entries.iter().filter(|e| !e.protected).count();
            if pending_after >= cfg.pending_limit
                || (!protected && non_protected_after >= non_protected_cap)
            {
                return Err(ToolError::QueueFull(format!(
                    "delivery queue full (pending={pending_after}/{}, protected_reserve={})",
                    cfg.pending_limit, cfg.protected_reserve
                )));
            }
        }

        // Initial persisted visibility:
        // - TextOnly / AsyncTextFirst / Artifact -> Visible
        // - SyncWithAudio -> Held (never leaked before first audible frame or timeout)
        // - AudioOnly protected -> AudioPending (promotes once on restart if audio never finished,
        //   moves to HistoryOnly once audio completes cleanly)
        // - AudioOnly non-protected -> HistoryOnly
        let initial_visibility = match effective_mode {
            DeliveryMode::TextOnly | DeliveryMode::AsyncTextFirst => PersistedVisibility::Visible,
            DeliveryMode::SyncWithAudio => PersistedVisibility::Held,
            DeliveryMode::AudioOnly if protected => PersistedVisibility::AudioPending,
            DeliveryMode::AudioOnly => PersistedVisibility::HistoryOnly,
        };

        // 5. Linearization point: short SQLite commit (0 ms wait on TTS/audio/WS).
        let admit = self
            .store
            .admit(AdmitRequest {
                session_id: req.session_id.clone(),
                task_id: req.task_id.clone(),
                input_segment_id: req.input_segment_id.clone(),
                call_key: req.call_key.clone(),
                fingerprint: fp,
                entry_kind,
                continue_work,
                severity,
                title: title.clone(),
                artifact_kind,
                language,
                body: body.clone(),
                initial_visibility,
                protected,
                accepted_at_ms: now_ms,
                progress_dedupe_ms: cfg.progress_dedupe_ms,
                progress_min_interval_ms: cfg.progress_min_interval_ms,
            })
            .await
            .map_err(|err| match err {
                StoreError::IdConflict => ToolError::IdConflict(format!(
                    "call_key '{}' reused with different arguments",
                    req.call_key
                )),
                StoreError::Busy => ToolError::QueueFull("delivery store busy".into()),
                StoreError::Unavailable(msg) => ToolError::StoreUnavailable(msg),
            })?;

        let (id, wants_stop) = match admit {
            AdmitOutcome::Replay { id, wants_stop } => {
                return Ok(AcceptedDelivery {
                    id: id.to_string(),
                    wants_stop,
                });
            }
            AdmitOutcome::Deduplicated { id } => {
                return Ok(AcceptedDelivery {
                    id: id.to_string(),
                    wants_stop: false,
                });
            }
            AdmitOutcome::Admitted { id, wants_stop } => (id, wants_stop),
        };

        // Re-check revocation and mute AFTER awaiting SQLite commit!
        // A revoked in-flight submission MUST NEVER adopt the post-revocation
        // playback generation or start a new TTS request / audio device.
        if is_revoked_now() {
            return Err(ToolError::Closed(
                "delivery authority revoked while awaiting store admission".into(),
            ));
        }

        let muted_after_admit = self.speech_muted.load(Ordering::Acquire);
        let pb_gen_changed = self.current_playback_generation() != entered_pb_gen;
        let final_effective_mode = if is_artifact || muted_after_admit || pb_gen_changed {
            DeliveryMode::TextOnly
        } else {
            effective_mode
        };

        // 6. Project sanitized TTS text (never leaks URL query strings, tokens, or
        //    secrets to outbound `/v1/audio/speech`!).
        let tts_safe_text = sanitize_preserving_whitespace(&body, true);
        let tts_has_speakable_text =
            !tts_safe_text.trim().is_empty() && tts_safe_text.trim() != "[REDACTED]";
        let needs_tts = !is_artifact
            && final_effective_mode != DeliveryMode::TextOnly
            && cfg.tts.backend != TtsBackendKind::Disabled
            && tts_has_speakable_text;

        let pb_gen = entered_pb_gen;
        let entry_cancel = CancellationToken::new();
        let buffer_space_notify = Arc::new(Notify::new());
        let pcm_available_notify = Arc::new(Notify::new());

        let (spawn_synth, visibility_updates, windows_to_publish) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let output_id = s.next_output_id;
            s.next_output_id += 1;
            let playback_key = PlaybackKey {
                epoch: EpochId(pb_gen),
                output_id: OutputId(output_id),
            };

            // Apply `supersede_progress` within the SAME `(session_id, task_id, input_segment_id)`.
            // - A new ordinary progress OR a new Final supersedes earlier unstarted ordinary progress.
            // - Alert NEVER gets superseded; already-Playing progress is NEVER cut off.
            // - If the superseded entry was already `Starting` (packets queued before first audible),
            //   cancel its playback key on the renderer and free `active_playback` immediately!
            let mut cleared_active_superseded = false;
            if cfg.backlog == BacklogPolicy::SupersedeProgress
                && matches!(entry_kind, StoredEntryKind::Progress | StoredEntryKind::Final)
            {
                let active_snapshot = s.active_playback.clone();
                for existing in &mut s.entries {
                    if existing.session_id == req.session_id
                        && existing.task_id == req.task_id
                        && existing.input_segment_id == req.input_segment_id
                        && existing.is_unstarted_progress()
                    {
                        existing.cancel.cancel();
                        #[cfg(feature = "audio")]
                        if let Some(audio) = self.current_audio() {
                            audio.cancel_playback_key(existing.playback_key);
                        }
                        #[cfg(feature = "audio")]
                        if let Some(lease) = existing.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                        existing.audio_stage = AudioStage::Terminal(AudioTerminalReason::Superseded);
                        if existing.text_state == TextGateState::Held {
                            existing.text_state = TextGateState::HistoryOnly;
                        }
                        if active_snapshot
                            .as_ref()
                            .is_some_and(|(sid, eid)| *sid == existing.session_id && *eid == existing.id)
                        {
                            cleared_active_superseded = true;
                        }
                    }
                }
            }
            if cleared_active_superseded {
                s.active_playback = None;
            }

            let initial_text_state = match final_effective_mode {
                DeliveryMode::AudioOnly if needs_tts => TextGateState::HistoryOnly,
                DeliveryMode::AudioOnly => TextGateState::Held,
                DeliveryMode::SyncWithAudio => TextGateState::Held,
                DeliveryMode::TextOnly | DeliveryMode::AsyncTextFirst => TextGateState::Held,
            };
            let audio_stage = if needs_tts {
                AudioStage::Pending
            } else {
                AudioStage::Terminal(AudioTerminalReason::Disabled)
            };

            let prebuffer_samples =
                (cfg.tts.prebuffer_ms as usize).saturating_mul(TTS_SAMPLES_PER_MS);
            let max_buffer_samples =
                (cfg.tts.buffered_ms_per_job as usize).saturating_mul(TTS_SAMPLES_PER_MS);

            s.entries.push(TrackedEntry {
                session_id: req.session_id.clone(),
                id,
                task_id: req.task_id,
                input_segment_id: req.input_segment_id,
                kind: entry_kind,
                protected,
                mode: final_effective_mode,
                text: body.clone(),
                title,
                accepted_at_ms: now_ms,
                sync_hold_timeout_ms: cfg.sync_hold_timeout_ms,
                progress_ttl_ms: cfg.progress_ttl_ms,
                first_pcm_timeout_ms: cfg.tts.first_pcm_timeout_ms,
                stream_idle_timeout_ms: cfg.tts.stream_idle_timeout_ms,
                start_deadline_ms: cfg.tts.start_deadline_ms,
                max_audio_ms: cfg.tts.max_audio_ms,
                prebuffer_samples,
                max_buffer_samples,
                playback_generation: pb_gen,
                playback_key,
                text_state: initial_text_state,
                shown_count: 0,
                audio_stage,
                audio_terminal_emitted: false,
                play_count: 0,
                synth_started_at_ms: None,
                last_pcm_at_ms: None,
                synth_eof: false,
                synth_has_audible: false,
                synth_total_samples: 0,
                buffered_pcm: VecDeque::new(),
                buffered_samples: 0,
                backpressured: false,
                playback_pump_done: false,
                scheduled_audible_at_ms: None,
                cancel: entry_cancel.clone(),
                buffer_space_notify: Arc::clone(&buffer_space_notify),
                pcm_available_notify: Arc::clone(&pcm_available_notify),
                #[cfg(feature = "audio")]
                first_audible_slot: None,
                #[cfg(feature = "audio")]
                gate_lease: None,
            });

            let (vis_updates, wins) = if matches!(
                final_effective_mode,
                DeliveryMode::TextOnly | DeliveryMode::AsyncTextFirst
            ) || (final_effective_mode == DeliveryMode::AudioOnly && !needs_tts && protected)
            {
                release_display_prefix_locked(&mut s, &req.session_id, id, &cfg)
            } else {
                (Vec::new(), Vec::new())
            };

            (needs_tts, vis_updates, wins)
        };

        self.apply_side_effects(visibility_updates, windows_to_publish);

        if spawn_synth {
            let svc = Arc::clone(self);
            let sid = req.session_id.clone();
            tokio::spawn(async move {
                svc.run_synthesis_job(
                    sid,
                    id,
                    tts_safe_text,
                    pb_gen,
                    frozen_synth,
                    frozen_tts_req,
                    frozen_local_fallback,
                    entry_cancel,
                    buffer_space_notify,
                    pcm_available_notify,
                )
                .await;
            });
        }

        Ok(AcceptedDelivery {
            id: id.to_string(),
            wants_stop,
        })
    }

    /// Drive timeouts, Display Gate prefix releases, and Playback Gate progression
    /// at monotonic timestamp `now_ms`.
    ///
    /// Called periodically in production and directly in deterministic manual-clock tests.
    pub async fn tick(self: &Arc<Self>) {
        let now_ms = self.clock.now_ms();
        let cfg = self.effective_config();

        let (vis_updates, wins, to_start) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut vis_updates = Vec::new();
            let mut wins = Vec::new();
            let current_pb_gen = self.current_playback_generation();

            // 1. Check progress TTL, 4 audio timeouts, and playback generation invalidation.
            //    Priority within same tick: revocation/interrupt > TTL/supersede > timeout > first-frame.
            let mut sessions_needing_prefix: Vec<(String, u64)> = Vec::new();
            let mut sessions_dirty: Vec<String> = Vec::new();
            let mut finished_active = false;
            let active_key = s.active_playback.clone();

            for idx in 0..s.entries.len() {
                let entry = &mut s.entries[idx];

                // Generation mismatch (stale after E-stop / global mute)
                if entry.is_audio_active() && entry.playback_generation != current_pb_gen {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage = AudioStage::Terminal(AudioTerminalReason::Interrupted);
                    if active_key
                        .as_ref()
                        .is_some_and(|(sid, eid)| *sid == entry.session_id && *eid == entry.id)
                    {
                        finished_active = true;
                    }
                    if entry.protected && entry.text_state != TextGateState::Visible {
                        if entry.mode == DeliveryMode::AudioOnly {
                            promote_audio_only_protected(
                                entry,
                                &mut vis_updates,
                                &mut sessions_dirty,
                            );
                        } else {
                            sessions_needing_prefix.push((entry.session_id.clone(), entry.id));
                        }
                    } else if !entry.protected && entry.text_state == TextGateState::Held {
                        entry.text_state = TextGateState::HistoryOnly;
                        vis_updates.push((
                            entry.session_id.clone(),
                            entry.id,
                            PersistedVisibility::HistoryOnly,
                        ));
                    }
                    continue;
                }

                // Progress TTL check before starting playback
                if !entry.protected
                    && entry.progress_ttl_ms > 0
                    && matches!(
                        entry.audio_stage,
                        AudioStage::Pending
                            | AudioStage::Synthesizing
                            | AudioStage::Ready
                            | AudioStage::Starting
                    )
                    && now_ms >= entry.accepted_at_ms.saturating_add(entry.progress_ttl_ms)
                {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage = AudioStage::Terminal(AudioTerminalReason::Expired);
                    if active_key
                        .as_ref()
                        .is_some_and(|(sid, eid)| *sid == entry.session_id && *eid == entry.id)
                    {
                        finished_active = true;
                    }
                    if entry.text_state == TextGateState::Held {
                        entry.text_state = TextGateState::HistoryOnly;
                        vis_updates.push((
                            entry.session_id.clone(),
                            entry.id,
                            PersistedVisibility::HistoryOnly,
                        ));
                    }
                    continue;
                }

                // Audio timeouts (independent of sync_hold_timeout_ms; 0 disables the limit):
                if entry.start_deadline_ms > 0
                    && matches!(
                        entry.audio_stage,
                        AudioStage::Pending
                            | AudioStage::Synthesizing
                            | AudioStage::Ready
                            | AudioStage::Starting
                    )
                    && now_ms >= entry.accepted_at_ms.saturating_add(entry.start_deadline_ms)
                {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage =
                        AudioStage::Terminal(AudioTerminalReason::StartDeadlineExceeded);
                    if active_key
                        .as_ref()
                        .is_some_and(|(sid, eid)| *sid == entry.session_id && *eid == entry.id)
                    {
                        finished_active = true;
                    }
                    if entry.mode == DeliveryMode::AudioOnly && entry.protected {
                        promote_audio_only_protected(entry, &mut vis_updates, &mut sessions_dirty);
                    } else if entry.text_state == TextGateState::Held {
                        sessions_needing_prefix.push((entry.session_id.clone(), entry.id));
                    }
                    continue;
                }

                if entry.audio_stage == AudioStage::Synthesizing && entry.first_pcm_timeout_ms > 0 {
                    if let Some(started) = entry.synth_started_at_ms {
                        if entry.synth_total_samples == 0
                            && now_ms >= started.saturating_add(entry.first_pcm_timeout_ms)
                        {
                            entry.cancel.cancel();
                            #[cfg(feature = "audio")]
                            if let Some(audio) = self.current_audio() {
                                audio.cancel_playback_key(entry.playback_key);
                            }
                            entry.audio_stage =
                                AudioStage::Terminal(AudioTerminalReason::FirstPcmTimeout);
                            if entry.mode == DeliveryMode::AudioOnly && entry.protected {
                                promote_audio_only_protected(
                                    entry,
                                    &mut vis_updates,
                                    &mut sessions_dirty,
                                );
                            } else if entry.text_state == TextGateState::Held {
                                sessions_needing_prefix
                                    .push((entry.session_id.clone(), entry.id));
                            }
                            continue;
                        }
                    }
                }

                // Stream idle timeout applies across Synthesizing / Ready / Starting / Playing
                // whenever synthesis has not reached EOF and is NOT actively backpressured!
                if entry.stream_idle_timeout_ms > 0
                    && matches!(
                        entry.audio_stage,
                        AudioStage::Synthesizing
                            | AudioStage::Ready
                            | AudioStage::Starting
                            | AudioStage::Playing
                    )
                    && !entry.synth_eof
                    && !entry.backpressured
                {
                    if let Some(last_pcm) = entry.last_pcm_at_ms {
                        if now_ms >= last_pcm.saturating_add(entry.stream_idle_timeout_ms) {
                            entry.cancel.cancel();
                            #[cfg(feature = "audio")]
                            if let Some(audio) = self.current_audio() {
                                audio.cancel_playback_key(entry.playback_key);
                            }
                            entry.audio_stage =
                                AudioStage::Terminal(AudioTerminalReason::StreamIdleTimeout);
                            if active_key
                                .as_ref()
                                .is_some_and(|(sid, eid)| {
                                    *sid == entry.session_id && *eid == entry.id
                                })
                            {
                                finished_active = true;
                            }
                            if entry.mode == DeliveryMode::AudioOnly && entry.protected {
                                promote_audio_only_protected(
                                    entry,
                                    &mut vis_updates,
                                    &mut sessions_dirty,
                                );
                            } else if entry.text_state == TextGateState::Held {
                                sessions_needing_prefix
                                    .push((entry.session_id.clone(), entry.id));
                            }
                            continue;
                        }
                    }
                }

                // Sync hold deadline (only governs text release, never cancels audio; 0 disables).
                if entry.sync_hold_timeout_ms > 0
                    && entry.mode == DeliveryMode::SyncWithAudio
                    && entry.text_state == TextGateState::Held
                    && now_ms >= entry.accepted_at_ms.saturating_add(entry.sync_hold_timeout_ms)
                {
                    sessions_needing_prefix.push((entry.session_id.clone(), entry.id));
                }

                // Check if FirstAudibleSlot fired for a Starting entry and honor its playback_ns!
                #[cfg(feature = "audio")]
                if entry.audio_stage == AudioStage::Starting {
                    if let Some(slot) = &entry.first_audible_slot {
                        if let Some(frame) = slot.try_read() {
                            if entry.playback_generation == current_pb_gen {
                                entry.audio_stage = AudioStage::Playing;
                                entry.play_count += 1;
                                let target_ms = frame.playback_ns / 1_000_000;
                                entry.scheduled_audible_at_ms = Some(target_ms);
                            }
                        }
                    }
                }

                // Release sync text once the monotonic clock reaches the reported playback timestamp.
                if entry.audio_stage == AudioStage::Playing
                    && entry.mode == DeliveryMode::SyncWithAudio
                    && entry.text_state == TextGateState::Held
                {
                    if let Some(target_ms) = entry.scheduled_audible_at_ms {
                        if now_ms >= target_ms {
                            sessions_needing_prefix.push((entry.session_id.clone(), entry.id));
                        }
                    }
                }
            }

            if finished_active {
                #[cfg(feature = "audio")]
                if let Some((sid, eid)) = s.active_playback.take() {
                    if let Some(entry) = s
                        .entries
                        .iter_mut()
                        .find(|e| e.session_id == sid && e.id == eid)
                    {
                        if let Some(lease) = entry.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                    }
                }
                #[cfg(not(feature = "audio"))]
                {
                    s.active_playback = None;
                }
            }

            // Apply ordered Display Gate prefix releases.
            for (sid, target_id) in sessions_needing_prefix {
                let (vu, w) = release_display_prefix_locked(&mut s, &sid, target_id, &cfg);
                vis_updates.extend(vu);
                wins.extend(w);
            }
            for sid in sessions_dirty {
                let w = rebuild_session_window_locked(&mut s, &sid, &cfg);
                wins.push((sid, w));
            }

            // Check if currently Playing entry has drained (EOF + pump done + !audio.is_playing_key(key)).
            if let Some((ref active_sid, active_id)) = s.active_playback.clone() {
                let mut done = false;
                if let Some(entry) = s
                    .entries
                    .iter_mut()
                    .find(|e| e.session_id == *active_sid && e.id == active_id)
                {
                    let key_playing = {
                        #[cfg(feature = "audio")]
                        {
                            self.current_audio()
                                .is_some_and(|a| a.is_playing_key(entry.playback_key))
                        }
                        #[cfg(not(feature = "audio"))]
                        {
                            false
                        }
                    };
                    if entry.audio_stage == AudioStage::Playing
                        && entry.synth_eof
                        && entry.playback_pump_done
                        && entry.buffered_pcm.is_empty()
                        && !key_playing
                    {
                        entry.audio_stage = AudioStage::Terminal(AudioTerminalReason::Completed);
                        if entry.mode == DeliveryMode::AudioOnly && entry.protected {
                            // Clean audio_only completion transitions from AudioPending -> HistoryOnly
                            // so future restarts know it was already spoken and do NOT pop text.
                            vis_updates.push((
                                entry.session_id.clone(),
                                entry.id,
                                PersistedVisibility::HistoryOnly,
                            ));
                        }
                        #[cfg(feature = "audio")]
                        if let Some(lease) = entry.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                        done = true;
                    } else if matches!(entry.audio_stage, AudioStage::Terminal(_)) {
                        #[cfg(feature = "audio")]
                        if let Some(lease) = entry.gate_lease.take() {
                            let tail = self.echo_tail_ms.load(Ordering::Acquire);
                            self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                        }
                        done = true;
                    }
                } else {
                    done = true;
                }
                if done {
                    s.active_playback = None;
                }
            }

            // Playback Gate: only the earliest non-terminal audio item may start!
            // If head is still Pending/Synthesizing (not Ready), later Ready items MUST wait.
            let mut to_start: Option<(String, u64, u64, PlaybackKey)> = None;
            if s.active_playback.is_none() {
                if let Some(head) = s.entries.iter_mut().find(|e| e.is_audio_active()) {
                    if head.is_ready_to_play() {
                        // All-silent EOF -> never enters Playing, downgrades to text!
                        if head.synth_eof && !head.synth_has_audible {
                            head.audio_stage =
                                AudioStage::Terminal(AudioTerminalReason::EmptyOrSilent);
                            let sid = head.session_id.clone();
                            let eid = head.id;
                            let is_audio_only_protected =
                                head.mode == DeliveryMode::AudioOnly && head.protected;
                            let is_held = head.text_state == TextGateState::Held;
                            if is_audio_only_protected {
                                promote_audio_only_protected(
                                    head,
                                    &mut vis_updates,
                                    &mut Vec::new(),
                                );
                                let w = rebuild_session_window_locked(&mut s, &sid, &cfg);
                                wins.push((sid, w));
                            } else if is_held {
                                let (vu, w) =
                                    release_display_prefix_locked(&mut s, &sid, eid, &cfg);
                                vis_updates.extend(vu);
                                wins.extend(w);
                            }
                        } else {
                            head.audio_stage = AudioStage::Starting;
                            let sid = head.session_id.clone();
                            let eid = head.id;
                            let pb_gen = head.playback_generation;
                            let key = head.playback_key;
                            s.active_playback = Some((sid.clone(), eid));
                            to_start = Some((sid, eid, pb_gen, key));
                        }
                    }
                }
            }

            (vis_updates, wins, to_start)
        };

        self.apply_side_effects(vis_updates, wins);

        // Never await gate acquisition or device writes inside `tick()`!
        // Detach the streaming playback pump onto its own Tokio task so timers
        // (sync_hold_timeout_ms, stream_idle_timeout_ms, start_deadline_ms) never stall.
        if let Some((sid, id, pb_gen, key)) = to_start {
            let svc = Arc::clone(self);
            tokio::spawn(async move {
                svc.start_playback_job(sid, id, pb_gen, key).await;
            });
            tokio::task::yield_now().await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_synthesis_job(
        self: Arc<Self>,
        session_id: String,
        id: u64,
        safe_text: String,
        expected_pb_gen: u64,
        frozen_synth: Arc<dyn Synthesize>,
        frozen_tts_req: TtsSynthesisRequest,
        frozen_local_fallback: bool,
        cancel: CancellationToken,
        buffer_space_notify: Arc<Notify>,
        pcm_available_notify: Arc<Notify>,
    ) {
        let sem = self
            .synth_semaphore
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let _permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            p = sem.acquire_owned() => match p {
                Ok(p) => p,
                Err(_) => return,
            }
        };

        // Re-check generation, mute, TTL, and superseding before opening synthesizer.
        let now_ms = self.clock.now_ms();
        let (should_run, max_audio_samples, max_buffer_samples, entry_start_deadline_ms) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = s
                .entries
                .iter_mut()
                .find(|e| e.session_id == session_id && e.id == id)
            else {
                return;
            };
            if cancel.is_cancelled()
                || !entry.is_audio_active()
                || self.is_stopped_latched()
                || self.is_speech_muted()
                || self.current_playback_generation() != expected_pb_gen
            {
                return;
            }
            if !entry.protected
                && entry.progress_ttl_ms > 0
                && now_ms >= entry.accepted_at_ms.saturating_add(entry.progress_ttl_ms)
            {
                entry.audio_stage = AudioStage::Terminal(AudioTerminalReason::Expired);
                if entry.text_state == TextGateState::Held {
                    entry.text_state = TextGateState::HistoryOnly;
                }
                return;
            }
            entry.audio_stage = AudioStage::Synthesizing;
            entry.synth_started_at_ms = Some(now_ms);
            (
                true,
                if entry.max_audio_ms == 0 {
                    0
                } else {
                    (entry.max_audio_ms as usize).saturating_mul(TTS_SAMPLES_PER_MS)
                },
                entry.max_buffer_samples,
                entry.start_deadline_ms,
            )
        };
        if !should_run {
            return;
        }

        // Use the frozen synthesizer & request snapshot captured at admission time so
        // concurrent config reloads NEVER silently redirect already-queued text to another endpoint.
        // Budget is accounting-only here (GAP-13): never pre-block outbound TTS via `Ctx.budget`.
        // Honor `start_deadline_ms == 0` / VoiceHub custom profiles with no implicit 120s cutoff;
        // cancellation and explicit per-provider timeouts remain authoritative.
        let ctx_deadline_secs = if entry_start_deadline_ms == 0
            || frozen_tts_req.backend == kiki_dive_contract::TtsBackendKind::VoiceHub
        {
            u64::from(u32::MAX)
        } else {
            entry_start_deadline_ms.div_ceil(1_000).max(120)
        };
        let make_ctx = || Ctx {
            budget: None,
            memory: crate::config::MemoryConfig::default(),
            execution_mode: crate::control::ExecutionMode::default(),
            command_origin: None,
            session_id: session_id.clone(),
            generation_id: expected_pb_gen,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(ctx_deadline_secs),
            cancellation_token: cancel.clone(),
        };

        let mut tried_local_fallback = false;
        let mut active_synth: Arc<dyn Synthesize> = frozen_synth;
        let mut active_req = frozen_tts_req;
        let mut emitted_any_samples = false;
        let mut failed_reason: Option<AudioTerminalReason>;

        'attempt: loop {
            failed_reason = None;
            let mut stream = active_synth.open(make_ctx(), safe_text.clone(), active_req.clone());

            while let Some(item) = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                next = stream.next() => next,
            } {
                if self.current_playback_generation() != expected_pb_gen || cancel.is_cancelled() {
                    pcm_available_notify.notify_one();
                    return;
                }
                let chunk = match item {
                    Ok(pcm) => pcm,
                    Err(ModelError::Cancelled) => {
                        failed_reason = Some(AudioTerminalReason::Interrupted);
                        break;
                    }
                    Err(_) => {
                        failed_reason = Some(AudioTerminalReason::SynthesisFailed);
                        break;
                    }
                };
                if chunk.is_empty() {
                    continue;
                }
                emitted_any_samples = true;

                // Incremental bounded slice enqueue: fill whatever buffer space is
                // currently available so `buffered_samples >= prebuffer_samples` flips
                // `Ready` immediately and starts playback draining instead of deadlocking
                // when a small initial chunk is followed by a chunk larger than remaining space.
                let mut slice_offset = 0usize;
                let mut exceeded = false;
                while slice_offset < chunk.len() {
                    let action = {
                        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(entry) = s
                            .entries
                            .iter_mut()
                            .find(|e| e.session_id == session_id && e.id == id)
                        else {
                            return;
                        };
                        if !entry.is_audio_active() {
                            return;
                        }
                        let remaining_in_chunk = chunk.len() - slice_offset;
                        let available = if max_buffer_samples == 0 {
                            remaining_in_chunk
                        } else {
                            max_buffer_samples.saturating_sub(entry.buffered_samples)
                        };
                        if available == 0 {
                            entry.backpressured = true;
                            None
                        } else {
                            entry.backpressured = false;
                            let take = remaining_in_chunk.min(available);
                            let piece = &chunk[slice_offset..slice_offset + take];
                            entry.synth_total_samples =
                                entry.synth_total_samples.saturating_add(take);
                            if max_audio_samples > 0 && entry.synth_total_samples > max_audio_samples {
                                Some(Err(()))
                            } else {
                                #[cfg(feature = "audio")]
                                let has_audible = piece
                                    .iter()
                                    .any(|&sample| sample.saturating_abs() >= AUDIBLE_SAMPLE_THRESHOLD);
                                #[cfg(not(feature = "audio"))]
                                let has_audible =
                                    piece.iter().any(|&sample| sample.saturating_abs() >= 8);
                                if has_audible {
                                    entry.synth_has_audible = true;
                                }
                                let chunk_now = self.clock.now_ms();
                                entry.buffered_samples =
                                    entry.buffered_samples.saturating_add(take);
                                entry.buffered_pcm.push_back(piece.to_vec());
                                entry.last_pcm_at_ms = Some(chunk_now);
                                if entry.audio_stage == AudioStage::Synthesizing
                                    && entry.buffered_samples >= entry.prebuffer_samples
                                {
                                    entry.audio_stage = AudioStage::Ready;
                                }
                                Some(Ok(take))
                            }
                        }
                    };
                    match action {
                        None => {
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    pcm_available_notify.notify_one();
                                    return;
                                }
                                _ = buffer_space_notify.notified() => {}
                            }
                        }
                        Some(Ok(taken)) => {
                            slice_offset += taken;
                            pcm_available_notify.notify_one();
                        }
                        Some(Err(())) => {
                            exceeded = true;
                            pcm_available_notify.notify_one();
                            break;
                        }
                    }
                }
                if exceeded {
                    failed_reason = Some(AudioTerminalReason::MaxAudioExceeded);
                    break;
                }
            }

            if emitted_any_samples && active_req.backend == TtsBackendKind::OpenAiCompatible {
                if let Some(meter) = self
                    .session_meter
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                {
                    meter.mark_unpriced();
                }
            }

            // Local WinRT fallback: if primary failed before yielding any PCM,
            // `local_fallback` is enabled, and this build supports WinRT, try WinRT once.
            if failed_reason == Some(AudioTerminalReason::SynthesisFailed)
                && !emitted_any_samples
                && !tried_local_fallback
                && !cancel.is_cancelled()
                && self.current_playback_generation() == expected_pb_gen
            {
                if frozen_local_fallback
                    && active_req.backend != TtsBackendKind::Winrt
                    && WinRtTts::is_supported_in_build()
                {
                    tried_local_fallback = true;
                    active_synth = Arc::new(WinRtTts::new());
                    active_req.backend = TtsBackendKind::Winrt;
                    continue 'attempt;
                }
            }
            break 'attempt;
        }

        // Finalize synthesis state.
        let cfg = self.effective_config();
        let (vis_updates, wins) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut vu = Vec::new();
            let mut w = Vec::new();
            let entry_outcome = if let Some(entry) = s
                .entries
                .iter_mut()
                .find(|e| e.session_id == session_id && e.id == id)
            {
                entry.backpressured = false;
                if let Some(reason) = failed_reason {
                    if entry.is_audio_active() {
                        entry.cancel.cancel();
                        #[cfg(feature = "audio")]
                        if let Some(audio) = self.current_audio() {
                            audio.cancel_playback_key(entry.playback_key);
                        }
                        entry.audio_stage = AudioStage::Terminal(reason);
                    }
                    Some((entry.mode, entry.protected, entry.text_state))
                } else if !cancel.is_cancelled()
                    && self.current_playback_generation() == expected_pb_gen
                {
                    entry.synth_eof = true;
                    if entry.synth_total_samples == 0 || !entry.synth_has_audible {
                        entry.audio_stage =
                            AudioStage::Terminal(AudioTerminalReason::EmptyOrSilent);
                        Some((entry.mode, entry.protected, entry.text_state))
                    } else {
                        if entry.audio_stage == AudioStage::Synthesizing {
                            entry.audio_stage = AudioStage::Ready;
                        }
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            if let Some((mode, protected, text_state)) = entry_outcome {
                if mode == DeliveryMode::AudioOnly && protected {
                    if let Some(entry) = s
                        .entries
                        .iter_mut()
                        .find(|e| e.session_id == session_id && e.id == id)
                    {
                        let mut dirty = Vec::new();
                        promote_audio_only_protected(entry, &mut vu, &mut dirty);
                    }
                    let win = rebuild_session_window_locked(&mut s, &session_id, &cfg);
                    w.push((session_id.clone(), win));
                } else if text_state == TextGateState::Held {
                    let (u, ws) = release_display_prefix_locked(&mut s, &session_id, id, &cfg);
                    vu.extend(u);
                    w.extend(ws);
                }
            }
            (vu, w)
        };
        pcm_available_notify.notify_one();
        self.apply_side_effects(vis_updates, wins);
    }

    async fn start_playback_job(
        self: Arc<Self>,
        session_id: String,
        id: u64,
        expected_pb_gen: u64,
        key: PlaybackKey,
    ) {
        let now_ms = self.clock.now_ms();
        let cfg = self.effective_config();

        #[cfg(feature = "audio")]
        let Some(audio) = self.ensure_audio_backend() else {
            self.fail_playback_entry(
                &session_id,
                id,
                AudioTerminalReason::DeviceUnavailable,
                &cfg,
            );
            return;
        };

        #[cfg(not(feature = "audio"))]
        {
            let _ = (expected_pb_gen, key, now_ms);
            self.fail_playback_entry(
                &session_id,
                id,
                AudioTerminalReason::DeviceUnavailable,
                &cfg,
            );
            return;
        }

        #[cfg(feature = "audio")]
        {
            // Look up the entry's cancellation token BEFORE awaiting the speech gate
            // so superseding/stopping immediately drops `acquire_speech_gate` and
            // releases its pending-ack lease without lingering until gate_timeout_ms.
            let entry_cancel = {
                let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = s
                    .entries
                    .iter()
                    .find(|e| e.session_id == session_id && e.id == id)
                else {
                    return;
                };
                if entry.audio_stage != AudioStage::Starting
                    || entry.playback_generation != expected_pb_gen
                    || entry.cancel.is_cancelled()
                {
                    return;
                }
                entry.cancel.clone()
            };

            // 1. Acquire anti-self-excitation speech gate BEFORE submitting any audible PCM!
            let gate_timeout = self.gate_timeout_ms.load(Ordering::Acquire);
            let lease_result = tokio::select! {
                biased;
                _ = entry_cancel.cancelled() => return,
                res = self.duplex_gate.acquire_speech_gate(now_ms, gate_timeout) => res,
            };
            let lease = match lease_result {
                Ok(lease) => lease,
                Err(_) => {
                    self.fail_playback_entry(
                        &session_id,
                        id,
                        AudioTerminalReason::GateDenied,
                        &cfg,
                    );
                    return;
                }
            };

            // Verify generation did not advance while awaiting gate ACK.
            if self.current_playback_generation() != expected_pb_gen {
                self.duplex_gate.release_speech_gate(
                    lease,
                    self.clock.now_ms(),
                    self.echo_tail_ms.load(Ordering::Acquire),
                );
                self.fail_playback_entry(&session_id, id, AudioTerminalReason::Interrupted, &cfg);
                return;
            }

            // 2. Register FirstAudibleSlot on AudioBackend BEFORE submitting any PCM.
            let slot = audio.observe_first_audible(key);
            let (cancel, pcm_available_notify) = {
                let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = s
                    .entries
                    .iter_mut()
                    .find(|e| e.session_id == session_id && e.id == id)
                else {
                    self.duplex_gate.release_speech_gate(
                        lease,
                        self.clock.now_ms(),
                        self.echo_tail_ms.load(Ordering::Acquire),
                    );
                    return;
                };
                if entry.audio_stage != AudioStage::Starting
                    || entry.playback_generation != expected_pb_gen
                    || entry.cancel.is_cancelled()
                {
                    self.duplex_gate.release_speech_gate(
                        lease,
                        self.clock.now_ms(),
                        self.echo_tail_ms.load(Ordering::Acquire),
                    );
                    return;
                }
                entry.first_audible_slot = slot.clone();
                entry.gate_lease = Some(lease);
                (entry.cancel.clone(), Arc::clone(&entry.pcm_available_notify))
            };

            // 3. Spawn async watcher for first-audible frame callback BEFORE submitting PCM
            //    so SyncWithAudio observes the exact hardware playback timestamp immediately.
            if let Some(slot) = slot {
                let svc = Arc::clone(&self);
                let sid = session_id.clone();
                let watcher_cancel = cancel.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = watcher_cancel.cancelled() => {}
                        frame = slot.wait() => {
                            svc.on_first_audible_observed(&sid, id, expected_pb_gen, frame);
                        }
                    }
                });
            }

            // 4. Streaming playback pump: continuously drain `entry.buffered_pcm` in
            //    20 ms (480-sample) slices until `synth_eof && buffered_pcm.is_empty()`.
            const PLAY_SLICE_SAMPLES: usize = 480;
            loop {
                if self.current_playback_generation() != expected_pb_gen || cancel.is_cancelled() {
                    audio.cancel_playback_key(key);
                    self.fail_playback_entry(
                        &session_id,
                        id,
                        AudioTerminalReason::Interrupted,
                        &cfg,
                    );
                    return;
                }

                enum PumpStep {
                    Chunk(Pcm),
                    WaitForMore,
                    Done,
                    Abort,
                }

                let (step, notify_space) = {
                    let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(entry) = s
                        .entries
                        .iter_mut()
                        .find(|e| e.session_id == session_id && e.id == id)
                    else {
                        return;
                    };
                    if !matches!(entry.audio_stage, AudioStage::Starting | AudioStage::Playing)
                        || entry.playback_generation != expected_pb_gen
                    {
                        (PumpStep::Abort, None)
                    } else if let Some(mut front) = entry.buffered_pcm.pop_front() {
                        let to_play = if front.len() > PLAY_SLICE_SAMPLES {
                            let rest = front.split_off(PLAY_SLICE_SAMPLES);
                            entry.buffered_pcm.push_front(rest);
                            front
                        } else {
                            front
                        };
                        entry.buffered_samples =
                            entry.buffered_samples.saturating_sub(to_play.len());
                        if entry.buffered_samples < entry.max_buffer_samples {
                            entry.backpressured = false;
                        }
                        (
                            PumpStep::Chunk(to_play),
                            Some(Arc::clone(&entry.buffer_space_notify)),
                        )
                    } else if entry.synth_eof {
                        entry.playback_pump_done = true;
                        (PumpStep::Done, None)
                    } else {
                        (PumpStep::WaitForMore, None)
                    }
                };

                if let Some(n) = notify_space {
                    n.notify_waiters();
                }

                match step {
                    PumpStep::Chunk(chunk) => {
                        if let Err(_) = audio.play_keyed_24k(key, chunk).await {
                            audio.cancel_playback_key(key);
                            self.fail_playback_entry(
                                &session_id,
                                id,
                                AudioTerminalReason::DeviceUnavailable,
                                &cfg,
                            );
                            return;
                        }
                    }
                    PumpStep::WaitForMore => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                audio.cancel_playback_key(key);
                                return;
                            }
                            _ = pcm_available_notify.notified() => {}
                        }
                    }
                    PumpStep::Done => {
                        return;
                    }
                    PumpStep::Abort => {
                        audio.cancel_playback_key(key);
                        return;
                    }
                }
            }
        }
    }

    #[cfg(feature = "audio")]
    fn on_first_audible_observed(
        self: &Arc<Self>,
        session_id: &str,
        id: u64,
        expected_pb_gen: u64,
        frame: FirstAudibleFrame,
    ) {
        if self.current_playback_generation() != expected_pb_gen {
            return;
        }
        let now_ms = self.clock.now_ms();
        let target_ms = frame.playback_ns / 1_000_000;
        let cfg = self.effective_config();

        let (vis_updates, wins, schedule_delay_ms, cancel_token) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut delay = None;
            let mut cancel_tok = None;
            let should_release_now = if let Some(entry) = s
                .entries
                .iter_mut()
                .find(|e| e.session_id == session_id && e.id == id)
            {
                if entry.playback_generation != expected_pb_gen
                    || !matches!(entry.audio_stage, AudioStage::Starting | AudioStage::Playing)
                {
                    return;
                }
                if entry.audio_stage == AudioStage::Starting {
                    entry.audio_stage = AudioStage::Playing;
                    entry.play_count += 1;
                }
                entry.scheduled_audible_at_ms = Some(target_ms);
                if entry.mode == DeliveryMode::SyncWithAudio && entry.text_state == TextGateState::Held
                {
                    if now_ms >= target_ms {
                        true
                    } else {
                        delay = Some(target_ms.saturating_sub(now_ms).min(2_000));
                        cancel_tok = Some(entry.cancel.clone());
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            let (vu, ws) = if should_release_now {
                release_display_prefix_locked(&mut s, session_id, id, &cfg)
            } else {
                (Vec::new(), Vec::new())
            };
            (vu, ws, delay, cancel_tok)
        };
        self.apply_side_effects(vis_updates, wins);

        // If hardware reported a future `playback_ns`, schedule a monotonic wake-up
        // (which re-checks `self.clock.now_ms() >= target_ms` so manual clocks never release early!).
        if let (Some(delay_ms), Some(cancel)) = (schedule_delay_ms, cancel_token) {
            let svc = Arc::clone(self);
            let sid = session_id.to_owned();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
                }
                if svc.clock.now_ms() < target_ms
                    || svc.current_playback_generation() != expected_pb_gen
                {
                    return;
                }
                let cfg = svc.effective_config();
                let (vu, ws) = {
                    let mut s = svc.state.lock().unwrap_or_else(|e| e.into_inner());
                    let ready = s.entries.iter().any(|e| {
                        e.session_id == sid
                            && e.id == id
                            && e.playback_generation == expected_pb_gen
                            && e.audio_stage == AudioStage::Playing
                            && e.mode == DeliveryMode::SyncWithAudio
                            && e.text_state == TextGateState::Held
                    });
                    if ready {
                        release_display_prefix_locked(&mut s, &sid, id, &cfg)
                    } else {
                        (Vec::new(), Vec::new())
                    }
                };
                svc.apply_side_effects(vu, ws);
            });
        }
    }

    fn fail_playback_entry(
        &self,
        session_id: &str,
        id: u64,
        reason: AudioTerminalReason,
        cfg: &EffectiveDelivery,
    ) {
        let now_ms = self.clock.now_ms();
        let (vis_updates, wins) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut vu = Vec::new();
            let mut wins = Vec::new();
            let outcome = if let Some(entry) = s
                .entries
                .iter_mut()
                .find(|e| e.session_id == session_id && e.id == id)
            {
                if !entry.is_audio_active() {
                    None
                } else {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage = AudioStage::Terminal(reason);
                    #[cfg(feature = "audio")]
                    if let Some(lease) = entry.gate_lease.take() {
                        let tail = self.echo_tail_ms.load(Ordering::Acquire);
                        self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                    }
                    Some((entry.mode, entry.protected, entry.text_state))
                }
            } else {
                None
            };
            if s.active_playback
                .as_ref()
                .is_some_and(|(sid, eid)| sid == session_id && *eid == id)
            {
                s.active_playback = None;
            }
            if let Some((mode, protected, text_state)) = outcome {
                if mode == DeliveryMode::AudioOnly && protected {
                    if let Some(entry) = s
                        .entries
                        .iter_mut()
                        .find(|e| e.session_id == session_id && e.id == id)
                    {
                        let mut dirty = Vec::new();
                        promote_audio_only_protected(entry, &mut vu, &mut dirty);
                    }
                    let win = rebuild_session_window_locked(&mut s, session_id, cfg);
                    wins.push((session_id.to_owned(), win));
                } else if text_state == TextGateState::Held {
                    let (u, ws) = release_display_prefix_locked(&mut s, session_id, id, cfg);
                    vu.extend(u);
                    wins.extend(ws);
                }
            }
            (vu, wins)
        };
        self.apply_side_effects(vis_updates, wins);
    }

    #[cfg(feature = "audio")]
    fn on_duplex_stop_signal(&self, _new_gen: u64, reason: PlaybackStopReason) {
        let now_ms = self.clock.now_ms();
        if let Some(audio) = self.current_audio() {
            audio.mute_immediately();
        }
        let term = match reason {
            PlaybackStopReason::GlobalMuted => AudioTerminalReason::Disabled,
            PlaybackStopReason::SessionClosed => AudioTerminalReason::SessionClosed,
            PlaybackStopReason::PttPressed
            | PlaybackStopReason::LocalBargeIn
            | PlaybackStopReason::EmergencyStop => AudioTerminalReason::Interrupted,
        };
        self.stop_all_audio_preserving_protected(now_ms, term);
    }

    /// Synchronous emergency stop (`Esc×2` / Stop hotkey / E1 Stop):
    /// latches stopped authority, bumps playback generation, mutes device immediately
    /// without lock contention, prevents stale synth/callback resurrection, shows
    /// protected text silently, and moves unshown progress to history_only.
    pub async fn emergency_stop(&self) {
        let now_ms = self.clock.now_ms();
        self.stopped_latched.store(true, Ordering::Release);
        self.authority_epoch.fetch_add(1, Ordering::AcqRel);
        #[cfg(feature = "audio")]
        {
            let audio_opt = self.current_audio();
            if let Some(audio) = &audio_opt {
                audio.mute_immediately();
            }
            self.duplex_gate.trigger_emergency_stop(now_ms);
            if let Some(audio) = &audio_opt {
                let _ = audio.flush_playback().await;
            }
        }
        #[cfg(not(feature = "audio"))]
        {
            self.local_generation.fetch_add(1, Ordering::AcqRel);
            self.stop_all_audio_preserving_protected(now_ms, AudioTerminalReason::Interrupted);
        }
    }

    /// Barge-in / utterance interruption scoped strictly to `session_id`:
    /// cancels only `session_id`'s queued & active playback keys while keeping
    /// all other sessions' queued/playing audio untouched, preserving session
    /// open status, protected text, and capture links.
    pub async fn barge_in(&self, session_id: &str) {
        let now_ms = self.clock.now_ms();
        self.stop_session_audio_preserving_protected(
            session_id,
            now_ms,
            AudioTerminalReason::Interrupted,
        );
    }

    /// Interrupt active and queued playback across all sessions without latching
    /// global emergency-stop or blocking subsequent session bindings/submissions.
    pub async fn barge_in_all(&self) {
        self.barge_in_all_sync();
    }

    /// Synchronous variant of [`Self::barge_in_all`] used by `VoiceRuntime` unload hooks
    /// to cancel active/queued TTS playback immediately before confirming slot unload.
    pub fn barge_in_all_sync(&self) {
        let now_ms = self.clock.now_ms();
        self.stop_all_audio_preserving_protected(now_ms, AudioTerminalReason::Interrupted);
    }

    /// Explicitly close a session: seal admission, stop audio for `session_id` only,
    /// release protected items to visible text, and demote unshown progress to history_only.
    pub async fn close_session(&self, session_id: &str) {
        let now_ms = self.clock.now_ms();
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.closed_sessions.insert(session_id.to_owned());
        }
        self.stop_session_audio_preserving_protected(
            session_id,
            now_ms,
            AudioTerminalReason::SessionClosed,
        );
    }

    fn stop_all_audio_preserving_protected(&self, now_ms: u64, reason: AudioTerminalReason) {
        let cfg = self.effective_config();
        let (vis_updates, wins) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut vu = Vec::new();
            let mut dirty_sessions = Vec::new();

            for entry in &mut s.entries {
                if entry.is_audio_active() {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage = AudioStage::Terminal(reason);
                    #[cfg(feature = "audio")]
                    if let Some(lease) = entry.gate_lease.take() {
                        let tail = self.echo_tail_ms.load(Ordering::Acquire);
                        self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                    }
                }
                let needs_text_fallback = entry.protected
                    && entry.text_state != TextGateState::Visible
                    && (entry.text_state == TextGateState::Held
                        || (entry.mode == DeliveryMode::AudioOnly
                            && entry.audio_stage
                                != AudioStage::Terminal(AudioTerminalReason::Completed)));
                if needs_text_fallback {
                    entry.text_state = TextGateState::Visible;
                    entry.shown_count += 1;
                    vu.push((
                        entry.session_id.clone(),
                        entry.id,
                        PersistedVisibility::Visible,
                    ));
                    if !dirty_sessions.contains(&entry.session_id) {
                        dirty_sessions.push(entry.session_id.clone());
                    }
                } else if !entry.protected && entry.text_state == TextGateState::Held {
                    entry.text_state = TextGateState::HistoryOnly;
                    vu.push((
                        entry.session_id.clone(),
                        entry.id,
                        PersistedVisibility::HistoryOnly,
                    ));
                }
            }
            s.active_playback = None;

            let mut wins = Vec::new();
            for sid in dirty_sessions {
                let win = rebuild_session_window_locked(&mut s, &sid, &cfg);
                wins.push((sid, win));
            }
            (vu, wins)
        };
        self.apply_side_effects(vis_updates, wins);
    }

    fn stop_session_audio_preserving_protected(
        &self,
        session_id: &str,
        now_ms: u64,
        reason: AudioTerminalReason,
    ) {
        let cfg = self.effective_config();
        let (vis_updates, wins) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut vu = Vec::new();
            let mut dirty = false;

            for entry in &mut s.entries {
                if entry.session_id != session_id {
                    continue;
                }
                if entry.is_audio_active() {
                    entry.cancel.cancel();
                    #[cfg(feature = "audio")]
                    if let Some(audio) = self.current_audio() {
                        audio.cancel_playback_key(entry.playback_key);
                    }
                    entry.audio_stage = AudioStage::Terminal(reason);
                    #[cfg(feature = "audio")]
                    if let Some(lease) = entry.gate_lease.take() {
                        let tail = self.echo_tail_ms.load(Ordering::Acquire);
                        self.duplex_gate.release_speech_gate(lease, now_ms, tail);
                    }
                }
                let needs_text_fallback = entry.protected
                    && entry.text_state != TextGateState::Visible
                    && (entry.text_state == TextGateState::Held
                        || (entry.mode == DeliveryMode::AudioOnly
                            && entry.audio_stage
                                != AudioStage::Terminal(AudioTerminalReason::Completed)));
                if needs_text_fallback {
                    entry.text_state = TextGateState::Visible;
                    entry.shown_count += 1;
                    vu.push((
                        entry.session_id.clone(),
                        entry.id,
                        PersistedVisibility::Visible,
                    ));
                    dirty = true;
                } else if !entry.protected && entry.text_state == TextGateState::Held {
                    entry.text_state = TextGateState::HistoryOnly;
                    vu.push((
                        entry.session_id.clone(),
                        entry.id,
                        PersistedVisibility::HistoryOnly,
                    ));
                }
            }
            if s.active_playback
                .as_ref()
                .is_some_and(|(sid, _)| sid == session_id)
            {
                s.active_playback = None;
            }
            let mut wins = Vec::new();
            if dirty {
                let win = rebuild_session_window_locked(&mut s, session_id, &cfg);
                wins.push((session_id.to_owned(), win));
            }
            (vu, wins)
        };
        self.apply_side_effects(vis_updates, wins);
    }

    fn apply_side_effects(
        &self,
        vis_updates: Vec<(String, u64, PersistedVisibility)>,
        wins: Vec<(String, UserMessageWindow)>,
    ) {
        let audio_terminals: Vec<(String, u64, AudioTerminalReason)> = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for entry in &mut s.entries {
                if !entry.audio_terminal_emitted
                    && let AudioStage::Terminal(reason) = entry.audio_stage
                {
                    entry.audio_terminal_emitted = true;
                    out.push((entry.session_id.clone(), entry.id, reason));
                }
            }
            out
        };
        if !vis_updates.is_empty() {
            let store = self.store.clone();
            tokio::spawn(async move {
                for (sid, id, vis) in vis_updates {
                    let _ = store.set_visibility(sid, id, vis).await;
                }
            });
        }
        for (sid, win) in wins {
            self.event_hub.publish_user_message_window(sid, win);
        }
        for (sid, entry_id, reason) in audio_terminals {
            self.event_hub.publish(
                sid,
                None,
                kiki_dive_contract::RuntimeEventPayload::DeliveryAudio {
                    entry_id,
                    reason: reason.as_str().to_owned(),
                },
            );
        }
    }
}

fn promote_audio_only_protected(
    entry: &mut TrackedEntry,
    vis_updates: &mut Vec<(String, u64, PersistedVisibility)>,
    dirty_sessions: &mut Vec<String>,
) {
    if entry.protected
        && entry.text_state != TextGateState::Visible
        && entry.audio_stage != AudioStage::Terminal(AudioTerminalReason::Completed)
    {
        entry.text_state = TextGateState::Visible;
        entry.shown_count += 1;
        vis_updates.push((
            entry.session_id.clone(),
            entry.id,
            PersistedVisibility::Visible,
        ));
        if !dirty_sessions.contains(&entry.session_id) {
            dirty_sessions.push(entry.session_id.clone());
        }
    }
}

/// Ordered Display Gate release: releases every `Held` entry in `session_id`
/// with `id <= target_id` in ascending `id` order, ensuring earlier sync items
/// are downgraded to text-first cleanly and never shown twice.
fn release_display_prefix_locked(
    s: &mut CoordinatorState,
    session_id: &str,
    target_id: u64,
    cfg: &EffectiveDelivery,
) -> (
    Vec<(String, u64, PersistedVisibility)>,
    Vec<(String, UserMessageWindow)>,
) {
    let mut updates = Vec::new();
    let mut changed = false;

    for entry in &mut s.entries {
        if entry.session_id != session_id || entry.id > target_id {
            continue;
        }
        if entry.text_state == TextGateState::Held {
            entry.text_state = TextGateState::Visible;
            entry.shown_count += 1;
            updates.push((
                entry.session_id.clone(),
                entry.id,
                PersistedVisibility::Visible,
            ));
            changed = true;
        }
    }

    let mut wins = Vec::new();
    if changed {
        let win = rebuild_session_window_locked(s, session_id, cfg);
        wins.push((session_id.to_owned(), win));
    }
    (updates, wins)
}

fn rebuild_session_window_locked(
    s: &mut CoordinatorState,
    session_id: &str,
    cfg: &EffectiveDelivery,
) -> UserMessageWindow {
    // Merge existing recovered visible items with live tracked visible entries,
    // ordered strictly by numeric `id` ascending.
    let mut by_id: BTreeMap<u64, UserMessageItem> = BTreeMap::new();
    if let Some(existing) = s.visible_windows.get(session_id) {
        for item in existing {
            if let Some(num) = item.numeric_id() {
                by_id.insert(num, item.clone());
            }
        }
    }
    for entry in &s.entries {
        if entry.session_id != session_id || entry.text_state != TextGateState::Visible {
            continue;
        }
        let id_str = entry.id.to_string();
        let item = match entry.kind {
            StoredEntryKind::Progress => UserMessageItem::Progress {
                id: id_str,
                text: entry.text.clone(),
            },
            StoredEntryKind::Final => UserMessageItem::Final {
                id: id_str,
                text: entry.text.clone(),
            },
            StoredEntryKind::Alert => UserMessageItem::Alert {
                id: id_str,
                text: entry.text.clone(),
            },
            StoredEntryKind::Artifact => UserMessageItem::Artifact {
                id: id_str,
                title: entry.title.clone().unwrap_or_default(),
            },
        };
        by_id.insert(entry.id, item);
    }

    let mut kept = Vec::new();
    let mut total_bytes = 0usize;
    for (_, item) in by_id.into_iter().rev() {
        let b = item.projected_bytes();
        if kept.len() >= cfg.visible_items {
            break;
        }
        if !kept.is_empty() && total_bytes.saturating_add(b) > cfg.visible_bytes {
            break;
        }
        total_bytes = total_bytes.saturating_add(b);
        kept.push(item);
    }
    kept.reverse();
    s.visible_windows.insert(session_id.to_owned(), kept.clone());
    UserMessageWindow { items: kept }
}

/// Production [`DeliveryPort`] adapter backed by `Arc<UserMessageDeliveryService>`.
///
/// Enforces host authority epoch and stopped-latch checks on every invocation
/// before forwarding to `UserMessageDeliveryService::submit`.
#[derive(Clone)]
pub struct ArcDeliveryPort(pub Arc<UserMessageDeliveryService>);

impl DeliveryPort for ArcDeliveryPort {
    fn submit_user_message<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendUserMessageArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
        let svc = Arc::clone(&self.0);
        let scope_epoch = scope.epoch;
        let scope_guard = scope.clone();
        let req = DeliverySubmitRequest {
            session_id: scope.session_id.clone(),
            task_id: scope.task_id.clone(),
            input_segment_id: scope.input_segment_id.clone(),
            call_key: scope.call_key.clone(),
            payload: DeliverySubmitPayload::Message(args),
        };
        Box::pin(async move {
            if scope_guard.is_revoked()
                || svc.is_stopped_latched()
                || svc.authority_epoch() != scope_epoch
            {
                return Err(ToolError::Closed(format!(
                    "delivery authority revoked (scope epoch {}, host epoch {})",
                    scope_epoch.0,
                    svc.authority_epoch().0
                )));
            }
            svc.submit_with_guard(
                req,
                Some(scope_epoch),
                Some(Arc::new(move || scope_guard.is_revoked())),
            )
            .await
        })
    }

    fn submit_artifact<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendArtifactArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, ToolError>> {
        let svc = Arc::clone(&self.0);
        let scope_epoch = scope.epoch;
        let scope_guard = scope.clone();
        let req = DeliverySubmitRequest {
            session_id: scope.session_id.clone(),
            task_id: scope.task_id.clone(),
            input_segment_id: scope.input_segment_id.clone(),
            call_key: scope.call_key.clone(),
            payload: DeliverySubmitPayload::Artifact(args),
        };
        Box::pin(async move {
            if scope_guard.is_revoked()
                || svc.is_stopped_latched()
                || svc.authority_epoch() != scope_epoch
            {
                return Err(ToolError::Closed(format!(
                    "delivery authority revoked (scope epoch {}, host epoch {})",
                    scope_epoch.0,
                    svc.authority_epoch().0
                )));
            }
            svc.submit_with_guard(
                req,
                Some(scope_epoch),
                Some(Arc::new(move || scope_guard.is_revoked())),
            )
            .await
        })
    }
}
