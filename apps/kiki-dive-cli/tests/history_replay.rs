//! Read-only replay handler, continuation guard, HUD replay timing and B1 evidence round-trip.

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use divekit_contract::{ExecutionEpoch, ExecutionReceipt};
use kiki_dive_runtime::control::{
    ControlStatus, CoreControlConfig, CoreControlHandle, SessionState,
};
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::daemon::{CoreLocalIpcClient};
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
use kiki_dive_runtime::models::brain::Usage;
use kiki_dive_runtime::overlay::{
    HudOptions, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene,
    platform_overlay_with_options,
};
use kiki_dive_runtime::telemetry::history::{
    HistoryAction, HistoryDescriptor, HistoryDisposition, HistoryPoint, HistorySteps,
    HistoryVersion,
};
use kiki_dive_runtime::telemetry::{HistoryRecord, HistoryStep, JsonlLedger, TelemetryEvent, TelemetrySink};
use futures::{future::BoxFuture, stream::BoxStream};
use kiki_dive_cli::brain_run::enforce_replay_guard;
use kiki_dive_cli::replay::{
    B1ModelRoute, B1TaskRun, ContinuationGuard, FreshObservation, ReplayCancel, ReplayError,
    ReplayOverlaySink, ReplayPendingState, ReplayRequest, clear_replay_guard,
    handle_replay_history, handle_replay_history_with_cancel, load_replay_guard,
    read_b1_task_evidence, record_b1_task_run, save_replay_guard,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingSink {
    shown: Mutex<Vec<HistorySteps>>,
    cancelled: Mutex<usize>,
}

impl ReplayOverlaySink for RecordingSink {
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, Result<(), ReplayError>> {
        self.shown.lock().expect("sink lock").push(steps);
        Box::pin(async { Ok(()) })
    }

    fn cancel_visual_replay(&self) {
        *self.cancelled.lock().expect("sink lock") += 1;
    }
}

#[derive(Default)]
struct CanvasOverlay {
    slot: PresentationSlot,
    shown: Mutex<Vec<HistorySteps>>,
}

impl Overlay for CanvasOverlay {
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

    fn start_visual_replay(
        &self,
        steps: HistorySteps,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        self.shown.lock().expect("overlay lock").push(steps);
        Box::pin(async { Ok(()) })
    }
}

fn point_step(
    action: HistoryAction,
    disposition: HistoryDisposition,
    offset_ms: u64,
    point: [f64; 2],
) -> HistoryStep {
    HistoryStep {
        version: HistoryVersion::V1,
        action,
        descriptor: HistoryDescriptor::Point(
            HistoryPoint::try_from(point).expect("valid normalized point"),
        ),
        display_ref: 0,
        offset_ms,
        disposition,
        confirmed: false,
        dry_run: false,
    }
}

fn step(
    action: HistoryAction,
    disposition: HistoryDisposition,
    offset_ms: u64,
) -> HistoryStep {
    point_step(action, disposition, offset_ms, [0.25, 0.5])
}

fn seed_history(
    ledger: &JsonlLedger,
    session_id: Uuid,
    timestamp_ms: u64,
    state: SessionState,
    steps: Vec<HistoryStep>,
) {
    let steps = HistorySteps::try_from(steps).expect("monotonic steps");
    ledger
        .record(TelemetryEvent::History(HistoryRecord {
            timestamp_ms,
            session_id,
            generation_id: 9,
            turn_id: timestamp_ms,
            state,
            elapsed_ms: 31,
            steps,
        }))
        .expect("record history");
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as u64
}

#[tokio::test]
async fn replay_history_is_read_only_and_guarded_until_fresh_observation() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ledger = JsonlLedger::new(dir.path().join("telemetry")).expect("ledger");
    let session_id = Uuid::new_v4();
    let timestamp_ms = 1_234;
    seed_history(
        &ledger,
        session_id,
        timestamp_ms,
        SessionState::Listening,
        vec![
            step(HistoryAction::Move, HistoryDisposition::Executed, 0),
            step(HistoryAction::Click, HistoryDisposition::Verified, 10),
            step(HistoryAction::Click, HistoryDisposition::Planned, 20),
        ],
    );
    let sink = RecordingSink::default();

    // Busy states reject replay before any read-only draw occurs.
    for busy in [
        SessionState::Running,
        SessionState::Editing,
        SessionState::Reviewing,
        SessionState::Terminated,
    ] {
        let error = handle_replay_history(
            &ledger,
            &sink,
            busy,
            ReplayRequest::new(session_id),
        )
        .await
        .expect_err("busy session must reject replay");
        assert!(matches!(
            error,
            ReplayError::SessionBusy { state } if state == busy
        ));
        assert_eq!(error.code(), "session_busy");
    }
    assert!(sink.shown.lock().expect("sink lock").is_empty());

    // Missing session and missing exact timestamp both report HistoryNotFound.
    let missing_session = handle_replay_history(
        &ledger,
        &sink,
        SessionState::Ready,
        ReplayRequest::new(Uuid::new_v4()),
    )
    .await
    .expect_err("missing history must be reported");
    assert!(matches!(missing_session, ReplayError::HistoryNotFound));
    assert_eq!(missing_session.code(), "history_not_found");
    let missing_timestamp = handle_replay_history(
        &ledger,
        &sink,
        SessionState::Ready,
        ReplayRequest::new(session_id).at_timestamp(Some(timestamp_ms + 1)),
    )
    .await
    .expect_err("mismatched timestamp must be reported");
    assert!(matches!(missing_timestamp, ReplayError::HistoryNotFound));
    assert!(sink.shown.lock().expect("sink lock").is_empty());

    let request = ReplayRequest::new(session_id)
        .at_timestamp(Some(timestamp_ms))
        .from_frame(Some(41));
    let outcome = handle_replay_history(&ledger, &sink, SessionState::Listening, request)
        .await
        .expect("replay succeeds");
    let metadata = outcome.plan.metadata();
    assert_eq!(metadata.session_id, session_id);
    assert_eq!(metadata.frame_id, Some(41));
    assert_eq!(metadata.delivered_prefix, 2);
    assert_eq!(
        metadata.pending_state,
        ReplayPendingState::AwaitingConfirmation
    );
    assert_eq!(metadata.steps.len(), 3);
    assert_eq!(outcome.input_writes, 0);
    assert!(outcome.completed);
    assert!(!outcome.plan.write_authority_granted());
    assert!(outcome.plan.requires_fresh_observation_to_continue());
    assert_eq!(outcome.guard.replay_source_frame_id(), Some(41));
    // The completion baseline is the wall-clock instant the replay finished; the
    // historical ledger timestamp is far in the past.
    let completed_at = outcome.guard.replay_completed_at_ms();
    assert!(
        completed_at > timestamp_ms,
        "completion baseline {completed_at} must be a real wall-clock time"
    );
    assert!(completed_at <= now_ms());
    let shown = sink.shown.lock().expect("sink lock");
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].steps().len(), 3);
    assert_eq!(shown[0].steps()[0].action, HistoryAction::Move);
    drop(shown);

    // Continuing with the replayed or any older frame is rejected.
    for stale in [0u64, 41, 40] {
        let error = outcome
            .guard
            .authorize_continuation(&FreshObservation::new(
                session_id,
                stale,
                Some(41),
                completed_at + 1,
            ))
            .expect_err("stale observation must be rejected");
        assert!(matches!(
            error,
            ReplayError::FreshObservationRequired { .. }
        ));
        assert_eq!(error.code(), "fresh_observation_required");
    }
    // An observation captured at or before replay completion is rejected even
    // when its observation id is newer.
    for early_ms in [0u64, timestamp_ms, completed_at] {
        let error = outcome
            .guard
            .authorize_continuation(&FreshObservation::new(
                session_id,
                42,
                Some(41),
                early_ms,
            ))
            .expect_err("observation before replay completion must be rejected");
        assert!(matches!(
            error,
            ReplayError::FreshObservationRequired { .. }
        ));
    }
    // A different session never authorizes continuation.
    assert!(matches!(
        outcome.guard.authorize_continuation(&FreshObservation::new(
            Uuid::new_v4(),
            42,
            Some(41),
            completed_at + 1,
        )),
        Err(ReplayError::FreshObservationRequired { .. })
    ));
    let fresh = outcome
        .guard
        .authorize_continuation(&FreshObservation::new(
            session_id,
            42,
            Some(41),
            completed_at + 1,
        ))
        .expect("newer observation is accepted");
    assert_eq!(fresh.observation_id, 42);
    assert_eq!(fresh.session_id, session_id);

    let status = ControlStatus {
        state: SessionState::Listening,
        session_id: session_id.to_string(),
        generation_id: 9,
        scene_revision: 4,
        observation_id: Some(42),
        next_seq: 1,
        review_id: None,
        execution_epoch: ExecutionEpoch(1),
        grant_owner: None,
    };
    let approved = outcome
        .guard
        .authorize_status(&status, completed_at + 1)
        .expect("status with newer observation is accepted");
    assert_eq!(approved.observation_id, 42);
    let replayed_status = ControlStatus {
        observation_id: Some(41),
        ..status.clone()
    };
    assert!(matches!(
        outcome
            .guard
            .authorize_status(&replayed_status, completed_at + 1),
        Err(ReplayError::FreshObservationRequired { .. })
    ));
    // A status observed at or before completion is rejected even with a newer
    // observation id.
    assert!(matches!(
        outcome.guard.authorize_status(&status, completed_at),
        Err(ReplayError::FreshObservationRequired { .. })
    ));
}

#[tokio::test]
async fn real_overlay_sink_delegates_to_start_visual_replay_and_wait() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ledger = JsonlLedger::new(dir.path().join("telemetry")).expect("ledger");
    let session_id = Uuid::new_v4();
    let timestamp_ms = 2_468;
    seed_history(
        &ledger,
        session_id,
        timestamp_ms,
        SessionState::Paused,
        vec![step(HistoryAction::Inspect, HistoryDisposition::Verified, 0)],
    );
    let overlay: Arc<dyn Overlay> = Arc::new(CanvasOverlay::default());
    let outcome = handle_replay_history(
        &ledger,
        &overlay,
        SessionState::Paused,
        ReplayRequest::new(session_id).at_timestamp(Some(timestamp_ms)),
    )
    .await
    .expect("overlay replay succeeds");
    assert_eq!(outcome.plan.metadata().delivered_prefix, 1);
    assert_eq!(outcome.plan.metadata().pending_state, ReplayPendingState::None);
    assert_eq!(outcome.plan.metadata().frame_id, None);
    assert_eq!(outcome.input_writes, 0);
    let completed_at = outcome.guard.replay_completed_at_ms();
    // With no recorded frame, any positive fresh observation is required.
    let error = outcome
        .guard
        .authorize_continuation(&FreshObservation::new(
            session_id,
            0,
            None,
            completed_at + 1,
        ))
        .expect_err("zero observation id must be rejected");
    assert!(matches!(
        error,
        ReplayError::FreshObservationRequired { .. }
    ));
    assert!(
        outcome
            .guard
            .authorize_continuation(&FreshObservation::new(
                session_id,
                1,
                None,
                completed_at + 1,
            ))
            .is_ok()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(target_os = "macos", ignore = "AppKit draws only from an application's main thread")]
async fn real_native_overlay_waits_for_every_step_and_cancels_early() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ledger = JsonlLedger::new(dir.path().join("telemetry")).expect("ledger");
    let session_id = Uuid::new_v4();
    let timestamp_ms = 3_000;
    seed_history(
        &ledger,
        session_id,
        timestamp_ms,
        SessionState::Ready,
        vec![
            point_step(HistoryAction::Move, HistoryDisposition::Verified, 0, [0.1, 0.2]),
            point_step(HistoryAction::Click, HistoryDisposition::Verified, 10, [0.5, 0.5]),
            point_step(HistoryAction::Click, HistoryDisposition::Verified, 20, [0.9, 0.8]),
        ],
    );
    let overlay: Arc<dyn Overlay> =
        platform_overlay_with_options(HudOptions::default()).expect("native overlay");
    let request = ReplayRequest::new(session_id)
        .at_timestamp(Some(timestamp_ms))
        .from_frame(Some(7));
    let outcome = handle_replay_history(&ledger, &overlay, SessionState::Ready, request)
        .await
        .expect("native replay completes");
    // Three steps at 800 ms per step must be fully awaited.
    assert!(outcome.completed, "replay must complete without cancellation");
    assert!(
        outcome.elapsed_ms >= 2_300,
        "three-step replay waited only {} ms",
        outcome.elapsed_ms
    );
    assert!(outcome.elapsed_ms < 10_000, "replay took {} ms", outcome.elapsed_ms);
    assert_eq!(outcome.input_writes, 0);
    let steps = outcome.plan.history_steps().expect("steps");
    assert_eq!(steps.steps().len(), 3);
    assert_eq!(steps.steps()[0].action, HistoryAction::Move);
    assert_eq!(steps.steps()[1].action, HistoryAction::Click);
    assert_eq!(steps.steps()[2].action, HistoryAction::Click);
    assert!(outcome.guard.replay_completed_at_ms() >= timestamp_ms);

    // Cancellation stops the visual wait early while remaining read-only.
    let cancel = ReplayCancel::new();
    let overlay_cancel: Arc<dyn Overlay> =
        platform_overlay_with_options(HudOptions::default()).expect("native overlay");
    let request = ReplayRequest::new(session_id)
        .at_timestamp(Some(timestamp_ms))
        .from_frame(Some(7));
    let started = std::time::Instant::now();
    let cancel_handle = cancel.clone();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        cancel_handle.cancel();
    });
    let outcome = handle_replay_history_with_cancel(
        &ledger,
        &overlay_cancel,
        SessionState::Ready,
        request,
        Some(&cancel),
    )
    .await
    .expect("cancelled replay returns");
    let wall_ms = started.elapsed().as_millis() as u64;
    canceller.await.expect("canceller task");
    assert!(!outcome.completed, "cancelled replay must report completed=false");
    assert!(outcome.elapsed_ms < 800, "cancel waited {} ms", outcome.elapsed_ms);
    assert!(wall_ms < 1_500, "cancel wall time was {wall_ms} ms");
    assert_eq!(outcome.input_writes, 0);
    // A cancelled replay still refuses to continue on the replayed frame.
    assert!(
        outcome
            .guard
            .authorize_continuation(&FreshObservation::new(
                session_id,
                7,
                Some(7),
                now_ms(),
            ))
            .is_err()
    );
}

struct CoreFixture {
    _lock_dir: tempfile::TempDir,
    _socket_dir: Option<tempfile::TempDir>,
    server: CoreDaemonServer,
    client: CoreLocalIpcClient,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
    endpoint: std::path::PathBuf,
}

impl CoreFixture {
    async fn start() -> Self {
        let lock_dir = tempfile::tempdir().expect("lock dir");
        let config = CoreControlConfig {
            lock_root: Some(lock_dir.path().to_path_buf()),
            ..CoreControlConfig::default()
        };
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let control = CoreControlHandle::start(config, desktop)
            .await
            .expect("core control");
        let server = CoreDaemonServer::new(control, None);
        #[cfg(windows)]
        let (endpoint, socket_dir) = (
            std::path::PathBuf::from(format!(
                r"\\.\pipe\rustcua-history-test-{}-{}",
                std::process::id(),
                Uuid::new_v4().simple()
            )),
            None,
        );
        #[cfg(unix)]
        let (endpoint, socket_dir) = {
            let dir = tempfile::tempdir().expect("socket dir");
            (dir.path().join("core.sock"), Some(dir))
        };
        let handle = spawn_core_ipc_server(endpoint.clone(), server.clone()).expect("spawn ipc");
        let client = CoreLocalIpcClient::new(endpoint.clone()).with_timeout(Duration::from_secs(5));
        Self {
            _lock_dir: lock_dir,
            _socket_dir: socket_dir,
            server,
            client,
            handle,
            endpoint,
        }
    }

    async fn session_id(&self) -> Result<Uuid, String> {
        match self.client.request(divekit_contract::CoreIpcRequest::Status).await {
            Ok(divekit_contract::CoreIpcResponse::Status { session, .. }) => {
                Uuid::parse_str(&session.session_id).map_err(|error| error.to_string())
            }
            Ok(other) => Err(format!("unexpected status response: {other:?}")),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn shutdown(self) {
        self.server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.handle).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_guard_requires_a_fresh_e1_observation_and_clears() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fixture = CoreFixture::start().await;
    let session_id = fixture.session_id().await.expect("status session id");

    // A guard whose source frame is ahead of any real observation rejects the
    // fresh E1 observation and remains persisted.
    let stale_guard = ContinuationGuard::new(session_id, Some(u64::MAX)).finish_at(now_ms());
    save_replay_guard(dir.path(), &stale_guard).expect("save guard");
    assert_eq!(
        load_replay_guard(dir.path()).expect("load guard"),
        Some(stale_guard)
    );
    let error = enforce_replay_guard(&fixture.client, dir.path())
        .await
        .expect_err("observation behind the replayed frame must be rejected");
    assert!(matches!(
        error.downcast_ref::<ReplayError>(),
        Some(ReplayError::FreshObservationRequired { .. })
    ));
    assert!(
        load_replay_guard(dir.path())
            .expect("load guard")
            .is_some(),
        "rejected continuation must keep the guard"
    );

    // A fresh observation after a completed replay clears the guard.
    let completed = now_ms().saturating_sub(1);
    let fresh_guard = ContinuationGuard::new(session_id, Some(0)).finish_at(completed);
    save_replay_guard(dir.path(), &fresh_guard).expect("save guard");
    let authorized = enforce_replay_guard(&fixture.client, dir.path())
        .await
        .expect("fresh observation authorizes continuation")
        .expect("guard was active");
    assert_eq!(authorized.session_id, session_id);
    assert!(authorized.observation_id > 0);
    assert!(authorized.observed_at_ms > completed);
    assert!(
        load_replay_guard(dir.path())
            .expect("load guard")
            .is_none(),
        "authorized continuation clears the guard"
    );
    clear_replay_guard(dir.path()).expect("clear is idempotent");

    // A guard recorded for a different session is not applied here.
    let other_guard = ContinuationGuard::new(Uuid::new_v4(), Some(u64::MAX)).finish_at(u64::MAX);
    save_replay_guard(dir.path(), &other_guard).expect("save guard");
    assert!(
        enforce_replay_guard(&fixture.client, dir.path())
            .await
            .expect("other session guard is ignored")
            .is_none()
    );
    assert!(dir.path().join("replay-guard.json").exists());

    // The persisted guard survives a restart of the reading process: a guard
    // completed in the future rejects the real-time observation.
    let future_guard = ContinuationGuard::new(session_id, None)
        .finish_at(now_ms().saturating_add(3_600_000));
    save_replay_guard(dir.path(), &future_guard).expect("save guard");
    let error = enforce_replay_guard(&fixture.client, dir.path())
        .await
        .expect_err("observation before replay completion must be rejected");
    assert!(matches!(
        error.downcast_ref::<ReplayError>(),
        Some(ReplayError::FreshObservationRequired { .. })
    ));
    clear_replay_guard(dir.path()).expect("clear guard");
    let _ = fixture.endpoint.clone();
    fixture.shutdown().await;
}

#[tokio::test]
async fn b1_task_evidence_round_trips_model_cost_action_and_readonly_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ledger = JsonlLedger::new(dir.path().join("telemetry")).expect("ledger");
    let session_id = Uuid::new_v4();
    let timestamp_ms = now_ms();
    seed_history(
        &ledger,
        session_id,
        timestamp_ms,
        SessionState::Listening,
        vec![
            step(HistoryAction::Text, HistoryDisposition::Executed, 0),
            step(HistoryAction::Key, HistoryDisposition::Verified, 5),
        ],
    );
    let sink = RecordingSink::default();
    let task_id = Uuid::new_v4();
    let receipt = ExecutionReceipt {
        observation_id: 77,
        queued_ms: 3,
        grounding_ms: Some(2),
        execution_ms: 9,
    };
    let usage = Usage {
        input_tokens: 120,
        output_tokens: 30,
        ..Usage::default()
    };
    let mut run = B1TaskRun::new(
        task_id,
        timestamp_ms,
        B1ModelRoute {
            role: "brain".into(),
            provider: "deepseek".into(),
            model: "deepseek-chat".into(),
        },
        1_250,
        receipt.clone(),
        session_id,
    )
    .with_usage(usage);
    let replay = run
        .replay
        .at_timestamp(Some(timestamp_ms))
        .from_frame(Some(77));
    run.replay = replay;
    let evidence = record_b1_task_run(&ledger, &sink, SessionState::Ready, run)
        .await
        .expect("B1 task run recorded");
    assert_eq!(evidence.schema_version, 1);
    assert_eq!(evidence.task_id, task_id);
    assert_eq!(evidence.session_id, session_id);
    assert_eq!(evidence.model_route.role, "brain");
    assert_eq!(evidence.model_route.provider, "deepseek");
    assert_eq!(evidence.model_route.model, "deepseek-chat");
    assert_eq!(evidence.cost_micro_usd, 1_250);
    assert_eq!(evidence.action_receipt, Some(receipt));
    let replay = evidence.replay.as_ref().expect("replay event recorded");
    assert_eq!(replay.session_id, session_id);
    assert_eq!(replay.frame_id, Some(77));
    assert_eq!(replay.replay_source_frame_id, Some(77));
    assert_eq!(replay.delivered_prefix, 2);
    assert_eq!(replay.pending_state, ReplayPendingState::None);
    assert_eq!(replay.step_count, 2);
    assert!(replay.requires_fresh_observation_to_continue);
    assert!(!replay.write_authority_granted);
    assert_eq!(replay.input_writes, 0);
    assert_eq!(sink.shown.lock().expect("sink lock").len(), 1);

    // The evidence row round-trips through the ledger directory.
    let rows = read_b1_task_evidence(&ledger).expect("read B1 evidence");
    assert_eq!(rows, vec![evidence.clone()]);

    // The model cost and real token usage are visible in the usage ledger.
    let usage = ledger.usage_records(1).expect("usage records");
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].role, "brain");
    assert_eq!(usage[0].provider, "deepseek");
    assert_eq!(usage[0].model, "deepseek-chat");
    assert_eq!(usage[0].input_tokens, 120);
    assert_eq!(usage[0].output_tokens, 30);
    assert_eq!(usage[0].micro_usd, Some(1_250));

    // Replay records on disk carry the same steps for independent readback.
    let history = ledger.history_records(1).expect("history records");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].session_id, session_id);
    assert_eq!(history[0].steps.steps().len(), 2);
}
