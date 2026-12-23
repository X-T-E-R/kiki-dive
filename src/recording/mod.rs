//! Isolated, default-OFF local operator screen recording subsystem.
//! Composed outside Owner, Work, FrameGate, MCP, Host::submit, and AI capture exclusion.

use std::{
    fmt,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{audio::AudioTap, config::RecordingSettings};

pub mod audio;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod storage;
pub mod video;
#[cfg(target_os = "windows")]
pub mod windows;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    #[default]
    Idle,
    Recording,
    ProtectedPaused,
    Stopping,
    Unavailable,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingErrorCode {
    NoFfmpeg,
    CleanUnsupported,
    DiskFull,
    AlreadyActive,
    NotActive,
    EncoderFailed,
    PermissionDenied,
    IoError,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingStatus {
    pub state: RecordingState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_file: Option<String>,
    #[serde(default)]
    pub has_audio: bool,
    #[serde(default)]
    pub include_hud: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<RecordingErrorCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
}

impl RecordingStatus {
    pub fn is_active(&self) -> bool {
        matches!(
            self.state,
            RecordingState::Recording | RecordingState::ProtectedPaused | RecordingState::Stopping
        )
    }

    pub fn formatted_elapsed(&self) -> String {
        let secs = self.elapsed_secs.unwrap_or(0);
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        let rem = secs % 60;
        if hours > 0 {
            format!("{hours}:{mins:02}:{rem:02}")
        } else {
            format!("{mins:02}:{rem:02}")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingError {
    pub code: RecordingErrorCode,
    pub detail: String,
}

impl RecordingError {
    pub fn new(code: RecordingErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for RecordingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for RecordingError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingStartRequest {
    pub settings: RecordingSettings,
    pub monitor_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingOutcome {
    pub file: PathBuf,
    pub elapsed_secs: u64,
    pub has_audio: bool,
    pub encoder: String,
}

pub trait ActiveRecordingSession: Send {
    fn stop(self: Box<Self>) -> Result<RecordingOutcome, RecordingError>;
}

pub trait RecordingBackend: Send + Sync {
    fn probe(&self, settings: &RecordingSettings) -> Result<String, RecordingError>;

    fn start(
        &self,
        req: RecordingStartRequest,
        temp_path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status_tx: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>, RecordingError>;
}

pub fn platform_backend() -> Arc<dyn RecordingBackend> {
    #[cfg(target_os = "macos")]
    {
        return Arc::new(macos::MacRecorder);
    }
    #[cfg(target_os = "windows")]
    {
        return Arc::new(windows::WinRecorder);
    }
    #[cfg(target_os = "linux")]
    {
        return Arc::new(linux::LinuxRecorder);
    }
    #[allow(unreachable_code)]
    Arc::new(FakeRecordingBackend::unavailable(
        RecordingErrorCode::Unavailable,
        "Screen recording is unsupported on this platform",
    ))
}

#[derive(Clone)]
pub struct FakeRecordingBackend {
    inner: Arc<Mutex<FakeState>>,
}

#[derive(Clone)]
struct FakeState {
    probe: Result<String, RecordingError>,
    start_error: Option<RecordingError>,
    stop_error: Option<RecordingError>,
    has_audio: bool,
    protected_pause: bool,
    stop_delay: std::time::Duration,
    encoder: String,
}

impl Default for FakeRecordingBackend {
    fn default() -> Self {
        Self::new("fake-mp4")
    }
}

impl FakeRecordingBackend {
    pub fn new(encoder: impl Into<String>) -> Self {
        let encoder = encoder.into();
        Self {
            inner: Arc::new(Mutex::new(FakeState {
                probe: Ok(encoder.clone()),
                start_error: None,
                stop_error: None,
                has_audio: false,
                protected_pause: false,
                stop_delay: std::time::Duration::ZERO,
                encoder,
            })),
        }
    }

    pub fn unavailable(code: RecordingErrorCode, detail: impl Into<String>) -> Self {
        let err = RecordingError::new(code, detail);
        Self {
            inner: Arc::new(Mutex::new(FakeState {
                probe: Err(err.clone()),
                start_error: Some(err),
                stop_error: None,
                has_audio: false,
                protected_pause: false,
                stop_delay: std::time::Duration::ZERO,
                encoder: "unavailable".into(),
            })),
        }
    }

    pub fn with_audio(self, has_audio: bool) -> Self {
        self.inner.lock().unwrap().has_audio = has_audio;
        self
    }

    pub fn with_protected_pause(self, protected_pause: bool) -> Self {
        self.inner.lock().unwrap().protected_pause = protected_pause;
        self
    }

    pub fn with_stop_delay(self, stop_delay: std::time::Duration) -> Self {
        self.inner.lock().unwrap().stop_delay = stop_delay;
        self
    }

    pub fn with_stop_error(self, code: RecordingErrorCode, detail: impl Into<String>) -> Self {
        self.inner.lock().unwrap().stop_error = Some(RecordingError::new(code, detail));
        self
    }
}

struct FakeSession {
    temp_path: PathBuf,
    encoder: String,
    has_audio: bool,
    stop_error: Option<RecordingError>,
    stop_delay: std::time::Duration,
    started: std::time::Instant,
}

impl ActiveRecordingSession for FakeSession {
    fn stop(self: Box<Self>) -> Result<RecordingOutcome, RecordingError> {
        if !self.stop_delay.is_zero() {
            std::thread::sleep(self.stop_delay);
        }
        if let Some(err) = self.stop_error {
            return Err(err);
        }
        Ok(RecordingOutcome {
            file: self.temp_path,
            elapsed_secs: self.started.elapsed().as_secs(),
            has_audio: self.has_audio,
            encoder: self.encoder,
        })
    }
}

impl RecordingBackend for FakeRecordingBackend {
    fn probe(&self, _settings: &RecordingSettings) -> Result<String, RecordingError> {
        self.inner.lock().unwrap().probe.clone()
    }

    fn start(
        &self,
        req: RecordingStartRequest,
        temp_path: PathBuf,
        _tap: Option<Arc<AudioTap>>,
        status_tx: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>, RecordingError> {
        let state = self.inner.lock().unwrap().clone();
        if let Some(err) = state.start_error {
            return Err(err);
        }
        if let Some(parent) = temp_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| RecordingError::new(RecordingErrorCode::IoError, e.to_string()))?;
        }
        std::fs::write(&temp_path, b"fake-mp4")
            .map_err(|e| RecordingError::new(RecordingErrorCode::IoError, e.to_string()))?;
        let next = RecordingStatus {
            state: if state.protected_pause {
                RecordingState::ProtectedPaused
            } else {
                RecordingState::Recording
            },
            elapsed_secs: Some(0),
            output_dir: req.settings.resolved_dir().map(|p| p.display().to_string()),
            last_file: None,
            has_audio: state.has_audio,
            include_hud: req.settings.include_hud,
            encoder: Some(state.encoder.clone()),
            error_code: None,
            error_detail: None,
        };
        let _ = status_tx.send(next);
        Ok(Box::new(FakeSession {
            temp_path,
            encoder: state.encoder,
            has_audio: state.has_audio,
            stop_error: state.stop_error,
            stop_delay: state.stop_delay,
            started: std::time::Instant::now(),
        }))
    }
}

#[derive(Clone)]
pub struct RecordingController {
    inner: Arc<video::ControllerInner>,
}

impl RecordingController {
    pub fn new(
        settings: RecordingSettings,
        monitor_id: Option<String>,
        tap: Option<Arc<AudioTap>>,
    ) -> Self {
        Self::with_backend(settings, monitor_id, tap, platform_backend())
    }

    pub fn with_backend(
        settings: RecordingSettings,
        monitor_id: Option<String>,
        tap: Option<Arc<AudioTap>>,
        backend: Arc<dyn RecordingBackend>,
    ) -> Self {
        Self {
            inner: Arc::new(video::ControllerInner::new(
                settings, monitor_id, tap, backend,
            )),
        }
    }

    pub fn status(&self) -> RecordingStatus {
        self.inner.status()
    }

    pub fn probe(&self) -> Result<String, RecordingError> {
        self.inner.probe()
    }

    pub fn subscribe(&self) -> watch::Receiver<RecordingStatus> {
        self.inner.subscribe()
    }

    pub fn update_settings(&self, settings: RecordingSettings) {
        self.inner.update_settings(settings);
    }

    pub async fn start(&self) -> Result<RecordingStatus, RecordingError> {
        self.inner.start().await
    }

    pub async fn stop(&self) -> Result<RecordingStatus, RecordingError> {
        self.inner.stop().await
    }

    pub async fn shutdown(&self) {
        self.inner.shutdown().await;
    }
}
