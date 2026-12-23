use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use futures::{future::BoxFuture, stream::BoxStream};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::{Notify, mpsc};

use crate::models::{PlaybackKey, PlaybackPrecision};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::LinuxAudio;

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod native;
pub mod duplex;
#[cfg(target_os = "windows")]
pub mod loopback;
pub mod rate;
pub mod tap;

mod mock;
pub use duplex::{
    AudioDuplexGate, AudioDuplexTelemetry, FrameDropReason, GateCloseReason, GateDeniedReason,
    PlaybackStopReason, SpeechGateLease, UplinkAudioSource, UplinkFrameDecision, UplinkGateCommand,
};
pub use mock::MockAudio;
pub use rate::{OPUS_FRAME_SAMPLES_48K, Resampler16kTo48k, resample_mono_to_24k};
pub use tap::{AudioTap, AudioTapFrame, TAP_MIC_RATE_HZ, TAP_PLAYBACK_RATE_HZ, TapSource};

/// Minimum absolute PCM16 sample amplitude counted as an audible sample.
/// Pre-fill zeros and stream-leading silence below this threshold do not fire
/// the first-audible-frame observation.
pub const AUDIBLE_SAMPLE_THRESHOLD: i16 = 8;

/// Lock-free first-audible-frame observation record fired at most once per
/// [`PlaybackKey`] from the audio render callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstAudibleFrame {
    pub key: PlaybackKey,
    /// Host monotonic timestamp in nanoseconds (`playback - callback` + buffer offset).
    pub playback_ns: u64,
    pub precision: PlaybackPrecision,
}

/// Pre-allocated lock-free notification slot shared between a hardware render
/// callback and the async delivery scheduler.
///
/// The hardware callback performs only atomic writes plus `Notify::notify_waiters`
/// — zero business locks, zero WS writes, zero disk I/O.
pub struct FirstAudibleSlot {
    key: PlaybackKey,
    fired: AtomicBool,
    playback_ns: AtomicU64,
    precision: AtomicU8,
    waker: Notify,
}

impl FirstAudibleSlot {
    pub fn new(key: PlaybackKey) -> Arc<Self> {
        Arc::new(Self {
            key,
            fired: AtomicBool::new(false),
            playback_ns: AtomicU64::new(0),
            precision: AtomicU8::new(0),
            waker: Notify::new(),
        })
    }

    pub fn key(&self) -> PlaybackKey {
        self.key
    }

    /// Record the first audible sample from the hardware render callback.
    /// Returns `true` strictly on the first trigger.
    pub fn notify_audible(&self, playback_ns: u64, precision: PlaybackPrecision) -> bool {
        if self.fired.load(Ordering::Relaxed) {
            return false;
        }
        if self
            .fired
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.playback_ns.store(playback_ns, Ordering::Release);
            let code = match precision {
                PlaybackPrecision::Unknown => 0,
                PlaybackPrecision::Estimated => 1,
                PlaybackPrecision::Confirmed => 2,
            };
            self.precision.store(code, Ordering::Release);
            self.waker.notify_waiters();
            true
        } else {
            false
        }
    }

    pub fn try_read(&self) -> Option<FirstAudibleFrame> {
        if !self.fired.load(Ordering::Acquire) {
            return None;
        }
        let precision = match self.precision.load(Ordering::Acquire) {
            1 => PlaybackPrecision::Estimated,
            2 => PlaybackPrecision::Confirmed,
            _ => PlaybackPrecision::Unknown,
        };
        Some(FirstAudibleFrame {
            key: self.key,
            playback_ns: self.playback_ns.load(Ordering::Acquire),
            precision,
        })
    }

    pub async fn wait(&self) -> FirstAudibleFrame {
        loop {
            let notified = self.waker.notified();
            if let Some(frame) = self.try_read() {
                return frame;
            }
            notified.await;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDeviceDirection {
    Input,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub direction: AudioDeviceDirection,
    pub is_default: bool,
}

/// Enumerate available platform audio devices with stable identifiers.
pub fn list_audio_devices(direction: AudioDeviceDirection) -> Vec<AudioDeviceInfo> {
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        native::enumerate_devices(direction)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = direction;
        Vec::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceDeviceState {
    #[default]
    Healthy,
    Recovering {
        attempt: u8,
    },
    Degraded {
        reason: String,
    },
}

const QUEUE_DEPTH: usize = 8;
const CAPTURE_SAMPLES: usize = 320;

fn capture_stream(
    mut receiver: mpsc::Receiver<Result<Pcm, AudioError>>,
) -> BoxStream<'static, Result<Pcm, AudioError>> {
    Box::pin(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)))
}

pub use crate::models::Pcm;

/// Open devices lazily, when a capture stream or playback is requested.
pub fn platform_audio() -> Result<Arc<dyn AudioBackend>, AudioError> {
    platform_audio_with_tap(None)
}

/// Open platform audio with an optional passive nonblocking tap observer.
pub fn platform_audio_with_tap(
    tap: Option<Arc<AudioTap>>,
) -> Result<Arc<dyn AudioBackend>, AudioError> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(LinuxAudio::with_tap(tap)))
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        Ok(Arc::new(native::CpalAudio::with_tap(tap)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = tap;
        Err(AudioError::Unavailable(std::env::consts::OS.into()))
    }
}

/// Number of mono 24 kHz samples rendered for one output. There is no
/// word timing in BrainEvent, so this never guesses a substring of TextDelta.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackPosition {
    pub key: PlaybackKey,
    pub samples: usize,
    pub precision: PlaybackPrecision,
}

pub fn heard_prefix(
    key: PlaybackKey,
    submitted: usize,
    position: Option<PlaybackPosition>,
) -> PlaybackPosition {
    match position {
        Some(pos) if pos.key == key && pos.precision != PlaybackPrecision::Unknown => {
            PlaybackPosition {
                samples: pos.samples.min(submitted),
                ..pos
            }
        }
        _ => PlaybackPosition {
            key,
            samples: 0,
            precision: PlaybackPrecision::Unknown,
        },
    }
}

pub trait AudioBackend: Send + Sync {
    fn capture_16k(&self) -> BoxStream<'static, Result<Pcm, AudioError>>;
    fn play_24k(&self, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>>;
    fn play_keyed_24k(&self, _key: PlaybackKey, pcm: Pcm) -> BoxFuture<'_, Result<(), AudioError>> {
        self.play_24k(pcm)
    }
    /// Register a lock-free first-audible-frame observation slot for `key`.
    /// Fires at most once when the first non-silent sample of `key` is rendered.
    fn observe_first_audible(&self, _key: PlaybackKey) -> Option<Arc<FirstAudibleSlot>> {
        None
    }
    /// Immediately silence remaining hardware callback samples without waiting
    /// on stream open/close locks (emergency stop fast path).
    fn mute_immediately(&self) {}
    /// Cancel any queued (not-yet-rendered) packets bound to `key` so a
    /// superseded, expired, or session-interrupted utterance produces zero
    /// non-silent samples on the renderer without disturbing unrelated keys.
    fn cancel_playback_key(&self, _key: PlaybackKey) {}
    /// Bind an explicit output device ID (`None` or `"default"` uses system default).
    fn set_output_device(&self, _device_id: Option<String>) -> Result<(), AudioError> {
        Ok(())
    }
    /// Bind an explicit input device ID (`None` or `"default"` uses system default).
    fn set_input_device(&self, _device_id: Option<String>) -> Result<(), AudioError> {
        Ok(())
    }
    fn playback_position(&self) -> Option<PlaybackPosition> {
        None
    }
    /// Called before flushing the device, while its position is still valid.
    fn interrupted(&self, _heard_prefix: PlaybackPosition) {}
    /// Discard both queued and currently playing samples on interruption.
    fn flush_playback(&self) -> BoxFuture<'_, Result<(), AudioError>>;
    fn is_playing(&self) -> bool;
    /// True only while packets or drain belonging specifically to `key` remain active.
    fn is_playing_key(&self, _key: PlaybackKey) -> bool {
        self.is_playing()
    }
    fn voice_device_state(&self) -> VoiceDeviceState {
        VoiceDeviceState::Healthy
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Audio unavailable: {0}")]
    Unavailable(String),
    #[error("Audio capture failed: {0}")]
    Capture(String),
    #[error("Audio playback failed: {0}")]
    Playback(String),
}

#[cfg(test)]
mod tests;
