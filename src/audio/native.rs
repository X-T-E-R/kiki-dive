//! CoreAudio and WASAPI use the device's native format. Conversion keeps the
//! model interface mono, signed, and independent of the hardware clock.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use tokio::sync::watch;

use super::{rate::Converter, *};
use crate::recording::audio::timestamp_ns;

#[cfg(target_os = "windows")]
#[path = "wasapi.rs"]
mod wasapi;

/// Enumerate CPAL input or output devices using CPAL 0.18's native stable [`cpal::DeviceId`].
pub(super) fn enumerate_devices(direction: AudioDeviceDirection) -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_id = match direction {
        AudioDeviceDirection::Input => host.default_input_device().and_then(|d| d.id().ok()),
        AudioDeviceDirection::Output => host.default_output_device().and_then(|d| d.id().ok()),
    };
    let devices = match direction {
        AudioDeviceDirection::Input => host.input_devices(),
        AudioDeviceDirection::Output => host.output_devices(),
    };
    let Ok(iter) = devices else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in iter {
        let Ok(dev_id) = dev.id() else {
            continue;
        };
        let name = dev
            .description()
            .map(|desc| desc.name().to_owned())
            .unwrap_or_else(|_| dev_id.to_string());
        let is_default = default_id.as_ref() == Some(&dev_id);
        out.push(AudioDeviceInfo {
            id: dev_id.to_string(),
            name,
            direction,
            is_default,
        });
    }
    out
}

/// Resolve an input or output CPAL device strictly by CPAL [`cpal::DeviceId`]
/// (or default when `explicit_id` is `None` / `"default"`). Never falls back to
/// the default device when an explicit ID is missing or wrong direction.
pub(super) fn resolve_cpal_device(
    direction: AudioDeviceDirection,
    explicit_id: Option<&str>,
) -> Result<Device, cpal::Error> {
    let host = cpal::default_host();
    let requested = explicit_id
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "default");
    match (direction, requested) {
        (AudioDeviceDirection::Input, None) => host
            .default_input_device()
            .ok_or_else(|| cpal::ErrorKind::DeviceNotAvailable.into()),
        (AudioDeviceDirection::Output, None) => host
            .default_output_device()
            .ok_or_else(|| cpal::ErrorKind::DeviceNotAvailable.into()),
        (direction, Some(raw_id)) => {
            let parsed: cpal::DeviceId = raw_id.parse().map_err(|_| {
                cpal::Error::with_message(
                    cpal::ErrorKind::DeviceNotAvailable,
                    format!("invalid audio device id '{raw_id}'"),
                )
            })?;
            let Some(dev) = host.device_by_id(&parsed) else {
                return Err(cpal::Error::with_message(
                    cpal::ErrorKind::DeviceNotAvailable,
                    format!("audio device '{raw_id}' not found"),
                ));
            };
            let supported = match direction {
                AudioDeviceDirection::Input => dev.supports_input(),
                AudioDeviceDirection::Output => dev.supports_output(),
            };
            if !supported {
                return Err(cpal::Error::with_message(
                    cpal::ErrorKind::DeviceNotAvailable,
                    format!("audio device '{raw_id}' does not support {direction:?}"),
                ));
            }
            Ok(dev)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
enum DeviceBinding {
    #[default]
    Default,
    Selected(String),
    Unavailable {
        requested: String,
        reason: String,
    },
}

#[derive(Default)]
struct KeyRegistry {
    first_audible: BTreeMap<(u64, u64), Arc<FirstAudibleSlot>>,
    key_states: BTreeMap<(u64, u64), KeyRenderState>,
}

impl KeyRegistry {
    fn slot_for(&self, key: Option<PlaybackKey>) -> Option<Arc<FirstAudibleSlot>> {
        let key = key?;
        self.first_audible
            .get(&(key.epoch.0, key.output_id.0))
            .cloned()
    }

    fn key_state(&mut self, key: Option<PlaybackKey>) -> Option<KeyRenderState> {
        let key = key?;
        if self.key_states.len() > 64 {
            self.key_states
                .retain(|_, st| st.pending_packets.load(Ordering::Acquire) > 0);
        }
        Some(
            self.key_states
                .entry((key.epoch.0, key.output_id.0))
                .or_default()
                .clone(),
        )
    }
}

#[derive(Default)]
pub(super) struct CpalAudio {
    output: Mutex<Output>,
    /// Lightweight, I/O-free key cancellation & first-audible registry.
    /// Kept strictly separate from `output` so synchronous E1 stop callbacks
    /// never contend with CPAL stream open/drop.
    key_registry: Mutex<KeyRegistry>,
    tap: Option<Arc<AudioTap>>,
    voice_state: Arc<Mutex<VoiceDeviceState>>,
    /// Lock-free emergency silence flag read inside the hardware output callback.
    atomic_silence: Arc<AtomicBool>,
    /// Lock-free epoch bumped on mute/flush so in-flight enqueue aborts before opening devices.
    output_epoch: AtomicU64,
    input_device: Arc<Mutex<DeviceBinding>>,
}

impl CpalAudio {
    pub(super) fn with_tap(tap: Option<Arc<AudioTap>>) -> Self {
        Self {
            output: Mutex::default(),
            key_registry: Mutex::default(),
            tap,
            voice_state: Arc::default(),
            atomic_silence: Arc::new(AtomicBool::new(false)),
            output_epoch: AtomicU64::new(0),
            input_device: Arc::new(Mutex::new(DeviceBinding::Default)),
        }
    }
}

#[derive(Default)]
struct Output {
    generation: u64,
    player: Option<Player>,
    cursor: Option<(PlaybackKey, Arc<AtomicUsize>)>,
    output_device: DeviceBinding,
}

#[derive(Clone)]
struct KeyRenderState {
    cancelled: Arc<AtomicBool>,
    pending_packets: Arc<AtomicUsize>,
}

impl Default for KeyRenderState {
    fn default() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            pending_packets: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl Output {
    // Each prompt/output pair owns its own counter. Queued packets from the
    // previous key can still play without advancing the new prompt's cursor.
    fn counter(&mut self, key: Option<PlaybackKey>) -> Option<Arc<AtomicUsize>> {
        if self.cursor.as_ref().map(|c| c.0) != key {
            self.cursor = key.map(|key| (key, Arc::default()));
        }
        self.cursor.as_ref().map(|c| c.1.clone())
    }
}

struct Packet {
    source: Pcm,
    rendered: Option<Arc<AtomicUsize>>,
    first_audible: Option<Arc<FirstAudibleSlot>>,
    cancelled: Option<Arc<AtomicBool>>,
    key_packets: Option<Arc<AtomicUsize>>,
}

struct Player {
    stream: Stream,
    tx: mpsc::Sender<Packet>,
    error: watch::Receiver<Option<String>>,
    progress: Arc<Progress>,
}

#[derive(Default)]
struct Progress {
    packets: AtomicUsize,
    drain_ns: AtomicU64,
}

fn unavailable(error: impl ToString) -> AudioError {
    AudioError::Unavailable(error.to_string())
}

// Both directions use the device's advertised sample format and layout.
macro_rules! build_stream {
    ($build:ident, $device:expr, $supported:expr, $($arg:expr),+) => {{
        let supported: cpal::SupportedStreamConfig = $supported;
        let config = supported.config();
        match supported.sample_format() {
            SampleFormat::F32 => $build::<f32>($device, config, $($arg),+),
            SampleFormat::F64 => $build::<f64>($device, config, $($arg),+),
            SampleFormat::I16 => $build::<i16>($device, config, $($arg),+),
            SampleFormat::I24 => $build::<cpal::I24>($device, config, $($arg),+),
            SampleFormat::I32 => $build::<i32>($device, config, $($arg),+),
            SampleFormat::U16 => $build::<u16>($device, config, $($arg),+),
            other => Err(cpal::Error::with_message(cpal::ErrorKind::UnsupportedConfig, other.to_string())),
        }
    }};
}

impl AudioBackend for CpalAudio {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>> {
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let tap = self.tap.clone();
        let binding = self
            .input_device
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match binding {
            DeviceBinding::Unavailable { requested, reason } => {
                let message = format!(
                    "configured input audio device '{requested}' is unavailable ({reason}); reselect in settings"
                );
                *self
                    .voice_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = VoiceDeviceState::Degraded {
                    reason: message.clone(),
                };
                let _ = tx.try_send(Err(AudioError::Unavailable(message)));
                return capture_stream(rx);
            }
            DeviceBinding::Selected(explicit) => {
                #[cfg(target_os = "windows")]
                {
                    let voice_state = self.voice_state.clone();
                    tokio::spawn(async move {
                        let (events, mut errors) = mpsc::channel(2);
                        let tx_err = tx.clone();
                        let open = tokio::task::spawn_blocking(move || {
                            microphone_with_device(
                                tx.clone(),
                                events,
                                tap,
                                false,
                                Some(explicit.as_str()),
                            )
                            .map(|stream| (stream, tx))
                        })
                        .await;
                        match open {
                            Ok(Ok((_stream, tx))) => {
                                // Like the default WASAPI supervisor, require the first packet.
                                // Consuming its Ok notification must not disable later errors.
                                let mut awaiting_packet = true;
                                let reason = loop {
                                    tokio::select! {
                                        _ = tx.closed() => return,
                                        event = errors.recv() => match event {
                                            Some(Ok(())) => {
                                                awaiting_packet = false;
                                                *voice_state.lock().unwrap_or_else(|e| e.into_inner()) = VoiceDeviceState::Healthy;
                                            }
                                            Some(Err(error)) => break error.to_string(),
                                            None => break "microphone stream closed".to_owned(),
                                        },
                                        _ = tokio::time::sleep(Duration::from_secs(2)), if awaiting_packet => {
                                            break "WASAPI microphone started but delivered no PCM".to_owned();
                                        }
                                    }
                                };
                                *voice_state.lock().unwrap_or_else(|e| e.into_inner()) =
                                    VoiceDeviceState::Degraded { reason: reason.clone() };
                                let _ = tx.send(Err(AudioError::Capture(reason))).await;
                            }
                            Ok(Err(error)) => {
                                let reason = error.to_string();
                                *voice_state.lock().unwrap_or_else(|e| e.into_inner()) =
                                    VoiceDeviceState::Degraded {
                                        reason: reason.clone(),
                                    };
                                let _ = tx_err.send(Err(unavailable(reason))).await;
                            }
                            Err(join_err) => {
                                let reason = join_err.to_string();
                                *voice_state.lock().unwrap_or_else(|e| e.into_inner()) =
                                    VoiceDeviceState::Degraded {
                                        reason: reason.clone(),
                                    };
                                let _ = tx_err.send(Err(unavailable(reason))).await;
                            }
                        }
                    });
                }
                #[cfg(target_os = "macos")]
                tokio::spawn(async move {
                    let (events, mut errors) = mpsc::channel(1);
                    let error = match microphone_with_device(
                        tx.clone(),
                        events,
                        tap,
                        Some(explicit.as_str()),
                    ) {
                        Err(error) => unavailable(error),
                        Ok(_stream) => tokio::select! {
                            _ = tx.closed() => return,
                            Some(Err(error)) = errors.recv() => AudioError::Capture(error.to_string()),
                        },
                    };
                    let _ = tx.send(Err(error)).await;
                });
            }
            DeviceBinding::Default => {
                #[cfg(target_os = "windows")]
                tokio::spawn(wasapi::capture(tx, tap, self.voice_state.clone()));
                #[cfg(target_os = "macos")]
                tokio::spawn(async move {
                    let (events, mut errors) = mpsc::channel(1);
                    let error = match microphone_with_device(tx.clone(), events, tap, None) {
                        Err(error) => unavailable(error),
                        Ok(_stream) => tokio::select! {
                            _ = tx.closed() => return,
                            Some(Err(error)) = errors.recv() => AudioError::Capture(error.to_string()),
                        },
                    };
                    let _ = tx.send(Err(error)).await;
                });
            }
        }
        capture_stream(rx)
    }

    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(None, pcm)
    }

    fn play_keyed_24k(&self, key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.enqueue(Some(key), pcm)
    }

    fn observe_first_audible(&self, key: PlaybackKey) -> Option<Arc<FirstAudibleSlot>> {
        let mut keys = self
            .key_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = keys
            .first_audible
            .entry((key.epoch.0, key.output_id.0))
            .or_insert_with(|| FirstAudibleSlot::new(key))
            .clone();
        Some(slot)
    }

    fn mute_immediately(&self) {
        // Lock-free atomic silence & epoch bump: never contends with output device open/drop mutex.
        self.atomic_silence.store(true, Ordering::Release);
        self.output_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn cancel_playback_key(&self, key: PlaybackKey) {
        // Touches only the lightweight in-memory key registry — NEVER `self.output`.
        let mut keys = self
            .key_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let id = (key.epoch.0, key.output_id.0);
        keys.first_audible.remove(&id);
        let state = keys.key_states.entry(id).or_default();
        state.cancelled.store(true, Ordering::Release);
    }

    fn set_output_device(&self, device_id: Option<String>) -> Result<(), AudioError> {
        let normalized = device_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "default");
        let next_binding = match normalized {
            None => DeviceBinding::Default,
            Some(explicit) => {
                match resolve_cpal_device(AudioDeviceDirection::Output, Some(explicit.as_str())) {
                    Ok(_) => DeviceBinding::Selected(explicit),
                    Err(err) => {
                        let reason = err.to_string();
                        let dropped = {
                            let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
                            output.output_device = DeviceBinding::Unavailable {
                                requested: explicit.clone(),
                                reason: reason.clone(),
                            };
                            output.generation += 1;
                            output.cursor = None;
                            output.player.take()
                        };
                        drop(dropped);
                        return Err(unavailable(format!(
                            "configured output audio device '{explicit}' unavailable ({reason}); reselect in settings"
                        )));
                    }
                }
            }
        };
        let dropped = {
            let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
            if output.output_device != next_binding {
                output.output_device = next_binding;
                output.generation += 1;
                output.cursor = None;
                output.player.take()
            } else {
                None
            }
        };
        if dropped.is_some() {
            let mut keys = self
                .key_registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            keys.first_audible.clear();
            keys.key_states.clear();
            drop(dropped);
        }
        Ok(())
    }

    fn set_input_device(&self, device_id: Option<String>) -> Result<(), AudioError> {
        let normalized = device_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && s != "default");
        match normalized {
            None => {
                *self
                    .input_device
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = DeviceBinding::Default;
                Ok(())
            }
            Some(explicit) => {
                match resolve_cpal_device(AudioDeviceDirection::Input, Some(explicit.as_str())) {
                    Ok(_) => {
                        *self
                            .input_device
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = DeviceBinding::Selected(explicit);
                        Ok(())
                    }
                    Err(err) => {
                        let reason = err.to_string();
                        let message = format!(
                            "configured input audio device '{explicit}' unavailable ({reason}); reselect in settings"
                        );
                        *self
                            .input_device
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = DeviceBinding::Unavailable {
                            requested: explicit,
                            reason: reason.clone(),
                        };
                        *self
                            .voice_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = VoiceDeviceState::Degraded {
                            reason: message.clone(),
                        };
                        Err(AudioError::Unavailable(message))
                    }
                }
            }
        }
    }

    fn playback_position(&self) -> Option<PlaybackPosition> {
        let output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let (key, samples) = output.cursor.as_ref()?;
        Some(PlaybackPosition {
            key: *key,
            samples: samples.load(Ordering::Acquire),
            precision: PlaybackPrecision::Confirmed,
        })
    }

    fn interrupted(&self, heard_prefix: PlaybackPosition) {
        {
            let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
            if output
                .cursor
                .as_ref()
                .is_some_and(|(key, _)| *key == heard_prefix.key)
            {
                output.cursor = None;
            }
        }
        self.key_registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first_audible
            .remove(&(heard_prefix.key.epoch.0, heard_prefix.key.output_id.0));
    }

    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>> {
        self.atomic_silence.store(true, Ordering::Release);
        self.output_epoch.fetch_add(1, Ordering::AcqRel);
        Box::pin(async {
            {
                let mut keys = self
                    .key_registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                keys.first_audible.clear();
                for st in keys.key_states.values() {
                    st.cancelled.store(true, Ordering::Release);
                    st.pending_packets.store(0, Ordering::Release);
                }
                keys.key_states.clear();
            }
            let dropped = {
                let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
                output.generation += 1;
                output.cursor = None;
                // Take the stream out before dropping so CPAL stream teardown
                // never holds `self.output`.
                output.player.take()
            };
            drop(dropped);
            self.atomic_silence.store(false, Ordering::Release);
            Ok(())
        })
    }

    fn is_playing(&self) -> bool {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .player
            .as_ref()
            .is_some_and(|player| {
                player.error.borrow().is_none()
                    && (player.progress.packets.load(Ordering::Acquire) != 0
                        || player.stream.now().as_nanos()
                            < u128::from(player.progress.drain_ns.load(Ordering::Acquire)))
            })
    }

    fn is_playing_key(&self, key: PlaybackKey) -> bool {
        let id = (key.epoch.0, key.output_id.0);
        {
            let keys = self
                .key_registry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(st) = keys.key_states.get(&id) {
                if st.cancelled.load(Ordering::Acquire) {
                    return false;
                }
                if st.pending_packets.load(Ordering::Acquire) > 0 {
                    return true;
                }
            }
        }
        let output = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let Some(player) = output.player.as_ref() else {
            return false;
        };
        if player.error.borrow().is_some() {
            return false;
        }
        // Only check hardware drain window if this key is still the active cursor.
        output
            .cursor
            .as_ref()
            .is_some_and(|(cur_key, _)| *cur_key == key)
            && player.stream.now().as_nanos()
                < u128::from(player.progress.drain_ns.load(Ordering::Acquire))
    }

    fn voice_device_state(&self) -> VoiceDeviceState {
        self.voice_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl CpalAudio {
    fn enqueue(&self, key: Option<PlaybackKey>, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        let entered_epoch = self.output_epoch.load(Ordering::Acquire);
        let generation = self
            .output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation;
        Box::pin(async move {
            if pcm.is_empty() || self.output_epoch.load(Ordering::Acquire) != entered_epoch {
                return Ok(());
            }
            let (first_audible, key_state) = {
                let mut keys = self
                    .key_registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let key_state = keys.key_state(key);
                if key_state
                    .as_ref()
                    .is_some_and(|st| st.cancelled.load(Ordering::Acquire))
                {
                    return Ok(());
                }
                (keys.slot_for(key), key_state)
            };
            let (tx, progress, mut error, rendered) = {
                let mut output = self.output.lock().unwrap_or_else(|e| e.into_inner());
                if generation != output.generation
                    || self.output_epoch.load(Ordering::Acquire) != entered_epoch
                {
                    return Ok(());
                }
                if key_state
                    .as_ref()
                    .is_some_and(|st| st.cancelled.load(Ordering::Acquire))
                {
                    return Ok(());
                }
                let explicit_out = match &output.output_device {
                    DeviceBinding::Default => None,
                    DeviceBinding::Selected(id) => Some(id.as_str()),
                    DeviceBinding::Unavailable { requested, reason } => {
                        return Err(unavailable(format!(
                            "configured output audio device '{requested}' unavailable ({reason}); reselect in settings"
                        )));
                    }
                };
                self.atomic_silence.store(false, Ordering::Release);
                if output.player.is_none() {
                    output.player = Some(Player::open(
                        self.tap.clone(),
                        explicit_out,
                        Arc::clone(&self.atomic_silence),
                    )?);
                }
                let rendered = output.counter(key);
                let player = output.player.as_ref().unwrap();
                (
                    player.tx.clone(),
                    player.progress.clone(),
                    player.error.clone(),
                    rendered,
                )
            };
            for packet in pcm.chunks(480) {
                if key_state
                    .as_ref()
                    .is_some_and(|st| st.cancelled.load(Ordering::Acquire))
                {
                    return Ok(());
                }
                tokio::select! {
                    biased;
                    failure = error.wait_for(Option::is_some) => {
                        // The error sender and data receiver close together on flush.
                        return match failure {
                            Ok(message) => Err(AudioError::Playback(message.clone().unwrap())),
                            Err(_) => Ok(()),
                        };
                    }
                    slot = tx.reserve() => {
                        let Ok(slot) = slot else { return Ok(()) };
                        if key_state
                            .as_ref()
                            .is_some_and(|st| st.cancelled.load(Ordering::Acquire))
                        {
                            return Ok(());
                        }
                        progress.packets.fetch_add(1, Ordering::Release);
                        let (cancelled, key_packets) = match &key_state {
                            Some(st) => {
                                st.pending_packets.fetch_add(1, Ordering::Release);
                                (
                                    Some(Arc::clone(&st.cancelled)),
                                    Some(Arc::clone(&st.pending_packets)),
                                )
                            }
                            None => (None, None),
                        };
                        slot.send(Packet {
                            source: packet.to_vec(),
                            rendered: rendered.clone(),
                            first_audible: first_audible.clone(),
                            cancelled,
                            key_packets,
                        });
                    }
                }
            }
            Ok(())
        })
    }
}

// A single readiness notification for WASAPI, followed by any terminal error.
type CaptureEvent = Result<(), cpal::Error>;

fn microphone(
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    events: mpsc::Sender<CaptureEvent>,
    tap: Option<Arc<AudioTap>>,
    #[cfg(target_os = "windows")] stalled: bool,
) -> Result<Stream, cpal::Error> {
    microphone_with_device(
        tx,
        events,
        tap,
        #[cfg(target_os = "windows")]
        stalled,
        None,
    )
}

fn microphone_with_device(
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    events: mpsc::Sender<CaptureEvent>,
    tap: Option<Arc<AudioTap>>,
    #[cfg(target_os = "windows")] stalled: bool,
    device_id: Option<&str>,
) -> Result<Stream, cpal::Error> {
    let device = resolve_cpal_device(AudioDeviceDirection::Input, device_id)?;
    let open = |supported| {
        let stream = build_stream!(
            input,
            &device,
            supported,
            tx.clone(),
            events.clone(),
            tap.clone()
        )?;
        if tx.is_closed() {
            return Err(cpal::ErrorKind::DeviceNotAvailable.into());
        }
        stream.play()?;
        Ok(stream)
    };
    #[cfg(target_os = "windows")]
    return wasapi::negotiate(
        device.default_input_config(),
        || device.supported_input_configs(),
        stalled,
        open,
    );
    #[cfg(target_os = "macos")]
    open(device.default_input_config()?)
}

fn input<T: SizedSample>(
    device: &Device,
    config: StreamConfig,
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    events: mpsc::Sender<CaptureEvent>,
    tap: Option<Arc<AudioTap>>,
) -> Result<Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let ready = cfg!(target_os = "windows").then(|| events.clone());
    device.build_input_stream(
        config,
        capture_callback::<T>(config, tx, ready, tap),
        move |error| report_capture_error(error, &events),
        None,
    )
}

fn capture_callback<T: SizedSample>(
    config: StreamConfig,
    tx: mpsc::Sender<Result<Pcm, AudioError>>,
    mut ready: Option<mpsc::Sender<CaptureEvent>>,
    tap: Option<Arc<AudioTap>>,
) -> impl FnMut(&[T], &cpal::InputCallbackInfo) + Send + 'static
where
    f32: FromSample<T>,
{
    let mut resample = Converter::new(config.sample_rate, TAP_MIC_RATE_HZ);
    let mut packet = Vec::with_capacity(CAPTURE_SAMPLES);
    let channels = usize::from(config.channels);
    move |data: &[T], info| {
        let observer = tap.as_ref().filter(|tap| tap.is_active());
        let mut start_ns = observer.map_or(0, |_| {
            let time = info.timestamp();
            let latency = time.callback.duration_since(time.capture);
            timestamp_ns().saturating_sub(latency.as_nanos() as u64 + packet.len() as u64 * 62_500)
        });
        for frame in data.chunks_exact(channels) {
            let mono = frame.iter().map(|&s| f32::from_sample(s)).sum::<f32>() / channels as f32;
            resample.push(mono, |sample| {
                packet.push(i16::from_sample(sample));
                if packet.len() == CAPTURE_SAMPLES {
                    // Never block the hardware callback on a slow consumer.
                    let complete =
                        std::mem::replace(&mut packet, Vec::with_capacity(CAPTURE_SAMPLES));
                    if let Some(tap) = observer {
                        tap.try_push_mic(start_ns, &complete);
                        start_ns += 20_000_000;
                    }
                    let _ = tx.try_send(Ok(complete));
                    if let Some(ready) = ready.take() {
                        let _ = ready.try_send(Ok(()));
                    }
                }
            });
        }
    }
}

fn report_capture_error(error: cpal::Error, events: &mpsc::Sender<CaptureEvent>) {
    if error.kind() != cpal::ErrorKind::Xrun {
        let _ = events.try_send(Err(error));
    }
}

impl Player {
    fn open(
        tap: Option<Arc<AudioTap>>,
        device_id: Option<&str>,
        atomic_silence: Arc<AtomicBool>,
    ) -> Result<Self, AudioError> {
        let device = resolve_cpal_device(AudioDeviceDirection::Output, device_id)
            .map_err(unavailable)?;
        let (tx, rx) = mpsc::channel(QUEUE_DEPTH);
        let (failed, error) = watch::channel(None);
        let progress = Arc::new(Progress::default());
        let stream = build_stream!(
            output,
            &device,
            device.default_output_config().map_err(unavailable)?,
            rx,
            failed,
            progress.clone(),
            tap,
            atomic_silence
        )
        .map_err(unavailable)?;
        stream.play().map_err(unavailable)?;
        Ok(Self {
            stream,
            tx,
            error,
            progress,
        })
    }
}

fn output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    rx: mpsc::Receiver<Packet>,
    failed: watch::Sender<Option<String>>,
    progress: Arc<Progress>,
    tap: Option<Arc<AudioTap>>,
    atomic_silence: Arc<AtomicBool>,
) -> Result<Stream, cpal::Error> {
    device.build_output_stream(
        config,
        renderer::<T>(config, rx, progress, tap, atomic_silence),
        move |error| {
            let _ = failed.send(Some(error.to_string()));
        },
        None,
    )
}

fn renderer<T: SizedSample + FromSample<f32>>(
    config: StreamConfig,
    mut rx: mpsc::Receiver<Packet>,
    progress: Arc<Progress>,
    tap: Option<Arc<AudioTap>>,
    atomic_silence: Arc<AtomicBool>,
) -> impl FnMut(&mut [T], &cpal::OutputCallbackInfo) + Send + 'static {
    let mut resample = Converter::new(TAP_PLAYBACK_RATE_HZ, config.sample_rate);
    let mut samples =
        VecDeque::with_capacity(config.sample_rate.div_ceil(TAP_PLAYBACK_RATE_HZ) as usize);
    let mut current: Option<Packet> = None;
    let mut offset = 0;
    let mut tapped = [0i16; 480];
    let sample_rate_f64 = f64::from(config.sample_rate.max(1));
    move |data, info| {
        if atomic_silence.load(Ordering::Acquire) {
            data.fill(T::EQUILIBRIUM);
            return;
        }
        let mut played = 0u32;
        let mut completed = 0;
        let observer = tap.as_ref().filter(|tap| tap.is_active());
        let mut count = 0;
        let time = info.timestamp();
        let base_playback_ns =
            timestamp_ns() + time.playback.duration_since(time.callback).as_nanos() as u64;
        let mut start_ns = base_playback_ns;
        // Consume just enough 24 kHz input for this output buffer. A partial
        // packet stays in the callback until the next device request.
        'frames: for (frame_idx, frame) in data
            .chunks_exact_mut(usize::from(config.channels))
            .enumerate()
        {
            while samples.is_empty() {
                if current.is_none() {
                    loop {
                        let Ok(next_pkt) = rx.try_recv() else {
                            break;
                        };
                        if next_pkt
                            .cancelled
                            .as_ref()
                            .is_some_and(|c| c.load(Ordering::Acquire))
                        {
                            // Cancelled before render: zero non-silent samples and never fire first_audible.
                            if let Some(kp) = &next_pkt.key_packets {
                                kp.fetch_sub(1, Ordering::Release);
                            }
                            completed += 1;
                            continue;
                        }
                        current = Some(next_pkt);
                        break;
                    }
                }
                let Some(packet) = current.as_mut() else {
                    break 'frames;
                };
                if packet
                    .cancelled
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Acquire))
                {
                    if let Some(kp) = &packet.key_packets {
                        kp.fetch_sub(1, Ordering::Release);
                    }
                    offset = 0;
                    current = None;
                    completed += 1;
                    continue;
                }
                let sample = packet.source[offset];
                offset += 1;
                if sample.saturating_abs() >= AUDIBLE_SAMPLE_THRESHOLD {
                    if let Some(slot) = &packet.first_audible {
                        let frame_offset_ns =
                            ((frame_idx as f64 / sample_rate_f64) * 1_000_000_000.0) as u64;
                        slot.notify_audible(
                            base_playback_ns.saturating_add(frame_offset_ns),
                            PlaybackPrecision::Confirmed,
                        );
                    }
                }
                resample.push(f32::from_sample(sample), |s| samples.push_back(s));
                if let Some(rendered) = &packet.rendered {
                    rendered.fetch_add(1, Ordering::Release);
                }
                if let Some(tap) = observer {
                    tapped[count] = sample;
                    count += 1;
                    if count == tapped.len() {
                        tap.try_push_playback(start_ns, &tapped);
                        count = 0;
                        start_ns += 20_000_000;
                    }
                }
                if offset == packet.source.len() {
                    if let Some(kp) = &packet.key_packets {
                        kp.fetch_sub(1, Ordering::Release);
                    }
                    offset = 0;
                    current = None;
                    if samples.is_empty() {
                        completed += 1;
                    }
                }
            }
            frame.fill(T::from_sample(samples.pop_front().unwrap()));
            played += 1;
            if samples.is_empty() && current.is_none() {
                completed += 1;
            }
        }
        if let Some(tap) = observer
            && count != 0
        {
            tap.try_push_playback(start_ns, &tapped[..count]);
        }
        if played > 0 {
            let duration =
                Duration::from_secs_f64(f64::from(played) / f64::from(config.sample_rate));
            let end = info.timestamp().playback + duration;
            progress
                .drain_ns
                .store(end.as_nanos() as u64, Ordering::Release);
        }
        if completed > 0 {
            progress.packets.fetch_sub(completed, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_channel_capture_downmixes_split_buffers_into_one_mono_packet() {
        let (tx, mut packets) = mpsc::channel(1);
        let tap = AudioTap::new();
        let frames = tap.subscribe(1);
        let (notify, mut events) = mpsc::channel(1);
        let config = StreamConfig {
            channels: 4,
            sample_rate: 48_000,
            buffer_size: cpal::BufferSize::Default,
        };
        let info = cpal::InputCallbackInfo::new(cpal::InputStreamTimestamp {
            capture: cpal::StreamInstant::ZERO,
            callback: cpal::StreamInstant::ZERO,
        });
        let mut input = capture_callback(config, tx, Some(notify), Some(tap));
        let samples = [1_000i16, 2_000, 3_000, 4_000].repeat(960);
        let (first, last) = samples.split_at(191 * usize::from(config.channels));
        input(first, &info);
        assert!(events.try_recv().is_err());
        input(last, &info);
        assert_eq!(events.try_recv(), Ok(Ok(())));
        let packet = packets.try_recv().unwrap().unwrap();
        assert_eq!(packet, [2_500; 320]);
        assert_eq!(frames.try_recv().unwrap().samples, packet);
    }

    #[test]
    fn cursor_counts_consumed_source_samples_and_isolates_prompt_epochs() {
        use crate::models::{OutputId, brain::history::EpochId};

        let tap = AudioTap::new();
        let frames = tap.subscribe(4);
        let audio = CpalAudio::with_tap(Some(tap.clone()));
        let key = PlaybackKey {
            epoch: EpochId(1),
            output_id: OutputId(7),
        };
        let progress = Arc::new(Progress::default());
        progress.packets.store(1, Ordering::Release);
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(Packet {
            source: vec![1, 2, 3, 4],
            rendered: audio.output.lock().unwrap().counter(Some(key)),
            first_audible: None,
            cancelled: None,
            key_packets: None,
        })
        .unwrap();
        let mut render = renderer::<i16>(
            StreamConfig {
                channels: 2,
                sample_rate: 48_000,
                buffer_size: cpal::BufferSize::Default,
            },
            rx,
            progress.clone(),
            Some(tap),
            Arc::new(AtomicBool::new(false)),
        );
        let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::ZERO,
        });
        assert_eq!(audio.playback_position().unwrap().samples, 0);
        render(&mut [0; 8], &info);
        let heard = audio.playback_position().unwrap();
        assert_eq!(
            heard,
            PlaybackPosition {
                key,
                samples: 2,
                precision: PlaybackPrecision::Confirmed
            }
        );
        assert_eq!(frames.try_recv().unwrap().samples, [1, 2]);
        let next = PlaybackKey {
            epoch: EpochId(2),
            ..key
        };
        audio.output.lock().unwrap().counter(Some(next));
        audio.interrupted(heard);
        render(&mut [0; 8], &info);
        assert_eq!(frames.try_recv().unwrap().samples, [3, 4]);
        assert_eq!(progress.packets.load(Ordering::Acquire), 0);
        let current = audio.playback_position().unwrap();
        assert_eq!((current.key, current.samples), (next, 0));
        audio.interrupted(current);
        assert!(audio.playback_position().is_none());
    }

    #[test]
    fn first_audible_skips_leading_silence_and_fires_once_on_audible_sample() {
        use crate::models::{OutputId, brain::history::EpochId};

        let key = PlaybackKey {
            epoch: EpochId(3),
            output_id: OutputId(9),
        };
        let slot = FirstAudibleSlot::new(key);
        let progress = Arc::new(Progress::default());
        progress.packets.store(2, Ordering::Release);
        let (tx, rx) = mpsc::channel(2);
        // First packet is pure silence (zeros & sub-threshold noise) -> must NOT trigger.
        tx.try_send(Packet {
            source: vec![0, 2, -3, 0],
            rendered: None,
            first_audible: Some(Arc::clone(&slot)),
            cancelled: None,
            key_packets: None,
        })
        .unwrap();
        // Second packet has an audible sample -> MUST trigger once.
        tx.try_send(Packet {
            source: vec![0, 500, 1200, 800],
            rendered: None,
            first_audible: Some(Arc::clone(&slot)),
            cancelled: None,
            key_packets: None,
        })
        .unwrap();

        let mut render = renderer::<i16>(
            StreamConfig {
                channels: 2,
                sample_rate: 24_000,
                buffer_size: cpal::BufferSize::Default,
            },
            rx,
            progress,
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
            callback: cpal::StreamInstant::ZERO,
            playback: cpal::StreamInstant::ZERO,
        });

        // Render first 4 frames (silent packet): must not fire.
        render(&mut [0; 8], &info);
        assert!(slot.try_read().is_none());

        // Render next 4 frames (audible packet): fires with Confirmed precision.
        render(&mut [0; 8], &info);
        let first = slot.try_read().expect("first audible fired");
        assert_eq!(first.key, key);
        assert_eq!(first.precision, PlaybackPrecision::Confirmed);
    }

    #[test]
    fn capture_ignores_xruns_and_reports_device_loss() {
        let (failed, mut errors) = mpsc::channel(1);

        report_capture_error(cpal::ErrorKind::Xrun.into(), &failed);
        assert_eq!(
            errors.try_recv().unwrap_err(),
            mpsc::error::TryRecvError::Empty
        );

        let error = cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable);
        report_capture_error(error.clone(), &failed);
        assert_eq!(errors.try_recv(), Ok(Err(error)));
    }

    #[tokio::test]
    async fn missing_explicit_input_device_locks_unavailable_and_never_falls_back_to_default() {
        use futures::StreamExt;

        let audio = CpalAudio::with_tap(None);
        let err = audio
            .set_input_device(Some("nonexistent-explicit-mic-id-r2".into()))
            .unwrap_err();
        assert!(matches!(err, AudioError::Unavailable(_)));

        // Subsequent capture MUST fail closed instead of silently opening default mic.
        let mut stream = audio.capture_16k();
        let first = stream
            .next()
            .await
            .expect("capture stream yields explicit unavailability error");
        assert!(
            matches!(first, Err(AudioError::Unavailable(ref msg)) if msg.contains("nonexistent-explicit-mic-id-r2")),
            "expected Unavailable mentioning missing device, got {first:?}"
        );

        // Selecting explicit "default" explicitly clears the unavailable lock.
        audio
            .set_input_device(Some("default".into()))
            .expect("selecting default resets binding");
        assert_eq!(
            *audio.input_device.lock().unwrap(),
            DeviceBinding::Default
        );
    }

    #[test]
    fn mute_and_cancel_key_never_block_on_output_device_lock() {
        use crate::models::{OutputId, brain::history::EpochId};

        let audio = CpalAudio::with_tap(None);
        let key = PlaybackKey {
            epoch: EpochId(9),
            output_id: OutputId(42),
        };
        let _slot = audio.observe_first_audible(key);

        // Simulate an active Player::open holding `self.output` while synchronous
        // E1 stop fires `mute_immediately()` + `cancel_playback_key(key)`.
        let _output_guard = audio.output.lock().unwrap();
        let prev_epoch = audio.output_epoch.load(Ordering::Acquire);
        audio.mute_immediately();
        audio.cancel_playback_key(key);

        assert!(audio.atomic_silence.load(Ordering::Acquire));
        assert!(audio.output_epoch.load(Ordering::Acquire) > prev_epoch);
        let keys = audio.key_registry.lock().unwrap();
        assert!(keys.first_audible.get(&(9, 42)).is_none());
        assert!(keys.key_states.get(&(9, 42)).unwrap().cancelled.load(Ordering::Acquire));
    }
}
