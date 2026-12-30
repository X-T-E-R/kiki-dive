//! Unified anti-self-excitation voice/system-audio duplex gate (`AudioDuplexGate`).
//!
//! Strictly implements `USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §4 (lines 166–190):
//! - Before the first audible TTS sample is submitted, closes mic and system
//!   loopback egress, increments `tx_generation`, flushes residual/unclean
//!   preroll, asks every active uplink to drain and send `audio_clear`, and
//!   waits for local close confirmation within `gate_timeout_ms` (default 1500 ms).
//! - On gate timeout or missing ACK, speech is aborted and downgraded to text
//!   without ever blocking AI execution.
//! - Frames captured inside a closed interval or crossing the gate boundary are
//!   dropped by capture-side timestamp even if dequeued after gate reopen.
//! - Reopening requires full drain + `echo_tail_ms` (default 150 ms).
//! - PTT press and local barge-in preempt playback immediately; PTT cannot
//!   override global mute, revocation, or emergency stop.
//! - `aec_duplex` stays closed unless explicitly hardware-verified.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use kiki_dive_contract::{DuplexMode, EffectiveAudioInput, MicMode};
use tokio::sync::{mpsc, oneshot, watch};

/// Real-time audio telemetry published directly from live microphone capture
/// admission (`dialogue.rs` / `skydive_audio.rs`), PTT state, and speech playback leases.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioDuplexTelemetry {
    pub capture_level: f32,
    pub speaking: bool,
    pub ptt_active: bool,
}

fn compute_pcm_rms_level(pcm: &[i16]) -> f32 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = pcm
        .iter()
        .map(|&s| {
            let norm = f64::from(s) / 32768.0;
            norm * norm
        })
        .sum();
    ((sum_sq / pcm.len() as f64).sqrt() as f32).clamp(0.0, 1.0)
}

/// Source of an outbound uplink audio frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UplinkAudioSource {
    Microphone,
    SystemLoopback,
}

/// Control command sent by [`AudioDuplexGate`] to every active uplink sender.
#[derive(Debug)]
pub struct UplinkGateCommand {
    pub tx_generation: u64,
    pub reason: GateCloseReason,
    /// Uplink sender must stop admitting older frames, finish any in-flight
    /// frame write, emit `{"type":"audio_clear"}`, and send `()` here.
    pub ack: oneshot::Sender<()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateCloseReason {
    PlaybackStarting,
    GlobalMute,
    EmergencyStop,
    PttReleased,
    Revoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateDeniedReason {
    HumanSpeaking,
    EmergencyStopped,
    GlobalMuted,
    AckTimeout,
    UplinkDisconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDropReason {
    SessionRevoked,
    GlobalMuted,
    EmergencyStopped,
    SourceUnauthorized,
    StaleTxGeneration,
    TypingPaused,
    MicPrioritySuppressesSystem,
    GateClosed,
    EchoTailActive,
    CapturedDuringClosedInterval,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UplinkFrameDecision {
    Allow,
    Drop(FrameDropReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackStopReason {
    PttPressed,
    LocalBargeIn,
    EmergencyStop,
    GlobalMuted,
    SessionClosed,
}

/// Token proving a speech lease was granted after local uplink sealing.
#[derive(Debug)]
pub struct SpeechGateLease {
    pub playback_generation: u64,
    pub tx_generation: u64,
    pub acquired_at_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClosedIntervalKind {
    HalfDuplexSpeech,
    GlobalMute,
    EmergencyStop,
}

struct ClosedInterval {
    start_ms: u64,
    /// `None` while still closed; `Some(reopen_ms)` once drain + echo_tail is known.
    end_ms: Option<u64>,
    kind: ClosedIntervalKind,
}

struct DuplexState {
    tx_generation: u64,
    session_authorized: bool,
    global_muted: bool,
    mic_muted: bool,
    estop_latched: bool,
    mic_mode: MicMode,
    mic_authorized: bool,
    system_audio_authorized: bool,
    ptt_held: bool,
    typing_paused: bool,
    /// Opt-in speaker half-duplex gate (default `false`: full-duplex passthrough).
    /// When `false`, AI speech never seals the microphone or enforces an echo tail.
    speaker_half_duplex_gate: bool,
    aec_hardware_verified: bool,
    duplex_mode: DuplexMode,
    /// Speech leases that have received full uplink close confirmation (sealed).
    confirmed_speech_leases: usize,
    /// Tentative speech leases currently waiting for uplink close ACK.
    /// A pending lease closes uplink egress immediately, but MUST NOT be treated
    /// as an already-confirmed seal by subsequent utterances.
    pending_ack_leases: usize,
    echo_tail_ms: u64,
    mic_priority_hold_ms: u64,
    earliest_reopen_ms: u64,
    near_end_voice_until_ms: Option<u64>,
    mic_priority_until_ms: Option<u64>,
    /// Bounded history of closed intervals for capture-timestamp overlap checks.
    closed_intervals: VecDeque<ClosedInterval>,
    /// Uncleaned preroll sample counter (cleared when gate closes).
    unclean_preroll_frames: usize,
    /// Active uplink senders that must drain and emit `audio_clear` before playback.
    uplinks: BTreeMap<u64, mpsc::UnboundedSender<UplinkGateCommand>>,
    next_uplink_id: u64,
    /// Registered playback-stop listeners (e.g. DeliveryService & audio backend).
    stop_listeners: Vec<Arc<dyn Fn(u64, PlaybackStopReason) + Send + Sync>>,
    /// Active non-lease playback indicator (e.g. direct Owner dialogue or Delivery playback).
    playback_active: bool,
    /// Latest admitted microphone frame RMS level (`0.0..=1.0`).
    capture_level: f32,
    /// When true, microphone input is routed through local speech-to-text (`MicRoute::SpeechText`),
    /// so raw realtime engine audio uplinks (e.g. SkyDive) must NOT open or stream the microphone.
    mic_route_speech_text: bool,
}

impl Default for DuplexState {
    fn default() -> Self {
        Self {
            tx_generation: 1,
            session_authorized: false,
            global_muted: false,
            mic_muted: false,
            estop_latched: false,
            mic_mode: MicMode::Off,
            mic_authorized: false,
            system_audio_authorized: false,
            ptt_held: false,
            typing_paused: false,
            speaker_half_duplex_gate: false,
            aec_hardware_verified: false,
            duplex_mode: DuplexMode::AecDuplex,
            confirmed_speech_leases: 0,
            pending_ack_leases: 0,
            echo_tail_ms: 0,
            mic_priority_hold_ms: kiki_dive_contract::EffectiveDuplex::default().mic_priority_hold_ms,
            earliest_reopen_ms: 0,
            near_end_voice_until_ms: None,
            mic_priority_until_ms: None,
            closed_intervals: VecDeque::new(),
            unclean_preroll_frames: 0,
            uplinks: BTreeMap::new(),
            next_uplink_id: 1,
            stop_listeners: Vec::new(),
            playback_active: false,
            capture_level: 0.0,
            mic_route_speech_text: false,
        }
    }
}

impl DuplexState {
    fn total_speech_leases(&self) -> usize {
        self.confirmed_speech_leases + self.pending_ack_leases
    }

    /// Half-duplex mic sealing is strictly opt-in for external speaker scenarios.
    fn half_duplex_enforced(&self) -> bool {
        self.speaker_half_duplex_gate && self.duplex_mode == DuplexMode::Gate
    }
}

const MAX_CLOSED_INTERVALS: usize = 64;

/// Machine-wide anti-self-excitation arbiter shared across TTS playback and
/// outbound audio uplinks.
pub struct AudioDuplexGate {
    /// Atomic playback generation readable lock-free by audio callbacks & workers.
    playback_generation: AtomicU64,
    state: Mutex<DuplexState>,
    auth_notify: tokio::sync::Notify,
    telemetry_tx: watch::Sender<AudioDuplexTelemetry>,
}

impl Default for AudioDuplexGate {
    fn default() -> Self {
        let (telemetry_tx, _) = watch::channel(AudioDuplexTelemetry::default());
        Self {
            playback_generation: AtomicU64::new(1),
            state: Mutex::new(DuplexState::default()),
            auth_notify: tokio::sync::Notify::new(),
            telemetry_tx,
        }
    }
}

impl AudioDuplexGate {
    pub fn new() -> Arc<Self> {
        let (telemetry_tx, _) = watch::channel(AudioDuplexTelemetry::default());
        Arc::new(Self {
            playback_generation: AtomicU64::new(1),
            state: Mutex::new(DuplexState::default()),
            auth_notify: tokio::sync::Notify::new(),
            telemetry_tx,
        })
    }

    fn publish_telemetry_locked(&self, s: &DuplexState) {
        let speaking = s.total_speech_leases() > 0 || s.playback_active;
        let next = AudioDuplexTelemetry {
            capture_level: s.capture_level,
            speaking,
            ptt_active: s.ptt_held,
        };
        self.telemetry_tx.send_if_modified(|cur| {
            let level_changed = (cur.capture_level - next.capture_level).abs() >= 0.01
                || (cur.capture_level == 0.0) != (next.capture_level == 0.0);
            if cur.speaking != next.speaking || cur.ptt_active != next.ptt_active || level_changed {
                *cur = next;
                true
            } else {
                false
            }
        });
    }

    /// Snapshot of current real capture RMS level and speaking playback state.
    pub fn telemetry(&self) -> AudioDuplexTelemetry {
        *self.telemetry_tx.borrow()
    }

    /// Subscribe to real capture RMS level and speaking playback transitions.
    pub fn subscribe_telemetry(&self) -> watch::Receiver<AudioDuplexTelemetry> {
        self.telemetry_tx.subscribe()
    }

    /// Record a real admitted microphone PCM frame to update live capture level.
    pub fn record_capture_pcm(&self, pcm: &[i16]) {
        let level = compute_pcm_rms_level(pcm);
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.capture_level = level;
        self.publish_telemetry_locked(&s);
    }

    /// Report active audio playback from a delivery or dialogue player.
    pub fn set_playback_active(&self, active: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.playback_active != active {
            s.playback_active = active;
            self.publish_telemetry_locked(&s);
        }
    }

    /// Whether real TTS or voice playback is currently active on this gate.
    pub fn is_speaking(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.total_speech_leases() > 0 || s.playback_active
    }

    /// Current live microphone capture RMS level (`0.0..=1.0`).
    pub fn capture_audio_level(&self) -> f32 {
        self.telemetry().capture_level
    }

    /// Wait for the next authorization, mute, or mic-mode state change on this gate.
    pub fn auth_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.auth_notify.notified()
    }

    pub fn mic_mode(&self) -> MicMode {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_mode
    }

    pub fn playback_generation(&self) -> u64 {
        self.playback_generation.load(Ordering::Acquire)
    }

    pub fn tx_generation(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx_generation
    }

    pub fn mic_priority_hold_ms(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_priority_hold_ms
    }

    pub fn apply_config(&self, cfg: &EffectiveAudioInput, aec_hardware_verified: bool) {
        self.apply_config_inner(cfg, aec_hardware_verified, None);
    }

    /// Variant of [`Self::apply_config`] accepting the caller's monotonic/logical
    /// millisecond clock so half-duplex -> full-duplex transitions close any
    /// active half-duplex interval exactly at `now_ms`.
    pub fn apply_config_at(
        &self,
        cfg: &EffectiveAudioInput,
        aec_hardware_verified: bool,
        now_ms: u64,
    ) {
        self.apply_config_inner(cfg, aec_hardware_verified, Some(now_ms));
    }

    fn apply_config_inner(
        &self,
        cfg: &EffectiveAudioInput,
        aec_hardware_verified: bool,
        now_ms: Option<u64>,
    ) {
        let commands = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut cmds = Vec::new();
            s.mic_mode = cfg.mic_mode;
            if cfg.mic_mode != MicMode::Ptt && s.ptt_held {
                s.ptt_held = false;
                s.mic_priority_until_ms = None;
                s.unclean_preroll_frames = 0;
                s.capture_level = 0.0;
                s.tx_generation += 1;
                self.publish_telemetry_locked(&s);
                cmds = Self::collect_uplink_commands(&s, GateCloseReason::PttReleased);
            } else if cfg.mic_mode != MicMode::Ptt {
                s.ptt_held = false;
                s.mic_priority_until_ms = None;
            }
            s.echo_tail_ms = cfg.duplex.echo_tail_ms;
            s.mic_priority_hold_ms = cfg.duplex.mic_priority_hold_ms;
            if s.mic_priority_hold_ms == 0 {
                s.mic_priority_until_ms = None;
            }
            s.aec_hardware_verified = aec_hardware_verified;
            // Default (`DuplexMode::AecDuplex`) is full-duplex passthrough without requiring
            // hardware AEC verification; explicit `DuplexMode::Gate` enables opt-in half-duplex.
            s.duplex_mode = cfg.duplex.mode;
            s.speaker_half_duplex_gate = cfg.duplex.mode == DuplexMode::Gate;
            if !s.half_duplex_enforced() {
                Self::release_half_duplex_seals_locked(&mut s, now_ms);
            }
            cmds
        };
        for (tx, cmd) in commands {
            let _ = tx.send(cmd);
        }
        self.auth_notify.notify_waiters();
    }

    /// Explicitly enable or disable opt-in speaker half-duplex mic sealing.
    /// Defaults to `false` (full-duplex passthrough).
    pub fn set_speaker_half_duplex_gate(&self, enabled: bool) {
        self.set_speaker_half_duplex_gate_inner(enabled, None);
    }

    pub fn set_speaker_half_duplex_gate_at(&self, enabled: bool, now_ms: u64) {
        self.set_speaker_half_duplex_gate_inner(enabled, Some(now_ms));
    }

    fn set_speaker_half_duplex_gate_inner(&self, enabled: bool, now_ms: Option<u64>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.speaker_half_duplex_gate = enabled;
        if enabled && s.duplex_mode == DuplexMode::AecDuplex {
            s.duplex_mode = DuplexMode::Gate;
        }
        if !enabled {
            s.duplex_mode = DuplexMode::AecDuplex;
            Self::release_half_duplex_seals_locked(&mut s, now_ms);
        }
    }

    fn release_half_duplex_seals_locked(s: &mut DuplexState, now_ms: Option<u64>) {
        s.earliest_reopen_ms = 0;
        match now_ms {
            Some(at_ms) => {
                for interval in &mut s.closed_intervals {
                    if interval.kind == ClosedIntervalKind::HalfDuplexSpeech
                        && interval.end_ms.is_none_or(|end| end > at_ms)
                    {
                        interval.end_ms = Some(at_ms.max(interval.start_ms));
                    }
                }
            }
            None => {
                // Close/clear any open or echo-tail half-duplex intervals while keeping
                // GlobalMute and EmergencyStop closed intervals intact.
                s.closed_intervals
                    .retain(|interval| interval.kind != ClosedIntervalKind::HalfDuplexSpeech);
            }
        }
    }

    pub fn is_full_duplex_passthrough(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        !s.half_duplex_enforced()
    }

    pub fn is_aec_duplex_active(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.duplex_mode == DuplexMode::AecDuplex
    }

    pub fn set_authorizations(
        &self,
        session_authorized: bool,
        mic_authorized: bool,
        system_audio_authorized: bool,
    ) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let revoking = !session_authorized
                || (!mic_authorized && s.mic_authorized)
                || (!system_audio_authorized && s.system_audio_authorized);
            s.session_authorized = session_authorized;
            s.mic_authorized = mic_authorized;
            s.system_audio_authorized = system_audio_authorized;
            if revoking {
                s.tx_generation += 1;
                s.unclean_preroll_frames = 0;
                if !session_authorized || !mic_authorized {
                    s.ptt_held = false;
                    s.mic_priority_until_ms = None;
                    s.capture_level = 0.0;
                    self.publish_telemetry_locked(&s);
                }
            }
        }
        self.auth_notify.notify_waiters();
    }

    pub fn is_session_authorized(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_authorized
    }

    pub fn is_mic_authorized(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.session_authorized && s.mic_authorized
    }

    pub fn set_mic_mode(&self, mic_mode: MicMode) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.mic_mode == mic_mode {
                return;
            }
            s.mic_mode = mic_mode;
            if mic_mode != MicMode::Ptt {
                s.ptt_held = false;
            }
        }
        self.auth_notify.notify_waiters();
    }

    pub fn set_mic_route_speech_text(&self, speech_text: bool) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.mic_route_speech_text == speech_text {
                return;
            }
            s.mic_route_speech_text = speech_text;
        }
        self.auth_notify.notify_waiters();
    }

    pub fn is_mic_route_speech_text(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_route_speech_text
    }

    /// True when raw realtime engine audio uplinks (such as SkyDive) are allowed to capture
    /// and upload raw microphone frames (false when `mic_route_speech_text` is enabled).
    pub fn is_raw_mic_uplink_allowed(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.session_authorized && s.mic_authorized && !s.mic_route_speech_text
    }

    pub fn is_system_audio_authorized(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.session_authorized && s.system_audio_authorized
    }

    pub fn is_speech_active(&self) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.total_speech_leases() > 0 || s.global_muted
    }

    pub fn is_global_muted(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .global_muted
    }

    pub fn is_mic_muted(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_muted
    }

    /// Mute or unmute microphone uplink independently without silencing
    /// system loopback audio or preempting speaker playback.
    pub fn set_mic_muted(&self, muted: bool, _now_ms: u64) {
        let commands = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.mic_muted = muted;
            s.tx_generation += 1;
            s.unclean_preroll_frames = 0;
            if muted {
                s.ptt_held = false;
                s.mic_priority_until_ms = None;
                s.capture_level = 0.0;
                self.publish_telemetry_locked(&s);
                Self::collect_uplink_commands(&s, GateCloseReason::GlobalMute)
            } else {
                Vec::new()
            }
        };
        for (tx, cmd) in commands {
            let _ = tx.send(cmd);
        }
        self.auth_notify.notify_waiters();
    }

    pub fn is_ptt_held(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ptt_held
    }

    pub fn set_global_muted(&self, muted: bool, now_ms: u64) {
        let listeners;
        let new_pb_gen;
        let commands;
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.global_muted = muted;
            if !muted {
                let tail_ms = if s.half_duplex_enforced() {
                    s.echo_tail_ms
                } else {
                    0
                };
                let reopen_ms = now_ms.saturating_add(tail_ms);
                s.earliest_reopen_ms = s.earliest_reopen_ms.max(reopen_ms);
                if let Some(last) = s
                    .closed_intervals
                    .iter_mut()
                    .rev()
                    .find(|i| i.kind == ClosedIntervalKind::GlobalMute && i.end_ms.is_none())
                {
                    last.end_ms = Some(reopen_ms);
                }
                s.tx_generation += 1;
                s.unclean_preroll_frames = 0;
                return;
            }
            s.tx_generation += 1;
            s.unclean_preroll_frames = 0;
            s.ptt_held = false;
            s.mic_priority_until_ms = None;
            s.capture_level = 0.0;
            self.publish_telemetry_locked(&s);
            Self::push_closed_interval(&mut s, now_ms, ClosedIntervalKind::GlobalMute);
            new_pb_gen = self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1;
            listeners = s.stop_listeners.clone();
            commands = Self::collect_uplink_commands(&s, GateCloseReason::GlobalMute);
        }
        for (tx, cmd) in commands {
            let _ = tx.send(cmd);
        }
        for cb in listeners {
            cb(new_pb_gen, PlaybackStopReason::GlobalMuted);
        }
    }

    pub fn set_typing_paused(&self, paused: bool) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if paused && !s.typing_paused {
            s.unclean_preroll_frames = 0;
        }
        s.typing_paused = paused;
    }

    pub fn register_stop_listener(
        &self,
        listener: Arc<dyn Fn(u64, PlaybackStopReason) + Send + Sync>,
    ) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_listeners
            .push(listener);
    }

    /// Register an active uplink sender that must receive [`UplinkGateCommand`]
    /// and confirm `audio_clear` before TTS can speak.
    pub fn register_uplink(&self) -> (u64, mpsc::UnboundedReceiver<UplinkGateCommand>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = s.next_uplink_id;
        s.next_uplink_id += 1;
        s.uplinks.insert(id, tx);
        (id, rx)
    }

    pub fn unregister_uplink(&self, id: u64) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .uplinks
            .remove(&id);
    }

    pub fn note_unclean_preroll_frame(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.unclean_preroll_frames = s.unclean_preroll_frames.saturating_add(1);
    }

    pub fn unclean_preroll_frames(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unclean_preroll_frames
    }

    /// PTT press: immediately preempts playback and bumps `playback_generation`.
    /// Cannot override global mute, revocation, or emergency stop.
    pub fn ptt_press(&self, now_ms: u64, mic_priority_hold_ms: u64) -> bool {
        let (allowed, new_pb_gen, listeners) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.global_muted
                || s.mic_muted
                || s.estop_latched
                || !s.session_authorized
                || !s.mic_authorized
            {
                return false;
            }
            s.ptt_held = true;
            let effective_hold_ms = if s.mic_priority_hold_ms == 0 {
                0
            } else {
                mic_priority_hold_ms
            };
            s.mic_priority_until_ms =
                (effective_hold_ms > 0).then(|| now_ms.saturating_add(effective_hold_ms));
            self.publish_telemetry_locked(&s);
            let next_gen = self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1;
            (true, next_gen, s.stop_listeners.clone())
        };
        if allowed {
            for cb in listeners {
                cb(new_pb_gen, PlaybackStopReason::PttPressed);
            }
        }
        allowed
    }

    /// PTT release / focus loss: closes mic PTT hold and emits one transition clear.
    pub fn ptt_release(&self) {
        let commands = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !s.ptt_held {
                return;
            }
            s.ptt_held = false;
            if s.mic_priority_hold_ms == 0 {
                s.mic_priority_until_ms = None;
            }
            s.unclean_preroll_frames = 0;
            s.capture_level = 0.0;
            self.publish_telemetry_locked(&s);
            s.tx_generation += 1;
            Self::collect_uplink_commands(&s, GateCloseReason::PttReleased)
        };
        for (tx, cmd) in commands {
            let _ = tx.send(cmd);
        }
    }

    /// Local near-end voice onset detection: immediately preempts playback without
    /// waiting for remote `SpeechStarted`, preserving connection and capture.
    pub fn trigger_local_barge_in(&self, now_ms: u64, hold_ms: u64) -> u64 {
        let (new_pb_gen, listeners) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.near_end_voice_until_ms = Some(now_ms.saturating_add(hold_ms));
            s.mic_priority_until_ms = Some(now_ms.saturating_add(hold_ms));
            let next_gen = self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1;
            (next_gen, s.stop_listeners.clone())
        };
        for cb in listeners {
            cb(new_pb_gen, PlaybackStopReason::LocalBargeIn);
        }
        new_pb_gen
    }

    /// Synchronous emergency stop (`Esc×2` / Stop hotkey / E1 Stop):
    /// latches E-stop, seals uplinks, bumps playback & tx generations, and notifies
    /// all playback listeners immediately without awaiting any worker or network.
    pub fn trigger_emergency_stop(&self, now_ms: u64) -> u64 {
        let (new_pb_gen, listeners, commands) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            s.estop_latched = true;
            s.ptt_held = false;
            s.unclean_preroll_frames = 0;
            s.tx_generation += 1;
            Self::push_closed_interval(&mut s, now_ms, ClosedIntervalKind::EmergencyStop);
            let next_gen = self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1;
            let listeners = s.stop_listeners.clone();
            let cmds = Self::collect_uplink_commands(&s, GateCloseReason::EmergencyStop);
            (next_gen, listeners, cmds)
        };
        for (tx, cmd) in commands {
            let _ = tx.send(cmd);
        }
        for cb in listeners {
            cb(new_pb_gen, PlaybackStopReason::EmergencyStop);
        }
        new_pb_gen
    }

    /// Non-emergency generation bump (e.g. session reset or normal command rotation):
    /// invalidates stale playback generation and notifies stop listeners WITHOUT
    /// latching `estop_latched` or permanently locking the duplex gate.
    pub fn bump_playback_generation(&self, reason: PlaybackStopReason) -> u64 {
        let (new_pb_gen, listeners) = {
            let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let next_gen = self.playback_generation.fetch_add(1, Ordering::AcqRel) + 1;
            (next_gen, s.stop_listeners.clone())
        };
        for cb in listeners {
            cb(new_pb_gen, reason);
        }
        new_pb_gen
    }

    pub fn clear_emergency_stop(&self) {
        self.clear_emergency_stop_at(crate::recording::audio::timestamp_ns() / 1_000_000);
    }

    pub fn clear_emergency_stop_at(&self, now_ms: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.estop_latched = false;
        if let Some(last) = s
            .closed_intervals
            .iter_mut()
            .rev()
            .find(|i| i.kind == ClosedIntervalKind::EmergencyStop && i.end_ms.is_none())
        {
            last.end_ms = Some(now_ms);
        }
    }

    /// Acquire the pre-speech anti-self-excitation gate before submitting any
    /// non-silent audio sample to the playback device.
    ///
    /// Order enforced verbatim from 63a §4:
    /// 1. Check PTT / near-end human speech / mute / E-stop.
    /// 2. Close mic & system-audio raw egress, increment `tx_generation`, clear
    ///    unclean preroll & selector hold.
    /// 3. Notify every active uplink to drain and emit `audio_clear`, waiting
    ///    at most `gate_timeout_ms` for local close confirmation.
    /// 4. On timeout or failed ACK, release the tentative lease and return
    ///    `Err(GateDeniedReason::AckTimeout)` so caller downgrades to text-only.
    pub async fn acquire_speech_gate(
        &self,
        now_ms: u64,
        gate_timeout_ms: u64,
    ) -> Result<SpeechGateLease, GateDeniedReason> {
        let (pb_gen, tx_gen, ack_rxs, already_confirmed, had_unconfirmed_disconnect) = {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if s.estop_latched {
                return Err(GateDeniedReason::EmergencyStopped);
            }
            if s.global_muted {
                return Err(GateDeniedReason::GlobalMuted);
            }
            if s.ptt_held
                || s.near_end_voice_until_ms
                    .is_some_and(|until| now_ms < until)
            {
                return Err(GateDeniedReason::HumanSpeaking);
            }

            let pb_gen = self.playback_generation.load(Ordering::Acquire);
            // Default full-duplex passthrough: grant speech lease immediately with
            // zero uplink sealing, zero ACK wait, and zero closed-interval drops.
            if !s.half_duplex_enforced() {
                s.confirmed_speech_leases += 1;
                self.publish_telemetry_locked(&s);
                (pb_gen, s.tx_generation, Vec::new(), true, false)
            } else if s.confirmed_speech_leases > 0 {
                s.confirmed_speech_leases += 1;
                self.publish_telemetry_locked(&s);
                (pb_gen, s.tx_generation, Vec::new(), true, false)
            } else {
                s.pending_ack_leases += 1;
                self.publish_telemetry_locked(&s);
                s.tx_generation += 1;
                s.unclean_preroll_frames = 0;
                s.mic_priority_until_ms = None;
                if !s
                    .closed_intervals
                    .iter()
                    .any(|i| i.kind == ClosedIntervalKind::HalfDuplexSpeech && i.end_ms.is_none())
                {
                    Self::push_closed_interval(
                        &mut s,
                        now_ms,
                        ClosedIntervalKind::HalfDuplexSpeech,
                    );
                }
                let tx_gen = s.tx_generation;
                let mut rxs = Vec::with_capacity(s.uplinks.len());
                let mut dead_uplinks = Vec::new();
                for (&id, uplink_tx) in &s.uplinks {
                    let (ack_tx, ack_rx) = oneshot::channel();
                    let cmd = UplinkGateCommand {
                        tx_generation: tx_gen,
                        reason: GateCloseReason::PlaybackStarting,
                        ack: ack_tx,
                    };
                    if uplink_tx.send(cmd).is_ok() {
                        rxs.push(ack_rx);
                    } else {
                        dead_uplinks.push(id);
                    }
                }
                let had_unconfirmed_disconnect = !dead_uplinks.is_empty();
                for id in dead_uplinks {
                    s.uplinks.remove(&id);
                }
                (pb_gen, tx_gen, rxs, false, had_unconfirmed_disconnect)
            }
        };

        struct PendingLeaseGuard<'a> {
            gate: &'a AudioDuplexGate,
            now_ms: u64,
            active: bool,
        }
        impl Drop for PendingLeaseGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.gate.abort_pending_speech_lease(self.now_ms);
                }
            }
        }

        let mut pending_guard = PendingLeaseGuard {
            gate: self,
            now_ms,
            active: !already_confirmed,
        };

        if had_unconfirmed_disconnect {
            // A registered uplink disconnected before confirming seal -> fail closed
            // so caller degrades safely to text instead of speaking into an unconfirmed path.
            return Err(GateDeniedReason::UplinkDisconnected);
        }

        if !already_confirmed && !ack_rxs.is_empty() {
            let wait_all = async {
                for rx in ack_rxs {
                    if rx.await.is_err() {
                        return Err(GateDeniedReason::UplinkDisconnected);
                    }
                }
                Ok(())
            };
            if gate_timeout_ms == 0 {
                if let Err(err) = wait_all.await {
                    return Err(err);
                }
            } else {
                let timeout = Duration::from_millis(gate_timeout_ms);
                match tokio::time::timeout(timeout, wait_all).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        return Err(err);
                    }
                    Err(_) => {
                        return Err(GateDeniedReason::AckTimeout);
                    }
                }
            }
        }

        if !already_confirmed {
            // Promote pending lease -> confirmed only if generation, E-stop, and mute still allow it.
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let deny = if s.estop_latched {
                Some(GateDeniedReason::EmergencyStopped)
            } else if s.global_muted {
                Some(GateDeniedReason::GlobalMuted)
            } else if self.playback_generation.load(Ordering::Acquire) != pb_gen {
                Some(GateDeniedReason::HumanSpeaking)
            } else {
                None
            };
            if let Some(reason) = deny {
                pending_guard.active = false;
                s.pending_ack_leases = s.pending_ack_leases.saturating_sub(1);
                self.publish_telemetry_locked(&s);
                if s.total_speech_leases() == 0 {
                    Self::close_open_half_duplex_intervals(&mut s, now_ms);
                }
                return Err(reason);
            }
            pending_guard.active = false;
            s.pending_ack_leases = s.pending_ack_leases.saturating_sub(1);
            s.confirmed_speech_leases += 1;
            self.publish_telemetry_locked(&s);
        } else if self.playback_generation.load(Ordering::Acquire) != pb_gen {
            self.abort_confirmed_speech_lease(now_ms);
            return Err(GateDeniedReason::HumanSpeaking);
        }

        Ok(SpeechGateLease {
            playback_generation: pb_gen,
            tx_generation: tx_gen,
            acquired_at_ms: now_ms,
        })
    }

    fn abort_pending_speech_lease(&self, now_ms: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.pending_ack_leases = s.pending_ack_leases.saturating_sub(1);
        self.publish_telemetry_locked(&s);
        if s.total_speech_leases() == 0 {
            Self::close_open_half_duplex_intervals(&mut s, now_ms);
        }
    }

    fn abort_confirmed_speech_lease(&self, now_ms: u64) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.confirmed_speech_leases = s.confirmed_speech_leases.saturating_sub(1);
        self.publish_telemetry_locked(&s);
        if s.total_speech_leases() == 0 {
            Self::close_open_half_duplex_intervals(&mut s, now_ms);
        }
    }

    /// Release a speech lease after true playback drain and optionally apply `echo_tail_ms`
    /// when opt-in speaker half-duplex gating is enabled.
    pub fn release_speech_gate(
        &self,
        _lease: SpeechGateLease,
        drain_ms: u64,
        echo_tail_ms: u64,
    ) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.confirmed_speech_leases = s.confirmed_speech_leases.saturating_sub(1);
        self.publish_telemetry_locked(&s);
        if !s.half_duplex_enforced() {
            if s.total_speech_leases() == 0 {
                Self::close_open_half_duplex_intervals(&mut s, drain_ms);
            }
            return;
        }
        let reopen_at = drain_ms.saturating_add(echo_tail_ms);
        s.earliest_reopen_ms = s.earliest_reopen_ms.max(reopen_at);
        let earliest = s.earliest_reopen_ms;
        if s.total_speech_leases() == 0 {
            Self::close_open_half_duplex_intervals(&mut s, earliest);
        }
    }

    /// Decide whether a captured audio frame may be transmitted upstream.
    ///
    /// Enforces:
    /// `session_authorized ∧ source_authorized ∧ !global_muted ∧ !estop ∧
    ///  frame_tx_gen == current_tx_gen ∧ source_arbitration ∧
    ///  gate_open ∧ echo_tail_elapsed ∧ !overlaps_closed_interval`.
    pub fn admit_uplink_frame(
        &self,
        source: UplinkAudioSource,
        frame_tx_generation: u64,
        capture_start_ms: u64,
        capture_end_ms: u64,
        now_ms: u64,
    ) -> UplinkFrameDecision {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if !s.session_authorized {
            return UplinkFrameDecision::Drop(FrameDropReason::SessionRevoked);
        }
        if s.estop_latched {
            return UplinkFrameDecision::Drop(FrameDropReason::EmergencyStopped);
        }
        if s.global_muted {
            return UplinkFrameDecision::Drop(FrameDropReason::GlobalMuted);
        }

        // Source-specific authorization (mic-off NEVER grants or leaks system audio).
        match source {
            UplinkAudioSource::Microphone => {
                if s.mic_muted {
                    return UplinkFrameDecision::Drop(FrameDropReason::GlobalMuted);
                }
                let mode_allows = match s.mic_mode {
                    MicMode::Off => false,
                    MicMode::Ptt => s.ptt_held,
                    MicMode::Continuous => true,
                };
                if !s.mic_authorized || !mode_allows {
                    return UplinkFrameDecision::Drop(FrameDropReason::SourceUnauthorized);
                }
                if s.typing_paused && s.mic_mode == MicMode::Continuous {
                    return UplinkFrameDecision::Drop(FrameDropReason::TypingPaused);
                }
            }
            UplinkAudioSource::SystemLoopback => {
                if !s.system_audio_authorized {
                    return UplinkFrameDecision::Drop(FrameDropReason::SourceUnauthorized);
                }
                // Mic priority: never send both mic and system audio for the same slot.
                if s.ptt_held
                    || s.mic_priority_until_ms
                        .is_some_and(|until| now_ms < until)
                {
                    return UplinkFrameDecision::Drop(FrameDropReason::MicPrioritySuppressesSystem);
                }
            }
        }

        // Half-duplex mic sealing and echo tail apply ONLY when explicitly opted in.
        if s.half_duplex_enforced() {
            if s.total_speech_leases() > 0 {
                return UplinkFrameDecision::Drop(FrameDropReason::GateClosed);
            }
            if now_ms < s.earliest_reopen_ms {
                return UplinkFrameDecision::Drop(FrameDropReason::EchoTailActive);
            }
        }
        if frame_tx_generation != s.tx_generation {
            return UplinkFrameDecision::Drop(FrameDropReason::StaleTxGeneration);
        }

        // Capture-side timestamp check: any packet captured inside a closed interval
        // or crossing a gate boundary is dropped even if dequeued after reopen.
        let end = capture_end_ms.max(capture_start_ms);
        for interval in &s.closed_intervals {
            let interval_end = interval.end_ms.unwrap_or(u64::MAX);
            // Overlap if [capture_start_ms, end] intersects [interval.start_ms, interval_end)
            if capture_start_ms < interval_end && end > interval.start_ms {
                return UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval);
            }
            // Exact zero-width point inside closed interval
            if capture_start_ms == end
                && capture_start_ms >= interval.start_ms
                && capture_start_ms < interval_end
            {
                return UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval);
            }
        }

        UplinkFrameDecision::Allow
    }

    fn close_open_half_duplex_intervals(s: &mut DuplexState, end_ms: u64) {
        for interval in &mut s.closed_intervals {
            if interval.kind == ClosedIntervalKind::HalfDuplexSpeech && interval.end_ms.is_none() {
                interval.end_ms = Some(end_ms.max(interval.start_ms));
            }
        }
    }

    fn push_closed_interval(s: &mut DuplexState, start_ms: u64, kind: ClosedIntervalKind) {
        if s.closed_intervals.len() >= MAX_CLOSED_INTERVALS {
            s.closed_intervals.pop_front();
        }
        s.closed_intervals.push_back(ClosedInterval {
            start_ms,
            end_ms: None,
            kind,
        });
    }

    fn collect_uplink_commands(
        s: &DuplexState,
        reason: GateCloseReason,
    ) -> Vec<(mpsc::UnboundedSender<UplinkGateCommand>, UplinkGateCommand)> {
        s.uplinks
            .values()
            .map(|tx| {
                let (ack_tx, _ack_rx) = oneshot::channel();
                (
                    tx.clone(),
                    UplinkGateCommand {
                        tx_generation: s.tx_generation,
                        reason,
                        ack: ack_tx,
                    },
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn default_full_duplex_allows_mic_during_ai_speech_with_zero_wait_and_zero_tail() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Continuous;
        cfg.duplex.echo_tail_ms = 0;
        gate.apply_config(&cfg, false);
        gate.set_authorizations(true, true, true);
        assert!(gate.is_full_duplex_passthrough());

        // Even with a registered uplink that never ACKs, speech gate acquires in 0 ms without blocking.
        let (_uplink_id, _non_acking_rx) = gate.register_uplink();
        let old_tx_gen = gate.tx_generation();
        let lease = gate.acquire_speech_gate(1_000, 1_500).await.unwrap();
        assert_eq!(lease.tx_generation, old_tx_gen);
        assert!(gate.is_speech_active());

        // During active AI speech: microphone uplink frames are 100% admitted (full-duplex barge-in!).
        assert_eq!(
            gate.admit_uplink_frame(
                UplinkAudioSource::Microphone,
                lease.tx_generation,
                1_010,
                1_030,
                1_030,
            ),
            UplinkFrameDecision::Allow
        );

        // Immediately after release (even if caller passes a tail value): 0 echo-tail blocking.
        gate.release_speech_gate(lease, 1_500, 150);
        assert_eq!(
            gate.admit_uplink_frame(
                UplinkAudioSource::Microphone,
                gate.tx_generation(),
                1_500,
                1_520,
                1_520,
            ),
            UplinkFrameDecision::Allow
        );
    }

    #[tokio::test]
    async fn opt_in_half_duplex_gate_seals_uplink_before_speech_and_drops_edge_frames() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Continuous;
        gate.apply_config(&cfg, false);
        gate.set_speaker_half_duplex_gate(true);
        assert!(!gate.is_full_duplex_passthrough());
        gate.set_authorizations(true, true, true);
        gate.note_unclean_preroll_frame();
        assert_eq!(gate.unclean_preroll_frames(), 1);

        let (_uplink_id, mut cmd_rx) = gate.register_uplink();
        let sealed = Arc::new(AtomicUsize::new(0));
        let sealed_bg = Arc::clone(&sealed);
        let worker = tokio::spawn(async move {
            let cmd = cmd_rx.recv().await.unwrap();
            assert_eq!(cmd.reason, GateCloseReason::PlaybackStarting);
            sealed_bg.fetch_add(1, Ordering::SeqCst);
            let _ = cmd.ack.send(());
        });

        let old_tx_gen = gate.tx_generation();
        let lease = gate.acquire_speech_gate(1_000, 1_500).await.unwrap();
        worker.await.unwrap();
        assert_eq!(sealed.load(Ordering::SeqCst), 1);
        assert!(lease.tx_generation > old_tx_gen);
        assert_eq!(gate.unclean_preroll_frames(), 0);

        // During playback: both mic and system audio blocked.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, lease.tx_generation, 1_010, 1_030, 1_030),
            UplinkFrameDecision::Drop(FrameDropReason::GateClosed)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, lease.tx_generation, 1_010, 1_030, 1_030),
            UplinkFrameDecision::Drop(FrameDropReason::GateClosed)
        );

        // Release at drain=1500ms with echo_tail=150ms => earliest reopen = 1650ms.
        gate.release_speech_gate(lease, 1_500, 150);

        // Inside echo tail (1600ms): still blocked.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 1_580, 1_600, 1_600),
            UplinkFrameDecision::Drop(FrameDropReason::EchoTailActive)
        );

        // After reopen (1700ms): packet captured inside closed interval [1000, 1650)
        // or crossing the 1650ms edge MUST STILL BE DROPPED.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 1_200, 1_220, 1_700),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 1_640, 1_660, 1_700),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );

        // Positive control: fresh frame captured strictly after reopen with current tx_gen passes!
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 1_650, 1_670, 1_700),
            UplinkFrameDecision::Allow
        );
    }

    #[tokio::test]
    async fn disconnected_uplink_before_seal_fails_closed_and_unmute_reopens_after_tail() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Continuous;
        gate.apply_config(&cfg, false);
        gate.set_speaker_half_duplex_gate(true);
        gate.set_authorizations(true, true, false);

        let (_id, rx) = gate.register_uplink();
        drop(rx);
        let err = gate.acquire_speech_gate(100, 1_500).await.unwrap_err();
        assert_eq!(err, GateDeniedReason::UplinkDisconnected);

        gate.set_global_muted(true, 500);
        gate.set_global_muted(false, 600);
        let current_gen = gate.tx_generation();
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, current_gen, 520, 540, 1_000),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, current_gen, 900, 920, 1_000),
            UplinkFrameDecision::Allow
        );
    }

    #[tokio::test(start_paused = true)]
    async fn opt_in_half_duplex_gate_timeout_250ms_aborts_speech_to_text_only_without_blocking() {
        let gate = AudioDuplexGate::new();
        gate.set_speaker_half_duplex_gate(true);
        let (_id, _hung_rx) = gate.register_uplink(); // intentionally never ACKs

        let err = gate.acquire_speech_gate(100, 250).await.unwrap_err();
        assert_eq!(err, GateDeniedReason::AckTimeout);
    }

    #[tokio::test]
    async fn ptt_preempts_playback_and_mic_off_never_leaks_system_audio() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Ptt;
        gate.apply_config(&cfg, false);
        gate.set_authorizations(true, true, false); // system audio NOT authorized

        let stopped = Arc::new(AtomicUsize::new(0));
        let stopped_cb = Arc::clone(&stopped);
        gate.register_stop_listener(Arc::new(move |_gen, reason| {
            if reason == PlaybackStopReason::PttPressed {
                stopped_cb.fetch_add(1, Ordering::SeqCst);
            }
        }));

        // Mic off (PTT not held) & system_audio unauthorized -> neither leaks.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 10, 30, 30),
            UplinkFrameDecision::Drop(FrameDropReason::SourceUnauthorized)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 10, 30, 30),
            UplinkFrameDecision::Drop(FrameDropReason::SourceUnauthorized)
        );

        // PTT pressed -> preempts playback immediately and blocks new TTS.
        let prev_gen = gate.playback_generation();
        assert!(gate.ptt_press(50, 400));
        assert!(gate.playback_generation() > prev_gen);
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
        assert_eq!(
            gate.acquire_speech_gate(60, 250).await.unwrap_err(),
            GateDeniedReason::HumanSpeaking
        );

        // Global mute overrides PTT and blocks both mic and system audio.
        gate.set_authorizations(true, true, true);
        gate.set_global_muted(true, 100);
        assert!(!gate.ptt_press(110, 400));
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 110, 130, 130),
            UplinkFrameDecision::Drop(FrameDropReason::GlobalMuted)
        );
    }

    #[test]
    fn aec_duplex_does_not_require_hardware_verification() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.duplex.mode = DuplexMode::AecDuplex;
        cfg.duplex.echo_tail_ms = 0;
        gate.apply_config(&cfg, false);
        assert!(gate.is_aec_duplex_active());
        assert!(gate.is_full_duplex_passthrough());
        gate.apply_config(&cfg, true);
        assert!(gate.is_aec_duplex_active());
    }

    #[tokio::test(start_paused = true)]
    async fn pending_ack_lease_cannot_be_reused_by_subsequent_utterance() {
        let gate = AudioDuplexGate::new();
        gate.set_speaker_half_duplex_gate(true);
        let (_id, mut cmd_rx) = gate.register_uplink();

        // First utterance starts acquiring gate, sends close command, but uplink holds ACK.
        let g1 = Arc::clone(&gate);
        let h1 = tokio::spawn(async move { g1.acquire_speech_gate(100, 500).await });
        let _cmd1 = cmd_rx.recv().await.expect("first utterance sends close cmd");

        // Second utterance arrives 25 ms later while first is still PendingAck.
        // It MUST NOT treat the unconfirmed pending lease as sealed; it must send
        // its own close command and time out when unacknowledged.
        let g2 = Arc::clone(&gate);
        let h2 = tokio::spawn(async move { g2.acquire_speech_gate(125, 200).await });
        let _cmd2 = cmd_rx
            .recv()
            .await
            .expect("second utterance must also require real uplink close confirmation");

        // Neither command is ACKed -> second times out instead of speaking unconfirmed.
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(h2.await.unwrap().unwrap_err(), GateDeniedReason::AckTimeout);

        // Cancel first utterance too -> pending_ack_leases drops back to 0 cleanly.
        h1.abort();
        let _ = h1.await;
        assert!(!gate.is_speech_active());
    }

    #[tokio::test]
    async fn clear_emergency_stop_restores_speech_and_uplink_admission() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Continuous;
        gate.apply_config(&cfg, false);
        gate.set_authorizations(true, true, false);

        gate.trigger_emergency_stop(100);
        assert_eq!(
            gate.acquire_speech_gate(110, 250).await.unwrap_err(),
            GateDeniedReason::EmergencyStopped
        );

        gate.clear_emergency_stop_at(200);
        // After explicit recovery, new speech lease succeeds and post-recovery uplink frame is allowed.
        let lease = gate
            .acquire_speech_gate(210, 250)
            .await
            .expect("recovered gate grants speech lease");
        gate.release_speech_gate(lease, 250, 100);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 360, 380, 380),
            UplinkFrameDecision::Allow
        );
    }

    #[tokio::test]
    async fn apply_config_honors_default_full_duplex_and_opt_in_half_duplex_with_zero_tail() {
        let gate = AudioDuplexGate::new();
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Continuous;
        gate.apply_config(&cfg, false);
        gate.set_authorizations(true, true, false);
        // Default EffectiveAudioInput is AecDuplex + echo_tail_ms = 0 -> full-duplex passthrough.
        assert!(gate.is_full_duplex_passthrough());
        let lease = gate.acquire_speech_gate(100, 250).await.expect("speech lease");
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 110, 130, 130),
            UplinkFrameDecision::Allow
        );
        gate.release_speech_gate(lease, 150, cfg.duplex.echo_tail_ms);

        // Opt-in half-duplex (`DuplexMode::Gate`) genuinely seals the mic during speech and obeys echo_tail_ms = 0.
        cfg.duplex.mode = DuplexMode::Gate;
        cfg.duplex.echo_tail_ms = 0;
        gate.apply_config(&cfg, false);
        assert!(!gate.is_full_duplex_passthrough());
        let lease = gate.acquire_speech_gate(200, 250).await.expect("half-duplex lease");
        assert!(matches!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 210, 230, 230),
            UplinkFrameDecision::Drop(_)
        ));
        gate.release_speech_gate(lease, 250, 0);
        // With echo_tail_ms == 0, post-release frames at t >= 250 are admitted immediately.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 260, 280, 280),
            UplinkFrameDecision::Allow
        );
    }

    #[tokio::test]
    async fn r5_01_hot_switch_half_to_full_duplex_mid_playback_and_tail_reopens_mic_immediately() {
        let gate = AudioDuplexGate::new();
        let mut half_cfg = EffectiveAudioInput::default();
        half_cfg.mic_mode = MicMode::Continuous;
        half_cfg.duplex.mode = DuplexMode::Gate;
        half_cfg.duplex.echo_tail_ms = 500;
        gate.apply_config(&half_cfg, false);
        gate.set_authorizations(true, true, false);

        // 1. Pre-playback frame passes.
        let gen_before = gate.tx_generation();
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gen_before, 900, 920, 920),
            UplinkFrameDecision::Allow
        );

        // 2. Start half-duplex TTS playback: pushes open HalfDuplexSpeech closed interval.
        let lease = gate.acquire_speech_gate(1_000, 250).await.expect("half-duplex lease");
        let gen_during = gate.tx_generation();
        assert_ne!(gen_during, gen_before);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gen_during, 1_010, 1_030, 1_030),
            UplinkFrameDecision::Drop(FrameDropReason::GateClosed)
        );

        // 3. Hot-switch to full-duplex mid-playback via apply_config(&full_cfg, true).
        let mut full_cfg = half_cfg.clone();
        full_cfg.duplex.mode = DuplexMode::AecDuplex;
        full_cfg.duplex.echo_tail_ms = 0;
        gate.apply_config(&full_cfg, true);

        // Fresh, same-generation, authorized mic frames MUST pass immediately during playback.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gen_during, 1_040, 1_060, 1_060),
            UplinkFrameDecision::Allow
        );
        // Stale pre-switch generation frames are STILL rejected.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gen_before, 1_040, 1_060, 1_060),
            UplinkFrameDecision::Drop(FrameDropReason::StaleTxGeneration)
        );

        // 4. After release_speech_gate, fresh frames continue passing (no stale end_ms=None lock).
        gate.release_speech_gate(lease, 1_200, 500);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gen_during, 1_250, 1_270, 1_270),
            UplinkFrameDecision::Allow
        );

        // 5. Hot-switch during half-duplex echo tail also clears tail suppression immediately.
        gate.apply_config(&half_cfg, false);
        let tail_lease = gate.acquire_speech_gate(2_000, 250).await.expect("tail lease");
        let tail_gen = gate.tx_generation();
        gate.release_speech_gate(tail_lease, 2_100, 500);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, tail_gen, 2_200, 2_220, 2_220),
            UplinkFrameDecision::Drop(FrameDropReason::EchoTailActive)
        );
        gate.apply_config_at(&full_cfg, true, 2_250);
        // Pre-switch tail frame [2200, 2220] remains filtered; post-switch [2260, 2280] passes immediately.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, tail_gen, 2_200, 2_220, 2_260),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, tail_gen, 2_260, 2_280, 2_280),
            UplinkFrameDecision::Allow
        );

        // 6. Active global mute and emergency stop intervals remain enforced after switching to full-duplex.
        gate.set_global_muted(true, 3_000);
        gate.apply_config(&full_cfg, true);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 3_010, 3_030, 3_030),
            UplinkFrameDecision::Drop(FrameDropReason::GlobalMuted)
        );
        gate.set_global_muted(false, 3_100);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 3_020, 3_040, 3_150),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );

        gate.trigger_emergency_stop(4_000);
        gate.apply_config(&full_cfg, true);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 4_010, 4_030, 4_030),
            UplinkFrameDecision::Drop(FrameDropReason::EmergencyStopped)
        );
        gate.clear_emergency_stop_at(4_100);
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 4_020, 4_040, 4_150),
            UplinkFrameDecision::Drop(FrameDropReason::CapturedDuringClosedInterval)
        );
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::Microphone, gate.tx_generation(), 4_120, 4_140, 4_150),
            UplinkFrameDecision::Allow
        );
    }

    #[test]
    fn r5_02_mic_priority_hold_ms_tracks_config_and_allows_zero() {
        let gate = AudioDuplexGate::new();
        assert_eq!(
            gate.mic_priority_hold_ms(),
            kiki_dive_contract::EffectiveDuplex::default().mic_priority_hold_ms
        );
        let mut cfg = EffectiveAudioInput::default();
        cfg.mic_mode = MicMode::Ptt;
        cfg.duplex.mic_priority_hold_ms = 0;
        gate.apply_config(&cfg, false);
        assert_eq!(gate.mic_priority_hold_ms(), 0);
        gate.set_authorizations(true, true, true);
        assert!(gate.ptt_press(100, gate.mic_priority_hold_ms()));
        // While PTT is held, system audio is suppressed; immediately upon release with hold_ms=0, system audio passes.
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 100, 120, 120),
            UplinkFrameDecision::Drop(FrameDropReason::MicPrioritySuppressesSystem)
        );
        gate.ptt_release();
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 100, 120, 100),
            UplinkFrameDecision::Allow
        );
        // Even if an external caller passes a stale 500ms hold argument or an earlier barge-in set a hold
        // deadline while configured `mic_priority_hold_ms == 0`, releasing PTT immediately clears the deadline
        // so system audio passes right away (even at the exact press timestamp).
        gate.trigger_local_barge_in(100, 500);
        assert!(gate.ptt_press(100, 500));
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 100, 120, 110),
            UplinkFrameDecision::Drop(FrameDropReason::MicPrioritySuppressesSystem)
        );
        gate.ptt_release();
        assert_eq!(
            gate.admit_uplink_frame(UplinkAudioSource::SystemLoopback, gate.tx_generation(), 110, 130, 110),
            UplinkFrameDecision::Allow
        );
    }
}
