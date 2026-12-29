//! Skydive 48 kHz PCM uplink wired through the single machine-wide
//! [`AudioDuplexGate`] (anti-self-excitation, 20 ms Opus frames).
//!
//! Sources:
//! - microphone via `AudioBackend::capture_16k()` or an injected deterministic
//!   16 kHz / 48 kHz PCM stream, resampled through [`Resampler16kTo48k`] into
//!   exact 960-sample frames;
//! - Windows system audio via `deskdive::audio::loopback::capture_system_loopback_16k`
//!   with mic-priority arbitration (one source chunk per loop tick, biased to
//!   the microphone, plus gate-side mic-priority suppression).
//!
//! Before every `push_audio_pcm16` the uplink asks
//! [`AudioDuplexGate::admit_uplink_frame`]; on `UplinkGateCommand` it stops
//! admitting old `tx_generation` frames, clears resampler/pending remainder,
//! sends `audio_clear` and acknowledges the gate.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cua_brain::skydive::protocol::AUDIO_CLEAR_FRAME;
use cua_brain::skydive::transport::SkydiveRtcTransport;
use cua_contract::{EffectiveAudioInput, MicMode};
use deskdive::audio::{
    AudioBackend, AudioDeviceDirection, AudioDuplexGate, AudioError, OPUS_FRAME_SAMPLES_48K, Pcm,
    Resampler16kTo48k, UplinkAudioSource, UplinkFrameDecision, UplinkGateCommand,
};
use deskdive::delivery::{DeliveryClock, SystemDeliveryClock};
use futures::stream::{BoxStream, StreamExt};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// One Opus uplink frame duration at 48 kHz (`960 / 48_000 = 20 ms`).
pub const UPLINK_FRAME_DURATION_MS: u64 = 20;
/// Default absolute PCM peak threshold for local near-end barge-in detection.
pub const LOCAL_BARGE_IN_PEAK_THRESHOLD: i16 = 3_000;
/// Legacy default fallback hold window; production reuses `EffectiveAudioInput.duplex.mic_priority_hold_ms`.
pub const LOCAL_BARGE_IN_HOLD_MS: u64 = 400;

/// Retry-free configuration for one Skydive audio uplink.
#[derive(Clone)]
pub struct SkydiveAudioUplinkConfig {
    pub session_id: String,
    /// Resolved effective audio input (mic/system mode, devices, typing pause,
    /// duplex barge-in and echo/gate timing) from the canonical config resolver.
    pub audio: EffectiveAudioInput,
    /// Configurable absolute PCM peak threshold for local near-end barge-in detection.
    pub barge_in_peak_threshold: u16,
    pub clock: Arc<dyn DeliveryClock>,
}

impl Default for SkydiveAudioUplinkConfig {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            audio: EffectiveAudioInput::default(),
            barge_in_peak_threshold: LOCAL_BARGE_IN_PEAK_THRESHOLD.unsigned_abs(),
            clock: Arc::new(SystemDeliveryClock::new()),
        }
    }
}

impl SkydiveAudioUplinkConfig {
    /// Build an uplink config from the resolved [`EffectiveAudioInput`].
    #[must_use]
    pub fn new(audio: EffectiveAudioInput) -> Self {
        Self {
            audio,
            ..Self::default()
        }
    }

    /// Project this uplink config onto the shared [`EffectiveAudioInput`]
    /// installed into [`AudioDuplexGate::apply_config`]. Values resolved from
    /// the user's canonical config (including `echo_tail_ms` / `gate_timeout_ms`)
    /// pass through untouched; the uplink never welds extra muting or echo-tail
    /// floors on top of the configured duplex policy.
    #[must_use]
    pub fn effective_audio_input(&self) -> EffectiveAudioInput {
        let mut config = self.audio.clone();
        config.mic_device = if config.mic_device.trim().is_empty() {
            "default".to_owned()
        } else {
            config.mic_device.trim().to_owned()
        };
        config.system_device = if config.system_device.trim().is_empty() {
            "default".to_owned()
        } else {
            config.system_device.trim().to_owned()
        };
        config
    }
}

type CaptureStream = BoxStream<'static, Result<Pcm, AudioError>>;
type InjectedStream = Arc<Mutex<Option<CaptureStream>>>;

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct UplinkActivity {
    pub microphone: bool,
    pub system: bool,
}

/// PCM source feeding the uplink: a real platform backend or a deterministic
/// injected stream used by tests and replay harnesses.
#[derive(Clone)]
pub enum UplinkPcmInput {
    AudioBackend(Arc<dyn AudioBackend>),
    Stream16k(InjectedStream),
    Stream48k(InjectedStream),
}

impl UplinkPcmInput {
    /// Wrap a deterministic 16 kHz mono PCM stream (320 samples = 20 ms packets).
    #[must_use]
    pub fn stream_16k(stream: BoxStream<'static, Result<Pcm, AudioError>>) -> Self {
        Self::Stream16k(Arc::new(Mutex::new(Some(stream))))
    }

    /// Wrap a deterministic 48 kHz mono PCM stream (960 samples = 20 ms frames).
    #[must_use]
    pub fn stream_48k(stream: BoxStream<'static, Result<Pcm, AudioError>>) -> Self {
        Self::Stream48k(Arc::new(Mutex::new(Some(stream))))
    }
}

/// Fail-closed configuration and device errors for the Skydive audio uplink.
#[derive(Debug, Error)]
pub enum AudioUplinkError {
    #[error("audio uplink device unavailable: {0}")]
    DeviceUnavailable(String),
    #[error("invalid audio uplink configuration: {0}")]
    InvalidConfig(String),
    #[error("audio uplink transport error: {0}")]
    Transport(String),
}

/// Live configuration hot-update message for an active SkyDive audio uplink.
#[derive(Debug)]
pub struct AudioUplinkLiveUpdate {
    pub audio: EffectiveAudioInput,
    pub barge_in_peak_threshold: Option<u16>,
    /// Optional completion channel receiving the exact outcome (`Ok(warning)` -> `None` on
    /// clean rebind, `Some(msg)` when a device was rejected and the previous source kept).
    pub reply: Option<tokio::sync::oneshot::Sender<Option<String>>>,
}

/// Live counters and hot-rebind channel for one uplink task.
#[derive(Clone)]
pub struct AudioUplinkController {
    frames_captured: Arc<AtomicU64>,
    frames_sent: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    audio_clears_sent: Arc<AtomicU64>,
    first_valid_uplink_seen: Arc<AtomicBool>,
    first_valid_uplink_notify: Arc<tokio::sync::Notify>,
    activity: tokio::sync::watch::Sender<UplinkActivity>,
    update_tx: Arc<Mutex<Option<mpsc::UnboundedSender<AudioUplinkLiveUpdate>>>>,
    last_rebind_warning: Arc<Mutex<Option<String>>>,
}

impl Default for AudioUplinkController {
    fn default() -> Self {
        Self {
            frames_captured: Arc::new(AtomicU64::new(0)),
            frames_sent: Arc::new(AtomicU64::new(0)),
            frames_dropped: Arc::new(AtomicU64::new(0)),
            audio_clears_sent: Arc::new(AtomicU64::new(0)),
            first_valid_uplink_seen: Arc::new(AtomicBool::new(false)),
            first_valid_uplink_notify: Arc::new(tokio::sync::Notify::new()),
            activity: tokio::sync::watch::channel(UplinkActivity::default()).0,
            update_tx: Arc::new(Mutex::new(None)),
            last_rebind_warning: Arc::new(Mutex::new(None)),
        }
    }
}

impl AudioUplinkController {
    #[must_use]
    pub fn audio_frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn frames_captured(&self) -> u64 {
        self.frames_captured.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn frames_dropped(&self) -> u64 {
        self.frames_dropped.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn audio_clears_sent(&self) -> u64 {
        self.audio_clears_sent.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn has_first_valid_uplink(&self) -> bool {
        self.first_valid_uplink_seen.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn has_first_valid_mic_uplink(&self) -> bool {
        self.activity.borrow().microphone
    }

    #[must_use]
    pub fn has_first_valid_system_uplink(&self) -> bool {
        self.activity.borrow().system
    }

    /// Resolves once at least one valid audio uplink frame (either source) has been sent.
    pub async fn wait_first_valid_uplink(&self) {
        if self.first_valid_uplink_seen.load(Ordering::Acquire) {
            return;
        }
        let notified = self.first_valid_uplink_notify.notified();
        if self.first_valid_uplink_seen.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }

    /// Resolves once at least one valid microphone frame has been captured and sent (R5-03).
    pub async fn wait_first_valid_mic_uplink(&self) {
        let _ = self.subscribe_activity().wait_for(|s| s.microphone).await;
    }

    /// Resolves once at least one valid system-loopback frame has been captured and sent (R5-03).
    pub async fn wait_first_valid_system_uplink(&self) {
        let _ = self.subscribe_activity().wait_for(|s| s.system).await;
    }

    pub fn subscribe_activity(&self) -> tokio::sync::watch::Receiver<UplinkActivity> {
        self.activity.subscribe()
    }

    fn set_activity(&self, source: UplinkAudioSource, active: bool) {
        self.activity.send_if_modified(|state| {
            let value = match source {
                UplinkAudioSource::Microphone => &mut state.microphone,
                UplinkAudioSource::SystemLoopback => &mut state.system,
            };
            std::mem::replace(value, active) != active
        });
    }

    /// Push a live audio config / device hot-rebind update without awaiting its outcome.
    pub fn apply_live_audio_config(
        &self,
        audio: EffectiveAudioInput,
        barge_in_peak_threshold: Option<u16>,
    ) -> bool {
        self.update_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|tx| {
                tx.send(AudioUplinkLiveUpdate {
                    audio,
                    barge_in_peak_threshold,
                    reply: None,
                })
                .is_ok()
            })
    }

    /// Push a live audio config / device hot-rebind update and await THIS update's exact
    /// rebind result (never reading a stale previous warning, R5-03).
    pub async fn apply_live_audio_config_sync(
        &self,
        audio: EffectiveAudioInput,
        barge_in_peak_threshold: Option<u16>,
    ) -> Result<Option<String>, String> {
        let (tx_reply, rx_reply) = tokio::sync::oneshot::channel();
        let sent = self
            .update_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|tx| {
                tx.send(AudioUplinkLiveUpdate {
                    audio,
                    barge_in_peak_threshold,
                    reply: Some(tx_reply),
                })
                .is_ok()
            });
        if !sent {
            return Err("音频上行会话已结束，未能应用热切换".to_owned());
        }
        rx_reply
            .await
            .map_err(|_| "音频上行循环在应用热切换前已退出".to_owned())
    }

    #[must_use]
    pub fn last_rebind_warning(&self) -> Option<String> {
        self.last_rebind_warning
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_rebind_warning(&self, warning: Option<String>) {
        *self
            .last_rebind_warning
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = warning;
    }

    fn attach_update_sender(&self, tx: mpsc::UnboundedSender<AudioUplinkLiveUpdate>) {
        *self.update_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    fn record_captured(&self) {
        self.frames_captured.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sent(&self, source: UplinkAudioSource) {
        self.frames_sent.fetch_add(1, Ordering::Relaxed);
        if !self.first_valid_uplink_seen.swap(true, Ordering::AcqRel) {
            self.first_valid_uplink_notify.notify_waiters();
        }
        self.set_activity(source, true);
    }

    fn record_dropped(&self) {
        self.frames_dropped.fetch_add(1, Ordering::Relaxed);
    }

    fn record_clear(&self) {
        self.audio_clears_sent.fetch_add(1, Ordering::Relaxed);
    }
}

/// Runtime bundle mounted into `SkydiveRuntimeOptions`.
#[derive(Clone)]
pub struct SkydiveAudioUplinkRuntime {
    pub gate: Arc<AudioDuplexGate>,
    pub config: SkydiveAudioUplinkConfig,
    pub input: UplinkPcmInput,
    /// When running against an external CLI daemon, holds the daemon IPC endpoint
    /// so the local audio gate re-syncs mute/PTT right before uplink starts.
    pub external_gate_ipc: Option<std::path::PathBuf>,
}

/// Handle owning one running uplink task. Dropping (or [`Self::shutdown`])
/// cancels the task and unregisters it from the shared gate.
pub struct AudioUplinkHandle {
    controller: AudioUplinkController,
    gate: Arc<AudioDuplexGate>,
    uplink_id: u64,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl AudioUplinkHandle {
    #[must_use]
    pub fn controller(&self) -> AudioUplinkController {
        self.controller.clone()
    }

    #[must_use]
    pub fn audio_frames_sent(&self) -> u64 {
        self.controller.audio_frames_sent()
    }

    /// Cancel the uplink, wait for it to finish, and unregister from the gate.
    pub async fn shutdown(mut self) {
        self.cancel.cancel();
        self.gate.unregister_uplink(self.uplink_id);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for AudioUplinkHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.controller.activity.send_replace(Default::default());
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.gate.unregister_uplink(self.uplink_id);
    }
}

fn explicit_device(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Spawn one Skydive audio uplink task over `transport`, registered with `gate`.
///
/// Explicit non-default microphone devices fail closed: a real backend must
/// accept `set_input_device(Some(device))` and (when the platform enumerates
/// devices) list the device; injected streams cannot verify an explicit device
/// and are rejected instead of silently falling back to the default device.
#[allow(clippy::too_many_arguments)]
pub fn spawn_skydive_audio_uplink(
    transport: Arc<dyn SkydiveRtcTransport>,
    gate: Arc<AudioDuplexGate>,
    config: SkydiveAudioUplinkConfig,
    input: UplinkPcmInput,
    cancel: CancellationToken,
) -> Result<AudioUplinkHandle, AudioUplinkError> {
    if config.audio.system_audio && !cfg!(windows) {
        return Err(AudioUplinkError::InvalidConfig(
            "system_audio loopback capture requires Windows".into(),
        ));
    }
    let explicit_mic = explicit_device(&config.audio.mic_device);
    let mut mic_backend: Option<Arc<dyn AudioBackend>> = None;
    let mut deferred_mic_stream: Option<BoxStream<'static, Result<Pcm, AudioError>>> = None;
    let (mic_stream, mic_is_48k): (
        Option<BoxStream<'static, Result<Pcm, AudioError>>>,
        bool,
    ) = match input {
        UplinkPcmInput::AudioBackend(backend) => {
            if let Some(device) = explicit_mic.as_deref() {
                backend
                    .set_input_device(Some(device.to_owned()))
                    .map_err(|error| {
                        AudioUplinkError::DeviceUnavailable(format!(
                            "microphone device '{device}' could not be selected: {error}"
                        ))
                    })?;
                let devices =
                    deskdive::audio::list_audio_devices(AudioDeviceDirection::Input);
                if !devices.is_empty()
                    && !devices.iter().any(|info| {
                        info.id.eq_ignore_ascii_case(device)
                            || info.name.eq_ignore_ascii_case(device)
                    })
                {
                    return Err(AudioUplinkError::DeviceUnavailable(format!(
                        "microphone device '{device}' is not present in the enumerated input device list"
                    )));
                }
            }
            let initial_stream = if config.audio.mic_mode == MicMode::Off
                || gate.is_mic_route_speech_text()
            {
                None
            } else {
                Some(backend.capture_16k())
            };
            mic_backend = Some(backend);
            (initial_stream, false)
        }
        UplinkPcmInput::Stream16k(slot) => {
            if let Some(device) = explicit_mic.as_deref() {
                return Err(AudioUplinkError::DeviceUnavailable(format!(
                    "microphone device '{device}' cannot be verified on an injected 16 kHz stream"
                )));
            }
            let stream = slot
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if config.audio.mic_mode != MicMode::Off && stream.is_none() {
                return Err(AudioUplinkError::InvalidConfig(
                    "injected 16 kHz microphone stream was already consumed".into(),
                ));
            }
            if config.audio.mic_mode == MicMode::Off {
                deferred_mic_stream = stream;
                (None, false)
            } else {
                (stream, false)
            }
        }
        UplinkPcmInput::Stream48k(slot) => {
            if let Some(device) = explicit_mic.as_deref() {
                return Err(AudioUplinkError::DeviceUnavailable(format!(
                    "microphone device '{device}' cannot be verified on an injected 48 kHz stream"
                )));
            }
            let stream = slot
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if config.audio.mic_mode != MicMode::Off && stream.is_none() {
                return Err(AudioUplinkError::InvalidConfig(
                    "injected 48 kHz microphone stream was already consumed".into(),
                ));
            }
            if config.audio.mic_mode == MicMode::Off {
                deferred_mic_stream = stream;
                (None, true)
            } else {
                (stream, true)
            }
        }
    };

    let explicit_system = explicit_device(&config.audio.system_device);
    let system_stream: Option<BoxStream<'static, Result<Pcm, AudioError>>> =
        if config.audio.system_audio {
            #[cfg(windows)]
            {
                Some(deskdive::audio::loopback::capture_system_loopback_16k(
                    explicit_system.clone(),
                    None,
                ))
            }
            #[cfg(not(windows))]
            {
                None
            }
        } else {
            None
        };

    let effective = config.effective_audio_input();
    gate.apply_config(&effective, false);
    gate.set_authorizations(
        true,
        config.audio.mic_mode != MicMode::Off,
        config.audio.system_audio,
    );
    // Typing-pause is a live input-state signal owned by the UI/delivery layer;
    // the uplink starts unpaused so Continuous mic frames are admitted until a
    // typing controller calls `set_typing_paused(true)` under `pause_while_typing`.
    gate.set_typing_paused(false);
    let (uplink_id, gate_rx) = gate.register_uplink();

    let controller = AudioUplinkController::default();
    let (update_tx, update_rx) = mpsc::unbounded_channel();
    controller.attach_update_sender(update_tx);
    let child_cancel = cancel.child_token();
    let task_controller = controller.clone();
    let task_cancel = child_cancel.clone();
    let task_transport = Arc::clone(&transport);
    let task_gate = Arc::clone(&gate);
    let task = tokio::spawn(async move {
        run_uplink_loop(
            task_transport,
            task_gate,
            config,
            mic_backend,
            deferred_mic_stream,
            mic_stream,
            mic_is_48k,
            explicit_system,
            system_stream,
            gate_rx,
            update_rx,
            task_controller,
            task_cancel,
            open_loopback,
        )
        .await;
    });

    Ok(AudioUplinkHandle {
        controller,
        gate,
        uplink_id,
        cancel: child_cancel,
        task: Some(task),
    })
}

struct UplinkLoopState {
    transport: Arc<dyn SkydiveRtcTransport>,
    gate: Arc<AudioDuplexGate>,
    config: SkydiveAudioUplinkConfig,
    controller: AudioUplinkController,
    resampler_mic: Resampler16kTo48k,
    resampler_system: Resampler16kTo48k,
    pending_mic: VecDeque<(u64, Vec<i16>)>,
    pending_system: VecDeque<(u64, Vec<i16>)>,
    min_tx_generation: u64,
    last_end_ms: u64,
}

impl UplinkLoopState {
    async fn handle_gate_command(&mut self, command: UplinkGateCommand) {
        self.min_tx_generation = self.min_tx_generation.max(command.tx_generation);
        self.resampler_mic.reset();
        self.resampler_system.reset();
        self.pending_mic.clear();
        self.pending_system.clear();
        match self.transport.send_event(AUDIO_CLEAR_FRAME.to_owned()).await {
            Ok(()) => self.controller.record_clear(),
            Err(error) => {
                tracing::warn!(%error, "Skydive uplink failed to send audio_clear");
            }
        }
        let _ = command.ack.send(());
    }

    async fn drain_gate_commands(
        &mut self,
        gate_rx: &mut mpsc::UnboundedReceiver<UplinkGateCommand>,
    ) {
        while let Ok(command) = gate_rx.try_recv() {
            self.handle_gate_command(command).await;
        }
    }

    fn queue_chunk(&mut self, source: UplinkAudioSource, is_48k: bool, pcm: Pcm) {
        if source == UplinkAudioSource::Microphone
            && self.config.audio.duplex.barge_in
            && self.gate.is_speech_active()
        {
            let peak = pcm
                .iter()
                .map(|sample| sample.unsigned_abs())
                .max()
                .unwrap_or(0);
            if peak >= self.config.barge_in_peak_threshold {
                let now_ms = self.config.clock.now_ms();
                let hold_ms = self.config.audio.duplex.mic_priority_hold_ms;
                self.gate.trigger_local_barge_in(now_ms, hold_ms);
            }
        }
        let generation = self.gate.tx_generation();
        let (resampler, pending) = match source {
            UplinkAudioSource::Microphone => (&mut self.resampler_mic, &mut self.pending_mic),
            UplinkAudioSource::SystemLoopback => {
                (&mut self.resampler_system, &mut self.pending_system)
            }
        };
        if is_48k {
            let mut frame = Vec::with_capacity(OPUS_FRAME_SAMPLES_48K);
            for sample in pcm {
                frame.push(sample);
                if frame.len() == OPUS_FRAME_SAMPLES_48K {
                    pending.push_back((generation, std::mem::take(&mut frame)));
                }
            }
        } else {
            resampler.push_16k(&pcm, |frame| pending.push_back((generation, frame)));
        }
    }

    async fn emit_pending(
        &mut self,
        source: UplinkAudioSource,
        gate_rx: &mut mpsc::UnboundedReceiver<UplinkGateCommand>,
    ) {
        loop {
            self.drain_gate_commands(gate_rx).await;
            let next = match source {
                UplinkAudioSource::Microphone => self.pending_mic.pop_front(),
                UplinkAudioSource::SystemLoopback => self.pending_system.pop_front(),
            };
            let Some((generation, frame)) = next else {
                break;
            };
            let now_ms = self.config.clock.now_ms();
            let end_ms = now_ms.max(self.last_end_ms);
            let start_ms = end_ms.saturating_sub(UPLINK_FRAME_DURATION_MS);
            self.last_end_ms = end_ms;
            self.controller.record_captured();
            if generation < self.min_tx_generation {
                self.controller.record_dropped();
                continue;
            }
            if !self.config.audio.pause_while_typing {
                self.gate.set_typing_paused(false);
            }
            match self.gate.admit_uplink_frame(
                source,
                generation,
                start_ms,
                end_ms,
                now_ms,
            ) {
                UplinkFrameDecision::Allow => {
                    if source == UplinkAudioSource::Microphone {
                        self.gate.record_capture_pcm(&frame);
                    }
                    match self.transport.push_audio_pcm16(frame).await {
                        Ok(()) => self.controller.record_sent(source),
                        Err(error) => {
                            tracing::warn!(%error, "Skydive uplink push_audio_pcm16 failed");
                        }
                    }
                }
                UplinkFrameDecision::Drop(_reason) => self.controller.record_dropped(),
            }
        }
    }

    async fn process_chunk(
        &mut self,
        source: UplinkAudioSource,
        is_48k: bool,
        pcm: Pcm,
        gate_rx: &mut mpsc::UnboundedReceiver<UplinkGateCommand>,
    ) {
        self.queue_chunk(source, is_48k, pcm);
        self.drain_gate_commands(gate_rx).await;
        self.emit_pending(source, gate_rx).await;
    }
}

type OpenResult = Result<CaptureStream, AudioError>;
type OpenFuture = futures::future::BoxFuture<'static, OpenResult>;

fn open_loopback(device: Option<String>) -> OpenFuture {
    #[cfg(windows)]
    {
        Box::pin(deskdive::audio::loopback::open_system_loopback_16k(device, None))
    }
    #[cfg(not(windows))]
    {
        let _ = device;
        Box::pin(async { Err(AudioError::Unavailable("system loopback requires Windows".into())) })
    }
}

async fn open_microphone(
    backend: Arc<dyn AudioBackend>,
    device: Option<String>,
    previous: Option<String>,
) -> OpenResult {
    let setup = backend.clone();
    let candidate = tokio::task::spawn_blocking(move || {
        setup.set_input_device(device)?;
        Ok::<_, AudioError>(setup.capture_16k())
    })
    .await
    .map_err(|err| AudioError::Capture(err.to_string()))?;
    // The backend opens asynchronously. A first packet (including silence) is the
    // readiness signal; keep that packet for the normal duplex admission path.
    let result = async {
        let mut stream = candidate?;
        let first = stream
            .next()
            .await
            .ok_or_else(|| AudioError::Capture("microphone stream closed before first frame".into()))??;
        Ok(futures::stream::once(std::future::ready(Ok(first)))
            .chain(stream)
            .boxed())
    }
    .await;
    if result.is_err() {
        tokio::task::spawn_blocking(move || backend.set_input_device(previous))
            .await
            .map_err(|err| AudioError::Capture(err.to_string()))??;
    }
    result
}

struct CaptureSource {
    kind: UplinkAudioSource,
    device: Option<String>,
    stream: Option<CaptureStream>,
}

impl CaptureSource {
    async fn next(&mut self) -> Option<Result<Pcm, AudioError>> {
        match &mut self.stream {
            Some(stream) => stream.next().await,
            None => std::future::pending().await,
        }
    }

    fn replace(&mut self, state: &mut UplinkLoopState, stream: Option<CaptureStream>) {
        self.stream = stream;
        state.controller.set_activity(self.kind, false);
        match self.kind {
            UplinkAudioSource::Microphone => {
                state.resampler_mic.reset();
                state.pending_mic.clear();
            }
            UplinkAudioSource::SystemLoopback => {
                state.resampler_system.reset();
                state.pending_system.clear();
            }
        }
    }

    fn apply(&mut self, state: &mut UplinkLoopState, device: Option<String>, result: OpenResult) -> Option<String> {
        match result {
            Ok(stream) => {
                self.replace(state, Some(stream));
                self.device = device;
                None
            }
            Err(err) => {
                let source = match self.kind {
                    UplinkAudioSource::Microphone => "麦克风",
                    UplinkAudioSource::SystemLoopback => "系统音频",
                };
                let actual = if self.stream.is_some() {
                    self.device.as_deref().unwrap_or("default")
                } else {
                    "未采集"
                };
                Some(format!(
                    "{source} '{}' 开流失败（{err}），当前：{actual}",
                    device.as_deref().unwrap_or("default")
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_uplink_loop(
    transport: Arc<dyn SkydiveRtcTransport>,
    gate: Arc<AudioDuplexGate>,
    config: SkydiveAudioUplinkConfig,
    mic_backend: Option<Arc<dyn AudioBackend>>,
    mut deferred_mic_stream: Option<CaptureStream>,
    mic_stream: Option<CaptureStream>,
    mic_is_48k: bool,
    explicit_system: Option<String>,
    system_stream: Option<CaptureStream>,
    mut gate_rx: mpsc::UnboundedReceiver<UplinkGateCommand>,
    mut update_rx: mpsc::UnboundedReceiver<AudioUplinkLiveUpdate>,
    controller: AudioUplinkController,
    cancel: CancellationToken,
    loopback: impl Fn(Option<String>) -> OpenFuture,
) {
    use UplinkAudioSource::{Microphone, SystemLoopback};
    let mut mic = CaptureSource {
        kind: Microphone,
        stream: mic_stream,
        device: explicit_device(&config.audio.mic_device),
    };
    let mut system = CaptureSource {
        kind: SystemLoopback,
        stream: system_stream,
        device: explicit_system,
    };
    let mut state = UplinkLoopState {
        last_end_ms: config.clock.now_ms(),
        min_tx_generation: gate.tx_generation(),
        transport,
        gate: gate.clone(),
        config,
        controller,
        resampler_mic: Resampler16kTo48k::new(),
        resampler_system: Resampler16kTo48k::new(),
        pending_mic: VecDeque::new(),
        pending_system: VecDeque::new(),
    };
    let mut reconcile = true;
    let mut opening = futures::stream::FuturesUnordered::new();
    let mut reply: Option<Option<tokio::sync::oneshot::Sender<Option<String>>>> = None;
    let mut warnings = Vec::new();
    loop {
        let auth_wait = gate.auth_notified();
        let want_mic = gate.is_raw_mic_uplink_allowed() && gate.mic_mode() != MicMode::Off;
        let want_sys = gate.is_system_audio_authorized();
        if reconcile {
            if !want_mic && mic.stream.is_some() {
                if mic_backend.is_none() {
                    deferred_mic_stream = mic.stream.take();
                }
                mic.replace(&mut state, None);
            }
            if !want_sys && system.stream.is_some() {
                system.replace(&mut state, None);
            }
            if opening.is_empty() {
                reconcile = false;
                let next_mic = explicit_device(&state.config.audio.mic_device);
                let next_sys = explicit_device(&state.config.audio.system_device);
                if want_mic && (mic.stream.is_none() || next_mic != mic.device) {
                    if let Some(backend) = &mic_backend {
                        let future = open_microphone(backend.clone(), next_mic.clone(), mic.device.clone());
                        opening.push(open_source(Microphone, next_mic, Box::pin(future)));
                    } else if next_mic.is_some() {
                        warnings.push("注入音源不支持切换麦克风设备".into());
                    } else if let Some(stream) = deferred_mic_stream.take() {
                        mic.replace(&mut state, Some(stream));
                    }
                }
                if want_sys && (system.stream.is_none() || next_sys != system.device) {
                    opening.push(open_source(SystemLoopback, next_sys.clone(), loopback(next_sys)));
                }
            }
        }
        if opening.is_empty() && (reply.is_some() || !warnings.is_empty()) {
            let warning = (!warnings.is_empty()).then(|| warnings.join("；"));
            warnings.clear();
            state.controller.set_rebind_warning(warning.clone());
            if let Some(Some(tx)) = reply.take() {
                let _ = tx.send(warning);
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(command) = gate_rx.recv() => state.handle_gate_command(command).await,
            Some(update) = update_rx.recv(), if opening.is_empty() => {
                reply = Some(update.reply);
                state.config.audio = update.audio;
                if let Some(threshold) = update.barge_in_peak_threshold {
                    state.config.barge_in_peak_threshold = threshold;
                }
                let effective = state.config.effective_audio_input();
                gate.apply_config(&effective, false);
                gate.set_authorizations(true, effective.mic_mode != MicMode::Off, effective.system_audio);
                reconcile = true;
            }
            () = auth_wait => reconcile = true,
            Some((kind, device, result)) = opening.next(), if !opening.is_empty() => {
                let warning = match kind {
                    Microphone if want_mic => mic.apply(&mut state, device, result),
                    SystemLoopback if want_sys => system.apply(&mut state, device, result),
                    _ => None,
                };
                if let Some(warning) = warning {
                    tracing::warn!(%warning);
                    warnings.push(warning);
                }
            }
            chunk = mic.next() => match chunk {
                Some(Ok(pcm)) => state.process_chunk(Microphone, mic_is_48k, pcm, &mut gate_rx).await,
                end => {
                    tracing::warn!(?end, "microphone capture ended");
                    mic.replace(&mut state, None);
                }
            },
            chunk = system.next() => match chunk {
                Some(Ok(pcm)) => state.process_chunk(SystemLoopback, false, pcm, &mut gate_rx).await,
                end => {
                    tracing::warn!(?end, "loopback capture ended");
                    system.replace(&mut state, None);
                }
            }
        }
    }
    state.controller.activity.send_replace(Default::default());
}

async fn open_source(
    kind: UplinkAudioSource,
    device: Option<String>,
    open: OpenFuture,
) -> (UplinkAudioSource, Option<String>, OpenResult) {
    (kind, device, open.await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_brain::skydive::transport::{
        RtcTrackSelection, TransportEvent, TransportFuture, TransportStats, VideoPixelFormat,
    };
    use futures::future::BoxFuture;

    struct Receiver(mpsc::UnboundedSender<Pcm>);
    impl SkydiveRtcTransport for Receiver {
        fn selection(&self) -> RtcTrackSelection {
            RtcTrackSelection::NativeRust
        }
        fn create_offer(&self) -> TransportFuture<'_, String> {
            unreachable!()
        }
        fn set_answer(&self, _: String) -> TransportFuture<'_, ()> {
            unreachable!()
        }
        fn send_event(&self, event: String) -> TransportFuture<'_, ()> {
            assert_eq!(event, AUDIO_CLEAR_FRAME);
            Box::pin(async { Ok(()) })
        }
        fn recv_event(&self) -> TransportFuture<'_, Option<TransportEvent>> {
            unreachable!()
        }
        fn push_video_rgb_or_i420(&self, _: VideoPixelFormat, _: u32, _: u32, _: Vec<u8>) -> TransportFuture<'_, ()> {
            unreachable!()
        }
        fn push_audio_pcm16(&self, pcm: Pcm) -> TransportFuture<'_, ()> {
            self.0.send(pcm).unwrap();
            Box::pin(async { Ok(()) })
        }
        fn request_keyframe(&self) -> TransportFuture<'_, ()> {
            unreachable!()
        }
        fn stats(&self) -> TransportFuture<'_, TransportStats> {
            unreachable!()
        }
        fn close(&self) -> TransportFuture<'_, ()> {
            unreachable!()
        }
    }

    fn input() -> (mpsc::UnboundedSender<Result<Pcm, AudioError>>, CaptureStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            tx,
            futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }).boxed(),
        )
    }

    struct Inputs {
        selected: Mutex<Option<String>>,
        opened: mpsc::UnboundedSender<mpsc::UnboundedSender<Result<Pcm, AudioError>>>,
    }
    impl AudioBackend for Inputs {
        fn set_input_device(&self, id: Option<String>) -> Result<(), AudioError> {
            if id.as_deref() == Some("missing") {
                return Err(AudioError::Unavailable("missing".into()));
            }
            *self.selected.lock().unwrap() = id;
            Ok(())
        }
        fn capture_16k(&self) -> CaptureStream {
            let (tx, rx) = input();
            self.opened.send(tx).unwrap();
            rx
        }
        fn play_24k(&self, _: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
            unreachable!()
        }
        fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
            unreachable!()
        }
        fn is_playing(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn w3c_hot_open_waits_keeps_old_source_and_tracks_second_source() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (frames, mut received) = mpsc::unbounded_channel();
            let (opened, mut opens) = mpsc::unbounded_channel();
            let backend = Arc::new(Inputs {
                selected: Mutex::new(Some("old".into())),
                opened,
            });
            let (old, old_stream) = input();
            let (loop_tx, loop_stream) = input();
            let loop_slot = Mutex::new(Some(loop_stream));
            let gate = AudioDuplexGate::new();
            let mut audio = EffectiveAudioInput::default();
            audio.mic_mode = MicMode::Continuous;
            audio.mic_device = "old".into();
            audio.system_audio = false;
            gate.apply_config(&audio, false);
            gate.set_authorizations(true, true, false);
            let (_, commands) = gate.register_uplink();
            let controller = AudioUplinkController::default();
            let (updates, update_rx) = mpsc::unbounded_channel();
            controller.attach_update_sender(updates);
            let mut live = controller.subscribe_activity();
            let cancel = CancellationToken::new();
            let task = tokio::spawn(run_uplink_loop(
                Arc::new(Receiver(frames)),
                gate,
                SkydiveAudioUplinkConfig::new(audio.clone()),
                Some(backend.clone()),
                None,
                Some(old_stream),
                false,
                None,
                None,
                commands,
                update_rx,
                controller.clone(),
                cancel.clone(),
                move |_| {
                    let stream = loop_slot.lock().unwrap().take().unwrap();
                    Box::pin(async move { Ok(stream) })
                },
            ));
            old.send(Ok(vec![700; 320])).unwrap();
            assert_eq!(received.recv().await.unwrap().len(), 960);
            live.wait_for(|s| s.microphone && !s.system).await.unwrap();
            audio.mic_device = "missing".into();
            assert!(
                controller
                    .apply_live_audio_config_sync(audio.clone(), None)
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("old")
            );
            audio.mic_device = "busy".into();
            let ctrl = controller.clone();
            let request = audio.clone();
            let busy = tokio::spawn(async move { ctrl.apply_live_audio_config_sync(request, None).await });
            let failing = opens.recv().await.unwrap();
            assert!(!busy.is_finished());
            old.send(Ok(vec![1010; 320])).unwrap();
            assert!(received.recv().await.unwrap().contains(&1010));
            failing.send(Err(AudioError::Capture("exclusive".into()))).unwrap();
            let warning = busy.await.unwrap().unwrap().unwrap();
            assert!(warning.contains("exclusive") && warning.contains("old"));
            assert_eq!(backend.selected.lock().unwrap().as_deref(), Some("old"));
            old.send(Ok(vec![2020; 320])).unwrap();
            assert!(received.recv().await.unwrap().contains(&2020));
            audio.mic_device = "valid".into();
            let ctrl = controller.clone();
            let request = audio.clone();
            let valid = tokio::spawn(async move { ctrl.apply_live_audio_config_sync(request, None).await });
            let next = opens.recv().await.unwrap();
            next.send(Ok(vec![3030; 320])).unwrap();
            assert_eq!(valid.await.unwrap().unwrap(), None);
            assert!(old.is_closed());
            assert!(received.recv().await.unwrap().contains(&3030));
            assert!(controller.last_rebind_warning().is_none());
            audio.system_audio = true;
            assert_eq!(
                controller
                    .apply_live_audio_config_sync(audio.clone(), None)
                    .await
                    .unwrap(),
                None
            );
            assert!(!live.borrow().system);
            loop_tx.send(Ok(vec![4040; 320])).unwrap();
            assert!(received.recv().await.unwrap().contains(&4040));
            live.wait_for(|s| s.microphone && s.system).await.unwrap();
            audio.system_audio = false;
            controller.apply_live_audio_config_sync(audio, None).await.unwrap();
            assert!(!live.borrow().system && live.borrow().microphone);
            assert!(loop_tx.is_closed());
            next.send(Err(AudioError::Capture("lost".into()))).unwrap();
            live.wait_for(|s| !s.microphone).await.unwrap();
            cancel.cancel();
            task.await.unwrap();
        })
        .await
        .unwrap();
    }
}
