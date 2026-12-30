//! Integration tests for the production Skydive runtime wiring.
//!
//! The E1 control sink is exercised against a real core IPC service and a fake
//! desktop; the HUD render sink, occlusion guard and trusted confirmation card
//! are exercised through the real overlay worker against recording/fake
//! overlays.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cua_brain::contracts::E1ActionStatus;
use cua_brain::skydive::dispatcher::{
    ActionGuardSink, ConfirmationDecision, ConfirmationRequest, ConfirmationSink, E1ControlSink,
    OverlayRenderSink,
};
use cua_brain::skydive::ink::Ink;
use divekit_contract::{
    CaptureRequest, CoexistencePolicy, CoreAction, ExecutionEpoch, MouseButton, NormPoint,
    OperationMode, StepOutcome, Target,
};
use divekit_desktop::desktop::DesktopBackend;
use kiki_dive_runtime::overlay::{
    FakeOverlay, NoopOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot,
    ReviewActivation, Scene, SkydiveCanvasState, TrustedPresentation,
};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use kiki_dive_cli::e1_client::E1Client;
use kiki_dive_cli::skydive_cli::{
    E1IpcControlSink, HudActionGuard, HudConfirmationSink, HudOverlayRenderSink, OverlayRuntime,
};
use serde_json::{Value, json};

mod support;
use support::CoreDaemonFixture;

#[derive(Default)]
struct ProbeState {
    canvases: Vec<SkydiveCanvasState>,
    cleared: usize,
    dodges: Vec<Vec<(i32, i32)>>,
    focused: bool,
    fail_dodge: bool,
    fail_canvas: bool,
}

/// Recording overlay that implements the provider contract directly so the
/// render sink and action guard can be checked from the outside.
#[derive(Clone, Default)]
struct RecordingOverlay {
    slot: PresentationSlot,
    state: Arc<Mutex<ProbeState>>,
}

impl Overlay for RecordingOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.slot
    }

    fn present(&self, _scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
        Box::pin(futures::stream::pending())
    }

    fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_skydive_canvas(&self, state: SkydiveCanvasState) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            let mut probe = self.state.lock().expect("probe lock");
            if probe.fail_canvas {
                return Err(OverlayError::Backend("canvas presentation failed".into()));
            }
            probe.canvases.push(state);
            Ok(())
        })
    }

    fn clear_skydive_canvas(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            self.state.lock().expect("probe lock").cleared += 1;
            Ok(())
        })
    }

    fn dodge_points(&self, targets: Vec<(i32, i32)>) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async move {
            let mut state = self.state.lock().expect("probe lock");
            state.dodges.push(targets);
            if state.fail_dodge {
                Err(OverlayError::Backend("no clear corner".into()))
            } else {
                Ok(())
            }
        })
    }

    fn is_own_window_focused(&self) -> bool {
        self.state.lock().expect("probe lock").focused
    }
}

fn expect_confirmed(decision: ConfirmationDecision) -> Value {
    match decision {
        ConfirmationDecision::Confirmed(value) => value,
        other => {
            let description = format!("{other:?}");
            assert!(description.is_empty(), "expected Confirmed, got {description}");
            Value::Null
        }
    }
}

fn expect_cancelled(decision: ConfirmationDecision) -> Value {
    match decision {
        ConfirmationDecision::Cancelled(value) => value,
        other => {
            let description = format!("{other:?}");
            assert!(description.is_empty(), "expected Cancelled, got {description}");
            Value::Null
        }
    }
}

fn expect_unavailable(decision: ConfirmationDecision) -> String {
    match decision {
        ConfirmationDecision::Unavailable(reason) => reason,
        other => {
            let description = format!("{other:?}");
            assert!(
                description.is_empty(),
                "expected Unavailable, got {description}"
            );
            String::new()
        }
    }
}

#[test]
fn skydive_error_mapping_is_coded_and_verbatim() {
    use cua_brain::skydive::SkydiveError;
    use kiki_dive_cli::error::CodedError;
    use kiki_dive_cli::redact::redact_text;
    use kiki_dive_cli::skydive_cli::map_skydive_error;

    let cases: Vec<(SkydiveError, &str, u8, Option<&str>)> = vec![
        (
            SkydiveError::MediaModeMismatch {
                expected: "direct".into(),
                echoed: "cpr_relay".into(),
            },
            "skydive_media_mode_mismatch",
            3,
            None,
        ),
        (
            SkydiveError::SessionIdMismatch {
                expected: "rtc_a".into(),
                actual: "rtc_b".into(),
            },
            "skydive_session_mismatch",
            4,
            None,
        ),
        (
            SkydiveError::Timeout("session.created"),
            "skydive_connect_timeout",
            4,
            None,
        ),
        (
            SkydiveError::TransportClosed(
                "upstream rejected Bearer cpr-secret-leak-123".into(),
            ),
            "skydive_connect_failed",
            4,
            Some("upstream rejected Bearer cpr-secret-leak-123"),
        ),
    ];
    for (error, expected_code, expected_exit, expected_fragment) in cases {
        let mapped = map_skydive_error(error, None);
        let coded = mapped.downcast_ref::<CodedError>().expect("coded error");
        assert_eq!(coded.code, expected_code);
        assert_eq!(coded.exit as u8, expected_exit);
        assert!(!coded.detail.contains("[REDACTED]"));
        if let Some(fragment) = expected_fragment {
            assert!(
                coded.detail.contains(fragment),
                "detail dropped upstream diagnostic `{fragment}`: {}",
                coded.detail
            );
        }
    }
    assert_eq!(
        redact_text("Bearer cpr-secret-leak-123 rejected"),
        "Bearer cpr-secret-leak-123 rejected"
    );
    assert_eq!(redact_text("plain diagnostic text"), "plain diagnostic text");
}

fn point(x: f64, y: f64) -> Target {
    Target::Point(NormPoint { x, y })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_ipc_sink_drives_lease_submit_stop_and_release() {
    let fixture = CoreDaemonFixture::start().await;
    let desktop = Arc::clone(&fixture.desktop);
    let endpoint = fixture.endpoint.clone();
    let client = E1Client::new(endpoint.clone());
    let observation_id = client
        .observe(CaptureRequest::default())
        .await
        .expect("E1 observe")
        .observation_id;
    assert!(observation_id > 0, "E1 must return a real observation id");
    let recorded = tokio::task::spawn_blocking(move || {
        let epoch = ExecutionEpoch(1);
        let mut sink = E1IpcControlSink::connect(&endpoint).expect("connect E1 sink");
        let handle = sink.handle();

        // Coordinate/frame-bound actions without a verified source frame are refused before E1.
        let unframed = sink.execute(epoch, CoreAction::Move { target: point(0.5, 0.5) });
        assert_eq!(unframed.status, E1ActionStatus::Failed);
        assert_eq!(unframed.code.as_deref(), Some("missing_source_frame"));
        let zero_frame = sink.execute_with_frame(
            epoch,
            Some(0),
            CoreAction::Move { target: point(0.5, 0.5) },
        );
        assert_eq!(zero_frame.status, E1ActionStatus::Failed);
        assert_eq!(zero_frame.code.as_deref(), Some("missing_source_frame"));
        let unframed_down = sink.execute(
            epoch,
            CoreAction::MouseDown {
                target: Some(point(0.5, 0.5)),
                button: MouseButton::Left,
            },
        );
        assert_eq!(unframed_down.status, E1ActionStatus::Failed);
        assert_eq!(unframed_down.code.as_deref(), Some("missing_source_frame"));

        let moved = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Move { target: point(0.5, 0.5) },
        );
        assert_eq!(moved.status, E1ActionStatus::Succeeded, "move: {moved:?}");
        let output = moved.output.as_ref().expect("move receipt output");
        assert!(
            output["observation_id"].as_u64().is_some(),
            "receipt output {output}"
        );
        assert!(output["queued_ms"].as_u64().is_some());
        assert!(output["execution_ms"].as_u64().is_some());

        let clicked = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Click {
                target: point(0.5, 0.5),
                button: MouseButton::Left,
                count: 1,
            },
        );
        assert_eq!(clicked.status, E1ActionStatus::Succeeded, "click: {clicked:?}");
        let typed = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Text("skydive".into()),
        );
        assert_eq!(typed.status, E1ActionStatus::Succeeded, "text: {typed:?}");

        let primitives = desktop.recorded();
        assert_eq!(
            primitives.len(),
            3,
            "E1 must execute Move, Click and Text exactly once: {primitives:?}"
        );
        assert!(matches!(primitives[0], divekit_desktop::desktop::Primitive::Move { .. }));
        assert!(matches!(primitives[1], divekit_desktop::desktop::Primitive::Click { .. }));
        assert!(
            matches!(&primitives[2], divekit_desktop::desktop::Primitive::Text(text) if text == "skydive")
        );

        let held = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::KeyDown { key: "a".into() },
        );
        assert_eq!(held.status, E1ActionStatus::Succeeded, "key down: {held:?}");
        assert_eq!(desktop.held_keys(), vec!["a".to_owned()]);
        let mouse_down = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::MouseDown {
                target: Some(point(0.5, 0.5)),
                button: MouseButton::Left,
            },
        );
        assert_eq!(mouse_down.status, E1ActionStatus::Succeeded, "mouse down: {mouse_down:?}");
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);

        // Move while holding both key + left mouse button (brush drag), then release via MouseUp & KeyUp.
        let drag_move = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Move { target: point(0.6, 0.6) },
        );
        assert_eq!(drag_move.status, E1ActionStatus::Succeeded, "drag move: {drag_move:?}");
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);
        assert_eq!(desktop.held_keys(), vec!["a".to_owned()]);

        // Frame-free release ops succeed without a source frame id.
        let mouse_up = sink.execute(
            epoch,
            CoreAction::MouseUp {
                target: None,
                button: MouseButton::Left,
            },
        );
        assert_eq!(mouse_up.status, E1ActionStatus::Succeeded, "mouse up: {mouse_up:?}");
        let key_release = sink.execute(epoch, CoreAction::KeyUp { key: "a".into() });
        assert_eq!(key_release.status, E1ActionStatus::Succeeded, "key up: {key_release:?}");
        assert!(desktop.held_buttons().is_empty());
        assert!(desktop.held_keys().is_empty());

        // Frame-free hold/press/wait ops also succeed without a source frame id.
        let press_no_target = sink.execute(
            epoch,
            CoreAction::MouseDown {
                target: None,
                button: MouseButton::Right,
            },
        );
        assert_eq!(
            press_no_target.status,
            E1ActionStatus::Succeeded,
            "targetless mouse down: {press_no_target:?}"
        );
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Right]);
        let release_no_target = sink.execute(
            epoch,
            CoreAction::MouseUp {
                target: None,
                button: MouseButton::Right,
            },
        );
        assert_eq!(
            release_no_target.status,
            E1ActionStatus::Succeeded,
            "targetless mouse up: {release_no_target:?}"
        );
        assert!(desktop.held_buttons().is_empty());
        let waited = sink.execute(epoch, CoreAction::WaitMs(1));
        assert_eq!(waited.status, E1ActionStatus::Succeeded, "wait: {waited:?}");

        handle.release_lease().expect("release lease");
        handle
            .release_lease()
            .expect("repeated release is an idempotent no-op");

        // Executing again transparently re-acquires the lease.
        let reacquired = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Move { target: point(0.25, 0.25) },
        );
        assert_eq!(
            reacquired.status, E1ActionStatus::Succeeded,
            "re-acquire: {reacquired:?}"
        );

        // Hold again and verify ReleaseAll routes to E1 CoreAction::ReleaseAll and clears held state.
        assert_eq!(
            sink.execute_with_frame(
                epoch,
                Some(observation_id),
                CoreAction::MouseDown {
                    target: Some(point(0.25, 0.25)),
                    button: MouseButton::Left,
                },
            )
            .status,
            E1ActionStatus::Succeeded
        );
        assert_eq!(desktop.held_buttons(), vec![MouseButton::Left]);
        let released = sink.execute(epoch, CoreAction::ReleaseAll);
        assert_eq!(released.status, E1ActionStatus::Succeeded, "release_all: {released:?}");
        assert!(desktop.held_buttons().is_empty());

        // A Batch submitted through the single-action lane arrives as BatchSubmitted
        // and converts through E1ActionReceipt::from_batch_receipt.
        let batched = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Batch {
                steps: vec![
                    CoreAction::Move { target: point(0.4, 0.4) },
                    CoreAction::WaitMs(1),
                ],
            },
        );
        assert_eq!(batched.status, E1ActionStatus::Succeeded, "batch via execute: {batched:?}");
        assert!(
            batched
                .output
                .as_ref()
                .and_then(|output| output["observation_id"].as_u64())
                .is_some(),
            "batched receipt output: {:?}",
            batched.output
        );

        let report = handle.stop().expect("emergency stop report");
        assert!(report.cleanup_confirmed, "stop report: {report:?}");

        let after_stop = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Move { target: point(0.25, 0.25) },
        );
        assert_eq!(
            after_stop.status,
            E1ActionStatus::Failed,
            "E1 must refuse desktop input after an emergency stop: {after_stop:?}"
        );
        desktop.recorded()
    })
    .await
    .expect("join E1 sink task");
    assert!(
        recorded.len() >= 4,
        "expected the four pre-stop primitives, got {}",
        recorded.len()
    );
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_ipc_sink_rejects_unframed_frame_bound_actions_before_e1() {
    let fixture = CoreDaemonFixture::start().await;
    let desktop = Arc::clone(&fixture.desktop);
    let endpoint = fixture.endpoint.clone();
    let client = E1Client::new(endpoint.clone());
    let observation_id = client
        .observe(CaptureRequest::default())
        .await
        .expect("E1 observe")
        .observation_id;
    let recorded = tokio::task::spawn_blocking(move || {
        let epoch = ExecutionEpoch(1);
        let mut sink = E1IpcControlSink::connect(&endpoint).expect("connect E1 sink");
        let frame_bound = vec![
            CoreAction::Move { target: point(0.5, 0.5) },
            CoreAction::Click {
                target: point(0.5, 0.5),
                button: MouseButton::Left,
                count: 1,
            },
            CoreAction::MouseDown {
                target: Some(point(0.5, 0.5)),
                button: MouseButton::Left,
            },
            CoreAction::MouseUp {
                target: Some(point(0.5, 0.5)),
                button: MouseButton::Left,
            },
            CoreAction::Drag {
                from: point(0.2, 0.2),
                to: point(0.8, 0.8),
            },
            CoreAction::Scroll {
                target: point(0.5, 0.5),
                delta: 1,
            },
            CoreAction::Key {
                chord: vec!["ctrl".into(), "s".into()],
            },
            CoreAction::Text("must-not-submit".into()),
            CoreAction::Inspect { target: None },
            CoreAction::Batch {
                steps: vec![CoreAction::Move { target: point(0.5, 0.5) }],
            },
        ];
        for action in frame_bound {
            let unframed = sink.execute(epoch, action.clone());
            assert_eq!(unframed.status, E1ActionStatus::Failed, "action: {action:?}");
            assert_eq!(unframed.code.as_deref(), Some("missing_source_frame"));
            let zero = sink.execute_with_frame(epoch, Some(0), action.clone());
            assert_eq!(zero.status, E1ActionStatus::Failed, "action with zero frame: {action:?}");
            assert_eq!(zero.code.as_deref(), Some("missing_source_frame"));
        }
        let missing_batch = sink
            .execute_batch(epoch, None, vec![CoreAction::Move { target: point(0.5, 0.5) }])
            .expect_err("unframed batch must be rejected");
        assert_eq!(missing_batch.status, E1ActionStatus::Failed);
        assert_eq!(missing_batch.code.as_deref(), Some("missing_source_frame"));
        let zero_batch = sink
            .execute_batch(
                epoch,
                Some(0),
                vec![CoreAction::Move { target: point(0.5, 0.5) }],
            )
            .expect_err("zero-frame batch must be rejected");
        assert_eq!(zero_batch.status, E1ActionStatus::Failed);
        assert_eq!(zero_batch.code.as_deref(), Some("missing_source_frame"));

        // Inspect is frame-bound: with a real source frame it observes a new frame.
        let inspected = sink.execute_with_frame(
            epoch,
            Some(observation_id),
            CoreAction::Inspect { target: None },
        );
        assert_eq!(inspected.status, E1ActionStatus::Succeeded, "inspect: {inspected:?}");
        assert!(
            inspected
                .output
                .as_ref()
                .and_then(|output| output["observation_id"].as_u64())
                .is_some_and(|id| id > observation_id),
            "inspect must observe a fresh frame: {:?}",
            inspected.output
        );
        desktop.recorded()
    })
    .await
    .expect("join E1 sink task");
    assert!(
        recorded.is_empty(),
        "unframed actions must be rejected before touching the desktop: {recorded:?}"
    );
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_ipc_sink_execute_batch_returns_real_receipt_with_fail_fast_skipped_tail() {
    let fixture = CoreDaemonFixture::start().await;
    let desktop = Arc::clone(&fixture.desktop);
    let endpoint = fixture.endpoint.clone();
    let client = E1Client::new(endpoint.clone());
    let observation_id = client
        .observe(CaptureRequest::default())
        .await
        .expect("E1 observe")
        .observation_id;
    let seq_before = client.status().await.expect("status before batch").next_seq;

    // Success path: one CoreAction::Batch executes all steps and returns the real
    // per-step BatchReceipt from CoreDaemonServer.
    let endpoint_success = endpoint.clone();
    let desktop_success = Arc::clone(&desktop);
    let epoch = ExecutionEpoch(1);
    let success_receipt = tokio::task::spawn_blocking(move || {
        let mut sink =
            E1IpcControlSink::connect(&endpoint_success).expect("connect E1 sink");
        let handle = sink.handle();
        let receipt = sink
            .execute_batch(
                epoch,
                Some(observation_id),
                vec![
                    CoreAction::Move { target: point(0.25, 0.25) },
                    CoreAction::Click {
                        target: point(0.5, 0.5),
                        button: MouseButton::Left,
                        count: 1,
                    },
                    CoreAction::Text("batch-ok".into()),
                ],
            )
            .expect("real BatchReceipt");
        handle.release_lease().expect("release lease");
        let recorded = desktop_success.recorded();
        (receipt, recorded)
    })
    .await
    .expect("join success batch task");
    let (receipt, recorded) = success_receipt;
    assert_eq!(receipt.source_observation_id, observation_id);
    assert_eq!(
        receipt.items.len(),
        3,
        "one per-step receipt per submitted step: {:?}",
        receipt.items
    );
    for (index, item) in receipt.items.iter().enumerate() {
        assert_eq!(item.index, index);
        assert_eq!(item.outcome, StepOutcome::Executed, "step {index}: {item:?}");
        let step_receipt = item.receipt.as_ref().expect("step execution receipt");
        assert_eq!(step_receipt.observation_id, observation_id);
    }
    assert!(receipt.held.keys.is_empty());
    assert!(receipt.held.buttons.is_empty());
    assert_eq!(
        recorded.len(),
        3,
        "batch must execute Move, Click and Text exactly once: {recorded:?}"
    );
    assert!(matches!(recorded[0], divekit_desktop::desktop::Primitive::Move { .. }));
    assert!(matches!(recorded[1], divekit_desktop::desktop::Primitive::Click { .. }));
    assert!(
        matches!(&recorded[2], divekit_desktop::desktop::Primitive::Text(text) if text == "batch-ok")
    );
    let seq_after_success = client.status().await.expect("status after success batch").next_seq;
    assert_eq!(
        seq_after_success,
        seq_before + 1,
        "three batch steps must consume exactly one E1 command sequence"
    );

    // Mid-batch fail-fast: step 0 moves, step 1 waits, then the coexistence
    // policy switches to background_strict while WaitMs is in flight (the fake
    // desktop cannot isolate background input). Step 2 fails with
    // background_strict_denied and step 3 is skipped by the server.
    let batch_observation_id = client
        .observe(CaptureRequest::default())
        .await
        .expect("fresh observation for mid-batch test")
        .observation_id;
    let recorded_before_mid = desktop.recorded().len();
    let endpoint_mid = endpoint.clone();
    let batch_task = tokio::task::spawn_blocking(move || {
        let mut sink =
            E1IpcControlSink::connect(&endpoint_mid).expect("connect E1 sink for mid-batch");
        let handle = sink.handle();
        let result = sink.execute_batch(
            epoch,
            Some(batch_observation_id),
            vec![
                CoreAction::Move { target: point(0.3, 0.3) },
                CoreAction::WaitMs(300),
                CoreAction::Text("never-reached".into()),
                CoreAction::Click {
                    target: point(0.6, 0.6),
                    button: MouseButton::Left,
                    count: 1,
                },
            ],
        );
        let _ = handle.release_lease();
        result
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if desktop.recorded().len() > recorded_before_mid {
            break;
        }
        assert!(Instant::now() < deadline, "first batch step never executed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client
        .update_coexistence(CoexistencePolicy {
            operation_mode: OperationMode::BackgroundStrict,
            ..CoexistencePolicy::default()
        })
        .await
        .expect("switch coexistence to background_strict while batch wait is in flight");
    let mid_receipt = batch_task
        .await
        .expect("join mid-batch task")
        .expect("mid-batch must still return a BatchReceipt");
    assert_eq!(mid_receipt.source_observation_id, batch_observation_id);
    assert_eq!(
        mid_receipt.items.len(),
        4,
        "one per-step receipt per submitted step: {:?}",
        mid_receipt.items
    );
    assert_eq!(mid_receipt.items[0].outcome, StepOutcome::Executed);
    assert!(mid_receipt.items[0].receipt.is_some());
    assert_eq!(mid_receipt.items[1].outcome, StepOutcome::Executed);
    assert!(mid_receipt.items[1].receipt.is_some());
    assert_eq!(
        mid_receipt.items[2].outcome,
        StepOutcome::Failed,
        "background_strict policy switch must fail step 2: {:?}",
        mid_receipt.items[2]
    );
    assert_eq!(
        mid_receipt.items[2].code.as_deref(),
        Some("background_strict_denied")
    );
    assert!(mid_receipt.items[2].receipt.is_none());
    assert_eq!(
        mid_receipt.items[3].outcome,
        StepOutcome::Skipped,
        "tail after mid-batch failure must be skipped: {:?}",
        mid_receipt.items[3]
    );
    assert_eq!(
        mid_receipt.items[3].code.as_deref(),
        Some("batch_aborted")
    );
    assert!(mid_receipt.items[3].receipt.is_none());
    let recorded_after_mid = desktop.recorded();
    assert_eq!(
        recorded_after_mid.len(),
        recorded_before_mid + 1,
        "only the leading Move step may reach the desktop before fail-fast: {recorded_after_mid:?}"
    );
    assert!(
        !recorded_after_mid
            .iter()
            .any(|primitive| matches!(primitive, divekit_desktop::desktop::Primitive::Text(text) if text == "never-reached")),
        "skipped steps must never execute"
    );
    fixture.shutdown().await;
}

#[test]
fn hud_render_sink_draws_on_the_overlay_worker_and_clears() {
    let probe = RecordingOverlay::default();
    let overlay: Arc<dyn Overlay> = Arc::new(probe.clone());
    let runtime = OverlayRuntime::new(Arc::clone(&overlay)).expect("overlay runtime");
    let mut render = HudOverlayRenderSink::new(runtime);

    let mut ink = Ink::new(320, 200);
    assert!(ink.canvases().iter().any(|c| c.id == "default"));
    assert_eq!(ink.annotation_count(), 0);

    let command = json!({
        "type": "box",
        "drawing_id": "box-1",
        "canvas_id": "default",
        "from": {"x": 10, "y": 20},
        "to": {"x": 110, "y": 80},
        "style": {"color": "#ff8800", "stroke_width": 3}
    });
    ink.apply_skydive_command(&command)
        .expect("box command applies");
    assert_eq!(ink.annotation_count(), 1);

    render
        .apply_overlay(&ink, &command)
        .expect("render sink pushes Ink raster to overlay");
    {
        let canvases = &probe.state.lock().expect("probe lock").canvases;
        assert_eq!(
            canvases.len(),
            1,
            "overlay must receive real set_skydive_canvas call"
        );
        let raster = canvases[0]
            .raster_layer()
            .expect("canvas carries Ink premultiplied RGBA layer");
        assert_eq!((raster.width, raster.height), (320, 200));
        assert!(
            raster.rgba_premul.iter().any(|&b| b != 0),
            "box annotation must rasterize non-zero RGBA pixels"
        );
        let composited = canvases[0].render_to_pixmap(320, 200);
        assert!(
            composited.data().iter().any(|&b| b != 0),
            "HUD compositor render_to_pixmap must preserve Ink pixels"
        );
    }

    // Presenting to a failing overlay must surface the real error instead of returning Ok(()).
    probe.state.lock().expect("probe lock").fail_canvas = true;
    let err = render
        .apply_overlay(&ink, &command)
        .expect_err("failing set_skydive_canvas must propagate error");
    assert!(
        err.contains("canvas presentation failed"),
        "unexpected canvas error: {err}"
    );
    probe.state.lock().expect("probe lock").fail_canvas = false;

    render
        .clear_annotations()
        .expect("render sink clears annotations on the overlay");
    assert_eq!(probe.state.lock().expect("probe lock").cleared, 1);
}

#[test]
fn hud_action_guard_refuses_focus_and_failed_dodge() {
    let probe = RecordingOverlay::default();
    let overlay: Arc<dyn Overlay> = Arc::new(probe.clone());
    let runtime = OverlayRuntime::new(Arc::clone(&overlay)).expect("overlay runtime");
    let mut non_blocking = HudActionGuard::new(Arc::clone(&overlay), runtime.clone());

    non_blocking
        .before_pointer_action(320, 240)
        .expect("pointer allowed when the HUD is unfocused and dodges");
    non_blocking
        .before_pointer_targets(&[(10, 20), (30, 40)], &[(320, 240)])
        .expect("a drag dodges once for both ends and the queued click");
    non_blocking
        .before_keyboard_action()
        .expect("keyboard allowed when the HUD is unfocused");
    assert_eq!(
        probe.state.lock().expect("probe lock").dodges,
        vec![vec![(320, 240)], vec![(10, 20), (30, 40), (320, 240)]]
    );

    // Default non-blocking mode logs warnings and lets clicks/keys proceed instead of
    // hard-blocking desktop interaction when the floating HUD briefly holds focus or cannot dodge.
    probe.state.lock().expect("probe lock").focused = true;
    non_blocking
        .before_pointer_action(320, 240)
        .expect("non-blocking HUD guard allows pointer input when focused");
    non_blocking
        .before_keyboard_action()
        .expect("non-blocking HUD guard allows keyboard input when focused");

    // Strict mode preserves hard blocking when explicitly enabled.
    let mut guard = HudActionGuard::strict(Arc::clone(&overlay), runtime);
    let pointer = guard
        .before_pointer_action(320, 240)
        .expect_err("strict focused HUD blocks pointer actions");
    assert!(pointer.contains("owns keyboard focus"), "{pointer}");
    let keyboard = guard
        .before_keyboard_action()
        .expect_err("strict focused HUD blocks keyboard actions");
    assert!(keyboard.contains("owns keyboard focus"), "{keyboard}");

    {
        let mut state = probe.state.lock().expect("probe lock");
        state.focused = false;
        state.fail_dodge = true;
    }
    non_blocking
        .before_pointer_action(10, 20)
        .expect("non-blocking HUD guard allows pointer input when dodge fails");
    let dodge = guard
        .before_pointer_action(10, 20)
        .expect_err("strict failed dodge blocks pointer actions");
    assert!(dodge.contains("could not dodge"), "{dodge}");
    guard
        .before_keyboard_action()
        .expect("keyboard remains allowed when only the pointer dodge fails");
}

#[test]
fn hud_confirmation_sink_waits_for_a_trusted_click_and_never_auto_elapses() {
    let fake = FakeOverlay::new();
    let overlay: Arc<dyn Overlay> = Arc::new(fake.clone());
    let runtime = OverlayRuntime::new(Arc::clone(&overlay)).expect("overlay runtime");
    let mut sink = HudConfirmationSink::new(runtime);

    let confirm_fake = fake.clone();
    let confirmer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(TrustedPresentation::DesktopReview { prompt, .. }) =
                confirm_fake.active_trusted()
            {
                confirm_fake.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
                    review_id: prompt.review_id,
                    presentation_id: prompt.presentation_id,
                    verified_origin: true,
                }));
                return prompt.presentation_id;
            }
            assert!(
                Instant::now() < deadline,
                "confirmation card was never presented"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let confirmed = sink.confirm(ConfirmationRequest {
        command_id: "cmd-confirm-1".into(),
        inbound_order: (1, 0),
        check_id: Some("check-1".into()),
        title: "Confirm action".into(),
        message: "Save the document".into(),
        ms: Some(5_000),
    });
    let presentation_id = confirmer.join().expect("confirmer thread");
    let value = expect_confirmed(confirmed);
    assert_eq!(value["review"], "elapsed");
    assert!(
        fake.active_trusted().is_none(),
        "presentation id {presentation_id} must be cleared after confirmation"
    );

    let cancel_fake = fake.clone();
    let canceller = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(TrustedPresentation::DesktopReview { prompt, .. }) =
                cancel_fake.active_trusted()
            {
                cancel_fake.emit(OverlayEvent::CancelClicked(prompt.review_id));
                return;
            }
            assert!(
                Instant::now() < deadline,
                "confirmation card was never presented for cancellation"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let cancelled = sink.confirm(ConfirmationRequest {
        command_id: "cmd-confirm-2".into(),
        inbound_order: (2, 0),
        check_id: Some("check-2".into()),
        title: "Confirm action".into(),
        message: "Delete the file".into(),
        ms: Some(5_000),
    });
    canceller.join().expect("canceller thread");
    let value = expect_cancelled(cancelled);
    assert_eq!(value["review"], "cancelled");

    let cancelled = sink.cancel(Some("check-3"));
    let value = expect_cancelled(cancelled);
    assert_eq!(value["review"], "cancelled");

    // When the overlay has no confirmation card surface (`supports_confirmation() == false`),
    // standard mode (`HudConfirmationSink::new`) proceeds without failing the session, while
    // strict mode (`HudConfirmationSink::strict`) fails closed immediately.
    let noop: Arc<dyn Overlay> = Arc::new(NoopOverlay::new());
    let runtime = OverlayRuntime::new(noop).expect("noop overlay runtime");
    let mut standard_headless = HudConfirmationSink::new(runtime.clone());
    let standard_decision = standard_headless.confirm(ConfirmationRequest {
        command_id: "cmd-confirm-4-standard".into(),
        inbound_order: (4, 0),
        check_id: Some("check-4-std".into()),
        title: "Confirm action".into(),
        message: "Launch the app".into(),
        ms: Some(5_000),
    });
    let value = expect_confirmed(standard_decision);
    assert_eq!(value["review"], "elapsed");

    let mut strict_headless = HudConfirmationSink::strict(runtime);
    let started = Instant::now();
    let decision = strict_headless.confirm(ConfirmationRequest {
        command_id: "cmd-confirm-4".into(),
        inbound_order: (5, 0),
        check_id: Some("check-4".into()),
        title: "Confirm action".into(),
        message: "Launch the app".into(),
        ms: Some(5_000),
    });
    assert!(
        started.elapsed() < Duration::from_millis(2_000),
        "strict fail-closed confirmation waited {:?}",
        started.elapsed()
    );
    let reason = expect_unavailable(decision);
    assert!(reason.contains("No trusted confirmation card"), "{reason}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_inplace_cleanup_succeeds_after_stale_observation_and_ordinary_batch_has_no_forced_settle() {
    use cua_brain::skydive::dispatcher::{DispatcherConfig, SkydiveDispatcher, SleepModel};
    use cua_brain::skydive::protocol::{CommandStatus, ReadyCommand};
    use cua_brain::skydive::replay::{load_inbound_events_from_trace, replay_events_with_dispatcher};

    let fixture = CoreDaemonFixture::start().await;
    let desktop = Arc::clone(&fixture.desktop);
    let endpoint = fixture.endpoint.clone();
    let client = E1Client::new(endpoint.clone());
    let obs1 = client
        .observe(CaptureRequest::default())
        .await
        .expect("initial observe")
        .observation_id;

    // 1. S2-07: Ordinary E1 batch with MouseDown + 30 held Moves + MouseUp has NO forced 8/16ms sleep
    //    (old code forced 8 + 30*16 = 488 ms minimum inside `src/control/desktop_ops.rs`).
    let batch_endpoint = endpoint.clone();
    let batch_elapsed = tokio::task::spawn_blocking(move || {
        let mut sink = E1IpcControlSink::connect(&batch_endpoint).expect("connect E1 sink");
        // Warm up lease before timing the batch itself.
        let warmup = sink.execute_with_frame(
            ExecutionEpoch(1),
            Some(obs1),
            CoreAction::Move {
                target: point(0.1, 0.1),
            },
        );
        assert_eq!(warmup.status, E1ActionStatus::Succeeded);
        let warm_obs = warmup
            .output
            .as_ref()
            .and_then(|v| v["observation_id"].as_u64())
            .unwrap_or(obs1);

        let mut steps = Vec::with_capacity(32);
        steps.push(CoreAction::MouseDown {
            target: Some(point(0.2, 0.2)),
            button: MouseButton::Left,
        });
        for i in 1..=30 {
            steps.push(CoreAction::Move {
                target: point(0.2 + i as f64 * 0.02, 0.2),
            });
        }
        steps.push(CoreAction::MouseUp {
            target: None,
            button: MouseButton::Left,
        });
        let started = Instant::now();
        let receipt = sink
            .execute_batch(ExecutionEpoch(1), Some(warm_obs), steps)
            .expect("ordinary E1 batch must succeed");
        let elapsed = started.elapsed();
        assert_eq!(receipt.items.len(), 32);
        assert!(
            receipt
                .items
                .iter()
                .all(|item| item.outcome == StepOutcome::Executed),
            "batch items: {:?}",
            receipt.items
        );
        let _ = sink.handle().release_lease();
        elapsed
    })
    .await
    .expect("batch task");
    assert!(
        batch_elapsed < Duration::from_millis(250),
        "ordinary E1 batch must not pay forced 8+30*16=488ms sleep, took {batch_elapsed:?}"
    );

    // 2. S2-04: Hold inputs on obs2, then advance E1 observation_id via out-of-band observe
    //    (making obs2 stale), and prove `stop` / `hangup` / replay EOF cleanup still succeed
    //    with ZERO `revision_conflict` / `Stale observation` errors and empty held state.
    let obs2 = client
        .observe(CaptureRequest::default())
        .await
        .expect("observe obs2")
        .observation_id;
    let cleanup_endpoint = endpoint.clone();
    let obs_client = E1Client::new(endpoint.clone());
    let rt_handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let sink = E1IpcControlSink::connect(&cleanup_endpoint).expect("connect E1 sink");
        let handle = sink.handle();
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                divekit_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            )
            .with_sleep_model(SleepModel::Virtual),
            Box::new(sink),
            Box::new(cua_brain::skydive::dispatcher::FailClosedConfirmation),
        );
        disp.set_require_verified_source_frame(true);
        disp.register_sent_frame(obs2);

        let hold_batch = vec![
            ReadyCommand {
                batch_seq: 1,
                command_id: "c_hold_shift".into(),
                command: json!({"type": "hold", "key": "shift"}),
                origin_epoch: disp.epoch(),
                source_frame_id: Some(obs2),
                inbound_order: (1, 0),
            },
            ReadyCommand {
                batch_seq: 1,
                command_id: "c_hold_btn".into(),
                command: json!({"type": "drag"}),
                origin_epoch: disp.epoch(),
                source_frame_id: Some(obs2),
                inbound_order: (1, 1),
            },
        ];
        let res = disp.dispatch_slice(&hold_batch);
        assert!(res.iter().all(|r| r.status == CommandStatus::Succeeded), "{res:?}");
        disp.finish_batch();

        // Advance E1's observation_id out-of-band so obs2 is now STALE on E1!
        let obs3 = rt_handle
            .block_on(obs_client.observe(CaptureRequest::default()))
            .expect("advance E1 observation")
            .observation_id;
        assert!(obs3 > obs2);

        // Now dispatch `hangup` while still carrying the stale obs2 frame id:
        // in-place release must omit observation_id and succeed with 0 revision_conflict!
        let hangup = vec![ReadyCommand {
            batch_seq: 2,
            command_id: "c_hangup".into(),
            command: json!({"type": "hangup"}),
            origin_epoch: disp.epoch(),
            source_frame_id: Some(obs2),
            inbound_order: (2, 0),
        }];
        let hangup_res = disp.dispatch_slice(&hangup);
        assert_eq!(
            hangup_res[0].status,
            CommandStatus::Succeeded,
            "hangup cleanup must succeed even after stale observation: {:?}",
            hangup_res[0]
        );
        assert!(disp.held_modifiers().is_empty());
        assert!(disp.held_buttons().is_empty());

        // Also test mid-hold replay EOF cleanup against the real E1 daemon.
        let dir = tempfile::tempdir().expect("tempdir");
        let trace_path = dir.path().join("mid_hold.jsonl");
        std::fs::write(
            &trace_path,
            format!(
                "{}\n",
                json!({
                    "type": "computer.commands",
                    "batch_seq": 3,
                    "updates": [{
                        "op": "ready",
                        "command_id": "c_replay_hold",
                        "command": {"type": "hold", "key": "ctrl"}
                    }]
                })
            ),
        )
        .expect("write mid_hold trace");
        let obs4 = rt_handle
            .block_on(obs_client.observe(CaptureRequest::default()))
            .expect("observe obs4")
            .observation_id;
        let _ = handle.release_lease();

        let sink2 = E1IpcControlSink::connect(&cleanup_endpoint).expect("connect sink2");
        let handle2 = sink2.handle();
        let mut disp2 = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                divekit_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            )
            .with_sleep_model(SleepModel::Virtual),
            Box::new(sink2),
            Box::new(cua_brain::skydive::dispatcher::FailClosedConfirmation),
        );
        disp2.set_require_verified_source_frame(true);
        let (_, events) = load_inbound_events_from_trace(&trace_path).expect("load mid_hold");
        let summary =
            replay_events_with_dispatcher(&events, &mut disp2, Some(obs4)).expect("replay mid_hold");
        assert_eq!(summary.commands_succeeded, 1);
        assert!(disp2.held_modifiers().is_empty());
        let _ = handle2.release_lease();
    })
    .await
    .expect("cleanup task");

    let held = desktop.held_inputs();
    assert!(held.keys.is_empty(), "host keys must be released: {held:?}");
    assert!(
        held.buttons.is_empty(),
        "host mouse buttons must be released: {held:?}"
    );
    fixture.shutdown().await;
}

#[test]
fn hud_confirm_hub_aligns_command_id_and_inbound_order() {
    use cua_brain::skydive::session::ConfirmHub;

    let fake = FakeOverlay::new();
    let overlay: Arc<dyn Overlay> = Arc::new(fake.clone());
    let hub = Arc::new(ConfirmHub::new());
    let runtime =
        OverlayRuntime::with_confirm_hub(Arc::clone(&overlay), Arc::clone(&hub)).expect("runtime");
    let mut sink = HudConfirmationSink::new(runtime);

    // 1. Pre-existing older unaddressed cancel (seq 9, 0) must NOT cancel a newer
    //    confirmation at inbound_order (10, 2), whereas a targeted cancel on the real
    //    `command_id` ("cmd_real_42") MUST cancel it even when `check_id` differs.
    hub.cancel((9, 0), None);
    let cancel_hub = Arc::clone(&hub);
    let cancel_fake = fake.clone();
    let remote_canceller = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while cancel_fake.active_trusted().is_none() {
            assert!(
                Instant::now() < deadline,
                "confirmation card was never presented (older cancel must not pre-cancel it)"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Cancel using the real inbound `command_id` (not `check_id` or local `review_id`)!
        cancel_hub.cancel((11, 0), Some("cmd_real_42"));
    });
    let decision = sink.confirm(ConfirmationRequest {
        command_id: "cmd_real_42".into(),
        inbound_order: (10, 2),
        check_id: Some("chk_completely_different".into()),
        title: "Confirm action".into(),
        message: "Run command".into(),
        ms: Some(5_000),
    });
    remote_canceller.join().expect("remote canceller");
    let val = expect_cancelled(decision);
    assert_eq!(val["review"], "cancelled");

    // 2. Unaddressed cancel at (12, 3) arriving BEFORE confirmation at (12, 1) pre-cancels it
    //    using true inbound_order (12, 1) < (12, 3), even though local review_id would differ.
    hub.cancel((12, 3), None);
    let pre_cancelled = sink.confirm(ConfirmationRequest {
        command_id: "cmd_real_43".into(),
        inbound_order: (12, 1),
        check_id: Some("chk_43".into()),
        title: "Confirm action".into(),
        message: "Should be pre-cancelled".into(),
        ms: Some(5_000),
    });
    let val2 = expect_cancelled(pre_cancelled);
    assert_eq!(val2["review"], "cancelled");
}

#[test]
fn skydive_error_diagnostic_preserves_remote_message_verbatim() {
    use std::io::{Read, Seek};
    use cua_brain::skydive::protocol::parse_inbound_event;
    use cua_brain::skydive::{InboundAction, InboundProtocolEngine, SecretString};

    let mut log = tempfile::tempfile().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_writer(log.try_clone().unwrap())
        .finish();
    let mut engine = InboundProtocolEngine::new(ExecutionEpoch(1))
        .with_diagnostic_secret(Some(SecretString::new("probe42")));
    let raw = json!({
        "type": "error",
        "error": {
            "client_event_id": "rejected-submit",
            "code": "invalid_event",
            "message": "Expected a valid computer-profile event.\nprobe42 Bearer sampleValue {\"api_key\":\"otherValue\"}"
        }
    });
    let error = parse_inbound_event(&raw.to_string()).unwrap();
    let action = tracing::subscriber::with_default(subscriber, || {
        engine.ingest_event(&error, None, None)
    });
    assert!(matches!(
        action,
        InboundAction::InvalidEvent { client_event_id } if client_event_id == "rejected-submit"
    ));
    log.rewind().unwrap();
    let mut text = String::new();
    log.read_to_string(&mut text).unwrap();
    assert!(text.contains("invalid_event"));
    assert!(text.contains("Expected a valid computer-profile event."));
    assert!(!text.contains("[REDACTED]"));
    for preserved in ["probe42", "sampleValue", "otherValue"] {
        assert!(text.contains(preserved), "diagnostic dropped {preserved}: {text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirm_cancel_out_of_band_works_across_direct_begin_ready_and_dot_alias() {
    use cua_brain::skydive::dispatcher::{DispatcherConfig, SkydiveDispatcher, SleepModel};
    use cua_brain::skydive::protocol::{CommandStatus, parse_inbound_event};
    use cua_brain::skydive::session::ConfirmHub;
    use cua_brain::skydive::{InboundAction, InboundProtocolEngine, execute_ready_batch};

    let fixture = CoreDaemonFixture::start().await;
    let desktop = fixture.desktop.clone();
    let endpoint = fixture.endpoint.clone();
    let obs = E1Client::new(endpoint.clone())
        .observe(CaptureRequest::default())
        .await
        .expect("initial E1 observe")
        .observation_id;

    let cases: [(&str, Value); 3] = [
        (
            "direct_computer_confirm_cancel",
            json!({
                "type": "computer.commands",
                "batch_seq": 2,
                "updates": [{
                    "op": "ready",
                    "command_id": "cancel_direct",
                    "command": {
                        "type": "computer.confirm.cancel",
                        "target_command_id": "cmp"
                    }
                }]
            }),
        ),
        (
            "begin_then_ready_cancel",
            json!({
                "type": "computer.commands",
                "batch_seq": 2,
                "updates": [
                    {
                        "op": "begin",
                        "command_id": "cancel_streamed",
                        "command": {
                            "type": "computer.confirm.cancel",
                            "target_command_id": "cmp"
                        }
                    },
                    {
                        "op": "ready",
                        "command_id": "cancel_streamed"
                    }
                ]
            }),
        ),
        (
            "direct_dot_alias_confirm_cancel",
            json!({
                "type": "computer.commands",
                "batch_seq": 2,
                "updates": [{
                    "op": "ready",
                    "command_id": "cancel_alias",
                    "command": {
                        "type": "confirm.cancel",
                        "target_command_id": "cmp"
                    }
                }]
            }),
        ),
    ];

    for (label, cancel_event_json) in cases {
        let recorded_before = desktop.recorded().len();
        let fake = FakeOverlay::new();
        let overlay: Arc<dyn Overlay> = Arc::new(fake.clone());
        let hub = Arc::new(ConfirmHub::new());
        let runtime = OverlayRuntime::with_confirm_hub(Arc::clone(&overlay), Arc::clone(&hub))
            .expect("overlay runtime");

        let mut engine = InboundProtocolEngine::new(divekit_contract::ExecutionEpoch(1));
        engine.accumulator.set_source_frame_id(Some(obs));

        let confirm_event = parse_inbound_event(
            &json!({
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [
                    {
                        "op": "ready",
                        "command_id": "cmp",
                        "command": {
                            "type": "confirm",
                            "check_id": "other",
                            "title": "Approve move",
                            "message": "Proceed?",
                            "ms": 5000
                        }
                    },
                    {
                        "op": "ready",
                        "command_id": "tail_move",
                        "command": {
                            "type": "move",
                            "x": 400,
                            "y": 300
                        }
                    }
                ]
            })
            .to_string(),
        )
        .expect("parse confirm batch");
        let InboundAction::DispatchBatch { ready: batch1, .. } =
            engine.ingest_event(&confirm_event, None, Some(&hub))
        else {
            panic!("{label}: expected DispatchBatch for confirm");
        };

        let sink_endpoint = endpoint.clone();
        let sink_runtime = runtime.clone();
        let exec_handle = std::thread::spawn(move || {
            let e1_sink = E1IpcControlSink::connect(&sink_endpoint).expect("connect E1");
            let e1_handle = e1_sink.handle();
            let mut disp = SkydiveDispatcher::new(
                DispatcherConfig::new(
                    1280,
                    720,
                    divekit_contract::Rect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    },
                )
                .with_sleep_model(SleepModel::Virtual),
                Box::new(e1_sink),
                Box::new(HudConfirmationSink::new(sink_runtime)),
            );
            disp.set_require_verified_source_frame(true);
            disp.register_sent_frame(obs);
            let executed = execute_ready_batch(&mut disp, &batch1, false, None);
            let _ = e1_handle.release_lease();
            executed
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if fake.active_trusted().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{label}: confirmation card did not appear"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let cancel_event =
            parse_inbound_event(&cancel_event_json.to_string()).expect("parse cancel event");
        let _ = engine.ingest_event(&cancel_event, None, Some(&hub));

        // Out-of-band cancel must clear ConfirmHub immediately; a late local click 180ms later
        // must NOT approve the card or trigger the trailing Move.
        assert!(
            !hub.has_pending(),
            "{label}: ConfirmHub must not stay pending after cancel arrives"
        );
        tokio::time::sleep(Duration::from_millis(180)).await;
        if let Some(TrustedPresentation::DesktopReview { prompt, .. }) = fake.active_trusted() {
            fake.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
                review_id: prompt.review_id,
                presentation_id: prompt.presentation_id,
                verified_origin: true,
            }));
        }

        let executed = exec_handle.join().expect("join executor");
        assert_eq!(
            executed.results[0].code.as_deref(),
            Some("confirmation_cancelled"),
            "{label}: confirm must cancel, got {:?}",
            executed.results
        );
        assert_eq!(
            executed.results[1].status,
            CommandStatus::Skipped,
            "{label}: trailing move must be skipped, got {:?}",
            executed.results
        );
        assert_eq!(
            desktop.recorded().len(),
            recorded_before,
            "{label}: 0 E1 actions may execute after cancel"
        );
    }

    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_safety_blocked_releases_held_ctrl_before_allowed_press() {
    use cua_brain::skydive::dispatcher::{
        DispatcherConfig, FailClosedConfirmation, SkydiveDispatcher, SleepModel,
    };
    use cua_brain::skydive::replay::{ReplayEvent, replay_events_with_dispatcher};

    let fixture = CoreDaemonFixture::start().await;
    let desktop = fixture.desktop.clone();
    let endpoint = fixture.endpoint.clone();
    let obs = E1Client::new(endpoint.clone())
        .observe(CaptureRequest::default())
        .await
        .expect("initial E1 observe")
        .observation_id;

    let raw_events = vec![
        json!({
            "type": "computer.commands",
            "batch_seq": 1,
            "updates": [{"op": "ready", "command_id": "c_hold_ctrl", "command": {"type": "hold", "key": "ctrl"}}]
        }),
        json!({
            "type": "computer.safety.finished",
            "check_id": "chk_b1",
            "outcome": "blocked",
            "reason": "policy"
        }),
        json!({
            "type": "computer.commands",
            "batch_seq": 2,
            "updates": [{"op": "ready", "command_id": "c_release", "command": {"type": "release"}}]
        }),
        json!({
            "type": "computer.commands",
            "batch_seq": 3,
            "updates": [{"op": "ready", "command_id": "c_stop", "command": {"type": "stop"}}]
        }),
        json!({
            "type": "computer.safety.finished",
            "check_id": "chk_a1",
            "outcome": "allowed"
        }),
        json!({
            "type": "computer.commands",
            "batch_seq": 4,
            "updates": [{"op": "ready", "command_id": "c_press_s", "command": {"type": "press", "key": "s"}}]
        }),
    ];
    let events: Vec<ReplayEvent> = raw_events
        .into_iter()
        .enumerate()
        .map(|(i, event)| ReplayEvent {
            line_no: i + 1,
            t_ms: None,
            raw_json: event.to_string(),
            event,
        })
        .collect();

    let summary = tokio::task::spawn_blocking(move || {
        let e1_sink = E1IpcControlSink::connect(&endpoint).expect("connect E1");
        let e1_handle = e1_sink.handle();
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                divekit_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            )
            .with_sleep_model(SleepModel::Virtual),
            Box::new(e1_sink),
            Box::new(FailClosedConfirmation),
        );
        disp.set_require_verified_source_frame(true);
        let res = replay_events_with_dispatcher(&events, &mut disp, Some(obs));
        let _ = e1_handle.release_lease();
        res
    })
    .await
    .expect("join replay")
    .expect("6-event E1 replay succeeds");

    assert_eq!(summary.commands_failed, 0, "{:?}", summary.results);
    assert_eq!(summary.commands_succeeded, 4, "{:?}", summary.results);
    let primitives = desktop.recorded();
    let down_pos = primitives
        .iter()
        .position(|p| {
            matches!(p, divekit_desktop::desktop::Primitive::KeyDown { key } if key.eq_ignore_ascii_case("ctrl") || key.eq_ignore_ascii_case("control"))
        })
        .unwrap_or_else(|| panic!("KeyDown(ctrl/control) recorded on FakeDesktop: {primitives:?}"));
    let press_pos = primitives
        .iter()
        .position(|p| matches!(p, divekit_desktop::desktop::Primitive::Key { chord } if chord.iter().any(|k| k == "s")))
        .unwrap_or_else(|| panic!("Key([s]) recorded on FakeDesktop: {primitives:?}"));
    assert!(
        primitives[down_pos..press_pos].iter().any(|p| matches!(
            p,
            divekit_desktop::desktop::Primitive::KeyUp { .. }
        )),
        "Ctrl must be released on FakeDesktop before allowed press s: {primitives:?}"
    );
    fixture.shutdown().await;
}

#[test]
fn hud_dual_monitor_ink_box_stays_on_primary_display() {
    use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
    use cua_brain::skydive::dispatcher::{
        DispatcherConfig, E1ControlSink, FailClosedConfirmation, SkydiveDispatcher, SleepModel,
    };
    use cua_brain::skydive::protocol::{CommandStatus, ReadyCommand};

    struct NoopSink;
    impl E1ControlSink for NoopSink {
        fn execute(
            &mut self,
            epoch: divekit_contract::ExecutionEpoch,
            _action: divekit_contract::CoreAction,
        ) -> E1ActionReceipt {
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }
    }

    let probe = RecordingOverlay::default();
    let overlay: Arc<dyn Overlay> = Arc::new(probe.clone());
    let runtime = OverlayRuntime::new(Arc::clone(&overlay)).expect("overlay runtime");
    let primary_bounds = divekit_contract::Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let render = HudOverlayRenderSink::with_target_rect(runtime, primary_bounds);

    let mut disp = SkydiveDispatcher::new(
        DispatcherConfig::new(1280, 720, primary_bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(NoopSink),
        Box::new(FailClosedConfirmation),
    )
    .with_overlay_sink(Box::new(render));

    let draw_box = ReadyCommand {
        batch_seq: 1,
        command_id: "c_box".into(),
        command: json!({
            "type": "box",
            "drawing_id": "target-box",
            "canvas_id": "default",
            "from": {"x": 950, "y": 300},
            "to": {"x": 1050, "y": 380},
            "style": {"color": "#ff8800", "stroke_width": 4}
        }),
        origin_epoch: disp.epoch(),
        source_frame_id: None,
        inbound_order: (1, 0),
    };
    let results = disp.dispatch_slice(std::slice::from_ref(&draw_box));
    assert_eq!(results[0].status, CommandStatus::Succeeded, "{results:?}");

    let state = probe
        .state
        .lock()
        .expect("probe lock")
        .canvases
        .last()
        .cloned()
        .expect("overlay received anchored SkydiveCanvasState");

    let single = kiki_dive_runtime::overlay::render_skydive_canvas(&state, 1920, 1080)
        .expect("render 1920x1080 single monitor");
    let dual_right = kiki_dive_runtime::overlay::render_skydive_canvas(&state, 3840, 1080)
        .expect("render 3840x1080 dual right monitor");
    let dual_left = kiki_dive_runtime::overlay::render_skydive_canvas_in_workspace(
        &state,
        divekit_desktop::desktop::Rect {
            x: -1920,
            y: 0,
            width: 3840,
            height: 1080,
        },
    )
    .expect("render 3840x1080 dual left negative-origin monitor");

    let stats = |w: u32, h: u32, data: &[u8]| -> (u32, u32, usize, usize) {
        let mut min_x = u32::MAX;
        let mut max_x = 0u32;
        let mut left_half = 0usize;
        let mut right_half = 0usize;
        for y in 0..h {
            for x in 0..w {
                let alpha = data[((y * w + x) * 4 + 3) as usize];
                if alpha > 0 {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    if x < 1920 {
                        left_half += 1;
                    } else {
                        right_half += 1;
                    }
                }
            }
        }
        (min_x, max_x, left_half, right_half)
    };

    let (s_min, s_max, s_left, s_right) = stats(single.width(), single.height(), single.data());
    let (r_min, r_max, r_left, r_right) =
        stats(dual_right.width(), dual_right.height(), dual_right.data());
    let (l_min, l_max, l_left, l_right) =
        stats(dual_left.width(), dual_left.height(), dual_left.data());

    eprintln!(
        "HUD_SINGLE_1920: X={s_min}..{s_max}, primary_px={s_left}, secondary_px={s_right}"
    );
    eprintln!(
        "HUD_DUAL_3840_RIGHT: X={r_min}..{r_max}, primary_px={r_left}, secondary_px={r_right}"
    );
    eprintln!(
        "HUD_DUAL_3840_LEFT_NEG: X={l_min}..{l_max}, left_px={l_left}, primary_px={l_right}"
    );

    assert!(s_left > 0 && s_right == 0);
    assert!(
        (1418..=1428).contains(&s_min) && (1572..=1584).contains(&s_max),
        "expected primary box around X=1421..1578, got {s_min}..{s_max}"
    );
    assert_eq!((r_min, r_max, r_left), (s_min, s_max, s_left));
    assert_eq!(r_right, 0, "right secondary monitor must have 0 pixels");
    assert_eq!(l_left, 0, "left negative-origin secondary monitor must have 0 pixels");
    assert_eq!((l_min, l_max, l_right), (s_min + 1920, s_max + 1920, s_left));

    if let Ok(dump_dir) = std::env::var("SKYDIVE_DUMP_HUD_DIR") {
        let dir = std::path::PathBuf::from(dump_dir);
        std::fs::create_dir_all(&dir).expect("create dump dir");
        let write_png = |path: std::path::PathBuf, w: u32, h: u32, premul: &[u8]| {
            let mut rgba = Vec::with_capacity(premul.len());
            for px in premul.chunks_exact(4) {
                let a = px[3];
                if a == 0 {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else if a == 255 {
                    rgba.extend_from_slice(px);
                } else {
                    let af = f32::from(a) / 255.0;
                    let r = (f32::from(px[0]) / af).round().clamp(0.0, 255.0) as u8;
                    let g = (f32::from(px[1]) / af).round().clamp(0.0, 255.0) as u8;
                    let b = (f32::from(px[2]) / af).round().clamp(0.0, 255.0) as u8;
                    rgba.extend_from_slice(&[r, g, b, a]);
                }
            }
            image::save_buffer(&path, &rgba, w, h, image::ColorType::Rgba8)
                .expect("save rendered HUD PNG");
        };
        write_png(
            dir.join("hud_single_1920.png"),
            single.width(),
            single.height(),
            single.data(),
        );
        write_png(
            dir.join("hud_dual_3840.png"),
            dual_right.width(),
            dual_right.height(),
            dual_right.data(),
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hybrid_source_enforces_display_allowlist_and_display_tools_against_real_e1() {
    use cua_brain::skydive::{
        DisplayController, DisplayPolicy, DisplayStrategy, DisplayToolExecutor, FrameSource,
        SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor,
    };
    use divekit_contract::{MonitorInfo, Rect};
    use kiki_dive_cli::native_capture::HybridSkydiveFrameSource;

    let fixture = CoreDaemonFixture::start().await;
    let endpoint = fixture.endpoint.clone();
    let e1 = E1Client::new(endpoint.clone());
    let obs = e1
        .observe(CaptureRequest::default())
        .await
        .expect("initial E1 observe");
    let primary_id = obs
        .monitors
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "mon-0".to_owned());

    // Simulate a 2-monitor policy where only the real primary monitor is authorized.
    let monitors = vec![
        MonitorInfo {
            id: primary_id.clone(),
            bounds: obs.bounds,
            work_area: Some(obs.bounds),
            scale_factor: 1.0,
            primary: true,
        },
        MonitorInfo {
            id: "mon-blocked".into(),
            bounds: Rect {
                x: -1080,
                y: 0,
                width: 1080,
                height: 1920,
            },
            work_area: Some(Rect {
                x: -1080,
                y: 0,
                width: 1080,
                height: 1920,
            }),
            scale_factor: 1.0,
            primary: false,
        },
    ];
    fixture
        .desktop
        .set_monitors(monitors.clone())
        .expect("seed live 2-monitor E1 topology");
    let policy = DisplayPolicy {
        strategy: DisplayStrategy::PrimaryOnly,
        allowed_monitor_ids: Some(vec![primary_id.clone()]),
        active_monitor_id: Some(primary_id.clone()),
    };
    let source = Arc::new(HybridSkydiveFrameSource::with_display_policy(
        E1Client::new(endpoint),
        policy,
        monitors,
        primary_id.clone(),
        obs.bounds,
        Duration::from_millis(66),
    ));

    // DisplayToolExecutor backed by the live HybridSkydiveFrameSource.
    let tool_exec = DisplayToolExecutor::new(Arc::clone(&source) as Arc<dyn DisplayController>);

    let list_res = tool_exec
        .execute_tool(SkydiveToolCallRequest {
            call_id: "c_list".into(),
            name: "list_displays".into(),
            arguments: json!({}),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match list_res {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            let parsed: serde_json::Value = serde_json::from_str(&output).expect("list json");
            let displays = parsed["displays"].as_array().expect("displays array");
            assert_eq!(displays.len(), 1);
            assert_eq!(displays[0]["id"], primary_id);
        }
        other => panic!("expected list_displays success, got {other:?}"),
    }

    // Attempting to switch to the blocked monitor with real `display_id` MUST fail with `display_not_authorized`!
    let blocked_res = tool_exec
        .execute_tool(SkydiveToolCallRequest {
            call_id: "c_switch_blocked".into(),
            name: "switch_display".into(),
            arguments: json!({ "display_id": "mon-blocked" }),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match blocked_res {
        SkydiveToolExecOutcome::Failed { code, .. } => {
            assert_eq!(code, "display_not_authorized");
        }
        other => panic!("unauthorized display switch must fail with display_not_authorized, got {other:?}"),
    }

    // Wrong parameter name (`monitor_id`) must be rejected cleanly with `invalid_arguments` (`B3-F6`).
    let bad_arg_res = tool_exec
        .execute_tool(SkydiveToolCallRequest {
            call_id: "c_switch_bad_arg".into(),
            name: "switch_display".into(),
            arguments: json!({ "monitor_id": "mon-blocked" }),
            input_video_capture_ntp_ms: None,
        })
        .await;
    match bad_arg_res {
        SkydiveToolExecOutcome::Failed { code, .. } => {
            assert_eq!(code, "invalid_arguments");
        }
        other => panic!("wrong switch_display arg name must fail with invalid_arguments, got {other:?}"),
    }

    // Capturing baseline against real E1 succeeds on the authorized monitor.
    let baseline = source
        .capture_baseline(640, 360)
        .await
        .expect("capture baseline");
    assert!(baseline.observation_id > 0);
    assert!(baseline.focus_paused.is_none());
    assert_eq!(baseline.frame_width % 2, 0);
    assert_eq!(baseline.frame_height % 2, 0);

    // B3-F8: When live E1 topology loses the active display (monitor unplugged),
    // BOTH `capture_baseline` AND `capture_passive` MUST pause with `DisplayDisconnected`
    // and NEVER silently fall back to another monitor!
    let other_only = vec![MonitorInfo {
        id: "mon-unlisted-other".into(),
        bounds: Rect {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        },
        work_area: None,
        scale_factor: 1.0,
        primary: true,
    }];
    fixture
        .desktop
        .set_monitors(other_only.clone())
        .expect("unplug active monitor in live E1 topology");
    let baseline_after_unplug = source
        .capture_baseline(640, 360)
        .await
        .expect("unplugged baseline capture returns paused sentinel");
    assert_eq!(
        baseline_after_unplug.focus_paused,
        Some(cua_brain::skydive::FocusPauseReason::DisplayDisconnected)
    );
    assert!(baseline_after_unplug.data.is_empty());

    source.update_monitors(other_only);
    let after_unplug = source
        .capture_passive(640, 360)
        .await
        .expect("unplugged passive capture returns paused sentinel");
    assert_eq!(
        after_unplug.focus_paused,
        Some(cua_brain::skydive::FocusPauseReason::DisplayDisconnected)
    );
    assert!(after_unplug.data.is_empty());

    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_connect_with_runtime_enforces_default_920_patch_budget() {
    use cua_brain::catalog::CPR_SKYDIVE_KEY_ENV;
    use cua_brain::skydive::{DEFAULT_VIDEO_PATCH_BUDGET, SkydiveVideoConfig};
    use kiki_dive_cli::skydive_cli::{
        SkydiveConnectOptions, SkydiveRuntimeOptions, run_connect_with_runtime,
    };

    // Temporarily ensure a placeholder key exists so we reach video validation / patch budget
    // without depending on ambient environment state.
    let prev = std::env::var_os(CPR_SKYDIVE_KEY_ENV);
    // SAFETY: Scoped test-only placeholder credential restored immediately before returning.
    unsafe {
        std::env::set_var(CPR_SKYDIVE_KEY_ENV, "sk_test_placeholder_budget_check");
    }

    let make_opts = |width: u32, height: u32| SkydiveConnectOptions {
        endpoint: "http://127.0.0.1:1".into(),
        media_mode: None,
        model: "sd-fast".into(),
        prompt: None,
        ipc_endpoint: std::env::temp_dir().join("kikidive-nonexistent-e1-pipe"),
        headless: true,
        state_db: None,
        primary_dot_lookup: false,
        record_trace: None,
        timeout_secs: Some(1),
        video: SkydiveVideoConfig {
            width,
            height,
            fps: 15,
            bitrate_bps: 3_000_000,
            intra_frame_period: 0,
        },
    };

    let rt_1080 = SkydiveRuntimeOptions::from(make_opts(1920, 1080));
    assert_eq!(rt_1080.max_patch_budget, Some(DEFAULT_VIDEO_PATCH_BUDGET));
    let err_1080 = run_connect_with_runtime(rt_1080)
        .await
        .expect_err("default 920 patch budget must reject 1920x1080 before dialing E1");
    assert!(
        err_1080.to_string().contains("920") || err_1080.to_string().contains("patch"),
        "expected patch budget error for 1920x1080, got: {err_1080}"
    );

    let err_odd = run_connect_with_runtime(SkydiveRuntimeOptions::from(make_opts(1279, 720)))
        .await
        .expect_err("odd width 1279x720 must fail video validation");
    assert!(
        err_odd.to_string().contains("1279") || err_odd.to_string().contains("even"),
        "expected invalid width error for 1279x720, got: {err_odd}"
    );

    let err_720 = run_connect_with_runtime(SkydiveRuntimeOptions::from(make_opts(1280, 720)))
        .await
        .expect_err("1280x720 passes 920 budget and reaches unreachable E1 probe");
    assert!(
        !err_720.to_string().contains("patch"),
        "1280x720 (exactly 920 patches) must pass budget gate and fail only on unreachable E1, got: {err_720}"
    );

    // SAFETY: Restore previous env state cleanly.
    unsafe {
        match prev {
            Some(val) => std::env::set_var(CPR_SKYDIVE_KEY_ENV, val),
            None => std::env::remove_var(CPR_SKYDIVE_KEY_ENV),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_replay_refuses_strip_trace_non_dry_run_with_zero_e1_clicks() {
    use kiki_dive_cli::skydive_cli::{SkydiveReplayOptions, run_replay};

    let fixture = CoreDaemonFixture::start().await;
    let desktop = Arc::clone(&fixture.desktop);
    let dir = tempfile::tempdir().expect("tempdir");
    let trace_path = dir.path().join("tiles.jsonl");
    let trace_content = format!(
        "{}\n{}\n",
        json!({
            "t_ms": 100,
            "dir": "in",
            "event": {
                "type": "computer.commands",
                "batch_seq": 1,
                "updates": [{
                    "op": "ready",
                    "command_id": "cmd_tile_switch",
                    "command": { "type": "click", "x": 339, "y": 343 }
                }]
            }
        }),
        json!({
            "t_ms": 105,
            "dir": "out",
            "event": {
                "type": "display.switched",
                "source": "thumbnail_strip",
                "display_id": "portrait"
            }
        }),
    );
    std::fs::write(&trace_path, trace_content).expect("write tiles.jsonl");

    // 1. Explicit non-dry-run physical replay proceeds without hard-locking while STILL
    //    skipping recorded local thumbnail switches so ZERO clicks leak to E1!
    let physical = run_replay(SkydiveReplayOptions {
        trace_path: trace_path.clone(),
        ipc_endpoint: fixture.endpoint.clone(),
        dry_run: false,
        headless: true,
        no_sleep: true,
        frame_width: Some(512),
        frame_height: Some(398),
    })
    .await
    .expect("explicit non-dry-run replay should not hard-lock on strip-switch trace");
    assert_eq!(physical.commands_succeeded, 0);
    assert_eq!(physical.commands_skipped, 1);
    assert!(
        desktop.recorded().is_empty(),
        "Recorded thumbnail switch in physical replay must emit ZERO actions to E1, got: {:?}",
        desktop.recorded()
    );

    // 2. Dry-run skips the recorded thumbnail switch cleanly (0 succeeded desktop clicks).
    let dry = run_replay(SkydiveReplayOptions {
        trace_path,
        ipc_endpoint: fixture.endpoint.clone(),
        dry_run: true,
        headless: true,
        no_sleep: true,
        frame_width: Some(512),
        frame_height: Some(398),
    })
    .await
    .expect("dry-run replay succeeds");
    assert_eq!(dry.commands_succeeded, 0);
    assert_eq!(dry.commands_skipped, 1);

    fixture.shutdown().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn win32_real_window_focus_query_bind_capture_and_close_pause() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use cua_brain::skydive::{
        ActionGuardSink, DisplayPolicy, FocusController, FocusPauseReason, FocusResolution,
        FocusScope, FocusToolExecutor, FrameSource, SkydiveToolCallRequest, SkydiveToolExecOutcome,
        SkydiveToolExecutor, VideoPixelFormat,
    };
    use kiki_dive_cli::native_capture::{
        FocusWindowActionGuard, HybridSkydiveFrameSource, Win32WindowFocusHost,
    };
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage,
        WM_CLOSE, WM_DESTROY, WNDCLASSW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let unique_title = format!("RustCUA_B3_Focus_Test_{}", std::process::id());
    let class_name = format!("RustCUA_B3_Focus_Cls_{}", std::process::id());
    let title_for_thread = unique_title.clone();
    let class_for_thread = class_name.clone();
    let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<usize>();

    let win_thread = std::thread::spawn(move || {
        let class_w = to_wide(&class_for_thread);
        let title_w = to_wide(&title_for_thread);
        // Solid blue background brush (0x00FF6600 in COLORREF 0x00BBGGRR) so captured pixels are non-black.
        let brush: HBRUSH = unsafe { CreateSolidBrush(0x00E0_7020) };
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: ptr::null_mut(),
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: brush,
            lpszMenuName: ptr::null(),
            lpszClassName: class_w.as_ptr(),
        };
        let _ = unsafe { RegisterClassW(&wc) };
        // Portrait 360x480 window so letterboxing inside 640x360 has clear black left/right bars!
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                120,
                120,
                360,
                480,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "CreateWindowExW failed");
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        let _ = hwnd_tx.send(hwnd as usize);

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe {
            let _ = DeleteObject(brush);
        }
    });

    let real_hwnd = hwnd_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("real window created");
    tokio::time::sleep(Duration::from_millis(120)).await;

    let host = Arc::new(Win32WindowFocusHost::new(FocusScope::Desktop));
    let tool_exec = FocusToolExecutor::new(Arc::clone(&host) as Arc<dyn FocusController>);

    // 1. Discover real window via `window_query` tool (opaque UUID token, ZERO raw HWND in JSON!).
    let query_res = tool_exec
        .execute_tool(SkydiveToolCallRequest {
            call_id: "c_wq".into(),
            name: "window_query".into(),
            arguments: json!({ "title": unique_title }),
            input_video_capture_ntp_ms: None,
        })
        .await;
    let session_token = match query_res {
        SkydiveToolExecOutcome::Succeeded { output, .. } => {
            assert!(
                !output.contains("hwnd") && !output.contains(&real_hwnd.to_string()),
                "window_query JSON must NEVER expose raw HWND: {output}"
            );
            let parsed: serde_json::Value = serde_json::from_str(&output).expect("query json");
            let windows = parsed["windows"].as_array().expect("windows array");
            assert!(
                !windows.is_empty(),
                "real test window was not found by window_query: {output}"
            );
            let tok = windows[0]["session_token"]
                .as_str()
                .expect("session_token")
                .to_owned();
            assert!(tok.starts_with("win_"));
            tok
        }
        other => panic!("expected window_query success, got {other:?}"),
    };

    // 2. Bind real window via `bind_target_window` using opaque UUID token.
    let bind_res = tool_exec
        .execute_tool(SkydiveToolCallRequest {
            call_id: "c_bind".into(),
            name: "bind_target_window".into(),
            arguments: json!({ "session_token": session_token }),
            input_video_capture_ntp_ms: None,
        })
        .await;
    assert!(
        matches!(bind_res, SkydiveToolExecOutcome::Succeeded { .. }),
        "bind_target_window failed: {bind_res:?}"
    );

    // 3. Capture real constant-resolution 640x360 letterboxed single-window frame!
    let captured = host
        .capture_current_window_once(640, 360)
        .expect("capture real focused window");
    assert!(
        captured.focus_paused.is_none(),
        "live visible window should not be paused: {:?}",
        captured.focus_paused
    );
    assert_eq!(captured.pixel_format, VideoPixelFormat::I420);
    assert_eq!((captured.frame_width, captured.frame_height), (640, 360));
    assert_eq!(captured.data.len(), 640 * 360 * 3 / 2);
    let content = captured.content_rect.expect("letterbox content_rect");
    assert!(
        content.x > 0 && content.width < 640,
        "portrait 360x480 window in 640x360 canvas must have horizontal letterbox bars: {content:?}"
    );

    // 3b. B3-F2: Passing a live in-process WindowFocusToken into a fresh
    //     `Win32WindowFocusHost::new(FocusScope::Window { token })` resolves immediately
    //     (NOT `TargetNotBound`) while its JSON form still omits raw HWNDs!
    let live_tok = host.bind_live_hwnd(real_hwnd).expect("bind live hwnd");
    let direct_host = Arc::new(Win32WindowFocusHost::new(FocusScope::Window {
        token: live_tok,
    }));
    match direct_host.resolve_live_target() {
        FocusResolution::Active { target, .. } => assert_eq!(target.hwnd, real_hwnd),
        other => panic!("fresh host with live WindowFocusToken must resolve Active, got {other:?}"),
    }

    // 3c. B3-F1: Wire HybridSkydiveFrameSource + real CoreDaemonFixture + Win32WindowFocusHost
    //     and confirm `capture_baseline` attaches E1's authoritative `source_bounds` separately
    //     from the Win32 window's `bounds`!
    let fixture = CoreDaemonFixture::start().await;
    let e1 = E1Client::new(fixture.endpoint.clone());
    let obs = e1
        .observe(CaptureRequest::default())
        .await
        .expect("fixture observe");
    let primary_mon_id = obs
        .monitors
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "mon-0".to_owned());
    let hybrid = HybridSkydiveFrameSource::with_display_policy(
        E1Client::new(fixture.endpoint.clone()),
        DisplayPolicy::default(),
        obs.monitors.clone(),
        primary_mon_id,
        obs.bounds,
        Duration::from_millis(66),
    )
    .with_win32_focus(Arc::clone(&direct_host));
    let focus_baseline = hybrid
        .capture_baseline(640, 360)
        .await
        .expect("hybrid focus baseline");
    assert!(focus_baseline.observation_id > 0);
    assert_eq!(focus_baseline.source_bounds, Some(obs.bounds));
    assert!(focus_baseline.bounds.width < obs.bounds.width);
    fixture.shutdown().await;

    // 3d. B3-F1: Spawn a second real WS_EX_TOPMOST occluding window directly over the target
    //     window's center and verify `FocusWindowActionGuard` blocks pointer input (`focus_target_occluded`).
    let target_center_x = captured.bounds.x + (captured.bounds.width as i32) / 2;
    let target_center_y = captured.bounds.y + (captured.bounds.height as i32) / 2;
    let occ_class = format!("RustCUA_B3_Occ_Cls_{}", std::process::id());
    let occ_title = format!("RustCUA_B3_Occ_{}", std::process::id());
    let (occ_tx, occ_rx) = std::sync::mpsc::channel::<usize>();
    let occ_thread = std::thread::spawn(move || {
        // Place occluding window using true physical coordinates so the test is
        // exact at both 100% and >100% (e.g. 200%) Windows DPI scaling.
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
        let class_w = to_wide(&occ_class);
        let title_w = to_wide(&occ_title);
        let brush: HBRUSH = unsafe { CreateSolidBrush(0x0020_20E0) };
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: ptr::null_mut(),
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: brush,
            lpszMenuName: ptr::null(),
            lpszClassName: class_w.as_ptr(),
        };
        let _ = unsafe { RegisterClassW(&wc) };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                class_w.as_ptr(),
                title_w.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                target_center_x - 100,
                target_center_y - 100,
                200,
                200,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!hwnd.is_null(), "occluding CreateWindowExW failed");
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        let _ = occ_tx.send(hwnd as usize);

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe {
            let _ = DeleteObject(brush);
        }
    });
    let occ_hwnd = occ_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("occluding window created");
    tokio::time::sleep(Duration::from_millis(120)).await;

    let mut lenient_guard = FocusWindowActionGuard::new(Arc::clone(&direct_host), None);
    lenient_guard
        .before_pointer_action(target_center_x, target_center_y)
        .expect("default lenient focus guard should not falsely block occluded clicks");

    let mut guard = FocusWindowActionGuard::strict(Arc::clone(&direct_host), None);
    let occ_err = guard
        .before_pointer_action(target_center_x, target_center_y)
        .expect_err("strict topmost occluding window must block pointer action at target center");
    assert!(
        occ_err.contains("focus_target_occluded"),
        "expected focus_target_occluded, got: {occ_err}"
    );

    unsafe {
        let _ = PostMessageW(occ_hwnd as HWND, WM_CLOSE, 0, 0);
    }
    occ_thread.join().expect("occluding thread exited cleanly");

    // 4. Close the real Win32 window and prove capture IMMEDIATELY pauses with WindowClosed (0 desktop leak!).
    unsafe {
        let _ = PostMessageW(real_hwnd as HWND, WM_CLOSE, 0, 0);
    }
    win_thread.join().expect("window thread exited cleanly");

    let after_close = host
        .capture_current_window_once(640, 360)
        .expect("capture after close returns paused sentinel");
    assert_eq!(after_close.focus_paused, Some(FocusPauseReason::WindowClosed));
    assert!(
        after_close.data.is_empty(),
        "paused sentinel must carry 0 video bytes (zero desktop fallback)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f8_unplug_only_authorized_display_pauses_live_session_without_manual_baseline() {
    use cua_brain::skydive::{
        ConfirmHub, DecoupledSessionConfig, DispatcherConfig, DisplayPolicy, DisplayStrategy,
        EmergencyStopPort, FailClosedConfirmation, FocusPauseReason, FrameSource, SessionFuture,
        SkydiveDispatcher, SkydiveRtcTransport, SleepModel, TransportError, TransportEvent,
        TransportStats, VideoPixelFormat, run_decoupled_session,
    };
    use divekit_contract::{MonitorInfo, Rect, StopReport};
    use kiki_dive_cli::native_capture::HybridSkydiveFrameSource;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::{Mutex as AsyncMutex, mpsc};
    use tokio_util::sync::CancellationToken;

    // Reproduces R2 B3-F8 (`P/unplug.rs`): unplug the sole authorized monitor in live E1
    // topology AFTER the initial baseline is delivered, WITHOUT manually calling
    // `capture_baseline` or `update_monitors`. Passive capture in the live session pump
    // MUST immediately detect the missing display, push ZERO further frames, and pause
    // with `DisplayDisconnected`.
    let fixture = CoreDaemonFixture::start().await;
    let endpoint = fixture.endpoint.clone();
    let e1 = E1Client::new(endpoint.clone());
    let obs = e1
        .observe(CaptureRequest::default())
        .await
        .expect("initial E1 observe");
    let primary_id = obs
        .monitors
        .first()
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "mon-primary".to_owned());
    let primary_mon = MonitorInfo {
        id: primary_id.clone(),
        bounds: obs.bounds,
        work_area: Some(obs.bounds),
        scale_factor: 1.0,
        primary: true,
    };
    let secondary_mon = MonitorInfo {
        id: "mon-unauthorized-secondary".into(),
        bounds: Rect {
            x: obs.bounds.x + obs.bounds.width as i32,
            y: obs.bounds.y,
            width: 1280,
            height: 720,
        },
        work_area: None,
        scale_factor: 1.0,
        primary: false,
    };
    fixture
        .desktop
        .set_monitors(vec![primary_mon.clone(), secondary_mon.clone()])
        .expect("seed 2-monitor topology");

    let policy = DisplayPolicy {
        strategy: DisplayStrategy::PrimaryOnly,
        allowed_monitor_ids: Some(vec![primary_id.clone()]),
        active_monitor_id: Some(primary_id.clone()),
    };
    let source = Arc::new(HybridSkydiveFrameSource::with_display_policy(
        E1Client::new(endpoint.clone()),
        policy,
        vec![primary_mon, secondary_mon.clone()],
        primary_id,
        obs.bounds,
        Duration::from_millis(20),
    ));

    struct CountingTransport {
        rx: AsyncMutex<mpsc::UnboundedReceiver<TransportEvent>>,
        pushes: Arc<AtomicUsize>,
    }
    impl SkydiveRtcTransport for CountingTransport {
        fn selection(&self) -> cua_brain::skydive::RtcTrackSelection {
            cua_brain::skydive::RtcTrackSelection::NativeRust
        }
        fn create_offer(&self) -> SessionFuture<'_, Result<String, TransportError>> {
            Box::pin(async { Ok("v=0\r\n".into()) })
        }
        fn set_answer(&self, _sdp: String) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn send_event(&self, _event_json: String) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn recv_event(&self) -> SessionFuture<'_, Result<Option<TransportEvent>, TransportError>> {
            Box::pin(async move { Ok(self.rx.lock().await.recv().await) })
        }
        fn push_video_rgb_or_i420(
            &self,
            _f: VideoPixelFormat,
            _w: u32,
            _h: u32,
            _d: Vec<u8>,
        ) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async move {
                self.pushes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
        fn push_video_repeat(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async move {
                self.pushes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
        fn push_audio_pcm16(&self, _s: Vec<i16>) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn request_keyframe(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
        fn stats(&self) -> SessionFuture<'_, Result<TransportStats, TransportError>> {
            Box::pin(async { Ok(TransportStats::default()) })
        }
        fn close(&self) -> SessionFuture<'_, Result<(), TransportError>> {
            Box::pin(async { Ok(()) })
        }
    }
    struct NoopStop;
    impl EmergencyStopPort for NoopStop {
        fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
            Box::pin(async {
                Ok(StopReport {
                    latched_epoch: divekit_contract::ExecutionEpoch(1),
                    applied_prefix: 0,
                    cleanup_confirmed: true,
                    cleanup_error: None,
                    in_flight_unknown: false,
                })
            })
        }
    }

    let (tx, rx) = mpsc::unbounded_channel();
    let pushes = Arc::new(AtomicUsize::new(0));
    let transport: Arc<dyn SkydiveRtcTransport> = Arc::new(CountingTransport {
        rx: AsyncMutex::new(rx),
        pushes: Arc::clone(&pushes),
    });
    let sink_endpoint = endpoint.clone();
    let sink = tokio::task::spawn_blocking(move || {
        E1IpcControlSink::connect(&sink_endpoint).expect("connect E1 sink")
    })
    .await
    .expect("join connect E1 sink");
    let dispatcher = SkydiveDispatcher::new(
        DispatcherConfig::new(640, 360, obs.bounds).with_sleep_model(SleepModel::Virtual),
        Box::new(sink),
        Box::new(FailClosedConfirmation),
    );
    let cancel = CancellationToken::new();
    let session = tokio::spawn(run_decoupled_session(
        transport,
        dispatcher,
        Arc::clone(&source) as Arc<dyn FrameSource>,
        Arc::new(NoopStop),
        Arc::new(ConfirmHub::new()),
        None,
        cancel.clone(),
        DecoupledSessionConfig {
            frame_interval: Duration::from_millis(25),
            max_video_width: 640,
            max_video_height: 360,
            timeout: Some(Duration::from_secs(5)),
            media_freshness_max_age: None,
            ..DecoupledSessionConfig::default()
        },
    ));

    // Wait until initial baseline frame #1 is pushed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while pushes.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline, "baseline #1 not pushed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Unplug the sole authorized monitor in live E1 WITHOUT calling capture_baseline/update_monitors!
    let mut secondary_promoted = secondary_mon;
    secondary_promoted.primary = true;
    fixture
        .desktop
        .set_monitors(vec![secondary_promoted])
        .expect("unplug sole authorized monitor");
    let pushes_at_unplug = pushes.load(Ordering::SeqCst);

    // Let several passive pump intervals run (8+ ticks at 25 ms).
    tokio::time::sleep(Duration::from_millis(220)).await;
    let pushes_after_unplug = pushes.load(Ordering::SeqCst);

    tx.send(TransportEvent::DataMessage(
        json!({ "type": "session.closed", "reason": "server_closed" }).to_string(),
    ))
    .unwrap();
    let outcome = session.await.unwrap().expect("session completed cleanly");

    // At most 1 in-flight tick could have been mid-capture right as set_monitors ran;
    // passive capture MUST have paused immediately rather than streaming 8 frames!
    assert!(
        pushes_after_unplug <= pushes_at_unplug + 1,
        "passive pump kept streaming after authorized display unplug! at_unplug={pushes_at_unplug}, after={pushes_after_unplug}"
    );
    assert!(
        outcome.focus_pauses >= 1,
        "expected focus_pauses >= 1 after unplugging sole authorized display, got {}",
        outcome.focus_pauses
    );

    // Direct passive capture MUST return DisplayDisconnected with 0 bytes (zero stale/GDI leak).
    let passive = source
        .capture_passive(640, 360)
        .await
        .expect("passive capture returns paused sentinel");
    assert_eq!(passive.focus_paused, Some(FocusPauseReason::DisplayDisconnected));
    assert!(passive.data.is_empty());

    fixture.shutdown().await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn b3_f1_focus_action_guard_physical_hit_test_in_dpi_unaware_thread() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use cua_brain::skydive::{ActionGuardSink, FocusScope};
    use kiki_dive_cli::native_capture::{FocusWindowActionGuard, Win32WindowFocusHost};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateSolidBrush, DeleteObject, EnumDisplayMonitors, HBRUSH, HDC, HMONITOR,
    };
    use windows_sys::Win32::UI::HiDpi::{
        AreDpiAwarenessContextsEqual, DPI_AWARENESS_CONTEXT_UNAWARE,
        GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, GetWindowRect,
        GetWindowTextW, HWND_TOPMOST, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
        SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SetWindowPos, ShowWindow, TranslateMessage, WM_CLOSE,
        WM_DESTROY, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP, WindowFromPoint,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DESTROY {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    // Discover all attached monitors in true physical pixels so we can place the
    // test window on a monitor that is not currently covered by an OS Z-band modal
    // overlay (e.g. `Shell_SystemDim` / `PickerHost`), preferring a high-DPI monitor.
    unsafe extern "system" fn enum_mon(
        _hmon: HMONITOR,
        _hdc: HDC,
        rc: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        if !rc.is_null() && data != 0 {
            let list = unsafe { &mut *(data as *mut Vec<RECT>) };
            list.push(unsafe { *rc });
        }
        1
    }
    let candidate_origins: Vec<(i32, i32)> = {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().expect("enter physical DPI");
        let mut rects: Vec<RECT> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(enum_mon),
                (&mut rects as *mut Vec<RECT>) as LPARAM,
            );
        }
        let mut pts = Vec::new();
        for r in rects {
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w >= 600 && h >= 600 {
                pts.push((r.left + 200, r.top + 200));
            }
        }
        if pts.is_empty() {
            pts.push((200, 200));
        }
        pts
    };

    // Create target (480x480) and top-left topmost occluder (180x180) in true
    // physical pixels (`PhysicalPixels::enter()`), picking the first monitor
    // where `target_hwnd` is actually unobstructed by OS system overlays.
    let pid = std::process::id();
    let target_cls = format!("RustCUA_B3_F1_DpiTarget_{pid}");
    let occ_cls = format!("RustCUA_B3_F1_DpiOcc_{pid}");
    let (tx, rx) = std::sync::mpsc::channel::<(usize, usize, RECT, RECT)>();

    let win_thread = std::thread::spawn(move || {
        let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().expect("enter physical DPI");
        let t_cls_w = to_wide(&target_cls);
        let o_cls_w = to_wide(&occ_cls);
        let t_title_w = to_wide("RustCUA B3-F1 DPI Target");
        let o_title_w = to_wide("RustCUA B3-F1 DPI Occluder");
        let t_brush: HBRUSH = unsafe { CreateSolidBrush(0x00C0_8040) };
        let o_brush: HBRUSH = unsafe { CreateSolidBrush(0x0020_20D0) };
        for (cls_w, brush) in [(&t_cls_w, t_brush), (&o_cls_w, o_brush)] {
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: ptr::null_mut(),
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: brush,
                lpszMenuName: ptr::null(),
                lpszClassName: cls_w.as_ptr(),
            };
            let _ = unsafe { RegisterClassW(&wc) };
        }
        let (init_x, init_y) = candidate_origins[0];
        let target_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                t_cls_w.as_ptr(),
                t_title_w.as_ptr(),
                WS_POPUP,
                init_x,
                init_y,
                480,
                480,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!target_hwnd.is_null());
        let occ_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST,
                o_cls_w.as_ptr(),
                o_title_w.as_ptr(),
                WS_POPUP,
                init_x,
                init_y,
                180,
                180,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        assert!(!occ_hwnd.is_null());

        let mut chosen_tr = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        let mut chosen_or = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        for &(ox, oy) in &candidate_origins {
            unsafe {
                SetWindowPos(
                    target_hwnd,
                    HWND_TOPMOST,
                    ox,
                    oy,
                    480,
                    480,
                    SWP_NOACTIVATE,
                );
                ShowWindow(target_hwnd, SW_SHOWNOACTIVATE);
                SetWindowPos(
                    occ_hwnd,
                    HWND_TOPMOST,
                    ox,
                    oy,
                    180,
                    180,
                    SWP_NOACTIVATE,
                );
                ShowWindow(occ_hwnd, SW_SHOWNOACTIVATE);
                GetWindowRect(target_hwnd, &mut chosen_tr);
                GetWindowRect(occ_hwnd, &mut chosen_or);
                let probe = WindowFromPoint(POINT {
                    x: chosen_tr.right - 40,
                    y: chosen_tr.bottom - 40,
                });
                if probe == target_hwnd {
                    break;
                }
            }
        }
        let _ = tx.send((target_hwnd as usize, occ_hwnd as usize, chosen_tr, chosen_or));

        let mut msg: MSG = unsafe { std::mem::zeroed() };
        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        unsafe {
            let _ = DeleteObject(t_brush);
            let _ = DeleteObject(o_brush);
        }
    });

    let (target_hwnd, occ_hwnd, t_rect, o_rect) =
        rx.recv_timeout(Duration::from_secs(5)).expect("windows");
    tokio::time::sleep(Duration::from_millis(80)).await;
    let occ_pt = ((o_rect.left + o_rect.right) / 2, (o_rect.top + o_rect.bottom) / 2);
    let clear_pt = (t_rect.right - 40, t_rect.bottom - 40);

    let host = Arc::new(Win32WindowFocusHost::new(FocusScope::Desktop));
    let token = host.bind_live_hwnd(target_hwnd).expect("bind live hwnd");
    let bound_host = Arc::new(Win32WindowFocusHost::new(FocusScope::Window { token }));

    // Reproduces R2 B3-F1A (`P/dpi.rs`): call `FocusWindowActionGuard::before_pointer_action`
    // from a thread explicitly in `DPI_AWARENESS_CONTEXT_UNAWARE` using physical pixel coordinates!
    let check_host = Arc::clone(&bound_host);
    let check_result = std::thread::spawn(move || {
        let prev = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) };
        assert!(!prev.is_null(), "SetThreadDpiAwarenessContext(UNAWARE) failed");

        let mut guard = FocusWindowActionGuard::strict(check_host, None);
        let occluded = guard.before_pointer_action(occ_pt.0, occ_pt.1);
        let clear = guard.before_pointer_action(clear_pt.0, clear_pt.1);
        let diag = if clear.is_err() {
            let _dpi = divekit_desktop::desktop::win32::PhysicalPixels::enter().ok();
            let hit = unsafe {
                WindowFromPoint(POINT {
                    x: clear_pt.0,
                    y: clear_pt.1,
                })
            };
            let mut buf = [0u16; 128];
            let n = unsafe { GetWindowTextW(hit, buf.as_mut_ptr(), buf.len() as i32) };
            let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
            format!(
                "t_rect=({},{},{},{}), o_rect=({},{},{},{}), clear_pt={clear_pt:?}, hit={hit:?} ({title:?}), expected={:#x}",
                t_rect.left, t_rect.top, t_rect.right, t_rect.bottom,
                o_rect.left, o_rect.top, o_rect.right, o_rect.bottom,
                target_hwnd
            )
        } else {
            String::new()
        };

        let after_ctx = unsafe { GetThreadDpiAwarenessContext() };
        let stayed_unaware = unsafe {
            AreDpiAwarenessContextsEqual(after_ctx, DPI_AWARENESS_CONTEXT_UNAWARE) != 0
        };
        unsafe {
            let _ = SetThreadDpiAwarenessContext(prev);
        }
        (occluded, clear, stayed_unaware, diag)
    })
    .join()
    .expect("dpi check thread joined");

    unsafe {
        let _ = PostMessageW(occ_hwnd as HWND, WM_CLOSE, 0, 0);
        let _ = PostMessageW(target_hwnd as HWND, WM_CLOSE, 0, 0);
    }
    win_thread.join().expect("win_thread exited cleanly");

    let (occluded, clear, stayed_unaware, diag) = check_result;
    let occ_err = occluded.expect_err("physical occluded corner must be rejected under UNAWARE thread");
    assert!(
        occ_err.contains("focus_target_occluded"),
        "expected focus_target_occluded, got: {occ_err}"
    );
    assert!(
        clear.is_ok(),
        "physical unobstructed target point must pass under UNAWARE thread, got: {clear:?} ({diag})"
    );
    assert!(
        stayed_unaware,
        "PhysicalPixels RAII guard must restore caller thread DPI awareness context"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn e1_sink_caches_next_seq_resyncs_on_revision_conflict_and_fast_paths_pure_release() {
    // Part A: Form A CoreDaemonFixture — verify next_seq caching across 10 batches,
    // automatic RevisionConflict resync on external stop/revision bump, and transparent
    // stale-observation fallback for pure in-place release batches.
    let fixture = CoreDaemonFixture::start().await;
    let endpoint = fixture.endpoint.clone();
    let client = E1Client::new(endpoint.clone());
    let obs_id = client
        .observe(CaptureRequest::default())
        .await
        .expect("initial E1 observe")
        .observation_id;

    let endpoint_a = endpoint.clone();
    let (status_after_10, status_after_conflict) = tokio::task::spawn_blocking(move || {
        let epoch = ExecutionEpoch(1);
        let mut sink = E1IpcControlSink::connect(&endpoint_a).expect("connect Form A E1 sink");
        for i in 0..10u32 {
            let x = 0.2 + (i as f64) * 0.05;
            let receipt = sink
                .execute_batch(
                    epoch,
                    Some(obs_id),
                    vec![CoreAction::Move {
                        target: point(x, 0.4),
                    }],
                )
                .expect("cached batch must succeed");
            assert_eq!(receipt.items.len(), 1);
            assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
        }
        let refreshes_10 = sink.status_refresh_count();
        assert_eq!(
            refreshes_10, 1,
            "10 consecutive batches must reuse cached session/next_seq with only 1 status_full IPC, got {refreshes_10}"
        );

        // Externally reset the E1 session behind the sink's back so session_id /
        // generation_id / next_seq change and the sink's cached envelope hits RevisionConflict.
        let external_client = E1Client::new(endpoint_a.clone());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            external_client
                .reset_session()
                .await
                .expect("external reset_session bumps session/generation");
        });
        let fresh_obs_id = rt
            .block_on(external_client.observe(CaptureRequest::default()))
            .expect("observe after reset")
            .observation_id;

        // Next batch must transparently catch RevisionConflict, refresh status_full once, and succeed.
        let recovered = sink
            .execute_batch(
                epoch,
                Some(fresh_obs_id),
                vec![CoreAction::Move {
                    target: point(0.5, 0.5),
                }],
            )
            .expect("batch after RevisionConflict must transparently resync and succeed");
        let handle = sink.handle();
        assert_eq!(recovered.items.len(), 1);
        assert_eq!(recovered.items[0].outcome, StepOutcome::Executed);
        let refreshes_conflict = sink.status_refresh_count();
        assert_eq!(
            refreshes_conflict, 2,
            "RevisionConflict must trigger exactly 1 automatic status_full resync, got {refreshes_conflict}"
        );

        // Pure in-place release batch with an explicitly stale observation_id must succeed
        // (transparently falling back to observation-free cleanup on Form A).
        let release = sink
            .execute_batch(
                epoch,
                Some(999_999),
                vec![
                    CoreAction::KeyUp {
                        key: "Control".into(),
                    },
                    CoreAction::MouseUp {
                        target: None,
                        button: MouseButton::Left,
                    },
                ],
            )
            .expect("pure release batch with stale observation_id must succeed on Form A");
        assert_eq!(release.items.len(), 2);
        assert!(
            release
                .items
                .iter()
                .all(|i| i.outcome == StepOutcome::Executed)
        );

        let _ = handle.release_lease();
        (refreshes_10, refreshes_conflict)
    })
    .await
    .expect("Form A task joined");
    assert_eq!(status_after_10, 1);
    assert_eq!(status_after_conflict, 2);
    fixture.shutdown().await;

    // Part B: Form B DaemonServer — verify pure in-place release batch executes in a
    // single cached IPC round-trip with stale/None observation_id and zero extra refreshes.
    let fake_b = Arc::new(divekit_desktop::desktop::FakeDesktop::new());
    fake_b
        .set_frame(support::non_blank_frame())
        .expect("seed Form B frame");
    let app_b = kiki_dive_runtime::config::AppConfig::default();
    let daemon_b = support::FormBDaemon::start(&app_b, fake_b as Arc<dyn DesktopBackend>).await;
    let endpoint_b = daemon_b.endpoint.clone();
    let client_b = E1Client::new(endpoint_b.clone());
    let obs_b = client_b
        .observe(CaptureRequest::default())
        .await
        .expect("Form B observe")
        .observation_id;

    tokio::task::spawn_blocking(move || {
        let epoch = ExecutionEpoch(2);
        let mut sink = E1IpcControlSink::connect(&endpoint_b).expect("connect Form B E1 sink");
        for i in 0..5u32 {
            let receipt = sink
                .execute_batch(
                    epoch,
                    Some(obs_b),
                    vec![CoreAction::Move {
                        target: point(0.3 + (i as f64) * 0.05, 0.5),
                    }],
                )
                .expect("Form B cached batch must succeed");
            assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
        }
        assert_eq!(
            sink.status_refresh_count(),
            1,
            "Form B 5 consecutive batches must reuse cached session with 1 status_full IPC"
        );

        // Pure release batch with stale observation_id executes directly on Form B in 1 IPC
        // without triggering fallback or extra status_full.
        let release = sink
            .execute_batch(
                epoch,
                Some(999_999),
                vec![
                    CoreAction::KeyUp {
                        key: "Control".into(),
                    },
                    CoreAction::MouseUp {
                        target: None,
                        button: MouseButton::Left,
                    },
                ],
            )
            .expect("Form B pure release batch with stale obs must succeed directly");
        assert_eq!(release.items.len(), 2);
        assert!(
            release
                .items
                .iter()
                .all(|i| i.outcome == StepOutcome::Executed)
        );
        assert_eq!(
            sink.status_refresh_count(),
            1,
            "Form B pure release fast path must not trigger fallback or extra status_full"
        );
        let _ = sink.handle().release_lease();
    })
    .await
    .expect("Form B task joined");
    daemon_b.shutdown().await;
}
