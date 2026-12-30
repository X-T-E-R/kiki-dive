//! Stage 1A convergence integration tests covering Form A (`CoreOwner` +
//! `CoreDaemonServer`) and Form B (`Owner` + `ControlHandle`) over real
//! `FakeDesktop` -> `DesktopCore` -> 16-slot `SharedSourceFramePool` +
//! `CoreAction::Batch` + `ObserveView`.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use divekit_contract::{
    AxNodeSummary, AxStatus, AxSummary, CaptureRequest, ClientIdentity, CoexistencePolicy,
    CoreAction, CoreIpcRequest, CoreIpcResponse, Envelope, ExecutionMode, GrantOwner, ImageFormat,
    InputDomain, IpcErrorCode, MAX_BATCH_STEPS, MonitorInfo, MouseButton, NormPoint,
    ObserveViewRequest, OperationMode, Primitive, Rect, StepOutcome, Target,
};
use divekit_frame::SharedSourceFramePool;
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::{
    control::{CoreControlConfig, CoreControlHandle},
    daemon::CoreLocalIpcClient,
    desktop::{
        Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, Observation, Receipt,
    },
};
use futures::{future::BoxFuture, stream::BoxStream};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn unique_pipe(tag: &str) -> PathBuf {
    let id = Uuid::new_v4();
    // Directly in the temporary folder. A socket path may have 104 bytes on macOS,
    // of which that folder takes half.
    #[cfg(unix)]
    let id = &id.simple().to_string()[..12];
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\rustcua-s1a-{tag}-{id}"))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!("s1a-{tag}-{id}.sock"))
    }
}

/// Wraps `FakeDesktop` (which already wires `DesktopCore` + `SharedSourceFramePool`),
/// adding configurable mid-batch failure injection and an `AxSummary` probe.
struct PoolAwareDesktop {
    inner: Arc<FakeDesktop>,
    fail_on_apply_call: AtomicUsize,
    apply_calls: AtomicUsize,
    applied: Mutex<Vec<Primitive>>,
    release_calls: AtomicUsize,
}

impl PoolAwareDesktop {
    fn new(width: u32, height: u32) -> Arc<Self> {
        let fake = FakeDesktop::with_monitors(vec![MonitorInfo {
            id: "primary".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        }])
        .expect("fake desktop");
        Arc::new(Self {
            inner: Arc::new(fake),
            fail_on_apply_call: AtomicUsize::new(0),
            apply_calls: AtomicUsize::new(0),
            applied: Mutex::new(Vec::new()),
            release_calls: AtomicUsize::new(0),
        })
    }

    fn fail_apply_on_nth(&self, nth_one_based: usize) {
        self.fail_on_apply_call.store(nth_one_based, Ordering::SeqCst);
        self.apply_calls.store(0, Ordering::SeqCst);
    }

    fn applied_primitives(&self) -> Vec<Primitive> {
        self.applied.lock().unwrap().clone()
    }
}

impl DesktopBackend for PoolAwareDesktop {
    fn observe(&self, request: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.observe(request).await })
    }

    fn observe_passive(
        &self,
        request: CaptureRequest,
    ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.observe_passive(request).await })
    }

    fn apply(
        &self,
        observation_id: u64,
        primitive: Primitive,
        cancellation_token: CancellationToken,
    ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
        let n = self.apply_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_at = self.fail_on_apply_call.load(Ordering::SeqCst);
        if fail_at != 0 && n == fail_at {
            return Box::pin(async move {
                Err(DesktopError::Backend("simulated mid-batch input failure".into()))
            });
        }
        self.applied.lock().unwrap().push(primitive.clone());
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.apply(observation_id, primitive, cancellation_token).await })
    }

    fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
        self.inner.events()
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.release_all_inputs().await })
    }

    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn source_frame_pool(&self) -> Option<Arc<SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        max_nodes: u32,
    ) -> BoxFuture<'_, AxSummary> {
        Box::pin(async move {
            let mut nodes = vec![
                AxNodeSummary {
                    node_ref: "e1".into(),
                    role: "button".into(),
                    label: Some("Submit".into()),
                    value: None,
                    states: vec!["enabled".into()],
                    bounds: Some(Rect {
                        x: 100,
                        y: 120,
                        width: 80,
                        height: 32,
                    }),
                    is_password: false,
                },
                AxNodeSummary {
                    node_ref: "e2".into(),
                    role: "edit".into(),
                    label: Some("Password".into()),
                    value: None,
                    states: vec!["focused".into(), "password".into()],
                    bounds: Some(Rect {
                        x: 100,
                        y: 60,
                        width: 200,
                        height: 28,
                    }),
                    is_password: true,
                },
            ];
            nodes.truncate(max_nodes as usize);
            AxSummary {
                status: AxStatus::Ok,
                window_id: Some("win-1".into()),
                window_title: Some("Login".into()),
                sampled_at_ms: 1,
                detail: None,
                nodes,
            }
        })
    }
}

fn core_config() -> CoreControlConfig {
    CoreControlConfig {
        execution_mode: ExecutionMode::Standard,
        coexistence: CoexistencePolicy {
            operation_mode: OperationMode::Preferred,
            auto_yield: false,
            deadband_px: 6,
        },
        service_instance_id: Uuid::new_v4(),
        ..CoreControlConfig::default()
    }
}

#[tokio::test]
async fn form_a_ipc_observe_view_same_frame_zoom_and_batch_receipt() {
    let desktop = PoolAwareDesktop::new(1920, 1080);
    let control = CoreControlHandle::start_deferred_claim(core_config(), desktop.clone())
        .await
        .expect("start core control");
    let server = CoreDaemonServer::new(control, None);
    let endpoint = unique_pipe("form-a");
    let server_task =
        spawn_core_ipc_server(endpoint.clone(), server).expect("spawn core ipc server");
    let client = CoreLocalIpcClient::new(endpoint);

    // 1. Capabilities declare both desktop_batch and observe_view.
    let CoreIpcResponse::Status {
        session: status0,
        capabilities,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    assert!(capabilities.desktop_batch);
    assert!(capabilities.observe_view);

    // 2. Fresh ObserveView retains native 1920x1080 in DesktopCore's 16-slot pool
    //    while delivering a 960x540 PNG + AxSummary.
    let CoreIpcResponse::ObservationView { meta, image } = client
        .request(CoreIpcRequest::ObserveView(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((960, 540)),
            },
            source_id: None,
            roi: None,
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: true,
            max_accessibility_nodes: Some(16),
            ..Default::default()
        }))
        .await
        .expect("fresh observe_view")
    else {
        panic!("expected ObservationView");
    };
    assert!(!meta.derived_from_source);
    assert!(meta.same_frame_zoom_available);
    assert_eq!(
        meta.geometry.source_bounds,
        Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
    assert_eq!(meta.geometry.image_width, 960);
    assert_eq!(meta.geometry.image_height, 540);
    assert!(!image.is_empty());
    let ax = meta.accessibility.expect("ax summary");
    assert_eq!(ax.status, AxStatus::Ok);
    assert_eq!(ax.nodes.len(), 2);
    assert!(ax.nodes[1].is_password);
    assert_eq!(ax.nodes[1].value, None);

    let obs_id = meta.observation_id;

    // 3. Same-frame Zoom derives HD crop from the 16-slot pool without advancing observation_id.
    let zoom_roi = Rect {
        x: 400,
        y: 200,
        width: 480,
        height: 270,
    };
    let CoreIpcResponse::ObservationView {
        meta: zoom_meta,
        image: zoom_img,
    } = client
        .request(CoreIpcRequest::ObserveView(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((960, 540)),
            },
            source_id: Some(obs_id),
            roi: Some(zoom_roi),
            format: ImageFormat::Png,
            quality: None,
            include_accessibility: false,
            max_accessibility_nodes: None,
            ..Default::default()
        }))
        .await
        .expect("same-frame zoom")
    else {
        panic!("expected ObservationView");
    };
    assert!(zoom_meta.derived_from_source);
    assert_eq!(zoom_meta.observation_id, obs_id);
    assert_eq!(zoom_meta.geometry.roi, zoom_roi);
    assert_eq!(zoom_meta.geometry.image_width, 480);
    assert_eq!(zoom_meta.geometry.image_height, 270);
    assert!(!zoom_img.is_empty());

    // Confirm status.observation_id did NOT advance on derived view.
    let CoreIpcResponse::Status {
        session: status_after_zoom,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    assert_eq!(status_after_zoom.observation_id, Some(obs_id));

    // 4. Unknown source_id returns StaleBinding.
    let CoreIpcResponse::Error { code, .. } = client
        .request(CoreIpcRequest::ObserveView(ObserveViewRequest {
            source_id: Some(999_999),
            ..ObserveViewRequest::default()
        }))
        .await
        .expect("stale observe_view")
    else {
        panic!("expected Error for unknown source_id");
    };
    assert_eq!(code, IpcErrorCode::StaleBinding);

    // 5. Acquire lease & verify R1-06 next_seq enforcement + batch idempotency.
    let holder = ClientIdentity::new("stage1a-test", GrantOwner::Cli, Some(std::process::id()));
    let CoreIpcResponse::LeaseGranted(lease) = client
        .request(CoreIpcRequest::AcquireLease {
            holder,
            domain: InputDomain::local_desktop(),
            ttl_ms: Some(30_000),
        })
        .await
        .expect("acquire lease")
    else {
        panic!("expected LeaseGranted");
    };

    // R1-06: Out-of-order seq (next_seq + 1) must be rejected without advancing next_seq
    // or poisoning the idempotency ledger for the real future seq.
    let expected_seq = status_after_zoom.next_seq;
    let CoreIpcResponse::Error {
        code: future_seq_code,
        ..
    } = client
        .request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: Envelope {
                session_id: status0.session_id.clone(),
                generation_id: status0.generation_id,
                seq: expected_seq + 1,
                command_id: "batch-future-seq".into(),
                observation_id: Some(obs_id),
                scene_revision: status_after_zoom.scene_revision,
            },
            action: CoreAction::Batch {
                steps: vec![CoreAction::WaitMs(1)],
            },
        })
        .await
        .expect("submit future seq batch")
    else {
        panic!("expected Error for future seq batch");
    };
    assert_eq!(future_seq_code, IpcErrorCode::RevisionConflict);
    let CoreIpcResponse::Status {
        session: status_after_reject,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    assert_eq!(status_after_reject.next_seq, expected_seq);

    let env1 = Envelope {
        session_id: status0.session_id.clone(),
        generation_id: status0.generation_id,
        seq: expected_seq,
        command_id: "batch-ok-1".into(),
        observation_id: Some(obs_id),
        scene_revision: status_after_zoom.scene_revision,
    };
    let steps = vec![
        CoreAction::Move {
            target: Target::Point(NormPoint { x: 0.25, y: 0.25 }),
        },
        CoreAction::WaitMs(5),
        CoreAction::Click {
            target: Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: MouseButton::Left,
            count: 1,
        },
    ];
    let CoreIpcResponse::BatchSubmitted { receipt } = client
        .request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: env1.clone(),
            action: CoreAction::Batch {
                steps: steps.clone(),
            },
        })
        .await
        .expect("submit batch")
    else {
        panic!("expected BatchSubmitted");
    };
    assert_eq!(receipt.source_observation_id, obs_id);
    assert_eq!(receipt.items.len(), 3);
    assert!(receipt.items.iter().all(|i| i.outcome == StepOutcome::Executed));
    assert_eq!(desktop.applied_primitives().len(), 2);

    // Idempotent replay with original seq=expected_seq still succeeds even though next_seq advanced.
    let CoreIpcResponse::BatchSubmitted { receipt: replayed } = client
        .request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: env1,
            action: CoreAction::Batch { steps },
        })
        .await
        .expect("replay batch")
    else {
        panic!("expected replayed BatchSubmitted");
    };
    assert_eq!(replayed.items.len(), 3);
    assert_eq!(desktop.applied_primitives().len(), 2);
    let CoreIpcResponse::Status {
        session: status_after_replay,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    assert_eq!(status_after_replay.next_seq, expected_seq + 1);

    // 6. Mid-batch failure truncates tail to Skipped and runs cleanup.
    desktop.fail_apply_on_nth(2);
    let CoreIpcResponse::Status {
        session: status_pre_fail,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    let env2 = Envelope {
        session_id: status_pre_fail.session_id.clone(),
        generation_id: status_pre_fail.generation_id,
        seq: status_pre_fail.next_seq,
        command_id: "batch-fail-2".into(),
        observation_id: Some(obs_id),
        scene_revision: status_pre_fail.scene_revision,
    };
    let CoreIpcResponse::BatchSubmitted {
        receipt: fail_receipt,
    } = client
        .request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: env2,
            action: CoreAction::Batch {
                steps: vec![
                    CoreAction::Move {
                        target: Target::Point(NormPoint { x: 0.1, y: 0.1 }),
                    },
                    CoreAction::Click {
                        target: Target::Point(NormPoint { x: 0.2, y: 0.2 }),
                        button: MouseButton::Left,
                        count: 1,
                    },
                    CoreAction::Key {
                        chord: vec!["a".into()],
                    },
                ],
            },
        })
        .await
        .expect("submit failing batch")
    else {
        panic!("expected BatchSubmitted");
    };
    assert_eq!(fail_receipt.items.len(), 3);
    assert_eq!(fail_receipt.items[0].outcome, StepOutcome::Executed);
    assert_eq!(fail_receipt.items[1].outcome, StepOutcome::Failed);
    assert_eq!(fail_receipt.items[2].outcome, StepOutcome::Skipped);
    assert!(fail_receipt.cleanup.attempted);
    assert!(fail_receipt.cleanup.confirmed);

    // 7. Reject > MAX_BATCH_STEPS and stale observation_id with zero extra input.
    let applied_before = desktop.applied_primitives().len();
    let CoreIpcResponse::Status {
        session: status_now,
        ..
    } = client.request(CoreIpcRequest::Status).await.expect("status")
    else {
        panic!("expected Status");
    };
    let too_many = vec![CoreAction::WaitMs(1); MAX_BATCH_STEPS + 1];
    let CoreIpcResponse::Error { code: over_code, .. } = client
        .request(CoreIpcRequest::Submit {
            lease: lease.clone(),
            envelope: Envelope {
                session_id: status_now.session_id.clone(),
                generation_id: status_now.generation_id,
                seq: status_now.next_seq,
                command_id: "batch-over-limit".into(),
                observation_id: Some(obs_id),
                scene_revision: status_now.scene_revision,
            },
            action: CoreAction::Batch { steps: too_many },
        })
        .await
        .expect("over limit batch")
    else {
        panic!("expected Error for over-limit batch");
    };
    assert_eq!(over_code, IpcErrorCode::InvalidRequest);

    let CoreIpcResponse::Error {
        code: stale_code, ..
    } = client
        .request(CoreIpcRequest::Submit {
            lease,
            envelope: Envelope {
                session_id: status_now.session_id,
                generation_id: status_now.generation_id,
                seq: status_now.next_seq,
                command_id: "batch-stale-obs".into(),
                observation_id: Some(obs_id + 42),
                scene_revision: status_now.scene_revision,
            },
            action: CoreAction::Batch {
                steps: vec![CoreAction::WaitMs(1)],
            },
        })
        .await
        .expect("stale obs batch")
    else {
        panic!("expected Error for stale observation_id");
    };
    assert_eq!(stale_code, IpcErrorCode::RevisionConflict);
    assert_eq!(desktop.applied_primitives().len(), applied_before);

    let _ = client.request(CoreIpcRequest::Shutdown).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_owner_shares_batch_and_observe_view_semantics() {
    use kiki_dive_runtime::{
        control::{ControlConfig, ResultMsg, SessionState, start_control},
        overlay::{FakeOverlay, OverlayEvent, PillState, ReviewActivation},
    };

    let desktop = PoolAwareDesktop::new(1600, 900);
    let config = ControlConfig {
        execution_mode: ExecutionMode::Standard,
        coexistence: CoexistencePolicy {
            operation_mode: OperationMode::Preferred,
            auto_yield: false,
            deadband_px: 6,
        },
        ..ControlConfig::default()
    };
    let mut models =
        kiki_dive_runtime::models::routing::build_models(&Default::default()).expect("default models");
    models.decider = Arc::new(kiki_dive_runtime::models::decider::LocalDecider::default());
    let overlay = Arc::new(FakeOverlay::new());
    let control = start_control(
        config,
        desktop.clone(),
        overlay.clone(),
        None,
        models,
    )
    .await
    .expect("start form b control");

    // Fresh ObserveView populates pool and registers valid_observations.
    let (meta, _) = control
        .observe_view(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id: None,
                max_size: Some((800, 450)),
            },
            include_accessibility: true,
            ..ObserveViewRequest::default()
        })
        .await
        .expect("form b observe_view");
    assert!(!meta.derived_from_source);
    assert!(meta.same_frame_zoom_available);
    assert_eq!(meta.accessibility.as_ref().map(|a| a.nodes.len()), Some(2));
    let obs_id = meta.observation_id;

    // Derived same-frame Zoom works on Form B without advancing observation_id.
    let (zoom, _) = control
        .observe_view(ObserveViewRequest {
            source_id: Some(obs_id),
            roi: Some(Rect {
                x: 100,
                y: 100,
                width: 400,
                height: 225,
            }),
            ..ObserveViewRequest::default()
        })
        .await
        .expect("form b zoom");
    assert!(zoom.derived_from_source);
    assert_eq!(zoom.observation_id, obs_id);
    assert_eq!(zoom.geometry.image_width, 400);
    assert_eq!(zoom.geometry.image_height, 225);

    // Submit batch via submit_core_with_lease.
    let status = control.status().await.expect("status");
    let holder = ClientIdentity::new("formb-test", GrantOwner::Cli, Some(std::process::id()));
    let lease = control
        .acquire_lease(holder, InputDomain::local_desktop(), Some(Duration::from_secs(30)))
        .await
        .expect("acquire")
        .expect("granted");

    // R1-06 on Form B: Reject ahead-of-order seq without advancing next_seq.
    let expected_seq = status.next_seq;
    let ahead = control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                seq: expected_seq + 1,
                command_id: "formb-future-seq".into(),
                observation_id: Some(obs_id),
                scene_revision: status.scene_revision,
            },
            CoreAction::Batch {
                steps: vec![CoreAction::WaitMs(5)],
            },
        )
        .await
        .expect("ahead seq result");
    assert!(matches!(ahead, ResultMsg::Nack { .. }));
    assert_eq!(control.status().await.expect("status").next_seq, expected_seq);

    // Standard asks for nothing, whichever words or keys the action holds, alone
    // and in a batch.
    let single = control
        .submit_core_with_lease(
            lease.clone(),
            Envelope {
                session_id: status.session_id.clone(),
                generation_id: status.generation_id,
                seq: expected_seq,
                command_id: "formb-single-confirm".into(),
                observation_id: Some(obs_id),
                scene_revision: status.scene_revision,
            },
            CoreAction::Text("confirm".into()),
        )
        .await
        .expect("single confirm submit");
    assert!(matches!(single, ResultMsg::Executed { .. }), "{single:?}");
    assert_eq!(desktop.applied_primitives().len(), 1);

    let fresh = |id: &'static str| {
        let control = control.clone();
        async move {
            let (meta, _) = control
                .observe_view(ObserveViewRequest::default())
                .await
                .expect("fresh observation");
            let status = control.status().await.expect("status");
            Envelope {
                session_id: status.session_id,
                generation_id: status.generation_id,
                seq: status.next_seq,
                command_id: id.into(),
                observation_id: Some(meta.observation_id),
                scene_revision: status.scene_revision,
            }
        }
    };
    let steps = vec![
        CoreAction::Text("confirm".into()),
        CoreAction::Move {
            target: Target::Point(NormPoint { x: 0.3, y: 0.4 }),
        },
        CoreAction::Key {
            chord: vec!["Enter".into()],
        },
    ];
    let envelope = fresh("formb-batch-confirm").await;
    let ResultMsg::Batch(receipt) = control
        .submit_core_with_lease(
            lease.clone(),
            envelope.clone(),
            CoreAction::Batch {
                steps: steps.clone(),
            },
        )
        .await
        .expect("submit form b batch")
    else {
        panic!("expected ResultMsg::Batch");
    };
    assert_eq!(Some(receipt.source_observation_id), envelope.observation_id);
    assert_eq!(receipt.items.len(), 3);
    for item in &receipt.items {
        assert_eq!(item.outcome, StepOutcome::Executed, "{item:?}");
    }
    let applied = desktop.applied_primitives().len();
    assert_eq!(applied, 4);

    // A replay gives the same receipt and neither acts again nor uses up a number.
    let seq = envelope.seq;
    let ResultMsg::Batch(replayed) = control
        .submit_core_with_lease(
            lease.clone(),
            envelope,
            CoreAction::Batch {
                steps: steps.clone(),
            },
        )
        .await
        .expect("replay form b batch")
    else {
        panic!("expected replayed ResultMsg::Batch");
    };
    assert_eq!(replayed.items.len(), receipt.items.len());
    assert_eq!(desktop.applied_primitives().len(), applied);
    assert_eq!(control.status().await.expect("status").next_seq, seq + 1);

    // StepConfirm holds the whole batch until the user approves it.
    control
        .set_execution_mode(ExecutionMode::StepConfirm)
        .await
        .expect("ask before every step");
    let envelope = fresh("formb-batch-asked").await;
    let held = tokio::spawn({
        let control = control.clone();
        async move {
            control
                .submit_core_with_lease(lease, envelope, CoreAction::Batch { steps })
                .await
        }
    });
    let prompt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if control.status().await.expect("status").state == SessionState::Reviewing
                && let Some(PillState::Reviewing(prompt)) = overlay.scene().map(|scene| scene.pill)
            {
                break prompt;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the batch must wait for the user");
    assert!(!held.is_finished());
    assert_eq!(desktop.applied_primitives().len(), applied);
    // The answer counts only once the card is on the screen for the owner too.
    tokio::time::sleep(Duration::from_millis(50)).await;
    overlay.emit(OverlayEvent::ConfirmClicked(ReviewActivation {
        review_id: prompt.review_id,
        presentation_id: prompt.presentation_id,
        verified_origin: true,
    }));
    let ResultMsg::Batch(receipt) = tokio::time::timeout(Duration::from_secs(5), held)
        .await
        .expect("approved batch must finish")
        .unwrap()
        .expect("approved batch")
    else {
        panic!("expected ResultMsg::Batch");
    };
    for item in &receipt.items {
        assert_eq!(item.outcome, StepOutcome::Executed, "{item:?}");
    }
    assert_eq!(desktop.applied_primitives().len(), applied + 3);
}

#[cfg(feature = "byok")]
#[tokio::test]
async fn form_b_batch_16_texts_risk_capture_does_not_evict_source_observation() {
    use divekit_contract::WindowInfo;
    use kiki_dive_runtime::{
        control::{ControlConfig, ResultMsg, start_control},
        overlay::FakeOverlay,
    };

    let desktop = PoolAwareDesktop::new(1600, 900);
    desktop.inner.set_active_window(Some(WindowInfo {
        id: "editor-1".into(),
        app: Some("Notepad".into()),
        title: "Untitled".into(),
        bounds: Some(Rect {
            x: 0,
            y: 0,
            width: 1600,
            height: 900,
        }),
        editable: Some(true),
    }));
    let config = ControlConfig {
        execution_mode: ExecutionMode::Standard,
        coexistence: CoexistencePolicy {
            operation_mode: OperationMode::Preferred,
            auto_yield: false,
            deadband_px: 6,
        },
        ..ControlConfig::default()
    };
    let mut models =
        kiki_dive_runtime::models::routing::build_models(&Default::default()).expect("default models");
    models.decider = Arc::new(kiki_dive_runtime::models::decider::LocalDecider::default());
    let control = start_control(
        config,
        desktop.clone(),
        Arc::new(FakeOverlay::new()),
        None,
        models,
    )
    .await
    .expect("start form b control");

    let (meta, _) = control
        .observe_view(ObserveViewRequest::default())
        .await
        .expect("initial observe_view");
    let obs_id = meta.observation_id;
    let history_before = desktop.inner.observation_metadata().len();
    assert_eq!(history_before, 1);

    let status = control.status().await.expect("status");
    let holder = ClientIdentity::new("formb-16-text", GrantOwner::Cli, Some(std::process::id()));
    let lease = control
        .acquire_lease(holder, InputDomain::local_desktop(), Some(Duration::from_secs(30)))
        .await
        .expect("acquire")
        .expect("granted");

    let ResultMsg::Batch(receipt) = control
        .submit_core_with_lease(
            lease,
            Envelope {
                session_id: status.session_id,
                generation_id: status.generation_id,
                seq: status.next_seq,
                command_id: "formb-16-texts".into(),
                observation_id: Some(obs_id),
                scene_revision: status.scene_revision,
            },
            CoreAction::Batch {
                steps: vec![CoreAction::Text("a".into()); 16],
            },
        )
        .await
        .expect("submit 16-text batch")
    else {
        panic!("expected ResultMsg::Batch");
    };

    assert_eq!(receipt.source_observation_id, obs_id);
    assert_eq!(receipt.items.len(), 16);
    for (idx, item) in receipt.items.iter().enumerate() {
        assert_eq!(
            item.outcome,
            StepOutcome::Executed,
            "step {idx} failed: code={:?} detail={:?}",
            item.code,
            item.detail
        );
    }
    assert_eq!(desktop.applied_primitives().len(), 16);
    assert!(
        desktop
            .applied_primitives()
            .iter()
            .all(|p| matches!(p, Primitive::Text(t) if t == "a"))
    );
    let history_after = desktop.inner.observation_metadata();
    assert_eq!(
        history_after.len(),
        history_before,
        "passive risk_capture must not publish observations or evict batch source"
    );
    assert!(history_after.iter().any(|m| m.observation_id == obs_id));
}
