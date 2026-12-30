//! Standalone microphone level tester decoupled from assistant power state.
//!
//! Reuses `kiki_dive_runtime::audio::AudioBackend::capture_16k` directly so OS capture
//! handles are opened on demand for Settings voice diagnostics and dropped
//! immediately on stop, tab exit, or app shutdown.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::host::{DesktopApp, DesktopEvent};
use kiki_dive_runtime::audio::{AudioBackend, AudioDeviceDirection, list_audio_devices, platform_audio};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const EMIT_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicLevelEvent {
    pub level: f32,
    pub peak: f32,
    pub active: bool,
    pub device_name: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicLevelTestStartReceipt {
    pub ok: bool,
    pub device_name: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MicLevelTestStopReceipt {
    pub ok: bool,
}

/// Computes normalized `[0.0, 1.0]` RMS level and peak amplitude from 16 kHz mono PCM samples.
#[must_use]
pub fn compute_pcm_rms_and_peak(samples: &[i16]) -> (f32, f32) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum_sq: f64 = 0.0;
    let mut max_abs: f32 = 0.0;
    for &sample in samples {
        let norm = (f32::from(sample) / f32::from(i16::MAX)).abs().min(1.0);
        if norm > max_abs {
            max_abs = norm;
        }
        let d = f64::from(norm);
        sum_sq += d * d;
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    (rms.clamp(0.0, 1.0), max_abs.clamp(0.0, 1.0))
}

struct ActiveMicTest {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct MicLevelTester {
    active: Mutex<Option<ActiveMicTest>>,
}

impl MicLevelTester {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a live microphone level probe on the platform audio backend and
    /// emits its levels as [`DesktopEvent::MicLevel`].
    pub async fn start(
        &self,
        app: &DesktopApp,
        device_name: Option<String>,
    ) -> MicLevelTestStartReceipt {
        let requested = device_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
            .map(ToOwned::to_owned);

        let inputs = list_audio_devices(AudioDeviceDirection::Input);
        let (device_id, resolved_display_name) = match requested.as_deref() {
            None => {
                let default_name = inputs
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| d.name.clone());
                (None, default_name)
            }
            Some(req) => {
                if let Some(found) = inputs.iter().find(|d| d.id == req || d.name == req) {
                    (Some(found.id.clone()), Some(found.name.clone()))
                } else {
                    (Some(req.to_owned()), Some(req.to_owned()))
                }
            }
        };

        let backend = match platform_audio() {
            Ok(b) => b,
            Err(err) => {
                let msg = format!("无法打开本机麦克风音频驱动：{err}");
                app.emit(DesktopEvent::MicLevel(MicLevelEvent {
                    level: 0.0,
                    peak: 0.0,
                    active: false,
                    device_name: resolved_display_name.clone(),
                    error: Some(msg.clone()),
                }));
                return MicLevelTestStartReceipt {
                    ok: false,
                    device_name: resolved_display_name,
                    error: Some(msg),
                };
            }
        };

        let emit_app = app.clone();
        self.start_with_backend(backend, device_id, resolved_display_name, move |ev| {
            emit_app.emit(DesktopEvent::MicLevel(ev));
        })
        .await
    }

    /// Core testable entrypoint accepting any `AudioBackend` and event sink.
    pub async fn start_with_backend<F>(
        &self,
        backend: Arc<dyn AudioBackend>,
        device_id: Option<String>,
        display_name: Option<String>,
        on_event: F,
    ) -> MicLevelTestStartReceipt
    where
        F: Fn(MicLevelEvent) + Send + Sync + 'static,
    {
        // Deterministically release any previous mic handle before opening a new one.
        let _ = self.stop().await;

        if let Some(id) = device_id
            && let Err(err) = backend.set_input_device(Some(id))
        {
            let msg = format!("所选麦克风不可用：{err}");
            on_event(MicLevelEvent {
                level: 0.0,
                peak: 0.0,
                active: false,
                device_name: display_name.clone(),
                error: Some(msg.clone()),
            });
            return MicLevelTestStartReceipt {
                ok: false,
                device_name: display_name,
                error: Some(msg),
            };
        }

        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let ev_device = display_name.clone();
        let stream = backend.capture_16k();

        let task = tokio::spawn(async move {
            let mut stream = stream;
            let mut decayed_peak: f32 = 0.0;
            let mut last_emit = Instant::now() - EMIT_INTERVAL;
            let mut terminal_error: Option<String> = None;

            on_event(MicLevelEvent {
                level: 0.0,
                peak: 0.0,
                active: true,
                device_name: ev_device.clone(),
                error: None,
            });

            loop {
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    next = stream.next() => match next {
                        Some(Ok(pcm)) => {
                            let (rms, frame_peak) = compute_pcm_rms_and_peak(&pcm);
                            decayed_peak = frame_peak.max(decayed_peak * 0.90);
                            if last_emit.elapsed() >= EMIT_INTERVAL {
                                last_emit = Instant::now();
                                on_event(MicLevelEvent {
                                    level: rms,
                                    peak: decayed_peak,
                                    active: true,
                                    device_name: ev_device.clone(),
                                    error: None,
                                });
                            }
                        }
                        Some(Err(err)) => {
                            terminal_error = Some(format!("麦克风采集异常：{err}"));
                            break;
                        }
                        None => break,
                    }
                }
            }

            // Explicitly drop capture stream before announcing inactive so the OS mic handle is free.
            drop(stream);
            on_event(MicLevelEvent {
                level: 0.0,
                peak: 0.0,
                active: false,
                device_name: ev_device,
                error: terminal_error,
            });
        });

        if let Ok(mut guard) = self.active.lock() {
            *guard = Some(ActiveMicTest { cancel, task });
        }

        MicLevelTestStartReceipt {
            ok: true,
            device_name: display_name,
            error: None,
        }
    }

    pub async fn stop(&self) -> MicLevelTestStopReceipt {
        let prev = self.active.lock().ok().and_then(|mut guard| guard.take());
        if let Some(run) = prev {
            run.cancel.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(1), run.task).await;
        }
        MicLevelTestStopReceipt { ok: true }
    }

    pub fn stop_sync(&self) {
        if let Ok(mut guard) = self.active.lock()
            && let Some(run) = guard.take()
        {
            run.cancel.cancel();
        }
    }
}

impl Drop for MicLevelTester {
    fn drop(&mut self) {
        self.stop_sync();
    }
}
