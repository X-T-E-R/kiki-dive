//! Per-step HUD feedback coverage for `Owner::submit_core_batch`.
//!
//! These tests drive the real `ControlHandle::submit_core_with_lease` entry
//! point with `FakeDesktop` and a recording `Overlay`, asserting the cues
//! observed on the batch hot path match the single-action `ActionFeedback`
//! contract: phase/target/pointer/click/drag/shortcut cues on success and no
//! impact ripple for failed or dry-run steps.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use divekit_contract::{
    BatchReceipt, ClientIdentity, CoexistencePolicy, CoreAction, Envelope, ExecutionMode,
    GrantOwner, InputDomain, MonitorInfo, MouseButton, NormPoint, OperationMode, Primitive, Rect,
    StepOutcome, Target,
};
use futures::{future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;

use crate::control::{
    Action, ActionPacing, ControlConfig, ControlHandle, ResultMsg, Update, start_control,
};
use crate::desktop::{
    Capabilities, CaptureRequest, DesktopBackend, DesktopError, FakeDesktop, InputEvent,
    Observation, Receipt,
};
use crate::overlay::{
    HudContext, HudCue, HudCueKind, HudPhase, HudTarget, NoopOverlay, Overlay, OverlayError,
    OverlayEvent, PresentationSlot, Scene,
};

/// Deliberately offset and odd-sized so HUD coordinates prove physical
/// `source_observation_id` bounds conversion instead of width/height scaling.
const SOURCE_BOUNDS: Rect = Rect {
    x: 120,
    y: 45,
    width: 1001,
    height: 501,
};

fn point(x: f64, y: f64) -> Target {
    Target::Point(NormPoint { x, y })
}

fn click_target(target: Target) -> CoreAction {
    CoreAction::Click {
        target,
        button: MouseButton::Left,
        count: 1,
    }
}

struct BatchProbeDesktop {
    inner: Arc<FakeDesktop>,
    fail_on_call: AtomicUsize,
    apply_calls: AtomicUsize,
    observe_calls: AtomicUsize,
    background_input: bool,
    applied: Mutex<Vec<Primitive>>,
}

impl BatchProbeDesktop {
    fn new(background_input: bool) -> Arc<Self> {
        let inner = FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: SOURCE_BOUNDS,
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .expect("fake desktop");
        Arc::new(Self {
            inner: Arc::new(inner),
            fail_on_call: AtomicUsize::new(0),
            apply_calls: AtomicUsize::new(0),
            observe_calls: AtomicUsize::new(0),
            background_input,
            applied: Mutex::new(Vec::new()),
        })
    }

    fn observe_calls(&self) -> usize {
        self.observe_calls.load(Ordering::SeqCst)
    }

    fn fail_on_nth_apply(&self, nth: usize) {
        self.fail_on_call.store(nth, Ordering::SeqCst);
        self.apply_calls.store(0, Ordering::SeqCst);
    }

    fn applied(&self) -> Vec<Primitive> {
        self.applied.lock().unwrap().clone()
    }
}

impl DesktopBackend for BatchProbeDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        self.observe_calls.fetch_add(1, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.observe(request).await })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        self.apply_paced(observation_id, primitive, ActionPacing::Standard, token)
    }

    fn apply_paced(
        &self,
        observation_id: u64,
        primitive: Primitive,
        pacing: ActionPacing,
        token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let call = self.apply_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_at = self.fail_on_call.load(Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if fail_at != 0 && call == fail_at {
                return Err(DesktopError::Backend(
                    "simulated mid-batch input failure".into(),
                ));
            }
            let receipt = inner
                .apply_paced(observation_id, primitive.clone(), pacing, token)
                .await?;
            self.applied.lock().unwrap().push(primitive);
            Ok(receipt)
        })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.release_all_inputs().await })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn supports_background_input(&self) -> bool {
        self.background_input
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }

    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }
}

struct RecordingOverlay {
    inner: NoopOverlay,
    cues: Mutex<Vec<HudCue>>,
}

impl RecordingOverlay {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: NoopOverlay::new(),
            cues: Mutex::new(Vec::new()),
        })
    }

    fn clear(&self) {
        self.cues.lock().unwrap().clear();
    }

    fn cues(&self) -> Vec<HudCue> {
        self.cues.lock().unwrap().clone()
    }
}

impl Overlay for RecordingOverlay {
    fn presentation_slot(&self) -> &PresentationSlot {
        self.inner.presentation_slot()
    }

    fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn present_hud(
        &self,
        _: Scene,
        _: HudContext,
    ) -> BoxFuture<'_, Result<(), OverlayError>> {
        Box::pin(async { Ok(()) })
    }

    fn feedback(&self, cue: HudCue) {
        self.cues.lock().unwrap().push(cue);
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
}

struct BatchHarness {
    desktop: Arc<BatchProbeDesktop>,
    overlay: Arc<RecordingOverlay>,
    control: ControlHandle,
}

async fn start_harness(
    mode: ExecutionMode,
    motion_trail: bool,
    background_input: bool,
) -> BatchHarness {
    let desktop = BatchProbeDesktop::new(background_input);
    let overlay = RecordingOverlay::new();
    let config = ControlConfig {
        execution_mode: mode,
        motion_trail,
        pacing: ActionPacing::Fast,
        coexistence: CoexistencePolicy {
            operation_mode: if background_input {
                OperationMode::BackgroundStrict
            } else {
                OperationMode::Preferred
            },
            auto_yield: false,
            deadband_px: 6,
        },
        ..ControlConfig::default()
    };
    let models = crate::models::routing::build_models(&Default::default())
        .expect("default local model bundle");
    let control = start_control(config, desktop.clone(), overlay.clone(), None, models)
        .await
        .expect("start control owner");
    BatchHarness {
        desktop,
        overlay,
        control,
    }
}

impl BatchHarness {
    async fn submit(&self, steps: Vec<CoreAction>) -> BatchReceipt {
        self.submit_batch(steps, true).await
    }

    async fn submit_batch(&self, steps: Vec<CoreAction>, observe_source: bool) -> BatchReceipt {
        self.overlay.clear();
        let observation_id = if observe_source {
            let observation = self
                .control
                .observe(CaptureRequest::default())
                .await
                .expect("observe source frame");
            assert_eq!(observation.bounds, SOURCE_BOUNDS);
            observation.observation_id
        } else {
            self.control
                .status()
                .await
                .expect("status before submit")
                .observation_id
                .expect("local observation id")
        };
        let status = self.control.status().await.expect("status before submit");
        assert_eq!(status.observation_id, Some(observation_id));
        let lease = self
            .control
            .acquire_lease(
                ClientIdentity::new(
                    "batch-feedback-test",
                    GrantOwner::Cli,
                    Some(std::process::id()),
                ),
                InputDomain::local_desktop(),
                Some(Duration::from_secs(30)),
            )
            .await
            .expect("acquire lease")
            .expect("lease granted");
        let envelope = Envelope {
            session_id: status.session_id.clone(),
            generation_id: status.generation_id,
            scene_revision: status.scene_revision,
            observation_id: Some(observation_id),
            seq: status.next_seq,
            command_id: format!("batch-feedback-{}", status.next_seq),
        };
        let result = self
            .control
            .submit_core_with_lease(lease, envelope, CoreAction::Batch { steps })
            .await
            .expect("submit core batch");
        let receipt = match result {
            ResultMsg::Batch(receipt) => receipt,
            other => panic!("expected ResultMsg::Batch, got {other:?}"),
        };
        let cues = self.overlay.cues();
        assert!(
            cues.iter().all(|cue| cue.generation_id == status.generation_id),
            "cues must stay on the submitting generation: {cues:?}"
        );
        receipt
    }
}

fn phases(cues: &[HudCue]) -> Vec<HudPhase> {
    cues.iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Phase(phase) => Some(phase),
            _ => None,
        })
        .collect()
}

fn clicks(cues: &[HudCue]) -> Vec<(i32, i32)> {
    cues.iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Click { at } => Some(at),
            _ => None,
        })
        .collect()
}

fn targets(cues: &[HudCue]) -> Vec<HudTarget> {
    cues.iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Target(target) => Some(target),
            _ => None,
        })
        .collect()
}

fn pointers(cues: &[HudCue]) -> Vec<(i32, i32)> {
    cues.iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Pointer { at } => Some(at),
            _ => None,
        })
        .collect()
}

fn drags(cues: &[HudCue]) -> Vec<((i32, i32), (i32, i32))> {
    cues.iter()
        .filter_map(|cue| match cue.kind {
            HudCueKind::Drag { from, to } => Some((from, to)),
            _ => None,
        })
        .collect()
}

fn shortcuts(cues: &[HudCue]) -> Vec<String> {
    cues.iter()
        .filter_map(|cue| match &cue.kind {
            HudCueKind::Shortcut(chord) => Some(chord.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn batch_feedback_emits_live_cues_for_move_click_key_drag() {
    let harness = start_harness(ExecutionMode::Standard, true, false).await;
    let steps = vec![
        CoreAction::Move {
            target: point(0.1, 0.2),
        },
        click_target(point(0.25, 0.5)),
        CoreAction::Key {
            chord: vec!["Ctrl".into(), "C".into()],
        },
        CoreAction::Drag {
            from: point(0.6, 0.4),
            to: point(0.75, 0.25),
        },
    ];
    let receipt = harness.submit(steps).await;
    assert_eq!(receipt.items.len(), 4);
    assert!(
        receipt
            .items
            .iter()
            .all(|item| item.outcome == StepOutcome::Executed),
        "all steps should execute: {:?}",
        receipt.items
    );

    let cues = harness.overlay.cues();
    let phases = phases(&cues);
    for expected in [
        HudPhase::Moving,
        HudPhase::Clicking,
        HudPhase::Typing,
        HudPhase::Dragging,
    ] {
        assert!(
            phases.contains(&expected),
            "missing {expected:?} phase in {phases:?}"
        );
    }

    // Physical bounds are (120, 45, 1001, 501), so normalized coordinates map to:
    // (0.25, 0.5) -> (370, 295), (0.6, 0.4) -> (720, 245), (0.75, 0.25) -> (870, 170).
    assert_eq!(clicks(&cues), vec![(370, 295)]);
    let targets = targets(&cues);
    assert!(
        targets.contains(&HudTarget {
            point: (370, 295),
            bounds: None,
        }),
        "click target cue missing: {targets:?}"
    );
    assert!(
        targets.contains(&HudTarget {
            point: (870, 170),
            bounds: None,
        }),
        "drag end target cue missing: {targets:?}"
    );
    assert_eq!(drags(&cues), vec![((720, 245), (870, 170))]);
    assert_eq!(shortcuts(&cues), vec!["Ctrl+C".to_string()]);
    let pointers = pointers(&cues);
    assert!(
        pointers.contains(&(370, 295)),
        "motion trail should reach the click target: {pointers:?}"
    );
    assert!(
        pointers
            .iter()
            .all(|&(x, y)| SOURCE_BOUNDS.contains(x, y)),
        "pointer cues must stay inside source bounds: {pointers:?}"
    );
    assert!(
        cues.iter()
            .any(|cue| matches!(cue.kind, HudCueKind::ActionFinished))
    );
    assert_eq!(harness.desktop.applied().len(), 4);
}

#[tokio::test]
async fn batch_feedback_failed_step_never_emits_click_ripple() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    harness.desktop.fail_on_nth_apply(2);
    let steps = vec![
        click_target(point(0.25, 0.5)),
        click_target(point(0.5, 0.5)),
        click_target(point(0.75, 0.25)),
    ];
    let receipt = harness.submit(steps).await;
    assert_eq!(receipt.items.len(), 3);
    assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(receipt.items[1].outcome, StepOutcome::Failed);
    assert_eq!(receipt.items[1].code.as_deref(), Some("backend_error"));
    assert_eq!(receipt.items[2].outcome, StepOutcome::Skipped);
    assert!(receipt.cleanup.attempted && receipt.cleanup.confirmed);

    let applied = harness.desktop.applied();
    assert_eq!(
        applied,
        vec![Primitive::Click {
            point: NormPoint { x: 0.25, y: 0.5 },
            button: MouseButton::Left,
            count: 1,
        }]
    );

    let cues = harness.overlay.cues();
    // Only the first click completed; the failing second click sends its
    // phase/target pre-cue but never its impact ripple, and the skipped tail
    // never reaches the desktop at all.
    assert_eq!(clicks(&cues), vec![(370, 295)]);
    assert!(
        !clicks(&cues).contains(&(620, 295)),
        "failed click must not emit a ripple: {cues:?}"
    );
    assert!(
        !clicks(&cues).contains(&(870, 170)),
        "skipped click must not emit a ripple: {cues:?}"
    );
    let targets = targets(&cues);
    assert!(
        targets.contains(&HudTarget {
            point: (370, 295),
            bounds: None,
        }),
        "completed click target missing: {targets:?}"
    );
    assert!(
        targets.contains(&HudTarget {
            point: (620, 295),
            bounds: None,
        }),
        "failed click pre-action target missing: {targets:?}"
    );
    assert!(
        !targets.contains(&HudTarget {
            point: (870, 170),
            bounds: None,
        }),
        "skipped click must never be dispatched: {targets:?}"
    );
    let phases = phases(&cues);
    assert!(phases.contains(&HudPhase::Clicking));
    assert_eq!(
        phases
            .iter()
            .filter(|&&phase| phase == HudPhase::Clicking)
            .count(),
        2,
        "executed and failed click phases should be reported, skipped tail omitted: {phases:?}"
    );
}

#[tokio::test]
async fn batch_feedback_resolves_local_last_frame_bounds_without_client_capture() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    let status = harness.control.status().await.expect("initial status");
    let inspected = harness
        .control
        .submit(
            Envelope {
                session_id: status.session_id,
                generation_id: status.generation_id,
                scene_revision: status.scene_revision,
                observation_id: None,
                seq: status.next_seq,
                command_id: "local-inspect-1".into(),
            },
            Update::Ready(Action::Inspect { target: None }),
        )
        .await
        .expect("local inspect submit");
    assert!(
        matches!(inspected, ResultMsg::Executed { .. }),
        "local inspect should capture the desktop frame: {inspected:?}"
    );
    let status = harness.control.status().await.expect("status after inspect");
    assert!(
        status.observation_id.is_some(),
        "inspect must populate local last/observation state"
    );
    // No client observe here: the batch must resolve bounds from `self.last`
    // just like the Owner does for local/brain-driven commands.
    let receipt = harness
        .submit_batch(vec![click_target(point(0.25, 0.5))], false)
        .await;
    assert_eq!(receipt.items.len(), 1);
    assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(clicks(&harness.overlay.cues()), vec![(370, 295)]);
}

#[tokio::test]
async fn batch_feedback_dry_run_never_emits_click_ripple() {
    let harness = start_harness(ExecutionMode::DryRun, true, false).await;
    let receipt = harness.submit(vec![click_target(point(0.25, 0.5))]).await;
    assert_eq!(receipt.items.len(), 1);
    assert_eq!(receipt.items[0].outcome, StepOutcome::Planned);
    assert!(harness.desktop.applied().is_empty());
    let cues = harness.overlay.cues();
    assert!(
        clicks(&cues).is_empty(),
        "dry run must not emit click ripples: {cues:?}"
    );
    assert!(
        cues.is_empty(),
        "dry run must not emit live action cues: {cues:?}"
    );
}

#[tokio::test]
async fn batch_feedback_preserves_held_inputs_readback() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    let receipt = harness
        .submit(vec![CoreAction::MouseDown {
            target: Some(point(0.25, 0.5)),
            button: MouseButton::Left,
        }])
        .await;
    assert_eq!(receipt.items.len(), 1);
    assert_eq!(receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(receipt.held.buttons, vec![MouseButton::Left]);
    assert_eq!(harness.desktop.inner.held_buttons(), vec![MouseButton::Left]);
}

#[tokio::test]
async fn batch_feedback_preserves_background_strict_capable_backends() {
    let harness = start_harness(ExecutionMode::Standard, false, true).await;
    let receipt = harness.submit(vec![click_target(point(0.25, 0.5))]).await;
    assert_eq!(receipt.items.len(), 1);
    assert_eq!(
        receipt.items[0].outcome,
        StepOutcome::Executed,
        "background-capable backend must not be denied through the HUD wrapper: {:?}",
        receipt.items[0]
    );
    assert_eq!(clicks(&harness.overlay.cues()), vec![(370, 295)]);
}

#[tokio::test]
async fn pure_inplace_release_fast_path_skips_capture_and_stale_observation_check() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    let lease = harness
        .control
        .acquire_lease(
            ClientIdentity::new(
                "release-fast-test",
                GrantOwner::Cli,
                Some(std::process::id()),
            ),
            InputDomain::local_desktop(),
            Some(Duration::from_secs(30)),
        )
        .await
        .expect("acquire lease")
        .expect("lease granted");
    let obs = harness
        .control
        .observe(CaptureRequest::default())
        .await
        .expect("initial observe");
    let status = harness.control.status().await.expect("status");
    // Prime held key + mouse button using our lease.
    let prime = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                scene_revision: status.scene_revision,
                observation_id: Some(obs.observation_id),
                seq: status.next_seq,
                command_id: "prime-held-1".into(),
            },
            CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyDown {
                        key: "Control".into(),
                    },
                    CoreAction::MouseDown {
                        target: Some(point(0.25, 0.5)),
                        button: MouseButton::Left,
                    },
                ],
            },
        )
        .await
        .expect("prime held inputs");
    let ResultMsg::Batch(prime_receipt) = prime else {
        panic!("expected ResultMsg::Batch, got {prime:?}");
    };
    assert_eq!(prime_receipt.items.len(), 2);
    assert!(
        prime_receipt
            .items
            .iter()
            .all(|i| i.outcome == StepOutcome::Executed)
    );
    assert_eq!(harness.desktop.inner.held_buttons(), vec![MouseButton::Left]);
    let obs_before = harness.desktop.observe_calls();

    // 1. Pure in-place cleanup batch with an explicitly STALE observation_id must succeed
    //    without performing any desktop screenshot capture.
    let status = harness.control.status().await.expect("status");
    let stale_release = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                scene_revision: status.scene_revision,
                observation_id: Some(999_999),
                seq: status.next_seq,
                command_id: "release-stale-batch-1".into(),
            },
            CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyUp {
                        key: "Control".into(),
                    },
                    CoreAction::MouseUp {
                        target: None,
                        button: MouseButton::Left,
                    },
                ],
            },
        )
        .await
        .expect("pure release batch with stale observation_id must succeed");
    let ResultMsg::Batch(receipt) = stale_release else {
        panic!("expected ResultMsg::Batch, got {stale_release:?}");
    };
    assert_eq!(receipt.items.len(), 2);
    assert!(
        receipt
            .items
            .iter()
            .all(|i| i.outcome == StepOutcome::Executed)
    );
    assert!(receipt.held.buttons.is_empty());
    assert_eq!(
        harness.desktop.observe_calls(),
        obs_before,
        "pure in-place release batch must perform 0 desktop captures"
    );

    // 2. Single-step KeyUp / unpositioned MouseUp / ReleaseAll must also perform 0 captures.
    for (idx, action) in [
        Action::KeyUp {
            key: "Shift".into(),
        },
        Action::MouseUp {
            target: None,
            button: MouseButton::Left,
        },
        Action::ReleaseAll,
    ]
    .into_iter()
    .enumerate()
    {
        let st = harness.control.status().await.expect("status");
        let res = harness
            .control
            .submit_with_lease(
                lease.clone(),
                Envelope {
                    session_id: st.session_id,
                    generation_id: st.generation_id,
                    scene_revision: st.scene_revision,
                    observation_id: None,
                    seq: st.next_seq,
                    command_id: format!("single-release-{idx}"),
                },
                Update::Ready(action),
            )
            .await
            .expect("single-step in-place release must succeed");
        assert!(
            matches!(res, ResultMsg::Executed { .. }),
            "expected Executed for single-step release #{idx}, got {res:?}"
        );
    }
    assert_eq!(
        harness.desktop.observe_calls(),
        obs_before,
        "single-step KeyUp/MouseUp(None)/ReleaseAll must perform 0 desktop captures"
    );

    // 3. Negative control: a coordinate-bearing Click batch with a stale observation_id
    //    must STILL fail closed with Stale observation.
    let st = harness.control.status().await.expect("status");
    let stale_click = harness
        .control
        .submit_core_with_lease(
            lease,
            Envelope {
                session_id: st.session_id,
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: Some(999_999),
                seq: st.next_seq,
                command_id: "stale-click-must-fail".into(),
            },
            CoreAction::Batch {
                steps: vec![click_target(point(0.5, 0.5))],
            },
        )
        .await;
    assert!(
        matches!(
            stale_click,
            Ok(ResultMsg::Nack { ref reason, .. }) if reason.contains("Stale observation")
        ),
        "coordinate-bearing batch with stale observation_id must still be rejected with Nack(Stale observation): {stale_click:?}"
    );
}

#[tokio::test]
async fn r1_01_cold_release_and_dpi_change_preserves_other_held_keys() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    let lease = harness
        .control
        .acquire_lease(
            ClientIdentity::new(
                "r1-01-release-test",
                GrantOwner::Cli,
                Some(std::process::id()),
            ),
            InputDomain::local_desktop(),
            Some(Duration::from_secs(30)),
        )
        .await
        .expect("acquire lease")
        .expect("lease granted");
    assert_eq!(harness.desktop.observe_calls(), 0);

    // 1. Cold start with 0 prior observations: both batch and single-step in-place releases
    //    must execute without requiring any observation or display capture.
    let st = harness.control.status().await.expect("status");
    let cold_batch = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: st.session_id.clone(),
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: None,
                seq: st.next_seq,
                command_id: "r1-01-cold-batch".into(),
            },
            CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyUp {
                        key: "Shift".into(),
                    },
                    CoreAction::MouseUp {
                        target: None,
                        button: MouseButton::Left,
                    },
                ],
            },
        )
        .await
        .expect("cold batch release must succeed");
    let ResultMsg::Batch(cold_receipt) = cold_batch else {
        panic!("expected Batch, got {cold_batch:?}");
    };
    assert!(
        cold_receipt
            .items
            .iter()
            .all(|i| i.outcome == StepOutcome::Executed),
        "cold batch release items must all execute: {cold_receipt:?}"
    );

    let st = harness.control.status().await.expect("status");
    let cold_single = harness
        .control
        .submit_with_lease(
            lease.clone(),
            Envelope {
                session_id: st.session_id,
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: None,
                seq: st.next_seq,
                command_id: "r1-01-cold-single".into(),
            },
            Update::Ready(Action::KeyUp {
                key: "Shift".into(),
            }),
        )
        .await
        .expect("cold single KeyUp must succeed");
    assert!(
        matches!(cold_single, ResultMsg::Executed { .. }),
        "cold single KeyUp must return Executed: {cold_single:?}"
    );
    assert_eq!(
        harness.desktop.observe_calls(),
        0,
        "cold in-place releases must perform 0 desktop captures"
    );

    // 2. Hold both Shift and Control, then mutate display scale_factor (topology change).
    //    Releasing ONLY Shift must succeed and MUST NOT release Control!
    let obs = harness
        .control
        .observe(CaptureRequest::default())
        .await
        .expect("observe");
    let st = harness.control.status().await.expect("status");
    let hold = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: st.session_id,
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: Some(obs.observation_id),
                seq: st.next_seq,
                command_id: "r1-01-hold-both".into(),
            },
            CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyDown {
                        key: "Shift".into(),
                    },
                    CoreAction::KeyDown {
                        key: "Control".into(),
                    },
                ],
            },
        )
        .await
        .expect("hold Shift+Control");
    assert!(matches!(hold, ResultMsg::Batch(ref r) if r.held.keys.len() == 2));

    // Change DPI scale_factor from 1.0 -> 1.25 so prior observation geometry is stale.
    harness
        .desktop
        .inner
        .set_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: SOURCE_BOUNDS,
            scale_factor: 1.25,
            primary: true,
            work_area: None,
        }])
        .expect("update scale_factor");

    let st = harness.control.status().await.expect("status");
    let release_shift = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: st.session_id,
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: Some(obs.observation_id),
                seq: st.next_seq,
                command_id: "r1-01-release-shift-after-dpi".into(),
            },
            CoreAction::Batch {
                steps: vec![CoreAction::KeyUp {
                    key: "Shift".into(),
                }],
            },
        )
        .await
        .expect("release Shift after DPI change must succeed");
    let ResultMsg::Batch(rel_receipt) = release_shift else {
        panic!("expected Batch, got {release_shift:?}");
    };
    assert_eq!(rel_receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(
        rel_receipt.held.keys,
        vec!["Control".to_owned()],
        "releasing Shift after DPI change must keep Control held!"
    );

    // 3. Negative control: mixed batch with positioned MouseUp(Some(point)) under stale obs
    //    must still be rejected with zero execution.
    let applied_before = harness.desktop.applied().len();
    let st = harness.control.status().await.expect("status");
    let mixed = harness
        .control
        .submit_core_with_lease(
            lease,
            Envelope {
                session_id: st.session_id,
                generation_id: st.generation_id,
                scene_revision: st.scene_revision,
                observation_id: Some(999_999),
                seq: st.next_seq,
                command_id: "r1-01-mixed-positioned-mouseup".into(),
            },
            CoreAction::Batch {
                steps: vec![
                    CoreAction::KeyUp {
                        key: "Control".into(),
                    },
                    CoreAction::MouseUp {
                        target: Some(point(0.5, 0.5)),
                        button: MouseButton::Left,
                    },
                ],
            },
        )
        .await;
    assert!(
        matches!(
            mixed,
            Ok(ResultMsg::Nack { ref reason, .. }) if reason.contains("Stale observation")
        ),
        "mixed positioned MouseUp batch with stale observation must be rejected: {mixed:?}"
    );
    assert_eq!(
        harness.desktop.applied().len(),
        applied_before,
        "rejected mixed batch must execute zero primitives"
    );
}

#[tokio::test]
async fn r1_05_inplace_cleanup_retry_after_new_observation_replays_exact_receipt() {
    let harness = start_harness(ExecutionMode::Standard, false, false).await;
    let lease = harness
        .control
        .acquire_lease(
            ClientIdentity::new(
                "r1-05-idempotency-test",
                GrantOwner::Cli,
                Some(std::process::id()),
            ),
            InputDomain::local_desktop(),
            Some(Duration::from_secs(30)),
        )
        .await
        .expect("acquire lease")
        .expect("lease granted");
    let obs1 = harness
        .control
        .observe(CaptureRequest::default())
        .await
        .expect("observe 1");
    let st = harness.control.status().await.expect("status");
    let env = Envelope {
        session_id: st.session_id,
        generation_id: st.generation_id,
        scene_revision: st.scene_revision,
        observation_id: Some(obs1.observation_id),
        seq: st.next_seq,
        command_id: "r1-05-retry-1".into(),
    };
    let steps = vec![CoreAction::KeyUp {
        key: "Shift".into(),
    }];

    let first = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            env.clone(),
            CoreAction::Batch {
                steps: steps.clone(),
            },
        )
        .await
        .expect("first cleanup submit");
    let ResultMsg::Batch(first_receipt) = first else {
        panic!("expected Batch, got {first:?}");
    };
    assert_eq!(first_receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(harness.desktop.applied().len(), 1);

    // Interleave a new observation so local_observation_id advances (obs1 -> obs2).
    let obs2 = harness
        .control
        .observe(CaptureRequest::default())
        .await
        .expect("observe 2");
    assert_ne!(obs2.observation_id, obs1.observation_id);

    // Exact retry must return the cached idempotent receipt with 0 extra executions.
    let retry = harness
        .control
        .submit_core_with_lease(
            lease.clone(),
            env.clone(),
            CoreAction::Batch { steps },
        )
        .await
        .expect("exact retry after new observation must replay cached receipt");
    let ResultMsg::Batch(retry_receipt) = retry else {
        panic!("expected replayed Batch, got {retry:?}");
    };
    assert_eq!(retry_receipt, first_receipt);
    assert_eq!(
        harness.desktop.applied().len(),
        1,
        "idempotent replay must not re-execute desktop input"
    );

    // Different payload with the same command_id must still fail with Conflict.
    let conflict = harness
        .control
        .submit_core_with_lease(
            lease,
            env,
            CoreAction::Batch {
                steps: vec![CoreAction::KeyUp {
                    key: "Control".into(),
                }],
            },
        )
        .await;
    assert!(
        conflict.is_err(),
        "mutated payload on consumed command_id must return conflict error: {conflict:?}"
    );
}
