//! The recording thread owns the native handle from creation through export.
//! No Rust pointers are retained by ScreenCaptureKit or its delegate.

use std::{
    ffi::{CString, c_char, c_int, c_void},
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use tokio::sync::watch;

use super::{
    ActiveRecordingSession, RecordingBackend, RecordingError, RecordingErrorCode as Code,
    RecordingOutcome, RecordingStartRequest, RecordingState as State, RecordingStatus,
    audio::{AudioMixer, timestamp_ns},
};
use crate::{
    audio::AudioTap,
    config::RecordingSettings,
    desktop::macos::{HUD, protected::is_protected_input_active},
};

unsafe extern "C" {
    fn dd_recorder_probe() -> c_int;
    fn dd_recorder_start(
        path: *const c_char,
        display: u32,
        excluded: *const u32,
        count: usize,
        protected: bool,
        handle: *mut *mut c_void,
        hardware: *mut c_int,
        elapsed_ns: *mut u64,
    ) -> c_int;
    fn dd_recorder_set_protected(handle: *mut c_void, protected: bool);
    fn dd_recorder_audio(handle: *mut c_void, start: u64, pcm: *const i16, count: usize);
    fn dd_recorder_error(handle: *mut c_void) -> c_int;
    fn dd_recorder_stop(handle: *mut c_void, has_audio: *mut bool) -> c_int;
}

fn check(code: c_int) -> Result<(), RecordingError> {
    let (code, detail) = match code {
        0 => return Ok(()),
        1 => (
            Code::Unavailable,
            "ScreenCaptureKit requires macOS 12.3 or later and an available display",
        ),
        2 => (
            Code::PermissionDenied,
            "Screen Recording permission is required",
        ),
        3 => (
            Code::EncoderFailed,
            "VideoToolbox or AVFoundation could not encode the recording",
        ),
        5 => (Code::DiskFull, "Insufficient disk space for recording"),
        _ => (Code::IoError, "Could not write or export the MP4 recording"),
    };
    Err(RecordingError::new(code, detail))
}

#[derive(Default)]
pub struct MacRecorder;

struct MacSession {
    stop: mpsc::Sender<()>,
    worker: thread::JoinHandle<Result<RecordingOutcome, RecordingError>>,
}

impl ActiveRecordingSession for MacSession {
    fn stop(self: Box<Self>) -> Result<RecordingOutcome, RecordingError> {
        let _ = self.stop.send(());
        self.worker.join().map_err(|_| {
            RecordingError::new(
                Code::EncoderFailed,
                "Recording thread terminated unexpectedly",
            )
        })?
    }
}

impl RecordingBackend for MacRecorder {
    fn probe(&self, _settings: &RecordingSettings) -> Result<String, RecordingError> {
        check(unsafe { dd_recorder_probe() })?;
        Ok("VideoToolbox H.264".into())
    }

    fn start(
        &self,
        req: RecordingStartRequest,
        temp_path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>, RecordingError> {
        let path = CString::new(temp_path.as_os_str().as_bytes())
            .map_err(|e| RecordingError::new(Code::IoError, e.to_string()))?;
        let display = match req.monitor_id {
            Some(id) => id
                .parse::<u32>()
                .ok()
                .filter(|id| *id != 0)
                .ok_or_else(|| {
                    RecordingError::new(Code::Unavailable, "Invalid macOS display ID")
                })?,
            None => 0,
        };
        let (stop, stop_rx) = mpsc::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("recording-mac".into())
            .spawn(move || {
                let excluded = if req.settings.include_hud {
                    None
                } else {
                    Some(HUD.lock().unwrap().visible.map_or([0; 3], |hud| hud.ids))
                };
                let protected = is_protected_input_active();
                let mut handle = std::ptr::null_mut();
                let mut hardware = -1;
                let mut elapsed_ns = 0;
                // Initialize the shared clock before the stream starts.
                timestamp_ns();
                let result = check(unsafe {
                    dd_recorder_start(
                        path.as_ptr(),
                        display,
                        excluded
                            .as_ref()
                            .map_or(std::ptr::null(), |ids| ids.as_ptr()),
                        excluded.as_ref().map_or(0, |ids| ids.len()),
                        protected,
                        &mut handle,
                        &mut hardware,
                        &mut elapsed_ns,
                    )
                });
                if let Err(error) = result {
                    let _ = ready.send(Err(error.clone()));
                    return Err(error);
                }
                let origin = timestamp_ns().saturating_sub(elapsed_ns);
                let encoder = match hardware {
                    1 => "VideoToolbox H.264 (hardware)",
                    0 => "VideoToolbox H.264 (software)",
                    _ => "VideoToolbox H.264",
                };
                let mixer = tap.as_deref().map(|tap| AudioMixer::subscribe(tap, origin));
                status.send_modify(|s| {
                    s.state = state(protected);
                    s.elapsed_secs = Some(0);
                    s.has_audio = false;
                    s.encoder = Some(encoder.into());
                    s.error_code = None;
                    s.error_detail = None;
                });
                let _ = ready.send(Ok(()));
                capture(handle, protected, mixer, &status, stop_rx);
                let elapsed_secs = timestamp_ns().saturating_sub(origin) / 1_000_000_000;
                let mut has_audio = false;
                let result = check(unsafe { dd_recorder_stop(handle, &mut has_audio) });
                if let Err(error) = result {
                    status.send_modify(|s| {
                        s.has_audio = has_audio;
                        s.error_code = Some(error.code);
                        s.error_detail = Some(error.detail.clone());
                    });
                    return Err(error);
                }
                Ok(RecordingOutcome {
                    file: temp_path,
                    elapsed_secs,
                    has_audio,
                    encoder: encoder.into(),
                })
            })
            .map_err(|e| RecordingError::new(Code::Unavailable, e.to_string()))?;
        started.recv().map_err(|_| {
            RecordingError::new(Code::Unavailable, "Recording thread stopped during startup")
        })??;
        Ok(Box::new(MacSession { stop, worker }))
    }
}

fn state(protected: bool) -> State {
    if protected {
        State::ProtectedPaused
    } else {
        State::Recording
    }
}

fn capture(
    handle: *mut c_void,
    mut protected: bool,
    mut mixer: Option<AudioMixer>,
    status: &watch::Sender<RecordingStatus>,
    stop_rx: mpsc::Receiver<()>,
) {
    let mut next_probe = Instant::now();
    let mut stopping = false;
    loop {
        let mut muted = protected;
        if Instant::now() >= next_probe && !stopping {
            next_probe = Instant::now() + Duration::from_millis(150);
            let current = is_protected_input_active();
            if current != protected {
                unsafe { dd_recorder_set_protected(handle, current) };
                protected = current;
                // Drain the entire transition interval as silence on resume.
                muted = true;
                status.send_if_modified(|s| {
                    if s.state == State::Stopping {
                        return false;
                    }
                    s.state = state(current);
                    true
                });
            }
        }
        if let Some(mixer) = &mut mixer {
            let now = timestamp_ns();
            // Mic packets cover the preceding 20 ms. Allow the second
            // source to arrive before committing a span of the mix.
            let end = if stopping || muted {
                now
            } else {
                now.saturating_sub(50_000_000)
            };
            let had_audio = mixer.has_audio();
            mixer.drain(end, muted, |start, pcm| unsafe {
                dd_recorder_audio(handle, start, pcm.as_ptr(), pcm.len())
            });
            if !had_audio && mixer.has_audio() {
                status.send_modify(|s| s.has_audio = true);
            }
        }
        if stopping {
            break;
        }
        if let Err(error) = check(unsafe { dd_recorder_error(handle) }) {
            status.send_modify(|s| {
                s.error_code = Some(error.code);
                s.error_detail = Some(error.detail);
            });
            break;
        }
        let mut wait = next_probe.saturating_duration_since(Instant::now());
        if mixer.is_some() {
            wait = wait.min(Duration::from_millis(20));
        }
        stopping = !matches!(
            stop_rx.recv_timeout(wait),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    }
}
