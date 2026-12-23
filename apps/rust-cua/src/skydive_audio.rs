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
use std::sync::atomic::{AtomicU64, Ordering};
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
/// Absolute PCM peak threshold for local near-end barge-in detection.
pub const LOCAL_BARGE_IN_PEAK_THRESHOLD: i16 = 3_000;
/// Hold window applied when local near-end voice triggers barge-in.
pub const LOCAL_BARGE_IN_HOLD_MS: u64 = 500;

/// Retry-free configuration for one Skydive audio uplink.
#[derive(Clone)]
pub struct SkydiveAudioUplinkConfig {
    pub session_id: String,
    /// Resolved effective audio input (mic/system mode, devices, typing pause,
    /// duplex barge-in and echo/gate timing) from the canonical config resolver.
    pub audio: EffectiveAudioInput,
    pub clock: Arc<dyn DeliveryClock>,
}

impl Default for SkydiveAudioUplinkConfig {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            audio: EffectiveAudioInput::default(),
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

type InjectedStream = Arc<Mutex<Option<BoxStream<'static, Result<Pcm, AudioError>>>>>;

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

/// Live counters for one uplink task.
#[derive(Clone, Default)]
pub struct AudioUplinkController {
    frames_captured: Arc<AtomicU64>,
    frames_sent: Arc<AtomicU64>,
    frames_dropped: Arc<AtomicU64>,
    audio_clears_sent: Arc<AtomicU64>,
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

    fn record_captured(&self) {
        self.frames_captured.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sent(&self) {
        self.frames_sent.fetch_add(1, Ordering::Relaxed);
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
            task_controller,
            task_cancel,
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

fn spawn_source_pump(
    mut stream: BoxStream<'static, Result<Pcm, AudioError>>,
    cancel: CancellationToken,
) -> (
    mpsc::UnboundedReceiver<Result<Pcm, AudioError>>,
    JoinHandle<()>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                item = stream.next() => match item {
                    Some(chunk) => {
                        if tx.send(chunk).is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    });
    (rx, task)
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
            if peak >= LOCAL_BARGE_IN_PEAK_THRESHOLD.unsigned_abs() {
                let now_ms = self.config.clock.now_ms();
                self.gate.trigger_local_barge_in(now_ms, LOCAL_BARGE_IN_HOLD_MS);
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
                        Ok(()) => self.controller.record_sent(),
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
        chunk: Result<Pcm, AudioError>,
        gate_rx: &mut mpsc::UnboundedReceiver<UplinkGateCommand>,
    ) {
        match chunk {
            Ok(pcm) => self.queue_chunk(source, is_48k, pcm),
            Err(error) => {
                tracing::warn!(%error, "Skydive uplink capture error");
                return;
            }
        }
        self.drain_gate_commands(gate_rx).await;
        self.emit_pending(source, gate_rx).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_uplink_loop(
    transport: Arc<dyn SkydiveRtcTransport>,
    gate: Arc<AudioDuplexGate>,
    config: SkydiveAudioUplinkConfig,
    mic_backend: Option<Arc<dyn AudioBackend>>,
    mut deferred_mic_stream: Option<BoxStream<'static, Result<Pcm, AudioError>>>,
    mic_stream: Option<BoxStream<'static, Result<Pcm, AudioError>>>,
    mic_is_48k: bool,
    explicit_system: Option<String>,
    system_stream: Option<BoxStream<'static, Result<Pcm, AudioError>>>,
    mut gate_rx: mpsc::UnboundedReceiver<UplinkGateCommand>,
    controller: AudioUplinkController,
    cancel: CancellationToken,
) {
    #[cfg(not(windows))]
    let _ = &explicit_system;
    let pump_cancel = cancel.child_token();
    let (mut mic_rx, mut mic_keepalive, mut mic_pump) = match mic_stream {
        Some(stream) => {
            let (rx, task) = spawn_source_pump(stream, pump_cancel.clone());
            (rx, None, Some(task))
        }
        None => {
            let (tx, rx) = mpsc::unbounded_channel();
            (rx, Some(tx), None)
        }
    };
    let (mut system_rx, mut system_keepalive, mut system_pump) = match system_stream {
        Some(stream) => {
            let (rx, task) = spawn_source_pump(stream, pump_cancel.clone());
            (rx, None, Some(task))
        }
        None => {
            let (tx, rx) = mpsc::unbounded_channel();
            (rx, Some(tx), None)
        }
    };
    let mut state = UplinkLoopState {
        last_end_ms: config.clock.now_ms(),
        min_tx_generation: gate.tx_generation(),
        transport,
        gate,
        config,
        controller,
        resampler_mic: Resampler16kTo48k::new(),
        resampler_system: Resampler16kTo48k::new(),
        pending_mic: VecDeque::new(),
        pending_system: VecDeque::new(),
    };
    let gate_for_notify = Arc::clone(&state.gate);
    loop {
        let auth_wait = gate_for_notify.auth_notified();
        tokio::pin!(auth_wait);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            Some(command) = gate_rx.recv() => {
                state.handle_gate_command(command).await;
            }
            () = &mut auth_wait => {
                // Dynamically open/close capture pumps when mic mode or system audio
                // authorization toggles mid-session (e.g., started with MicMode::Off
                // and later switched to Continuous/Ptt).
                let want_mic = state.gate.is_raw_mic_uplink_allowed()
                    && state.gate.mic_mode() != MicMode::Off;
                if want_mic && mic_pump.is_none() {
                    let stream = if let Some(backend) = mic_backend.as_ref() {
                        Some(backend.capture_16k())
                    } else {
                        deferred_mic_stream.take()
                    };
                    if let Some(stream) = stream {
                        let (rx, task) = spawn_source_pump(stream, pump_cancel.clone());
                        mic_rx = rx;
                        mic_keepalive = None;
                        mic_pump = Some(task);
                    }
                } else if !want_mic && mic_pump.is_some() && mic_backend.is_some() {
                    if let Some(task) = mic_pump.take() {
                        task.abort();
                    }
                    let (tx, rx) = mpsc::unbounded_channel();
                    mic_rx = rx;
                    mic_keepalive = Some(tx);
                    state.resampler_mic.reset();
                    state.pending_mic.clear();
                }

                #[cfg(windows)]
                {
                    let want_sys = state.gate.is_system_audio_authorized();
                    if want_sys && system_pump.is_none() {
                        let stream = deskdive::audio::loopback::capture_system_loopback_16k(
                            explicit_system.clone(),
                            None,
                        );
                        let (rx, task) = spawn_source_pump(stream, pump_cancel.clone());
                        system_rx = rx;
                        system_keepalive = None;
                        system_pump = Some(task);
                    } else if !want_sys && system_pump.is_some() {
                        if let Some(task) = system_pump.take() {
                            task.abort();
                        }
                        let (tx, rx) = mpsc::unbounded_channel();
                        system_rx = rx;
                        system_keepalive = Some(tx);
                        state.resampler_system.reset();
                        state.pending_system.clear();
                    }
                }
            }
            // Mic priority: when both sources have queued chunks in one tick,
            // biased select always processes the microphone chunk first and each
            // iteration drains exactly one source chunk.
            Some(chunk) = mic_rx.recv() => {
                state
                    .process_chunk(
                        UplinkAudioSource::Microphone,
                        mic_is_48k,
                        chunk,
                        &mut gate_rx,
                    )
                    .await;
            }
            Some(chunk) = system_rx.recv() => {
                state
                    .process_chunk(UplinkAudioSource::SystemLoopback, false, chunk, &mut gate_rx)
                    .await;
            }
        }
    }
    drop(mic_keepalive);
    drop(system_keepalive);
    if let Some(task) = mic_pump {
        task.abort();
    }
    if let Some(task) = system_pump {
        task.abort();
    }
    pump_cancel.cancel();
}
