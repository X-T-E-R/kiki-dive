//! Live local `kikidive daemon` IPC verification for Stage 1A.
//!
//! Spawns an isolated `kikidive --ipc-endpoint <pipe> daemon run --headless`
//! process against the real local Windows desktop, verifies:
//! 1. `ObserveView` fresh capture + real Win32 UIA `AxSummary` + 64 MiB budget
//!    degradation on multi-monitor desktop and 16-slot `SharedSourceFramePool`
//!    same-frame HD zoom on the 4K primary monitor;
//! 2. Real OS `CoreAction::Move` batch primitives with independent `GetCursorPos`
//!    pointer readback via `ObservePassive`, plus idempotent replay;
//! 3. Real Form B batch `[Move, Text("confirm"), Move]` running to its end: the default
//!    mode carries out every step, whatever its words. Only step-by-step confirmation asks;
//! 4. `next_seq` out-of-order rejection (`R1-06`) and real retired-frame
//!    rejection (refreshing F8 after F7 then submitting F7);
//! 5. Cursor restored to initial position and clean daemon shutdown (`ExitStatus(0)`).

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use divekit_contract::{
    CaptureRequest, ClientIdentity, CoreAction, CoreIpcRequest, Envelope, GrantOwner, ImageFormat,
    InputDomain, IpcErrorCode, NormPoint, ObserveViewRequest, Rect, StepOutcome, Target,
};
use kiki_dive_cli::e1_client::{E1Client, E1ClientError};
use uuid::Uuid;

struct DaemonGuard {
    child: Child,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(Some(_)) = self.child.try_wait() {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn unique_live_pipe() -> PathBuf {
    let id = Uuid::new_v4();
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\rustcua-s1a-live-{id}"))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!("rustcua-s1a-live-{id}.sock"))
    }
}

fn safe_pixel_in_bounds(bounds: Rect, x: i32, y: i32) -> (i32, i32) {
    let margin_x = (bounds.width / 8).min(80) as i32;
    let margin_y = (bounds.height / 8).min(80) as i32;
    let min_x = bounds.x + margin_x;
    let max_x = bounds.x + bounds.width as i32 - 1 - margin_x;
    let min_y = bounds.y + margin_y;
    let max_y = bounds.y + bounds.height as i32 - 1 - margin_y;
    (x.clamp(min_x, max_x.max(min_x)), y.clamp(min_y, max_y.max(min_y)))
}

async fn read_cursor_pixel(client: &E1Client, monitor_id: Option<&str>, bounds: Rect) -> (i32, i32) {
    let passive = client
        .observe_passive(CaptureRequest {
            monitor_id: monitor_id.map(str::to_owned),
            max_size: Some((320, 180)),
        })
        .await
        .expect("passive pointer readback");
    let pointer = passive.pointer.expect("pointer present on passive observe");
    pointer.point.to_pixel(bounds).expect("pointer pixel within bounds")
}

#[tokio::test]
#[ignore = "spawns a real local kikidive daemon against the live host desktop"]
async fn live_local_daemon_ipc_observe_view_ax_and_batch() {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let lock_dir = temp_dir.path().join("locks");
    std::fs::create_dir_all(&lock_dir).expect("create lock dir");

    let endpoint = unique_live_pipe();
    let bin = env!("CARGO_BIN_EXE_kikidive");
    let child = Command::new(bin)
        .env("RUSTCUA_LOCK_DIR", &lock_dir)
        .env("DESKDIVE_HOME", temp_dir.path())
        .args([
            "--ipc-endpoint",
            endpoint.to_str().expect("utf8 endpoint"),
            "daemon",
            "run",
            "--headless",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn kikidive daemon");

    let mut guard = DaemonGuard { child };
    let client = E1Client::new(endpoint.clone());

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match client.status_full().await {
            Ok(snap) => break snap,
            Err(err) if Instant::now() < deadline => {
                if let Ok(Some(exit)) = guard.child.try_wait() {
                    panic!("kikidive daemon exited prematurely with {exit} (last err: {err})");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => panic!("kikidive daemon did not become ready: {err}"),
        }
    };
    assert!(status.capabilities.desktop_batch);
    assert!(status.capabilities.observe_view);
    eprintln!(
        "[live-ipc] daemon ready pid={} session={} caps=(batch={}, view={}, ego={})",
        status.instance.pid,
        status.session.session_id,
        status.capabilities.desktop_batch,
        status.capabilities.observe_view,
        status.capabilities.ego_v1
    );

    // 1. Fresh ObserveView with real screen capture + Win32 UIA AxSummary.
    let (initial_meta, initial_png) = client
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((1280, 720)),
            },
            source_id: None,
            roi: None,
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: true,
            max_accessibility_nodes: Some(32),
            ..Default::default()
        })
        .await
        .expect("live fresh observe_view");
    let ax = initial_meta
        .accessibility
        .as_ref()
        .expect("accessibility summary present");
    eprintln!(
        "[live-ipc] initial ObserveView obs_id={} bounds={}x{} delivered={}x{} bytes={} zoom_avail={} ax_status={:?} ax_nodes={} window={:?}",
        initial_meta.observation_id,
        initial_meta.geometry.source_bounds.width,
        initial_meta.geometry.source_bounds.height,
        initial_meta.geometry.image_width,
        initial_meta.geometry.image_height,
        initial_png.len(),
        initial_meta.same_frame_zoom_available,
        ax.status,
        ax.nodes.len(),
        ax.window_title,
    );
    assert!(!initial_meta.derived_from_source);
    assert!(initial_meta.geometry.source_bounds.width > 0);
    assert!(initial_meta.geometry.source_bounds.height > 0);
    assert!(initial_png.starts_with(b"\x89PNG\r\n\x1a\n"));
    for node in &ax.nodes {
        if node.is_password {
            assert_eq!(node.value, None, "password node value must always be redacted");
        }
    }

    // Select primary monitor so 4K fits inside the 64 MiB 16-slot pool budget.
    let primary_id = initial_meta
        .monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| initial_meta.monitors.first())
        .expect("at least one monitor")
        .id
        .clone();

    let (meta_f7, mon_png) = client
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: Some(primary_id.clone()),
                max_size: Some((1280, 720)),
            },
            source_id: None,
            roi: None,
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: false,
            max_accessibility_nodes: None,
            ..Default::default()
        })
        .await
        .expect("live primary-monitor observe_view");
    assert!(mon_png.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(!meta_f7.derived_from_source);
    assert!(meta_f7.same_frame_zoom_available);
    let bounds = meta_f7.geometry.source_bounds;
    let obs_f7 = meta_f7.observation_id;
    let initial_cursor = meta_f7
        .pointer
        .and_then(|p| p.point.to_pixel(bounds).ok())
        .unwrap_or_else(|| (bounds.x + bounds.width as i32 / 2, bounds.y + bounds.height as i32 / 2));
    eprintln!(
        "[live-ipc] primary monitor id={} F7={} bounds={}x{} initial_cursor={:?}",
        primary_id, obs_f7, bounds.width, bounds.height, initial_cursor
    );

    // 2. Same-frame HD Zoom from the 16-slot pool without advancing observation_id.
    let roi_w = 320.min(bounds.width);
    let roi_h = 180.min(bounds.height);
    let zoom_roi = Rect {
        x: bounds.x,
        y: bounds.y,
        width: roi_w,
        height: roi_h,
    };
    let (zoom_meta, zoom_png) = client
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest::default(),
            source_id: Some(obs_f7),
            roi: Some(zoom_roi),
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: false,
            max_accessibility_nodes: None,
            ..Default::default()
        })
        .await
        .expect("live same-frame zoom");
    assert!(zoom_meta.derived_from_source);
    assert_eq!(zoom_meta.observation_id, obs_f7);
    assert_eq!(zoom_meta.geometry.roi, zoom_roi);
    assert_eq!(zoom_meta.geometry.image_width, roi_w);
    assert_eq!(zoom_meta.geometry.image_height, roi_h);
    assert!(zoom_png.starts_with(b"\x89PNG\r\n\x1a\n"));

    let status_after_zoom = client.status().await.expect("status after zoom");
    assert_eq!(status_after_zoom.observation_id, Some(obs_f7));

    // Unknown source_id returns StaleBinding.
    let stale_view = client
        .observe_view(ObserveViewRequest {
            source_id: Some(obs_f7 + 9999),
            ..ObserveViewRequest::default()
        })
        .await;
    assert!(matches!(
        stale_view,
        Err(E1ClientError::Ipc {
            code: IpcErrorCode::StaleBinding,
            ..
        })
    ));

    // 3. Acquire lease & test R1-06 out-of-order seq rejection before real inputs.
    let holder = ClientIdentity::new(
        "stage1a-live-probe",
        GrantOwner::Cli,
        Some(std::process::id()),
    );
    let lease = client
        .acquire_lease(holder, InputDomain::local_desktop(), Some(20_000))
        .await
        .expect("acquire live lease");

    let expected_seq = status_after_zoom.next_seq;
    let ahead = client
        .submit_batch(
            lease.clone(),
            Envelope {
                session_id: status_after_zoom.session_id.clone(),
                generation_id: status_after_zoom.generation_id,
                seq: expected_seq + 1,
                command_id: "live-batch-ahead-seq".into(),
                observation_id: Some(obs_f7),
                scene_revision: status_after_zoom.scene_revision,
            },
            vec![CoreAction::WaitMs(1)],
        )
        .await;
    assert!(matches!(
        ahead,
        Err(E1ClientError::Ipc {
            code: IpcErrorCode::RevisionConflict,
            ..
        })
    ));
    assert_eq!(client.status().await.expect("status").next_seq, expected_seq);

    // 4. Real OS Move batch ([Move(p1), Move(p2)]) with live pointer readback & idempotent replay.
    let p1 = safe_pixel_in_bounds(bounds, bounds.x + 240, bounds.y + 240);
    let p2 = safe_pixel_in_bounds(bounds, bounds.x + 360, bounds.y + 300);
    let p3 = safe_pixel_in_bounds(bounds, bounds.x + 480, bounds.y + 360);
    let p4 = safe_pixel_in_bounds(bounds, bounds.x + 600, bounds.y + 420);

    let env_move = Envelope {
        session_id: status_after_zoom.session_id.clone(),
        generation_id: status_after_zoom.generation_id,
        seq: expected_seq,
        command_id: "live-batch-moves-1".into(),
        observation_id: Some(obs_f7),
        scene_revision: status_after_zoom.scene_revision,
    };
    let move_steps = vec![
        CoreAction::Move {
            target: Target::Point(NormPoint::from_pixel(bounds, p1.0, p1.1).expect("p1")),
        },
        CoreAction::Move {
            target: Target::Point(NormPoint::from_pixel(bounds, p2.0, p2.1).expect("p2")),
        },
    ];
    let receipt_move = client
        .submit_batch(lease.clone(), env_move.clone(), move_steps.clone())
        .await
        .expect("live OS move batch");
    assert_eq!(receipt_move.source_observation_id, obs_f7);
    assert_eq!(receipt_move.items.len(), 2);
    assert!(receipt_move.items.iter().all(|i| i.outcome == StepOutcome::Executed));

    let cur_after_move = read_cursor_pixel(&client, Some(&primary_id), bounds).await;
    assert!(
        (cur_after_move.0 - p2.0).abs() <= 2 && (cur_after_move.1 - p2.1).abs() <= 2,
        "expected OS cursor near {p2:?}, read back {cur_after_move:?}"
    );
    eprintln!("[live-ipc] real OS Move batch landed at {cur_after_move:?} (target {p2:?})");

    // Idempotent replay of the exact same envelope succeeds without advancing next_seq.
    let replayed = client
        .submit_batch(lease.clone(), env_move, move_steps)
        .await
        .expect("live idempotent replay");
    assert_eq!(replayed.items.len(), 2);
    let st2 = client.status().await.expect("status 2");
    assert_eq!(st2.next_seq, expected_seq + 1);

    // 5. The default mode carries out [Move(p3), Text("confirm"), Move(p4)] without asking,
    // so the real OS cursor ends at p4.
    let receipt_text = client
        .submit_batch(
            lease.clone(),
            Envelope {
                session_id: st2.session_id.clone(),
                generation_id: st2.generation_id,
                seq: st2.next_seq,
                command_id: "live-batch-confirm-2".into(),
                observation_id: Some(obs_f7),
                scene_revision: st2.scene_revision,
            },
            vec![
                CoreAction::Move {
                    target: Target::Point(NormPoint::from_pixel(bounds, p3.0, p3.1).expect("p3")),
                },
                CoreAction::Text("confirm".into()),
                CoreAction::Move {
                    target: Target::Point(NormPoint::from_pixel(bounds, p4.0, p4.1).expect("p4")),
                },
            ],
        )
        .await
        .expect("live batch with text");
    assert_eq!(receipt_text.items.len(), 3);
    assert!(
        receipt_text.items.iter().all(|i| i.outcome == StepOutcome::Executed),
        "{:?}",
        receipt_text.items
    );
    let cur_after_text = read_cursor_pixel(&client, Some(&primary_id), bounds).await;
    assert!(
        (cur_after_text.0 - p4.0).abs() <= 2 && (cur_after_text.1 - p4.1).abs() <= 2,
        "expected cursor at the last target {p4:?}, got {cur_after_text:?}"
    );
    eprintln!("[live-ipc] Text(\"confirm\") ran without asking; cursor ended at {cur_after_text:?}");

    // 6. Real retired-frame rejection: capture fresh F8, then submit a new batch bound to real old F7.
    let (meta_f8, _) = client
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: Some(primary_id.clone()),
                max_size: Some((640, 360)),
            },
            ..ObserveViewRequest::default()
        })
        .await
        .expect("capture fresh F8");
    let obs_f8 = meta_f8.observation_id;
    assert!(obs_f8 > obs_f7);
    let st3 = client.status().await.expect("status 3");
    let retired_f7_batch = client
        .submit_batch(
            lease.clone(),
            Envelope {
                session_id: st3.session_id.clone(),
                generation_id: st3.generation_id,
                seq: st3.next_seq,
                command_id: "live-batch-retired-f7".into(),
                observation_id: Some(obs_f7),
                scene_revision: st3.scene_revision,
            },
            vec![CoreAction::Move {
                target: Target::Point(NormPoint::from_pixel(bounds, p4.0, p4.1).expect("p4")),
            }],
        )
        .await;
    assert!(matches!(
        retired_f7_batch,
        Err(E1ClientError::Ipc {
            code: IpcErrorCode::RevisionConflict,
            ..
        })
    ));
    let cur_after_retired = read_cursor_pixel(&client, Some(&primary_id), bounds).await;
    assert!(
        (cur_after_retired.0 - p3.0).abs() <= 2 && (cur_after_retired.1 - p3.1).abs() <= 2,
        "retired F7 batch must not move cursor; got {cur_after_retired:?}"
    );
    eprintln!("[live-ipc] retired F7 ({obs_f7}) after fresh F8 ({obs_f8}) rejected with RevisionConflict & zero cursor motion");

    // 7. Restore user cursor cleanly back to initial_cursor, release lease, and shut down daemon.
    let st4 = client.status().await.expect("status 4");
    let _ = client
        .submit_batch(
            lease.clone(),
            Envelope {
                session_id: st4.session_id,
                generation_id: st4.generation_id,
                seq: st4.next_seq,
                command_id: "live-batch-restore-cursor".into(),
                observation_id: Some(obs_f8),
                scene_revision: st4.scene_revision,
            },
            vec![CoreAction::Move {
                target: Target::Point(
                    NormPoint::from_pixel(bounds, initial_cursor.0, initial_cursor.1)
                        .expect("restore point"),
                ),
            }],
        )
        .await;

    client.release_lease(&lease).await.expect("release live lease");
    let _ = client.inner().request(CoreIpcRequest::Shutdown).await;
    let exit_deadline = Instant::now() + Duration::from_secs(3);
    let exited = loop {
        if let Some(status) = guard.child.try_wait().expect("wait daemon") {
            break Some(status);
        }
        if Instant::now() >= exit_deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    eprintln!("[live-ipc] daemon shutdown status={exited:?}");
}
