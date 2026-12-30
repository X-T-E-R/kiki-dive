use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, UNIX_EPOCH},
};

use kiki_dive_runtime::{
    audio::{AudioTap, TapSource},
    config::RecordingSettings,
    recording::{
        ActiveRecordingSession, FakeRecordingBackend, RecordingBackend, RecordingController,
        RecordingError, RecordingErrorCode, RecordingStartRequest, RecordingState, RecordingStatus,
        audio::AudioMixer, storage::RecordingFile,
    },
};
use tokio::sync::watch;

static HUD_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn hud_snapshot_tracks_exclusion_until_cleared() {
    use kiki_dive_runtime::{desktop::Rect, overlay::hud_snapshot};

    let _lock = HUD_LOCK.lock().unwrap();
    let area = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    hud_snapshot::update(area, true, None, None, false, None);
    assert_eq!(hud_snapshot::overlay_excluded(), Some(true));
    hud_snapshot::update(area, false, None, None, false, None);
    assert_eq!(hud_snapshot::overlay_excluded(), Some(false));
    assert!(hud_snapshot::current().is_none());

    #[cfg(target_os = "windows")]
    {
        use kiki_dive_runtime::recording::windows::WinRecorder;

        let settings = RecordingSettings {
            include_hud: false,
            ..Default::default()
        };
        let error = WinRecorder.probe(&settings).unwrap_err();
        assert_eq!(error.code, RecordingErrorCode::CleanUnsupported);
        let request = RecordingStartRequest {
            settings,
            monitor_id: None,
        };
        let (status, _) = watch::channel(RecordingStatus::default());
        let result = WinRecorder.start(request, PathBuf::new(), None, status);
        assert_eq!(result.err(), Some(error));
    }

    hud_snapshot::clear();
    assert_eq!(hud_snapshot::overlay_excluded(), None);
    assert!(hud_snapshot::current().is_none());
}

#[test]
fn hud_pixels_are_retained_only_while_recording() {
    use kiki_dive_runtime::{desktop::Rect, overlay::hud_snapshot};

    let _lock = HUD_LOCK.lock().unwrap();
    let area = Rect {
        x: 0,
        y: 0,
        width: 1,
        height: 1,
    };
    let canvas = tiny_skia::Pixmap::new(1, 1).unwrap();
    let paint = || hud_snapshot::update(area, true, None, None, false, Some((area, &canvas)));
    paint();
    assert!(hud_snapshot::current().is_none());
    let guard = hud_snapshot::begin_recording();
    paint();
    assert!(hud_snapshot::current().unwrap().canvas.is_some());
    drop(guard);
    assert_eq!(hud_snapshot::overlay_excluded(), Some(true));
    assert!(hud_snapshot::current().is_none());
    paint();
    assert!(hud_snapshot::current().is_none());
    hud_snapshot::clear();
}

#[test]
fn private_directory_and_atomic_publication_with_utc_collision_suffixes() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("nested/recordings");
    let settings = RecordingSettings {
        output_dir: Some(dir.display().to_string()),
        ..Default::default()
    };
    // 2000-02-29 12:34:56 UTC.
    let when = UNIX_EPOCH + Duration::from_secs(951_827_696);
    for suffix in ["", "-2", "-3"] {
        let part = RecordingFile::prepare(&settings, when).unwrap();
        let path = part.temp_path().to_owned();
        assert_eq!(
            path,
            dir.join(format!(
                ".deskdive-20000229-123456-{}.part.mp4",
                std::process::id()
            ))
        );
        let final_path = dir.join(format!("deskdive-20000229-123456{suffix}.mp4"));
        fs::write(&path, format!("movie{suffix}")).unwrap();
        assert!(!final_path.exists());
        assert_eq!(part.finalize().unwrap(), final_path);
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(&final_path).unwrap(),
            format!("movie{suffix}")
        );
    }
    assert_eq!(
        fs::read_to_string(dir.join("deskdive-20000229-123456.mp4")).unwrap(),
        "movie"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn opt_in_cap_counts_active_part_and_sidecars_once_and_retains_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = RecordingSettings {
        output_dir: Some(dir.path().display().to_string()),
        ..Default::default()
    };
    let movie = dir.path().join("old.mp4");
    fs::write(&movie, vec![7; 1024 * 1024 - 4]).unwrap();
    let part = RecordingFile::prepare(&settings, UNIX_EPOCH).unwrap();
    fs::write(part.temp_path(), [1, 2]).unwrap();
    part.check_limit(Some(1)).unwrap();
    let sidecar = part.temp_path().with_extension("mp4.video.mp4");
    fs::write(&sidecar, [3, 4]).unwrap();
    assert_eq!(
        part.check_limit(Some(1)).unwrap_err().code,
        RecordingErrorCode::DiskFull
    );
    part.check_limit(settings.max_disk_mb).unwrap();
    settings.max_disk_mb = Some(1);
    assert_eq!(
        RecordingFile::prepare(&settings, UNIX_EPOCH)
            .err()
            .unwrap()
            .code,
        RecordingErrorCode::DiskFull
    );
    assert_eq!(fs::read(movie).unwrap(), vec![7; 1024 * 1024 - 4]);
    assert_eq!(fs::read(sidecar).unwrap(), [3, 4]);
}

fn settings(dir: &Path) -> RecordingSettings {
    RecordingSettings {
        output_dir: Some(dir.display().to_string()),
        ..Default::default()
    }
}

#[tokio::test]
async fn controller_publishes_recording_and_final_state_even_without_subscribers() {
    let root = tempfile::tempdir().unwrap();
    let controller = RecordingController::with_backend(
        settings(root.path()),
        None,
        None,
        Arc::new(FakeRecordingBackend::new("test-h264").with_audio(true)),
    );
    assert_eq!(controller.status().state, RecordingState::Idle);
    assert_eq!(
        controller.stop().await.unwrap_err().code,
        RecordingErrorCode::NotActive
    );
    let active = controller.start().await.unwrap();
    assert_eq!(active.state, RecordingState::Recording);
    assert_eq!(active.elapsed_secs, Some(0));
    assert_eq!(
        controller.start().await.unwrap_err().code,
        RecordingErrorCode::AlreadyActive
    );
    assert_eq!(controller.status(), active);
    let done = controller.stop().await.unwrap();
    assert_eq!(done.state, RecordingState::Idle);
    assert!(done.elapsed_secs.is_none());
    assert!(done.has_audio);
    assert_eq!(done.encoder.as_deref(), Some("test-h264"));
    let file = Path::new(done.last_file.as_ref().unwrap());
    assert_eq!(file.parent().unwrap(), root.path());
    assert_eq!(fs::read(file).unwrap(), b"fake-mp4");
    assert_eq!(controller.status(), done);
    let mut next = settings(&root.path().join("next"));
    next.include_hud = false;
    controller.update_settings(next.clone());
    assert_eq!(controller.status().output_dir, next.output_dir);
    assert!(!controller.start().await.unwrap().include_hud);
    controller.shutdown().await;
    assert_eq!(controller.status().state, RecordingState::Idle);
    assert!(
        Path::new(&controller.status().last_file.unwrap()).starts_with(root.path().join("next"))
    );
}

// Let the test drive the same asynchronous status changes as a platform backend.
struct Controlled {
    fake: FakeRecordingBackend,
    status: OnceLock<watch::Sender<RecordingStatus>>,
    fail_start: bool,
}

impl RecordingBackend for Controlled {
    fn probe(&self, settings: &RecordingSettings) -> Result<String, RecordingError> {
        self.fake.probe(settings)
    }

    fn start(
        &self,
        req: RecordingStartRequest,
        path: PathBuf,
        tap: Option<Arc<AudioTap>>,
        status: watch::Sender<RecordingStatus>,
    ) -> Result<Box<dyn ActiveRecordingSession>, RecordingError> {
        if let Some(tap) = &tap {
            let _ = tap.subscribe(64);
        }
        if self.fail_start {
            fs::write(path, b"unfinished").unwrap();
            return Err(RecordingError::new(
                RecordingErrorCode::EncoderFailed,
                "start failed",
            ));
        }
        self.status.set(status.clone()).unwrap();
        self.fake.start(req, path, tap, status)
    }
}

#[tokio::test]
async fn protected_pause_ticks_and_slow_stop_does_not_block_the_executor() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(Controlled {
        fake: FakeRecordingBackend::default().with_stop_delay(Duration::from_millis(250)),
        status: Default::default(),
        fail_start: false,
    });
    let tap = AudioTap::new();
    let controller = RecordingController::with_backend(
        settings(dir.path()),
        None,
        Some(tap.clone()),
        backend.clone(),
    );
    let mut events = controller.subscribe();
    assert_eq!(
        controller.start().await.unwrap().state,
        RecordingState::Recording
    );
    assert!(tap.is_active());
    backend
        .status
        .get()
        .unwrap()
        .send_modify(|s| s.state = RecordingState::ProtectedPaused);
    tokio::time::timeout(
        Duration::from_secs(4),
        events.wait_for(|s| s.elapsed_secs >= Some(1)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(controller.status().state, RecordingState::ProtectedPaused);
    let stopping = tokio::spawn({
        let controller = controller.clone();
        async move { controller.stop().await }
    });
    tokio::time::timeout(
        Duration::from_secs(2),
        events.wait_for(|s| s.state == RecordingState::Stopping),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!stopping.is_finished());
    assert_eq!(
        controller.start().await.unwrap_err().code,
        RecordingErrorCode::AlreadyActive
    );
    assert_eq!(stopping.await.unwrap().unwrap().state, RecordingState::Idle);
    assert!(!tap.is_active());
    assert_eq!(controller.status().elapsed_secs, None);
}

async fn automatic_stop(events: &mut watch::Receiver<RecordingStatus>) -> RecordingStatus {
    // Bound detection independently of the file and directory syncs.
    tokio::time::timeout(
        Duration::from_secs(4),
        events.wait_for(|s| s.state == RecordingState::Stopping || !s.is_active()),
    )
    .await
    .unwrap()
    .unwrap();
    events.wait_for(|s| !s.is_active()).await.unwrap().clone()
}

#[tokio::test]
async fn live_disk_cap_stops_and_finalizes_without_deleting_any_movie() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = settings(dir.path());
    let old = dir.path().join("prior.mp4");
    fs::write(&old, vec![11; 1024 * 1024 - 8]).unwrap();
    let controller = RecordingController::with_backend(
        cfg.clone(),
        None,
        None,
        Arc::new(FakeRecordingBackend::default()),
    );
    let mut events = controller.subscribe();
    controller.start().await.unwrap();
    cfg.max_disk_mb = Some(1);
    controller.update_settings(cfg);
    let stopped = automatic_stop(&mut events).await;
    assert_eq!(stopped.state, RecordingState::Idle);
    assert_eq!(stopped.error_code, Some(RecordingErrorCode::DiskFull));
    assert_eq!(fs::read(stopped.last_file.unwrap()).unwrap(), b"fake-mp4");
    assert_eq!(
        controller.start().await.unwrap_err().code,
        RecordingErrorCode::DiskFull
    );
    assert_eq!(fs::read(old).unwrap(), vec![11; 1024 * 1024 - 8]);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[tokio::test]
async fn backend_error_discards_the_fragment_and_preserves_the_last_movie() {
    let dir = tempfile::tempdir().unwrap();
    let previous = dir.path().join("previous.mp4");
    fs::write(&previous, b"previous").unwrap();
    let backend = Arc::new(Controlled {
        fake: FakeRecordingBackend::default()
            .with_protected_pause(true)
            .with_stop_error(RecordingErrorCode::EncoderFailed, "drain failed"),
        status: Default::default(),
        fail_start: false,
    });
    let controller =
        RecordingController::with_backend(settings(dir.path()), None, None, backend.clone());
    assert_eq!(
        controller.start().await.unwrap().state,
        RecordingState::ProtectedPaused
    );
    backend.status.get().unwrap().send_modify(|s| {
        s.last_file = Some(previous.display().to_string());
    });
    assert_eq!(
        controller.stop().await.unwrap_err().code,
        RecordingErrorCode::EncoderFailed
    );
    let status = controller.status();
    assert_eq!(status.state, RecordingState::Failed);
    assert!(status.elapsed_secs.is_none());
    assert_eq!(Path::new(status.last_file.as_ref().unwrap()), previous);
    assert_eq!(fs::read(previous).unwrap(), b"previous");
    controller.shutdown().await;
    controller.shutdown().await;
    assert_eq!(controller.status().state, RecordingState::Failed);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn finalized_video_only_movie_clears_detected_audio() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(Controlled {
        fake: FakeRecordingBackend::default().with_audio(false),
        status: Default::default(),
        fail_start: false,
    });
    let controller =
        RecordingController::with_backend(settings(dir.path()), None, None, backend.clone());
    controller.start().await.unwrap();
    backend
        .status
        .get()
        .unwrap()
        .send_modify(|s| s.has_audio = true);
    assert!(controller.status().has_audio);
    let done = controller.stop().await.unwrap();
    assert_eq!(done.state, RecordingState::Idle);
    assert!(!done.has_audio);
    assert_eq!(fs::read(done.last_file.unwrap()).unwrap(), b"fake-mp4");
}

#[tokio::test]
async fn failed_start_cleans_the_part_and_detaches_audio() {
    let dir = tempfile::tempdir().unwrap();
    let tap = AudioTap::new();
    let controller = RecordingController::with_backend(
        settings(dir.path()),
        None,
        Some(tap.clone()),
        Arc::new(Controlled {
            fake: FakeRecordingBackend::default(),
            status: Default::default(),
            fail_start: true,
        }),
    );
    assert_eq!(
        controller.start().await.unwrap_err().code,
        RecordingErrorCode::EncoderFailed
    );
    assert_eq!(controller.status().state, RecordingState::Failed);
    assert!(!tap.is_active());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn tap_is_passive_and_drops_instead_of_waiting_for_capacity() {
    let tap = AudioTap::new();
    assert!(!tap.is_active());
    tap.try_push_mic(0, &[1; 320]);
    tap.try_push_playback(1, &[2; 480]);
    assert_eq!(tap.dropped_frames(), 0);
    let rx = tap.subscribe(1);
    assert!(tap.is_active());
    tap.try_push_mic(2, &[]);
    tap.try_push_mic(3, &[1, 2]);
    tap.try_push_playback(4, &[3, 4]);
    assert_eq!(tap.dropped_frames(), 1);
    let mic = rx.try_recv().unwrap();
    assert_eq!((mic.source, mic.timestamp_ns), (TapSource::Mic16k, 3));
    assert_eq!(mic.samples, [1, 2]);
    drop(mic);
    tap.try_push_playback(5, &[5]);
    assert_eq!(rx.try_recv().unwrap().source, TapSource::Playback24k);
    tap.unsubscribe();
    assert!(!tap.is_active());
    tap.try_push_mic(6, &[6]);
    assert_eq!(tap.dropped_frames(), 1);
    assert!(rx.try_recv().is_err());
}

#[test]
fn mixer_aligns_linear_upsampling_saturates_and_silences_protected_intervals() {
    let tap = AudioTap::new();
    let mut mixer = AudioMixer::subscribe(&tap, 0);
    mixer.drain(1_000_000_000, false, |_, _| panic!("video only"));
    tap.try_push_mic(1_000_000_000, &[]);
    mixer.drain(1_020_000_000, false, |_, _| panic!("video only"));
    assert!(!mixer.has_audio());

    // Both packets cover six output samples at the same video-relative offset.
    tap.try_push_mic(1_100_000_000, &[0, 300]);
    tap.try_push_playback(1_100_000_000, &[0, 20, 40]);
    let mut pcm = Vec::new();
    mixer.drain(1_100_125_000, false, |start, samples| {
        assert_eq!(start, 52_800);
        pcm.extend_from_slice(samples);
    });
    assert!(mixer.has_audio());
    assert_eq!(pcm, [0, 110, 220, 330, 340, 340]);
    tap.try_push_mic(1_100_125_000, &[30_000, -30_000]);
    tap.try_push_playback(1_100_125_000, &[10_000, -10_000, -10_000]);
    mixer.drain(1_100_250_000, false, |_, samples| {
        pcm.extend_from_slice(samples)
    });
    assert_eq!(pcm[6], i16::MAX);
    assert_eq!(pcm[11], i16::MIN);
    tap.try_push_mic(1_100_250_000, &[500; 320]);
    tap.try_push_playback(1_100_250_000, &[300; 480]);
    mixer.drain(1_120_250_000, true, |_, samples| {
        pcm.extend_from_slice(samples)
    });
    assert_eq!(&pcm[12..], &[0; 960]);
    tap.try_push_playback(1_120_250_000, &[123]);
    mixer.drain(1_120_291_667, false, |_, samples| {
        pcm.extend_from_slice(samples)
    });
    assert_eq!(&pcm[972..], &[123, 123]);
}

#[tokio::test]
async fn unavailable_probe_can_be_retried_and_never_creates_a_part() {
    let dir = tempfile::tempdir().unwrap();
    let controller = RecordingController::with_backend(
        settings(dir.path()),
        None,
        None,
        Arc::new(FakeRecordingBackend::unavailable(
            RecordingErrorCode::PermissionDenied,
            "permission",
        )),
    );
    for _ in 0..2 {
        assert_eq!(
            controller.start().await.unwrap_err().code,
            RecordingErrorCode::PermissionDenied
        );
        assert_eq!(controller.status().state, RecordingState::Unavailable);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn asynchronous_capture_failure_stops_the_session_and_detaches_the_tap() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(Controlled {
        fake: FakeRecordingBackend::default(),
        status: Default::default(),
        fail_start: false,
    });
    let tap = AudioTap::new();
    let controller = RecordingController::with_backend(
        settings(dir.path()),
        None,
        Some(tap.clone()),
        backend.clone(),
    );
    let mut events = controller.subscribe();
    controller.start().await.unwrap();
    backend.status.get().unwrap().send_modify(|s| {
        s.error_code = Some(RecordingErrorCode::EncoderFailed);
        s.error_detail = Some("stream stopped".into());
    });
    let failed = automatic_stop(&mut events).await;
    assert_eq!(failed.state, RecordingState::Failed);
    assert_eq!(failed.error_code, Some(RecordingErrorCode::EncoderFailed));
    assert_eq!(failed.error_detail.as_deref(), Some("stream stopped"));
    assert_eq!(fs::read(failed.last_file.unwrap()).unwrap(), b"fake-mp4");
    assert!(!tap.is_active());
}

#[test]
fn delayed_packet_cannot_reintroduce_protected_samples_after_resume() {
    let tap = AudioTap::new();
    let mut mixer = AudioMixer::subscribe(&tap, 0);
    tap.try_push_mic(100_000_000, &[500; 320]);
    mixer.drain(120_000_000, true, |_, _| panic!("protected audio"));
    mixer.drain(90_000_000, false, |_, _| panic!("video only"));
    tap.try_push_mic(100_000_000, &[500; 320]);
    mixer.drain(140_000_000, false, |_, _| panic!("stale audio"));
    assert!(!mixer.has_audio());
}

#[test]
fn predicted_playback_does_not_skip_earlier_mic_audio() {
    let tap = AudioTap::new();
    let mut mixer = AudioMixer::subscribe(&tap, 1_000_000_000);
    // The output callback runs before its scheduled playback. The input
    // callback delivers a packet covering the interval just before it.
    tap.try_push_playback(1_020_000_000, &[100; 480]);
    mixer.drain(1_005_000_000, false, |_, _| panic!("too early"));
    tap.try_push_mic(1_010_000_000, &[200; 320]);
    let mut pcm = Vec::new();
    mixer.drain(1_040_000_000, false, |start, samples| {
        assert_eq!(start, 480 + pcm.len() as u64);
        pcm.extend_from_slice(samples);
    });
    assert_eq!(pcm.len(), 1440);
    assert_eq!(&pcm[..480], &[200; 480]);
    assert_eq!(&pcm[480..960], &[300; 480]);
    assert_eq!(&pcm[960..], &[100; 480]);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_recording_probe_and_isolated_x11_mux() {
    use kiki_dive_runtime::recording::{audio::timestamp_ns, linux::LinuxRecorder};
    use std::process::Command;
    const MODE: &str = "DESKDIVE_TEST_FFMPEG";
    let mut config = RecordingSettings::default();
    match std::env::var(MODE).as_deref() {
        Ok("missing") => {
            let error = LinuxRecorder.probe(&config).unwrap_err();
            assert_eq!(error.code, RecordingErrorCode::NoFfmpeg);
            assert!(error.detail.contains("PATH"));
            return;
        }
        Ok("wayland") => {
            assert_eq!(
                LinuxRecorder.probe(&config).unwrap_err().code,
                RecordingErrorCode::Unavailable
            );
            config.include_hud = false;
            assert_eq!(
                LinuxRecorder.probe(&config).unwrap_err().code,
                RecordingErrorCode::CleanUnsupported
            );
            return;
        }
        Ok("x11") => {}
        _ => {
            let exe = std::env::current_exe().unwrap();
            let args = [
                "--exact",
                "linux_recording_probe_and_isolated_x11_mux",
                "--test-threads=1",
                "-q",
            ];
            assert!(
                Command::new(&exe)
                    .args(args)
                    .env(MODE, "missing")
                    .env("PATH", "")
                    .status()
                    .unwrap()
                    .success()
            );
            if Command::new("ffmpeg").arg("-version").output().is_err() {
                return;
            }
            assert!(
                Command::new(&exe)
                    .args(args)
                    .env(MODE, "wayland")
                    .env("WAYLAND_DISPLAY", "test")
                    .status()
                    .unwrap()
                    .success()
            );
            if Command::new("ffprobe").arg("-version").output().is_err() {
                return;
            }
            let result = Command::new("xvfb-run")
                .args(["-a", "-s", "-screen 0 320x200x24"])
                .arg(exe)
                .args(args)
                .env_remove("WAYLAND_DISPLAY")
                .env("XDG_SESSION_TYPE", "x11")
                .env(MODE, "x11")
                .status();
            if matches!(&result, Err(e) if e.kind()==std::io::ErrorKind::NotFound) {
                return;
            }
            assert!(result.unwrap().success());
            return;
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    runtime.block_on(async {
        let tap = AudioTap::new();
        let controller = RecordingController::new(
            settings(dir.path()),
            Some("screen".into()),
            Some(tap.clone()),
        );
        let mut events = controller.subscribe();
        for with_audio in [false, true] {
            let active = controller.start().await.unwrap();
            assert_eq!(active.state, RecordingState::Recording);
            assert!(!active.has_audio);
            tokio::time::sleep(Duration::from_millis(220)).await;
            if with_audio {
                tap.try_push_mic(timestamp_ns(), &[1000; 320]);
                tap.try_push_playback(timestamp_ns(), &[2000; 480]);
                tokio::time::timeout(Duration::from_secs(3), events.wait_for(|s| s.has_audio))
                    .await
                    .unwrap()
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let done = controller.stop().await.unwrap();
            assert!(!tap.is_active());
            assert_eq!(done.has_audio, with_audio);
            let probe = Command::new("ffprobe")
                .args(["-v", "error", "-show_streams", "-of", "json"])
                .arg(done.last_file.unwrap())
                .output()
                .unwrap();
            assert!(
                probe.status.success(),
                "{}",
                String::from_utf8_lossy(&probe.stderr)
            );
            let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let streams = info["streams"].as_array().unwrap();
            assert_eq!(streams.len(), 1 + usize::from(with_audio));
            assert_eq!(streams[0]["codec_name"], "h264");
            assert_eq!(streams[0]["width"], 320);
            assert_eq!(streams[0]["height"], 200);
            if with_audio {
                assert_eq!(streams[1]["codec_name"], "aac");
                assert_eq!(streams[1]["sample_rate"], "48000");
                assert_eq!(streams[1]["channels"], 1);
                assert!(
                    streams[1]["start_time"]
                        .as_str()
                        .unwrap()
                        .parse::<f64>()
                        .unwrap()
                        > 0.1
                );
            }
        }
    });
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
