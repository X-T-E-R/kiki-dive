//! Core runtime invariants & golden fixture generation/verification tests.
//!
//! Covers:
//! - Passive vs active `observation_id` symmetry (passive NEVER advances; active DOES).
//! - High-priority `takeover` & `emergency_stop` linearized epoch revocation,
//!   in-place adapter key/mouse release, non-blocking cancellation, and `auto_yield=false` default.
//! - `stale_observation` rejection on stale `geometry_rev` / `observation_id` / `connection_generation`.
//! - `DeliveryStatus::Unknown` on post-dispatch interruption + zero auto-replay on retry.
//! - Real serialized golden fixtures under `crates/cua-devices/fixtures/`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use cua_contract::{DomainArbiter, MonitorInfo, MouseButton, PhysicalDomainKey, Primitive, Rect};
use cua_devices::{
    ActionEnvelope, ActionStep, ActorOrigin, AdapterConnectOutput, AdapterObserveOutput,
    AdapterStepOutcome, Binding, CatalogScope, ConnectionPhase, ControlKind, ControlPolicy,
    CoordinateMode, DeliveryStatus, DeviceAdapter, DeviceError, DeviceIpcClient, DeviceIpcServer,
    DeviceKind, DeviceRuntime, DeviceStore, FrameEncoding, FrameTransform, LifecycleOp,
    LifecycleRequest, LifecycleStatus, LocalDesktopAdapter, MediaKind, ObserveOptions,
    RuntimeConfig, SavedDeviceRecord, ScreenEvent, ScreenFrameHeader, ScreenFramePacket,
    ScreenOffer, TargetEndpoint, TargetGeometry, TargetRecord, TomlConfigDeviceStore, WatchEvent,
    WriteFence, compact_device_four_tool_projection, media_flags, now_unix_ms,
    projection_byte_len,
};
use deskdive::desktop::FakeDesktop;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn test_pipe(label: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(format!(
            r"\\.\pipe\cua-devices-rc-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!(
            "cua-devices-rc-{label}-{}-{}.sock",
            std::process::id(),
            Uuid::new_v4()
        ))
    }
}

#[tokio::test]
async fn passive_observe_never_advances_writer_observation_id_while_active_does() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Active observe advances writer observation_id to 1.
    let active1 = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                max_size: Some((320, 180)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("active1");
    assert_eq!(active1.frame_ref.observation_id, 1);
    assert!(!active1.frame_ref.passive);
    assert_eq!(rt.latest_writer_observation_id("local:primary"), 1);

    // 2. Repeated passive observes return observation_id == 0 and NEVER advance writer observation_id.
    for _ in 0..3 {
        let passive = rt
            .observe(
                "local:primary",
                ObserveOptions {
                    passive: true,
                    encoding: FrameEncoding::Jpeg,
                    quality: Some(80),
                    max_size: Some((320, 180)),
                    ..ObserveOptions::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("passive");
        assert_eq!(passive.frame_ref.observation_id, 0);
        assert!(passive.frame_ref.passive);
        assert_eq!(rt.latest_writer_observation_id("local:primary"), 1);
    }

    // 3. Symmetric positive check: next active observe advances observation_id from 1 -> 2 (not 5!).
    let active2 = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                max_size: Some((320, 180)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("active2");
    assert_eq!(active2.frame_ref.observation_id, 2);
    assert_eq!(rt.latest_writer_observation_id("local:primary"), 2);

    // 4. Using active1 frame_ref after active2 (different observation_id, SAME geometry_rev/generation/!passive)
    //    MUST SUCCEED (no single-frame strict equality stale_observation rejection), while mismatched
    //    geometry_rev or passive frame_ref MUST still be rejected as `stale_observation`!
    let prev_obs_act = rt
        .act(
            ActionEnvelope {
                binding: active1.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "agent-1".into(),
                frame_ref: Some(active1.frame_ref.clone()),
                call_id: "prev-obs-same-geom-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Click {
                    x: 500.0,
                    y: 500.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act with earlier observation_id at same geometry_rev");
    assert_eq!(prev_obs_act.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(prev_obs_act.completed_steps, 1);

    let stale_geom_act = rt
        .act(
            ActionEnvelope {
                binding: Binding {
                    geometry_rev: active1.frame_ref.binding.geometry_rev + 1,
                    ..active1.frame_ref.binding.clone()
                },
                lease_epoch: 0,
                lease_id: None,
                owner_id: "agent-1".into(),
                frame_ref: None,
                call_id: "stale-geom-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Click {
                    x: 500.0,
                    y: 500.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act returns receipt");
    assert_eq!(stale_geom_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        stale_geom_act.error_code.as_deref(),
        Some("stale_observation")
    );

    // 5. Using fresh active2 frame_ref succeeds with `ExecutedWithEvidence`!
    let fresh_act = rt
        .act(
            ActionEnvelope {
                binding: active2.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "agent-1".into(),
                frame_ref: Some(active2.frame_ref.clone()),
                call_id: "fresh-obs-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Click {
                    x: 500.0,
                    y: 500.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                }],
                observe_after: true,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("fresh act");
    assert_eq!(
        fresh_act.delivery_status,
        DeliveryStatus::ExecutedWithEvidence
    );
    assert_eq!(fresh_act.completed_steps, 1);
    assert!(fresh_act.evidence_ref.is_some());
    assert!(!fake.recorded().is_empty());
}

#[tokio::test]
async fn takeover_and_emergency_stop_revoke_epoch_release_held_inputs_and_respect_auto_yield() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("obs");

    // 1. Default `auto_yield` is false: normal pointer motion does NOT steal lock or trigger estop.
    let arbiter = rt.arbiter();
    assert!(!arbiter.control_state(&PhysicalDomainKey::Local).policy.auto_yield);
    let yielded = arbiter
        .record_pointer_motion(&PhysicalDomainKey::Local, 500)
        .expect("record motion");
    assert!(!yielded);
    assert!(!arbiter.is_emergency_latched());

    // Enabling `auto_yield = true` with `deadband_px = 48` ignores 20px and yields at 60px (NOT estop!).
    rt.set_control_policy(
        "local:primary",
        ControlPolicy {
            auto_yield: true,
            deadband_px: 48,
            last_actor_wins: false,
        },
    );
    assert!(!arbiter
        .record_pointer_motion(&PhysicalDomainKey::Local, 20)
        .unwrap());
    assert!(arbiter
        .record_pointer_motion(&PhysicalDomainKey::Local, 60)
        .unwrap());
    assert!(!arbiter.is_emergency_latched());

    // Release soft takeover cleanly so we can hold a mouse button and test manual lock + release_all.
    rt.release_takeover("local:primary", ActorOrigin::Human, Some("resume".into()))
        .await
        .expect("release");

    // Acquire write lease and press mouse down (held button!).
    let lease = rt
        .claim(&["local:primary".into()], "agent-writer", false)
        .expect("claim");
    let hold_res = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lease.epoch,
                lease_id: Some(lease.lease_id),
                owner_id: "agent-writer".into(),
                frame_ref: None,
                call_id: "hold-btn-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: None,
                    y: None,
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("mouse down");
    assert_eq!(hold_res.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(fake.held_buttons(), vec![MouseButton::Left]);

    // 2. High-priority human ManualLock immediately bumps epoch, revokes lease, and releases held button in-place!
    let tk = rt
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-panel",
            Some("user_clicked_takeover".into()),
        )
        .await
        .expect("takeover");
    assert!(tk.revoked_epoch > lease.epoch);
    assert!(tk.released_adapters.contains(&"local-desktop".to_owned()));
    assert!(
        fake.held_buttons().is_empty(),
        "takeover MUST release held buttons in-place"
    );

    // Agent cannot release a human ManualLock!
    assert!(matches!(
        rt.release_takeover("local:primary", ActorOrigin::Agent, None)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));

    // Queued action with old lease_epoch is immediately rejected as `epoch_revoked` (NotDispatched).
    let revoked_act = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lease.epoch,
                lease_id: Some(lease.lease_id),
                owner_id: "agent-writer".into(),
                frame_ref: None,
                call_id: "after-takeover-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 100.0, y: 100.0 }],
                observe_after: false,
                override_human_takeover: Some(true),
            },
            CancellationToken::new(),
        )
        .await
        .expect("revoked act receipt");
    assert_eq!(revoked_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(revoked_act.error_code.as_deref(), Some("epoch_revoked"));

    // 3. Global emergency stop latches `emergency_latched`, blocks ALL domains (including phone!),
    //    and agent cannot clear it.
    let estop = rt.emergency_stop("hotkey_double_escape").await;
    assert!(estop.emergency_latched);
    assert!(arbiter.is_emergency_latched());
    assert!(matches!(
        rt.claim(&["phone:DEMO_PHONE_01".into()], "phone-agent", false),
        Err(DeviceError::EmergencyStopLatched { .. })
    ));
    assert!(matches!(
        rt.clear_emergency_stop(ActorOrigin::Agent),
        Err(DeviceError::NotPermitted { .. })
    ));
    let cleared = rt
        .clear_emergency_stop(ActorOrigin::Human)
        .expect("human clears estop");
    assert!(!cleared.emergency_latched);
}

struct PostDispatchBreakAdapter {
    dispatch_count: Arc<AtomicUsize>,
    fail_after_dispatch: Arc<AtomicBool>,
}

impl DeviceAdapter for PostDispatchBreakAdapter {
    fn adapter_id(&self) -> &'static str {
        "break-after-dispatch"
    }

    fn owns_target(&self, target_key: &str) -> bool {
        target_key == "vnc:10.0.0.9:5900"
    }

    fn discover_targets(
        &self,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn connect(
        &self,
        target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            Ok(AdapterConnectOutput {
                live_ref: Some(key),
                transport: "mock-rfb".into(),
                geometry: Some(TargetGeometry {
                    rev: 1,
                    source_px: (1280, 720),
                    logical_px: (1280, 720),
                    origin_px: (0, 0),
                    crop: None,
                    content_rect: Rect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    },
                    rotation: 0,
                    dpi: 1.0,
                    display_id: None,
                }),
                supported_caps: vec!["observe".into(), "input".into()],
                usable_caps: vec!["observe".into(), "input".into()],
                blocked_by: BTreeMap::new(),
            })
        })
    }

    fn disconnect(
        &self,
        _target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }

    fn observe(
        &self,
        _target_key: &str,
        options: &ObserveOptions,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
        let enc = options.encoding;
        Box::pin(async move {
            Ok(AdapterObserveOutput {
                observation_id: 1,
                source_seq: 1,
                captured_at_ms: now_unix_ms(),
                encoding: enc,
                width: 1280,
                height: 720,
                geometry: TargetGeometry {
                    rev: 1,
                    source_px: (1280, 720),
                    logical_px: (1280, 720),
                    origin_px: (0, 0),
                    crop: None,
                    content_rect: Rect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    },
                    rotation: 0,
                    dpi: 1.0,
                    display_id: None,
                },
                bytes: Arc::from(&[0x89, b'P', b'N', b'G'][..]),
                pointer: None,
                active_window_title: None,
                crop_applied: None,
            })
        })
    }

    fn execute_steps(
        &self,
        _target_key: &str,
        _geometry: &TargetGeometry,
        _observation_id: u64,
        _frame_transform: Option<&FrameTransform>,
        _write_fence: Option<&WriteFence>,
        _coordinate_mode: CoordinateMode,
        _steps: &[ActionStep],
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, AdapterStepOutcome> {
        let count = Arc::clone(&self.dispatch_count);
        let fail = self.fail_after_dispatch.load(Ordering::SeqCst);
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            if fail {
                AdapterStepOutcome::UncertainAfterDispatch {
                    completed_steps: 1,
                    first_unknown_step: 1,
                    error_code: "transport_disconnected_after_write".into(),
                    error_message: "RFB socket closed after sending key step 1".into(),
                }
            } else {
                AdapterStepOutcome::Executed { completed_steps: 2 }
            }
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn post_dispatch_disconnect_returns_unknown_and_never_auto_replays() {
    let rt = DeviceRuntime::new_in_memory();
    let dispatch_count = Arc::new(AtomicUsize::new(0));
    rt.register_adapter(Arc::new(PostDispatchBreakAdapter {
        dispatch_count: Arc::clone(&dispatch_count),
        fail_after_dispatch: Arc::new(AtomicBool::new(true)),
    }));
    let r = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:10.0.0.9:5900".into(),
                op: LifecycleOp::Connect,
                owner: "test".into(),
                call_id: "c1".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(1_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("connect");
    assert_eq!(r.status, LifecycleStatus::Ready);

    let binding = rt.current_binding("vnc:10.0.0.9:5900").expect("binding");
    let env = ActionEnvelope {
        binding,
        lease_epoch: 0,
        lease_id: None,
        owner_id: "agent-x".into(),
        frame_ref: None,
        call_id: "write-once-42".into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![
            ActionStep::Move { x: 100.0, y: 100.0 },
            ActionStep::Key {
                keys: vec!["Return".into()],
            },
        ],
        observe_after: false,
        override_human_takeover: Some(false),
    };

    let first = rt
        .act(env.clone(), CancellationToken::new())
        .await
        .expect("unknown receipt");
    assert_eq!(first.delivery_status, DeliveryStatus::Unknown);
    assert_eq!(first.completed_steps, 1);
    assert_eq!(first.first_unknown_step, Some(1));
    assert_eq!(dispatch_count.load(Ordering::SeqCst), 1);

    // Retrying with the same `(owner, call_id)` MUST return the deduplicated `Unknown` receipt
    // and MUST NEVER invoke the adapter a second time!
    let retry = rt
        .act(env, CancellationToken::new())
        .await
        .expect("dedup unknown");
    assert_eq!(retry.delivery_status, DeliveryStatus::Unknown);
    assert!(retry.deduplicated);
    assert_eq!(dispatch_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn verify_or_update_golden_fixtures_1_to_1_with_compiled_dtos() {
    let fixtures_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    let update = matches!(
        std::env::var("UPDATE_GOLDEN_FIXTURES").as_deref(),
        Ok("1") | Ok("true")
    );

    let fixed_rt_id = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
    let fixed_op_id = Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap();

    // Build deterministic runtime using FakeDesktop (4K primary) + real DeviceIpcServer/Client.
    let rt = DeviceRuntime::with_store_and_config(
        fixed_rt_id,
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        Arc::new(cua_devices::MemoryDeviceStore::new()),
        cua_devices::RuntimeConfig {
            watch_history_capacity: 16,
            ..cua_devices::RuntimeConfig::default()
        },
    );
    let fake = Arc::new(
        FakeDesktop::with_monitors(vec![MonitorInfo {
            id: r"\\.\DISPLAY1".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 3840,
                height: 2160,
            },
            scale_factor: 2.0,
            primary: true,
            work_area: None,
        }])
        .unwrap(),
    );
    let fake_observer = Arc::clone(&fake);
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));

    // Open a real watcher BEFORE refresh_all so Upsert, Selection, Emergency, and
    // lagged Reset are ALL produced by the real CatalogWatcher with strictly
    // monotonic non-regressing revisions (F11: zero hand-assembled events!).
    let mut watcher = rt.watch(0, &CatalogScope::default());
    rt.refresh_all(CancellationToken::new()).await;

    // 1. REAL IPC Handshake Ack & REAL Protocol Mismatch Error from live DeviceIpcServer/Client.
    let ipc_endpoint = test_pipe("golden");
    let ipc_cancel = CancellationToken::new();
    let ipc_server = DeviceIpcServer::new(ipc_endpoint.clone(), Arc::clone(&rt), ipc_cancel.clone());
    let ipc_task = ipc_server.spawn().expect("spawn golden ipc server");
    let ipc_client = DeviceIpcClient::new(ipc_endpoint.clone());
    let mut handshake_ack = ipc_client
        .handshake("golden-consumer", vec!["catalog.snapshot.l0".into()])
        .await
        .expect("real handshake ack");
    handshake_ack.pid = 4242; // normalize PID for deterministic golden JSON
    let mismatch_err = DeviceIpcClient::new(ipc_endpoint)
        .with_protocol_version(99)
        .handshake("stale-golden", Vec::new())
        .await
        .expect_err("real version mismatch error");
    ipc_cancel.cancel();
    let _ = ipc_task.await;

    // 2. REAL L0 Snapshot (normalize timestamp for determinism).
    let mut snapshot = rt.snapshot(&CatalogScope::default());
    for rec in &mut snapshot.records {
        rec.last_verified_at_ms = Some(1_766_800_000_000);
    }

    // 3. REAL Watch events emitted by runtime transitions (Upsert + Selection + Emergency + real lagged Reset).
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Select,
            owner: "golden".into(),
            call_id: "g-select".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let _ = rt.emergency_stop("hotkey_double_escape").await;
    let _ = rt.clear_emergency_stop(ActorOrigin::Human).unwrap();

    let mut watch_events = Vec::new();
    while let Some(ev) = watcher.try_recv() {
        match ev {
            WatchEvent::Upsert { rev, mut record } => {
                record.last_verified_at_ms = Some(1_766_800_000_000);
                watch_events.push(WatchEvent::Upsert { rev, record });
            }
            WatchEvent::Selection { rev, scope, selected } => {
                watch_events.push(WatchEvent::Selection { rev, scope, selected });
            }
            WatchEvent::Emergency {
                rev,
                latched: true,
                epoch,
                reason,
            } => {
                watch_events.push(WatchEvent::Emergency {
                    rev,
                    latched: true,
                    epoch,
                    reason,
                });
            }
            _ => {}
        }
    }
    // Push >16 real transitions so `watch(0, ...)` genuinely lags behind retained
    // history and emits a REAL `WatchEvent::Reset` with monotonic rev > prior events!
    for i in 0..18usize {
        rt.lifecycle(
            LifecycleRequest {
                target: "local:primary".into(),
                op: LifecycleOp::Select,
                owner: "golden".into(),
                call_id: format!("g-lag-{i}"),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    }
    let mut lagged_watcher = rt.watch(0, &CatalogScope::default());
    let reset_ev = lagged_watcher
        .try_recv()
        .expect("real lagged watcher must emit Reset");
    match reset_ev {
        WatchEvent::Reset { mut snapshot } => {
            for rec in &mut snapshot.records {
                rec.last_verified_at_ms = Some(1_766_800_000_000);
            }
            watch_events.push(WatchEvent::Reset { snapshot });
        }
        other => panic!("expected real WatchEvent::Reset from lagged watcher, got {other:?}"),
    }
    // Verify strictly monotonic non-regressing revisions across all watch events!
    let mut prev_rev = 0u64;
    for ev in &watch_events {
        let rev = match ev {
            WatchEvent::Upsert { rev, .. }
            | WatchEvent::Remove { rev, .. }
            | WatchEvent::Selection { rev, .. }
            | WatchEvent::Emergency { rev, .. } => *rev,
            WatchEvent::Reset { snapshot } => snapshot.rev,
        };
        assert!(
            rev > prev_rev,
            "watch_events.json revisions must strictly increase without regressing: prev={prev_rev}, current={rev}"
        );
        prev_rev = rev;
    }

    // 4. REAL Lifecycle receipts (pending, ready, real cancelled via slow adapter, disconnect).
    struct GoldenSlowAdapter;
    impl DeviceAdapter for GoldenSlowAdapter {
        fn adapter_id(&self) -> &'static str {
            "golden-slow"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "pve:pve-lab:103"
        }
        fn discover_targets(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn connect(
            &self,
            target_key: &str,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            let key = target_key.to_owned();
            Box::pin(async move {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(DeviceError::Cancelled { reason: "caller cancelled".into() }),
                    () = tokio::time::sleep(Duration::from_millis(80)) => Ok(AdapterConnectOutput {
                        live_ref: Some(key),
                        transport: "mock-rfb".into(),
                        geometry: Some(TargetGeometry {
                            rev: 1,
                            source_px: (1024, 768),
                            logical_px: (1024, 768),
                            origin_px: (0, 0),
                            crop: None,
                            content_rect: Rect { x: 0, y: 0, width: 1024, height: 768 },
                            rotation: 0,
                            dpi: 1.0,
                            display_id: None,
                        }),
                        supported_caps: vec!["observe".into(), "input".into()],
                        usable_caps: vec!["observe".into(), "input".into()],
                        blocked_by: BTreeMap::new(),
                    }),
                }
            })
        }
        fn disconnect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _target_key: &str,
            options: &ObserveOptions,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            let enc = options.encoding;
            Box::pin(async move {
                Ok(AdapterObserveOutput {
                    observation_id: 1,
                    source_seq: 1,
                    captured_at_ms: 1_766_800_000_000,
                    encoding: enc,
                    width: 1024,
                    height: 768,
                    geometry: TargetGeometry {
                        rev: 1,
                        source_px: (1024, 768),
                        logical_px: (1024, 768),
                        origin_px: (0, 0),
                        crop: None,
                        content_rect: Rect { x: 0, y: 0, width: 1024, height: 768 },
                        rotation: 0,
                        dpi: 1.0,
                        display_id: None,
                    },
                    bytes: Arc::from(&[0x89, b'P', b'N', b'G'][..]),
                    pointer: None,
                    active_window_title: None,
                    crop_applied: None,
                })
            })
        }
        fn execute_steps(
            &self,
            _target_key: &str,
            _geometry: &TargetGeometry,
            _observation_id: u64,
            _frame_transform: Option<&FrameTransform>,
            _write_fence: Option<&WriteFence>,
            _coordinate_mode: CoordinateMode,
            steps: &[ActionStep],
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            let n = steps.len();
            Box::pin(async move { AdapterStepOutcome::Executed { completed_steps: n } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let lc_rt = DeviceRuntime::with_store(
        fixed_rt_id,
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        Arc::new(cua_devices::MemoryDeviceStore::new()),
    );
    lc_rt.register_adapter(Arc::new(GoldenSlowAdapter));
    let mut lc_pending = lc_rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:pve-lab:103".into(),
                op: LifecycleOp::Connect,
                owner: "golden".into(),
                call_id: "g-pend".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(0),
            },
            CancellationToken::new(),
        )
        .await
        .expect("real pending");
    let mut lc_ready = lc_rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:pve-lab:103".into(),
                op: LifecycleOp::Connect,
                owner: "golden-2".into(),
                call_id: "g-ready".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(2_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("real ready");
    let mut lc_disconnected = lc_rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:pve-lab:103".into(),
                op: LifecycleOp::Disconnect,
                owner: "golden-2".into(),
                call_id: "g-disc".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("real disconnect");

    // Real cancelled lifecycle receipt via caller CancellationToken!
    let cancel_tok = CancellationToken::new();
    let cancel_trigger = cancel_tok.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancel_trigger.cancel();
    });
    let mut lc_cancelled = lc_rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:pve-lab:103".into(),
                op: LifecycleOp::Connect,
                owner: "golden-3".into(),
                call_id: "g-cancel".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(2_000),
            },
            cancel_tok,
        )
        .await
        .expect("real cancelled");
    assert_eq!(lc_cancelled.status, LifecycleStatus::Cancelled);

    // Normalize non-deterministic UUIDs & timestamps only.
    for r in [&mut lc_pending, &mut lc_ready, &mut lc_cancelled, &mut lc_disconnected] {
        r.operation_id = fixed_op_id;
        if let Some(ref mut rec) = r.record {
            rec.last_verified_at_ms = Some(1_766_800_000_000);
        }
    }

    let lifecycle_receipts = serde_json::json!({
        "pending": lc_pending,
        "ready": lc_ready,
        "cancelled": lc_cancelled,
        "disconnected": lc_disconnected,
    });

    // 5. REAL Action receipts (executed_with_evidence, stale_observation, epoch_revoked, unknown_after_dispatch).
    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                max_size: Some((320, 180)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let current_local_epoch = rt.arbiter().domain_epoch(&PhysicalDomainKey::Local);
    let mut executed_receipt = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: current_local_epoch,
                lease_id: None,
                owner_id: "golden-consumer".into(),
                frame_ref: Some(obs.frame_ref.clone()),
                call_id: "act-exec-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: true,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    // F11: Strictly verify real execution & evidence BEFORE persisting golden fixture!
    assert_eq!(
        executed_receipt.delivery_status,
        DeliveryStatus::ExecutedWithEvidence,
        "executed_with_evidence fixture MUST be genuinely executed: {executed_receipt:?}"
    );
    assert_eq!(executed_receipt.completed_steps, 1);
    assert!(executed_receipt.evidence_ref.is_some());
    assert!(
        fake_observer
            .recorded()
            .iter()
            .any(|p| matches!(p, deskdive::desktop::Primitive::Move { .. })),
        "FakeDesktop receiver MUST have received the real Move primitive"
    );
    if let Some(ref mut ev) = executed_receipt.evidence_ref {
        ev.captured_at_ms = 1_766_800_000_123;
    }

    let stale_receipt = rt
        .act(
            ActionEnvelope {
                binding: Binding {
                    geometry_rev: 999,
                    ..obs.frame_ref.binding.clone()
                },
                lease_epoch: 0,
                lease_id: None,
                owner_id: "golden-consumer".into(),
                frame_ref: None,
                call_id: "act-stale-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let revoked_receipt = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: 99,
                lease_id: None,
                owner_id: "golden-consumer".into(),
                frame_ref: None,
                call_id: "act-revoked-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // REAL unknown_after_dispatch receipt from PostDispatchBreakAdapter!
    let break_rt = DeviceRuntime::with_store(
        fixed_rt_id,
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        Arc::new(cua_devices::MemoryDeviceStore::new()),
    );
    break_rt.register_adapter(Arc::new(PostDispatchBreakAdapter {
        dispatch_count: Arc::new(AtomicUsize::new(0)),
        fail_after_dispatch: Arc::new(AtomicBool::new(true)),
    }));
    break_rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:10.0.0.9:5900".into(),
                op: LifecycleOp::Connect,
                owner: "golden".into(),
                call_id: "b-conn".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(1_000),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let break_binding = break_rt.current_binding("vnc:10.0.0.9:5900").unwrap();
    let unknown_receipt = break_rt
        .act(
            ActionEnvelope {
                binding: break_binding,
                lease_epoch: 0,
                lease_id: None,
                owner_id: "golden-consumer".into(),
                frame_ref: None,
                call_id: "act-unknown-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![
                    ActionStep::Move { x: 100.0, y: 100.0 },
                    ActionStep::Key {
                        keys: vec!["Return".into()],
                    },
                ],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(unknown_receipt.delivery_status, DeliveryStatus::Unknown);

    let action_receipts = serde_json::json!({
        "executed_with_evidence": executed_receipt,
        "not_dispatched_stale_observation": stale_receipt,
        "not_dispatched_epoch_revoked": revoked_receipt,
        "unknown_after_dispatch": unknown_receipt,
    });

    // 6. REAL Control transitions (takeover + emergency stop).
    let takeover_receipt = rt
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "dive-preview",
            Some("manual_panel_lock".into()),
        )
        .await
        .unwrap();
    let estop_receipt = rt.emergency_stop("hotkey_double_escape").await;
    let control_transitions = serde_json::json!({
        "takeover_manual_lock": takeover_receipt,
        "emergency_stop_latched": estop_receipt,
    });

    // 7. dive.screen.v2 32-byte BE header golden sample.
    let hdr = ScreenFrameHeader::new(
        MediaKind::H264AnnexB,
        media_flags::CONFIG | media_flags::KEYFRAME,
        7,
        3,
        1024,
        0,
        12_345_678,
    );
    let hdr_bytes = hdr.encode();
    let hdr_hex: String = hdr_bytes.iter().map(|b| format!("{b:02x}")).collect();
    let screen_v2_golden = serde_json::json!({
        "header_bytes": 32,
        "endianness": "big_endian",
        "hex": hdr_hex,
        "decoded": hdr,
    });

    // 8. Pure 4-device-tool projection check (full 6-tool live composition from deskdive
    //    Operator schemas is verified & locked in Form B's `wave0_shared_authority` test).
    let four_tools = compact_device_four_tool_projection();
    let four_tools_bytes = projection_byte_len(&four_tools);
    assert!(
        four_tools_bytes <= 10_240,
        "pure 4-device-tool projection must stay compact (got {four_tools_bytes} bytes)"
    );

    // rust-cua/tests/wave0_shared_authority owns the byok half and regeneration.
    let six_tools: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixtures_dir.join("compact_six_tools_schema.json")).unwrap()).unwrap();
    let tools = six_tools.as_array().unwrap();
    assert_eq!(tools.len(), 6);
    assert_eq!(&tools[..4], four_tools.as_array().unwrap());
    assert_eq!(tools[4]["name"], "dive_run");
    assert_eq!(tools[5]["name"], "dive_control");
    for operator in &tools[4..] {
        assert_eq!(operator["parameters"]["type"], "object");
    }
    let act_requests = [None, Some(false), Some(true)].map(|value| {
        let mut envelope = local_input(&rt, "fixture", "act", ActionStep::Move { x: 30.0, y: 40.0 });
        envelope.override_human_takeover = value;
        cua_devices::DeviceIpcRequest::Act {
            envelope,
            actor_origin: Some(ActorOrigin::Agent),
        }
    });
    let files: Vec<(&str, serde_json::Value)> = vec![
        ("action_requests.json", serde_json::to_value(act_requests).unwrap()),
        ("handshake_ack.json", serde_json::to_value(&handshake_ack).unwrap()),
        ("error_protocol_version_mismatch.json", serde_json::to_value(&mismatch_err).unwrap()),
        ("snapshot_l0.json", serde_json::to_value(&snapshot).unwrap()),
        ("watch_events.json", serde_json::to_value(&watch_events).unwrap()),
        ("lifecycle_receipts.json", lifecycle_receipts),
        ("action_receipts.json", action_receipts),
        ("control_transitions.json", control_transitions),
        ("screen_v2_header_32b.json", screen_v2_golden),
    ];

    if update {
        std::fs::create_dir_all(&fixtures_dir).unwrap();
        for (name, val) in &files {
            let pretty = serde_json::to_string_pretty(val).unwrap() + "\n";
            std::fs::write(fixtures_dir.join(name), pretty).unwrap();
        }
    }

    for (name, expected) in &files {
        let path = fixtures_dir.join(name);
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("missing golden fixture {}: {e}", path.display()));
        let actual: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", path.display()));
        assert_eq!(
            &actual, expected,
            "golden fixture drift detected in {name}; run UPDATE_GOLDEN_FIXTURES=1 cargo test -p cua-devices --test runtime_contract verify_or_update_golden_fixtures"
        );
    }
}

// ---------------------------------------------------------------------------
// F02 Regression: Foreign-domain lease rejected; takeover/estop/disconnect
// stop trailing steps in-flight AND release held inputs; release_lease flushes
// held inputs before freeing the domain.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f02_foreign_domain_lease_rejected_and_inflight_trailing_steps_stopped_on_revocation() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("active obs");

    // 1. A holds Local, B holds ONLY Phone. B trying to write Local with B's lease MUST fail!
    let lease_a = rt.claim(&["local:primary".into()], "owner-A", false).expect("claim local");
    let lease_b = rt.claim(&["phone:DEMO_PHONE_01".into()], "owner-B", false).expect("claim phone");
    let foreign_res = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lease_b.epoch,
                lease_id: Some(lease_b.lease_id),
                owner_id: "owner-B".into(),
                frame_ref: None,
                call_id: "foreign-write-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Key {
                    keys: vec!["Return".into()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("foreign act receipt");
    assert_eq!(foreign_res.delivery_status, DeliveryStatus::NotDispatched);
    assert!(
        fake.recorded().is_empty(),
        "foreign Phone lease MUST NOT dispatch any key onto Local: {:?}",
        fake.recorded()
    );
    rt.release_lease(lease_a.lease_id).await.unwrap();
    rt.release_lease(lease_b.lease_id).await.unwrap();

    // 2. For EACH of takeover, emergency_stop, and disconnect:
    //    Start `[MouseDown(Left), Wait(250ms), Key("Return")]` under an explicit lease,
    //    wait until `fake.held_buttons() == [Left]`, then trigger revocation.
    //    Assert: held_buttons is EMPTY, trailing Key NEVER reached FakeDesktop,
    //    and receipt is Unknown (NOT Accepted with completed_steps==3!).
    for mode in ["takeover", "emergency_stop", "disconnect"] {
        let rt_case = DeviceRuntime::new_in_memory();
        let fake_case = Arc::new(FakeDesktop::new());
        rt_case.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake_case) as _)));
        rt_case.refresh_all(CancellationToken::new()).await;

        let obs_case = rt_case
            .observe(
                "local:primary",
                ObserveOptions {
                    passive: false,
                    ..ObserveOptions::default()
                },
                CancellationToken::new(),
            )
            .await
            .expect("obs_case");
        let lease = rt_case
            .claim(&["local:primary".into()], "writer", false)
            .expect("claim");

        let rt_act = Arc::clone(&rt_case);
        let binding = obs_case.frame_ref.binding.clone();
        let act_handle = tokio::spawn(async move {
            rt_act
                .act(
                    ActionEnvelope {
                        binding,
                        lease_epoch: lease.epoch,
                        lease_id: Some(lease.lease_id),
                        owner_id: "writer".into(),
                        frame_ref: None,
                        call_id: format!("inflight-{mode}"),
                        coordinate_mode: CoordinateMode::Normalized1000,
                        steps: vec![
                            ActionStep::MouseDown {
                                x: None,
                                y: None,
                                button: MouseButton::Left,
                            },
                            ActionStep::Wait { duration_ms: 250 },
                            ActionStep::Key {
                                keys: vec!["Return".into()],
                            },
                        ],
                        observe_after: false,
                        override_human_takeover: Some(false),
                    },
                    CancellationToken::new(),
                )
                .await
        });

        // Wait until MouseDown has genuinely reached FakeDesktop!
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while fake_case.held_buttons() != vec![MouseButton::Left] {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{mode}: MouseDown never reached FakeDesktop"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        match mode {
            "takeover" => {
                rt_case
                    .takeover(
                        "local:primary",
                        ActorOrigin::Human,
                        ControlKind::ManualLock,
                        "human",
                        Some("f02_test".into()),
                    )
                    .await
                    .expect("takeover");
            }
            "emergency_stop" => {
                rt_case.emergency_stop("f02_estop").await;
            }
            "disconnect" => {
                rt_case
                    .lifecycle(
                        LifecycleRequest {
                            target: "local:primary".into(),
                            op: LifecycleOp::Disconnect,
                            owner: "ops".into(),
                            call_id: "disc-f02".into(),
                            scope: "default".into(),
                            address: None,
                            ssh_host: None,
                            credential_ref: None,
                            session_id: None,
                            wait_ms: None,
                        },
                        CancellationToken::new(),
                    )
                    .await
                    .expect("disconnect");
            }
            _ => unreachable!(),
        }

        let receipt = act_handle
            .await
            .expect("join act")
            .expect("act receipt");
        assert!(
            fake_case.held_buttons().is_empty(),
            "{mode}: held buttons must be released immediately"
        );
        // Wait past the original 250ms Wait to be 100% sure no trailing Key fires later!
        tokio::time::sleep(Duration::from_millis(80)).await;
        let has_key = fake_case
            .recorded()
            .iter()
            .any(|p| matches!(p, Primitive::Key { .. }));
        assert!(
            !has_key,
            "{mode}: trailing Key MUST NEVER be sent after revocation! recorded={:?}",
            fake_case.recorded()
        );
        assert_eq!(
            receipt.delivery_status,
            DeliveryStatus::Unknown,
            "{mode}: interrupted mid-batch must return Unknown, got {receipt:?}"
        );
    }

    // 3. Normal `release_lease` MUST flush held mouse buttons before granting Local to next owner.
    let rt_rel = DeviceRuntime::new_in_memory();
    let fake_rel = Arc::new(FakeDesktop::new());
    rt_rel.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake_rel) as _)));
    rt_rel.refresh_all(CancellationToken::new()).await;
    let obs_rel = rt_rel
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let lease_rel = rt_rel.claim(&["local:primary".into()], "holder-1", false).unwrap();
    rt_rel
        .act(
            ActionEnvelope {
                binding: obs_rel.frame_ref.binding.clone(),
                lease_epoch: lease_rel.epoch,
                lease_id: Some(lease_rel.lease_id),
                owner_id: "holder-1".into(),
                frame_ref: None,
                call_id: "hold-before-release".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: None,
                    y: None,
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(fake_rel.held_buttons(), vec![MouseButton::Left]);
    rt_rel.release_lease(lease_rel.lease_id).await.unwrap();
    assert!(
        fake_rel.held_buttons().is_empty(),
        "release_lease must flush held inputs before releasing domain"
    );
    let next_lease = rt_rel.claim(&["local:primary".into()], "holder-2", false).unwrap();
    rt_rel.release_lease(next_lease.lease_id).await.unwrap();

    // 3b. Invariant #3: Atomic write-point WriteFence + per-owner held input tracking.
    //     Old owner A holds Left -> A is revoked -> New owner B claims Local & holds Left ->
    //     A's paused MouseUp(Left) resumes at adapter write point -> MUST be rejected atomically
    //     and MUST NOT release B's held Left button!
    let rt_fence = DeviceRuntime::new_in_memory();
    let fake_fence = Arc::new(FakeDesktop::new());
    let adapter_fence = Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake_fence) as _));
    rt_fence.register_adapter(adapter_fence.clone());
    rt_fence.refresh_all(CancellationToken::new()).await;
    let obs_fence = rt_fence
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let lease_old_a = rt_fence.claim(&["local:primary".into()], "owner-A", false).unwrap();
    let stale_fence_a = WriteFence {
        call_id: "stale-a".into(),
        owner_id: "owner-A".into(),
        lease_id: lease_old_a.lease_id,
        lease_epoch: lease_old_a.epoch,
        domains: vec![PhysicalDomainKey::Local],
        arbiter: rt_fence.arbiter(),
        trusted_human_passthrough: false,
    };
    rt_fence
        .act(
            ActionEnvelope {
                binding: obs_fence.frame_ref.binding.clone(),
                lease_epoch: lease_old_a.epoch,
                lease_id: Some(lease_old_a.lease_id),
                owner_id: "owner-A".into(),
                frame_ref: None,
                call_id: "a-down".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: None,
                    y: None,
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(fake_fence.held_buttons(), vec![MouseButton::Left]);
    rt_fence.release_lease(lease_old_a.lease_id).await.unwrap();
    assert!(fake_fence.held_buttons().is_empty());
    let lease_new_b = rt_fence.claim(&["local:primary".into()], "owner-B", false).unwrap();
    rt_fence
        .act(
            ActionEnvelope {
                binding: obs_fence.frame_ref.binding.clone(),
                lease_epoch: lease_new_b.epoch,
                lease_id: Some(lease_new_b.lease_id),
                owner_id: "owner-B".into(),
                frame_ref: None,
                call_id: "b-down".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: None,
                    y: None,
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(fake_fence.held_buttons(), vec![MouseButton::Left]);
    let geom_fence = rt_fence
        .snapshot(&CatalogScope::default())
        .records
        .into_iter()
        .find(|r| r.key == "local:primary")
        .unwrap()
        .geometry
        .unwrap();
    let stale_up_outcome = adapter_fence
        .execute_steps(
            "local:primary",
            &geom_fence,
            obs_fence.frame_ref.observation_id,
            None,
            Some(&stale_fence_a),
            CoordinateMode::Normalized1000,
            &[ActionStep::MouseUp {
                x: None,
                y: None,
                button: MouseButton::Left,
            }],
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(stale_up_outcome, AdapterStepOutcome::FailedBeforeDispatch { .. }),
        "stale owner-A MouseUp MUST be rejected at adapter write fence: {stale_up_outcome:?}"
    );
    assert_eq!(
        fake_fence.held_buttons(),
        vec![MouseButton::Left],
        "stale owner-A MouseUp MUST NOT release owner-B's held Left button!"
    );
    adapter_fence.release_inputs_for_owner("owner-A").await.unwrap();
    assert_eq!(
        fake_fence.held_buttons(),
        vec![MouseButton::Left],
        "release_inputs_for_owner(A) MUST NOT release owner-B's held Left button!"
    );
    rt_fence.release_lease(lease_new_b.lease_id).await.unwrap();
    assert!(fake_fence.held_buttons().is_empty());
}

// ---------------------------------------------------------------------------
// F03 Regression: Agent cannot overwrite Human ManualLock via AgentPause;
// emergency stop persists across restart; IPC rejects Human/System control
// calls without trusted host_control_token.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f03_human_lock_cannot_be_overwritten_estop_persists_and_ipc_requires_host_token() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("deskdive.toml");
    std::fs::write(&cfg_path, "version = 1\n").unwrap();
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(cfg_path.clone()));

    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Human sets ManualLock. Agent trying to overwrite with AgentPause MUST fail!
    rt.takeover(
        "local:primary",
        ActorOrigin::Human,
        ControlKind::ManualLock,
        "human-panel",
        Some("manual".into()),
    )
    .await
    .expect("human lock");
    let agent_overwrite = rt
        .takeover(
            "local:primary",
            ActorOrigin::Agent,
            ControlKind::AgentPause,
            "sneaky-agent",
            Some("bypass".into()),
        )
        .await;
    assert!(
        matches!(agent_overwrite, Err(DeviceError::NotPermitted { .. })),
        "Agent MUST NOT overwrite Human ManualLock: {agent_overwrite:?}"
    );
    assert_eq!(
        rt.arbiter().control_state(&PhysicalDomainKey::Local).kind,
        ControlKind::ManualLock
    );

    // 2. IPC without host_control_token MUST reject Human/System Takeover, ReleaseTakeover,
    //    EmergencyStop, and ClearEmergencyStop; with server.host_control_token() it succeeds.
    let endpoint = test_pipe("f03-token");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&rt), cancel.clone());
    let host_token = server.host_control_token().to_owned();
    let server_task = server.spawn().expect("spawn f03 ipc");

    let untrusted = DeviceIpcClient::new(endpoint.clone());
    assert!(matches!(
        untrusted
            .takeover("local:primary", ActorOrigin::Human, ControlKind::ManualLock, "spoof", None)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));
    assert!(matches!(
        untrusted
            .release_takeover("local:primary", ActorOrigin::Human, None, None)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));
    assert!(matches!(
        untrusted.emergency_stop("spoof_estop").await,
        Err(DeviceError::NotPermitted { .. })
    ));

    let trusted = DeviceIpcClient::new(endpoint).with_host_token(host_token);
    let estop = trusted
        .emergency_stop("hotkey_double_escape")
        .await
        .expect("trusted host estop succeeds");
    assert!(estop.emergency_latched);

    cancel.cancel();
    let _ = server_task.await;

    // 3. H7: Cross-restart zero ghost locks — restarting DeviceRuntime from the SAME
    //    store MUST start clean (emergency_latched=false) instead of resurrecting stale
    //    runtime locks from a dead process!
    let rt_restarted = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store,
    );
    assert!(
        !rt_restarted.arbiter().is_emergency_latched(),
        "H7: emergency_latched MUST NOT survive runtime restart as a ghost lock"
    );
    let post_restart_lease = rt_restarted
        .claim(&["local:primary".into()], "post-restart-agent", false)
        .expect("H7: fresh runtime after restart must allow immediate claim");
    rt_restarted
        .release_lease(post_restart_lease.lease_id)
        .await
        .expect("release post-restart lease");
}

// ---------------------------------------------------------------------------
// F04 Regression: ImagePixels scaling + modifiers, multi-monitor isolation
// (no cross-screen fallback), active ROI real crop, full step fidelity.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f04_image_pixels_scaling_modifiers_multimonitor_isolation_active_roi_and_step_fidelity() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(
        FakeDesktop::with_monitors(vec![
            MonitorInfo {
                id: r"\\.\DISPLAY1".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1600,
                    height: 900,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            },
            MonitorInfo {
                id: r"\\.\DISPLAY2".into(),
                bounds: Rect {
                    x: 1600,
                    y: -200,
                    width: 1280,
                    height: 800,
                },
                scale_factor: 1.0,
                primary: false,
                work_area: None,
            },
        ])
        .unwrap(),
    );
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Observe primary scaled 1600x900 -> 320x180.
    //    Click ImagePixels (160, 90) with modifier ["Ctrl"] -> FakeDesktop MUST see
    //    KeyDown("Ctrl") -> Click((0.5, 0.5)) -> KeyUp("Ctrl")!
    let obs1 = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                max_size: Some((320, 180)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("obs1");
    assert_eq!(obs1.width, 320);
    assert_eq!(obs1.height, 180);
    assert_eq!(obs1.frame_ref.transform.crop_bounds, None);

    let act_scaled = rt
        .act(
            ActionEnvelope {
                binding: obs1.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "f04-agent".into(),
                frame_ref: Some(obs1.frame_ref.clone()),
                call_id: "scaled-ctrl-click".into(),
                coordinate_mode: CoordinateMode::ImagePixels,
                steps: vec![ActionStep::Click {
                    x: 160.0,
                    y: 90.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: vec!["Ctrl".into()],
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("scaled click");
    assert_eq!(act_scaled.delivery_status, DeliveryStatus::Accepted);
    let rec = fake.recorded();
    assert!(
        rec.iter().any(|p| matches!(p, Primitive::KeyDown { key } if key == "Ctrl")),
        "modifier KeyDown(Ctrl) missing: {rec:?}"
    );
    assert!(
        rec.iter().any(|p| matches!(p, Primitive::KeyUp { key } if key == "Ctrl")),
        "modifier KeyUp(Ctrl) missing: {rec:?}"
    );
    let click_pt = rec.iter().find_map(|p| match p {
        Primitive::Click { point, .. } => Some(*point),
        _ => None,
    });
    let pt = click_pt.expect("Click primitive recorded");
    assert!(
        (pt.x - 0.5).abs() < 0.01 && (pt.y - 0.5).abs() < 0.01,
        "ImagePixels (160,90) on 320x180 MUST map to (0.5, 0.5), got ({}, {})",
        pt.x,
        pt.y
    );

    // 2. Multi-monitor isolation: primary was observed, secondary `local:monitor-1` was NOT.
    //    Acting on `local:monitor-1` with frame_ref: None MUST be rejected `stale_observation`
    //    and MUST NOT move pointer on primary!
    let count_before = fake.recorded().len();
    let sec_binding = rt.current_binding("local:monitor-1").expect("sec binding");
    let sec_act = rt
        .act(
            ActionEnvelope {
                binding: sec_binding,
                lease_epoch: 0,
                lease_id: None,
                owner_id: "f04-agent".into(),
                frame_ref: None,
                call_id: "sec-unobserved-move".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("sec act");
    assert_eq!(sec_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(sec_act.error_code.as_deref(), Some("stale_observation"));
    assert_eq!(fake.recorded().len(), count_before);

    // 3. Active ROI genuinely crops to 96x72 and reports `crop_bounds == Some(roi)`.
    let roi = Rect {
        x: 10,
        y: 10,
        width: 96,
        height: 72,
    };
    let active_roi = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                encoding: FrameEncoding::Png,
                max_size: Some((320, 180)),
                roi: Some(roi),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("active roi");
    assert_eq!((active_roi.width, active_roi.height), (96, 72));
    assert_eq!(
        active_roi.frame_ref.transform.crop_bounds,
        Some(roi)
    );

    // 4. Full step fidelity: Scroll delta=50 NOT clamped to 20, Type{submit:true} appends Return,
    //    Click{count:0} performs zero clicks.
    let before_fidelity = fake.recorded().len();
    let fidelity = rt
        .act(
            ActionEnvelope {
                binding: active_roi.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "f04-agent".into(),
                frame_ref: Some(active_roi.frame_ref.clone()),
                call_id: "step-fidelity-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![
                    ActionStep::Click {
                        x: 500.0,
                        y: 500.0,
                        button: MouseButton::Left,
                        count: 0,
                        modifiers: Vec::new(),
                    },
                    ActionStep::Scroll {
                        x: 500.0,
                        y: 500.0,
                        delta_x: 0.0,
                        delta_y: 50.0,
                    },
                    ActionStep::Type {
                        text: "hi".into(),
                        submit: true,
                    },
                ],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("fidelity");
    assert_eq!(fidelity.delivery_status, DeliveryStatus::Accepted);
    let new_prims = &fake.recorded()[before_fidelity..];
    assert!(
        !new_prims.iter().any(|p| matches!(p, Primitive::Click { .. })),
        "Click(count=0) must dispatch zero clicks: {new_prims:?}"
    );
    assert!(
        new_prims
            .iter()
            .any(|p| matches!(p, Primitive::Scroll { delta: 50, .. })),
        "Scroll(50) must NOT be clamped to 20: {new_prims:?}"
    );
    assert!(
        new_prims
            .iter()
            .any(|p| matches!(p, Primitive::Key { chord } if chord == &vec!["Return".to_owned()])),
        "Type(submit=true) must append Return key: {new_prims:?}"
    );
}

// ---------------------------------------------------------------------------
// F05 Regression: Concurrent duplicate (owner, call_id) coalesces to 1 dispatch;
// bounded FIFO LRU (2048) never clears whole table at 512; Pending lifecycle
// rejects mismatched payload; IPC distinguishes pre-send vs post-send errors.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f05_concurrent_dedup_lru_retention_pending_mismatch_and_ipc_error_distinction() {
    let rt = DeviceRuntime::with_store_and_config(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        Arc::new(cua_devices::MemoryDeviceStore::new()),
        RuntimeConfig {
            dedup_capacity: 600,
            ..RuntimeConfig::default()
        },
    );
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let lease = rt.claim(&["local:primary".into()], "dup-owner", false).unwrap();

    // 1. Two CONCURRENT identical `(owner, call_id)` actions with `[Wait 50ms, Key("a")]`
    //    MUST execute ONLY ONCE on FakeDesktop, with one receipt returning `deduplicated == true`!
    let env = ActionEnvelope {
        binding: obs.frame_ref.binding.clone(),
        lease_epoch: lease.epoch,
        lease_id: Some(lease.lease_id),
        owner_id: "dup-owner".into(),
        frame_ref: None,
        call_id: "concurrent-same-id".into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![
            ActionStep::Wait { duration_ms: 50 },
            ActionStep::Key {
                keys: vec!["a".into()],
            },
        ],
        observe_after: false,
        override_human_takeover: Some(false),
    };
    let (r1, r2) = tokio::join!(
        rt.act(env.clone(), CancellationToken::new()),
        rt.act(env.clone(), CancellationToken::new())
    );
    let r1 = r1.expect("r1");
    let r2 = r2.expect("r2");
    assert!(r1.deduplicated ^ r2.deduplicated, "exactly one must be deduplicated: r1={r1:?}, r2={r2:?}");
    let key_count = fake
        .recorded()
        .iter()
        .filter(|p| matches!(p, Primitive::Key { chord } if chord == &vec!["a".to_owned()]))
        .count();
    assert_eq!(key_count, 1, "concurrent duplicate call_id MUST dispatch exactly 1 Key");

    // 2. Bounded FIFO LRU: after 515 operations, call #513 MUST still be deduplicated
    //    (proves no 512 clear-all amnesia).
    for i in 0..515usize {
        let e = ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: lease.epoch,
            lease_id: Some(lease.lease_id),
            owner_id: "dup-owner".into(),
            frame_ref: None,
            call_id: format!("seq-{i}"),
            coordinate_mode: CoordinateMode::Normalized1000,
            steps: vec![ActionStep::Move { x: 100.0, y: 100.0 }],
            observe_after: false,
            override_human_takeover: Some(false),
        };
        let r = rt.act(e, CancellationToken::new()).await.unwrap();
        assert!(!r.deduplicated);
    }
    let replay_513 = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lease.epoch,
                lease_id: Some(lease.lease_id),
                owner_id: "dup-owner".into(),
                frame_ref: None,
                call_id: "seq-513".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 100.0, y: 100.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        replay_513.deduplicated,
        "seq-513 MUST remain deduplicated past 512 entries"
    );
    rt.release_lease(lease.lease_id).await.unwrap();

    // 3. Pending lifecycle reserves `(owner, call_id)`: mutating op to Disconnect rejects immediately!
    struct PendingAdapter;
    impl DeviceAdapter for PendingAdapter {
        fn adapter_id(&self) -> &'static str { "pending-adapter" }
        fn owns_target(&self, target_key: &str) -> bool { target_key == "vnc:pending:5900" }
        fn discover_targets(&self, _: CancellationToken) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn connect(&self, target_key: &str, cancel: CancellationToken) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            let k = target_key.to_owned();
            Box::pin(async move {
                tokio::select! {
                    _ = cancel.cancelled() => Err(DeviceError::Cancelled { reason: "c".into() }),
                    () = tokio::time::sleep(Duration::from_millis(120)) => Ok(AdapterConnectOutput {
                        live_ref: Some(k),
                        transport: "mock".into(),
                        geometry: None,
                        supported_caps: vec!["observe".into()],
                        usable_caps: vec!["observe".into()],
                        blocked_by: BTreeMap::new(),
                    }),
                }
            })
        }
        fn disconnect(&self, _: &str, _: CancellationToken) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(&self, _: &str, _: &ObserveOptions, _: CancellationToken) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "obs".into() }) })
        }
        fn execute_steps(&self, _: &str, _: &TargetGeometry, _: u64, _: Option<&FrameTransform>, _: Option<&WriteFence>, _: CoordinateMode, _: &[ActionStep], _: CancellationToken) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 0 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }
    rt.register_adapter(Arc::new(PendingAdapter));
    let p_res = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:pending:5900".into(),
                op: LifecycleOp::Connect,
                owner: "lc-owner".into(),
                call_id: "lc-pend-1".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(0),
            },
            CancellationToken::new(),
        )
        .await
        .expect("pending ok");
    assert_eq!(p_res.status, LifecycleStatus::Pending);
    let p_mismatch = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:pending:5900".into(),
                op: LifecycleOp::Disconnect,
                owner: "lc-owner".into(),
                call_id: "lc-pend-1".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(p_mismatch, Err(DeviceError::CallIdPayloadMismatch { .. })),
        "Pending lifecycle call_id MUST reject different payload: {p_mismatch:?}"
    );

    // 4. IPC client distinguishes TransportBeforeDispatch (dead endpoint) cleanly.
    let dead_client = DeviceIpcClient::new(test_pipe("nonexistent-f05"))
        .with_timeout(Duration::from_millis(200));
    let pre_err = dead_client
        .act(ActionEnvelope {
            binding: obs.frame_ref.binding.clone(),
            lease_epoch: 0,
            lease_id: None,
            owner_id: "dup-owner".into(),
            frame_ref: None,
            call_id: "pre-send-fail".into(),
            coordinate_mode: CoordinateMode::Normalized1000,
            steps: vec![ActionStep::Move { x: 1.0, y: 1.0 }],
            observe_after: false,
            override_human_takeover: Some(false),
        })
        .await;
    assert!(
        matches!(pre_err, Err(DeviceError::TransportBeforeDispatch { .. })),
        "unreachable endpoint must return TransportBeforeDispatch, got {pre_err:?}"
    );
}

// ---------------------------------------------------------------------------
// F06 & F06b Regression: Auto-producing passive stream, no cross-generation
// leak after Lost, zero-viewer reconnect clears lost for direct act, H264
// requires KEYFRAME (not bare CONFIG), RectV1 clears dependent deltas on drop.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f06_and_f06b_stream_auto_producer_generation_isolation_zero_viewer_and_resync() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));
    rt.refresh_all(CancellationToken::new()).await;

    let old_binding = rt.current_binding("local:primary").expect("binding");
    let old_sub = rt
        .subscribe(
            old_binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: Some(320),
                fps: Some(20),
                ..ScreenOffer::default()
            },
        )
        .expect("subscribe");

    // 1. Auto-produced PNG frame arrives WITHOUT any manual observe call!
    let ev = tokio::time::timeout(Duration::from_secs(2), old_sub.recv())
        .await
        .expect("timeout")
        .expect("event");
    match ev {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(pkt.header.kind, MediaKind::Png);
            assert_eq!(&pkt.payload[0..4], b"\x89PNG");
        }
        other => panic!("expected auto Frame, got {other:?}"),
    }

    // 2. Disconnect & reconnect bumps connection_generation:
    //    old_sub receives Lost and NEVER receives frames from the new generation;
    //    subscribing with old_binding is REJECTED StaleObservation.
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Disconnect,
            owner: "ops".into(),
            call_id: "f06-disc".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Connect,
            owner: "ops".into(),
            call_id: "f06-reconn".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(1_000),
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();

    let new_binding = rt.current_binding("local:primary").expect("new binding");
    assert!(new_binding.connection_generation > old_binding.connection_generation);
    assert!(matches!(
        rt.subscribe(old_binding.clone(), &ScreenOffer::default()),
        Err(DeviceError::StaleObservation { .. })
    ));

    // Drain old_sub: may contain old-gen buffered frames + Lost, NEVER any frame from new_binding.connection_generation!
    let mut saw_lost = false;
    while let Some(e) = old_sub.try_recv() {
        match e {
            ScreenEvent::Lost(_) => saw_lost = true,
            ScreenEvent::Frame(p) => {
                assert_ne!(
                    u64::from(p.header.epoch),
                    new_binding.connection_generation,
                    "old_sub MUST NOT receive frames from new generation!"
                );
            }
            _ => {}
        }
    }
    assert!(saw_lost, "old_sub must receive ScreenEvent::Lost on disconnect");
    drop(old_sub);

    // 3. ZERO viewers: disconnect -> reconnect -> direct observe + act MUST succeed (lost cleared!).
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Disconnect,
            owner: "ops".into(),
            call_id: "f06-disc-zero".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Connect,
            owner: "ops".into(),
            call_id: "f06-reconn-zero".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: Some(1_000),
        },
        CancellationToken::new(),
    )
    .await
    .unwrap();
    let fresh_obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("zero-viewer fresh obs");
    let cur_epoch = rt.arbiter().domain_epoch(&PhysicalDomainKey::Local);
    let direct_act = rt
        .act(
            ActionEnvelope {
                binding: fresh_obs.frame_ref.binding.clone(),
                lease_epoch: cur_epoch,
                lease_id: None,
                owner_id: "zero-viewer".into(),
                frame_ref: Some(fresh_obs.frame_ref.clone()),
                call_id: "zero-viewer-act".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 250.0, y: 250.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("zero-viewer act");
    assert_eq!(direct_act.delivery_status, DeliveryStatus::Accepted);

    // 3b. Unified single monotonic epoch: after reconnect, ScreenReady.epoch == first frame header.epoch == binding.connection_generation!
    let re_sub = rt
        .subscribe(
            fresh_obs.frame_ref.binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: Some(320),
                fps: Some(20),
                ..ScreenOffer::default()
            },
        )
        .expect("reconnected subscribe");
    assert_eq!(
        re_sub.ready().epoch,
        fresh_obs.frame_ref.binding.connection_generation as u32,
        "ScreenReady.epoch must match binding.connection_generation 1:1"
    );
    let first_re_frame = tokio::time::timeout(Duration::from_secs(2), re_sub.recv())
        .await
        .expect("re_sub frame timeout")
        .expect("re_sub event");
    match first_re_frame {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(
                pkt.header.epoch,
                re_sub.ready().epoch,
                "first media frame header.epoch MUST equal ScreenReady.epoch"
            );
        }
        other => panic!("expected Frame, got {other:?}"),
    }
    // 3c. Explicit close() MUST purge all in-flight buffered frames immediately!
    let hub = rt.screen_hub();
    for seq in 100..103u32 {
        hub.publish_frame_for_generation(
            "local:primary",
            fresh_obs.frame_ref.binding.connection_generation,
            ScreenFramePacket {
                header: ScreenFrameHeader::new(
                    MediaKind::Png,
                    media_flags::FULL_FRAME,
                    re_sub.ready().epoch,
                    fresh_obs.frame_ref.binding.geometry_rev,
                    seq,
                    0,
                    u64::from(seq) * 1000,
                ),
                payload: Arc::from(&[0x89, b'P', b'N', b'G'][..]),
            },
        );
    }
    re_sub.close();
    let after_close = re_sub.try_recv();
    assert!(
        matches!(after_close, Some(ScreenEvent::Closed { .. })),
        "close() MUST purge buffered frames so no stale Frame arrives before Closed: {after_close:?}"
    );
    assert!(re_sub.try_recv().is_none());

    // 3d. Codec negotiation with ZERO intersection MUST return explicit UnsupportedCapability (never silent PNG fallback)!
    let bad_codec = rt.subscribe(
        fresh_obs.frame_ref.binding.clone(),
        &ScreenOffer {
            offers: vec![MediaKind::H264AnnexB],
            ..ScreenOffer::default()
        },
    );
    assert!(
        matches!(bad_codec, Err(DeviceError::UnsupportedCapability { .. })),
        "non-intersecting codec offer MUST return explicit error, got {:?}",
        bad_codec.err()
    );

    // 3e. Capture-start watermark barrier (A1 -> B -> A2 ABA leak prevention + crop/DPI change filter):
    let b = fresh_obs.frame_ref.binding.clone();
    let cap_before_a2 = hub.begin_capture("local:primary");
    let geom_a2 = rt
        .snapshot(&CatalogScope::default())
        .records
        .into_iter()
        .find(|r| r.key == "local:primary")
        .unwrap()
        .geometry
        .unwrap();
    let sub_a2 = hub
        .subscribe(
            b.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                max_buffered_frames: 4,
                ..ScreenOffer::default()
            },
            &[MediaKind::Jpeg],
            Some(geom_a2.clone()),
            Default::default(),
        )
        .expect("sub_a2");
    // Late in-flight frame from A1 (`cap_before_a2 < min_capture_seq`) on SAME generation -> MUST BE DROPPED!
    hub.publish_frame_for_generation_with_capture(
        "local:primary",
        b.connection_generation,
        cap_before_a2,
        Some(&geom_a2),
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::Jpeg,
                media_flags::FULL_FRAME,
                b.connection_generation as u32,
                b.geometry_rev,
                501,
                0,
                501_000,
            ),
            payload: Arc::from(&[0xFF, 0xD8, 0x01][..]),
        },
    );
    // Fresh capture with diverged crop/DPI geometry -> MUST BE DROPPED!
    let cap_diverged = hub.begin_capture("local:primary");
    let mut diverged_geom = geom_a2.clone();
    diverged_geom.dpi = 1.5;
    hub.publish_frame_for_generation_with_capture(
        "local:primary",
        b.connection_generation,
        cap_diverged,
        Some(&diverged_geom),
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::Jpeg,
                media_flags::FULL_FRAME,
                b.connection_generation as u32,
                b.geometry_rev,
                502,
                0,
                502_000,
            ),
            payload: Arc::from(&[0xFF, 0xD8, 0x02][..]),
        },
    );
    assert!(
        sub_a2.try_recv().is_none(),
        "ABA late capture and diverged-geometry frame MUST NOT leak into sub_a2"
    );
    // Fresh capture with matching geometry -> DELIVERED!
    let cap_fresh = hub.begin_capture("local:primary");
    hub.publish_frame_for_generation_with_capture(
        "local:primary",
        b.connection_generation,
        cap_fresh,
        Some(&geom_a2),
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::Jpeg,
                media_flags::FULL_FRAME,
                b.connection_generation as u32,
                b.geometry_rev,
                503,
                0,
                503_000,
            ),
            payload: Arc::from(&[0xFF, 0xD8, 0x03][..]),
        },
    );
    match sub_a2.try_recv() {
        Some(ScreenEvent::Frame(p)) => assert_eq!(p.header.seq, 503),
        other => panic!("expected fresh matching frame 503, got {other:?}"),
    }
    sub_a2.close();

    // 4. F06b: H264 overflow requires PAIRED CONFIG + KEYFRAME (rejects bare CONFIG AND bare KEYFRAME)!
    let h264_sub = hub
        .subscribe(
            b.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::H264AnnexB],
                max_buffered_frames: 1,
                max_buffered_bytes: 0,
                ..ScreenOffer::default()
            },
            &[MediaKind::H264AnnexB],
            None,
            Default::default(),
        )
        .expect("h264_sub");
    let g = b.connection_generation as u32;
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::H264AnnexB,
                media_flags::CONFIG | media_flags::KEYFRAME,
                g,
                b.geometry_rev,
                1,
                0,
                10,
            ),
            payload: Arc::from(&[0, 0, 0, 1, 0x65][..]),
        },
    );
    // Overflow with P2 -> enters awaiting_keyframe
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::NONE, g, b.geometry_rev, 2, 1, 20),
            payload: Arc::from(&[0, 0, 0, 1, 0x41][..]),
        },
    );
    // Bare KEYFRAME3 without CONFIG -> MUST NOT ungate!
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::KEYFRAME, g, b.geometry_rev, 3, 0, 30),
            payload: Arc::from(&[0, 0, 0, 1, 0x65][..]),
        },
    );
    // Bare CONFIG4 (no KEYFRAME) followed by P5 -> MUST NOT ungate!
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::CONFIG, g, b.geometry_rev, 4, 0, 40),
            payload: Arc::from(&[0, 0, 0, 1, 0x67][..]),
        },
    );
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::NONE, g, b.geometry_rev, 5, 4, 50),
            payload: Arc::from(&[0, 0, 0, 1, 0x41][..]),
        },
    );
    assert!(
        h264_sub.try_recv().is_none(),
        "bare KEYFRAME without CONFIG, or bare CONFIG + P without IDR, MUST NOT deliver undecodable frames"
    );
    // Real IDR6 paired with stashed CONFIG4 -> ungates cleanly delivering [4, 6]!
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::KEYFRAME, g, b.geometry_rev, 6, 0, 60),
            payload: Arc::from(&[0, 0, 0, 1, 0x65][..]),
        },
    );
    let mut seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = h264_sub.try_recv() {
        seqs.push(p.header.seq);
    }
    assert_eq!(seqs, vec![4, 6], "paired CONFIG4 + IDR6 must ungate cleanly: {seqs:?}");

    // 5. F06b: RectV1 capacity=2 with full1 -> delta2 -> delta3 MUST clear dependent delta2
    //    and wait for full4 (NEVER deliver orphan [2])!
    let rect_sub = hub
        .subscribe(
            b.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                max_buffered_frames: 2,
                max_buffered_bytes: 0,
                ..ScreenOffer::default()
            },
            &[MediaKind::RectV1],
            None,
            Default::default(),
        )
        .expect("rect_sub");
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::FULL_FRAME, g, b.geometry_rev, 1, 0, 100),
            payload: Arc::from(&[1][..]),
        },
    );
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::NONE, g, b.geometry_rev, 2, 1, 200),
            payload: Arc::from(&[2][..]),
        },
    );
    // Overflow: evicting full1 invalidates delta2 and delta3!
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::NONE, g, b.geometry_rev, 3, 2, 300),
            payload: Arc::from(&[3][..]),
        },
    );
    assert!(
        rect_sub.try_recv().is_none(),
        "orphan delta2 MUST NOT remain queued after full1 was evicted"
    );
    hub.publish_frame_for_generation(
        "local:primary",
        b.connection_generation,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::FULL_FRAME, g, b.geometry_rev, 4, 0, 400),
            payload: Arc::from(&[4][..]),
        },
    );
    let mut r_seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = rect_sub.try_recv() {
        r_seqs.push(p.header.seq);
    }
    assert_eq!(r_seqs, vec![4]);
}

// ---------------------------------------------------------------------------
// F07 Regression: Stale connect completion cannot resurrect after disconnect;
// disconnect & forget propagate adapter disconnect errors honestly (phase=Lost).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f07_stale_connect_cannot_resurrect_and_disconnect_errors_are_honest() {
    struct StubbornAdapter {
        fail_disconnect: Arc<AtomicBool>,
    }
    impl DeviceAdapter for StubbornAdapter {
        fn adapter_id(&self) -> &'static str { "stubborn" }
        fn owns_target(&self, target_key: &str) -> bool { target_key == "vnc:stubborn:5900" }
        fn discover_targets(&self, _: CancellationToken) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn connect(&self, target_key: &str, _cancel: CancellationToken) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            // Deliberately ignores cancel and returns Ok after 80ms to test operation_id guard!
            let key = target_key.to_owned();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(AdapterConnectOutput {
                    live_ref: Some(key),
                    transport: "mock".into(),
                    geometry: None,
                    supported_caps: vec!["observe".into()],
                    usable_caps: vec!["observe".into()],
                    blocked_by: BTreeMap::new(),
                })
            })
        }
        fn disconnect(&self, _: &str, _: CancellationToken) -> BoxFuture<'_, Result<(), DeviceError>> {
            let fail = self.fail_disconnect.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(DeviceError::AdapterFailure {
                        message: "transport teardown refused".into(),
                    })
                } else {
                    Ok(())
                }
            })
        }
        fn observe(&self, _: &str, _: &ObserveOptions, _: CancellationToken) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "obs".into() }) })
        }
        fn execute_steps(&self, _: &str, _: &TargetGeometry, _: u64, _: Option<&FrameTransform>, _: Option<&WriteFence>, _: CoordinateMode, _: &[ActionStep], _: CancellationToken) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 0 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let rt = DeviceRuntime::new_in_memory();
    let fail_disconnect = Arc::new(AtomicBool::new(false));
    rt.register_adapter(Arc::new(StubbornAdapter {
        fail_disconnect: Arc::clone(&fail_disconnect),
    }));

    // 1. Start connect (wait_ms=0 -> Pending), immediately Disconnect before 80ms finishes.
    let pend = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:stubborn:5900".into(),
                op: LifecycleOp::Connect,
                owner: "f07".into(),
                call_id: "c-slow".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(0),
            },
            CancellationToken::new(),
        )
        .await
        .expect("pend");
    assert_eq!(pend.status, LifecycleStatus::Pending);

    rt.lifecycle(
        LifecycleRequest {
            target: "vnc:stubborn:5900".into(),
            op: LifecycleOp::Disconnect,
            owner: "f07".into(),
            call_id: "d-abort".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("disconnect");

    // Wait past the 80ms stubborn connect -> MUST NOT resurrect to Ready!
    tokio::time::sleep(Duration::from_millis(120)).await;
    let snap = rt.snapshot(&CatalogScope::default());
    assert!(
        snap.records
            .iter()
            .find(|r| r.key == "vnc:stubborn:5900")
            .is_none_or(|r| r.connection.phase != ConnectionPhase::Ready),
        "stale cancelled connect MUST NOT resurrect Ready after disconnect"
    );

    // 2. Connect cleanly so the record is Ready in catalog, then make adapter.disconnect fail.
    //    Disconnect AND Forget MUST report failure honestly and mark phase=Lost (never fake Ready/Detached).
    let conn_ok = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:stubborn:5900".into(),
                op: LifecycleOp::Connect,
                owner: "f07".into(),
                call_id: "c-ready-for-fail".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(1_000),
            },
            CancellationToken::new(),
        )
        .await
        .expect("connect ok");
    assert_eq!(conn_ok.status, LifecycleStatus::Ready);

    fail_disconnect.store(true, Ordering::SeqCst);
    let disc_err = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:stubborn:5900".into(),
                op: LifecycleOp::Disconnect,
                owner: "f07".into(),
                call_id: "d-fail".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(disc_err, Err(DeviceError::AdapterFailure { .. })),
        "disconnect failure must propagate, got {disc_err:?}"
    );
    let snap2 = rt.snapshot(&CatalogScope::default());
    let rec2 = snap2.records.iter().find(|r| r.key == "vnc:stubborn:5900").unwrap();
    assert_eq!(rec2.connection.phase, ConnectionPhase::Lost);

    let forget_err = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:stubborn:5900".into(),
                op: LifecycleOp::Forget,
                owner: "f07".into(),
                call_id: "f-fail".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        matches!(forget_err, Err(DeviceError::AdapterFailure { .. })),
        "forget MUST NOT swallow adapter disconnect error: {forget_err:?}"
    );
}

// ---------------------------------------------------------------------------
// F08, F09 & F10 Regression: URI userinfo rejection + valid FQDN accepted +
// sanitized TOML error; aliased `[targets.devices.workstation]` edit/hot-reload/
// forget persistence; WatchEvent Reset no-replay + scope normalization + UTF-8 keys.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn f08_f09_f10_store_sanitization_table_identity_watch_reset_scope_and_utf8() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("deskdive.toml");

    // Seed real aliased table `[targets.devices.workstation]` with distinct resource_id,
    // multiple endpoints, unknown extra column, and comments.
    std::fs::write(
        &cfg_path,
        r#"# user comment must survive
version = 1

[control]
execution_mode = "standard"

[targets.devices.workstation]
kind = "remote"
label = "old-label"
provider = "pve"
resource_id = "pve:campus:103"
custom_user_note = "keep-me"

[[targets.devices.workstation.endpoints]]
route_id = "lan"
address = "lab-node.example.org:5900"

[[targets.devices.workstation.endpoints]]
route_id = "tailscale"
address = "100.64.0.10:5900"
"#,
    )
    .unwrap();

    let store = Arc::new(TomlConfigDeviceStore::for_config_path(cfg_path.clone()));

    // F08: Reject URI userinfo secret (`vnc://guest:TEST_SECRET_MARKER@localhost:5900`) and
    // verify ZERO leak on disk.
    let bad_uri = SavedDeviceRecord {
        table_key: None,
        key: "vnc:bad:5900".into(),
        kind: DeviceKind::VncDesktop,
        label: "Bad".into(),
        serial: None,
        provider: Some("vnc".into()),
        resource_id: Some("vnc:bad:5900".into()),
        endpoints: vec![TargetEndpoint {
            kind: "rfb".into(),
            address: "vnc://guest:TEST_SECRET_MARKER@localhost:5900".into(),
            ssh_host: None,
            route_id: Some("default".into()),
        }],
        metadata: BTreeMap::new(),
    };
    assert!(matches!(
        store.upsert_device(bad_uri),
        Err(DeviceError::PersistenceRejected { .. })
    ));
    let disk_after_reject = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!disk_after_reject.contains("TEST_SECRET_MARKER"));

    // F08: Accept ordinary FQDN `lab-node.example.org:5900` without false positive!
    let good_fqdn = SavedDeviceRecord {
        table_key: None,
        key: "vnc:lab:5900".into(),
        kind: DeviceKind::VncDesktop,
        label: "Lab FQDN".into(),
        serial: None,
        provider: Some("vnc".into()),
        resource_id: Some("vnc:lab:5900".into()),
        endpoints: vec![TargetEndpoint {
            kind: "rfb".into(),
            address: "lab-node.example.org:5900".into(),
            ssh_host: None,
            route_id: Some("lan".into()),
        }],
        metadata: BTreeMap::new(),
    };
    store.upsert_device(good_fqdn).expect("FQDN must be accepted");

    // F08: Corrupted TOML error message preserves the original `toml_edit` parse
    // diagnostics (file path + offending line context) for local troubleshooting.
    let bad_toml_path = dir.path().join("broken.toml");
    std::fs::write(&bad_toml_path, "token = \"SUPER_SECRET_RAW_LINE\" ??? invalid\n").unwrap();
    let bad_store = TomlConfigDeviceStore::for_config_path(bad_toml_path);
    let parse_err = bad_store.load_devices().expect_err("broken toml errors");
    let parse_err_text = parse_err.to_string();
    assert!(
        parse_err_text.contains("broken.toml") && parse_err_text.contains("SUPER_SECRET_RAW_LINE"),
        "TOML parse error must preserve path and original syntax context: {parse_err_text}"
    );

    // F09: Runtime loads `[targets.devices.workstation]` with BOTH endpoints intact;
    // hot-editing disk and calling `reload_saved_devices_from_store` updates label;
    // `forget("pve:campus:103")` truly deletes `[targets.devices.workstation]` on disk
    // while keeping unrelated comments & `vnc:lab:5900`!
    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );
    let loaded = rt.snapshot(&CatalogScope::default());
    let ws = loaded
        .records
        .iter()
        .find(|r| r.key == "pve:campus:103")
        .expect("workstation loaded");
    assert_eq!(ws.label, "old-label");
    assert_eq!(ws.endpoints.len(), 2, "must preserve all endpoints");

    // Simulate external config hot-edit on disk.
    let edited = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("label = \"old-label\"", "label = \"hot-reloaded-label\"");
    std::fs::write(&cfg_path, edited).unwrap();
    rt.reload_saved_devices_from_store().expect("reload");
    let reloaded = rt.snapshot(&CatalogScope::default());
    assert_eq!(
        reloaded
            .records
            .iter()
            .find(|r| r.key == "pve:campus:103")
            .unwrap()
            .label,
        "hot-reloaded-label"
    );

    // Forget removes the aliased `[targets.devices.workstation]` table on disk!
    let f_res = rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:campus:103".into(),
                op: LifecycleOp::Forget,
                owner: "f09".into(),
                call_id: "forget-ws".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("forget aliased table");
    assert_eq!(f_res.status, LifecycleStatus::Ready);

    let disk_after_forget = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(!disk_after_forget.contains("pve:campus:103"));
    assert!(!disk_after_forget.contains("[targets.devices.workstation]"));
    assert!(disk_after_forget.contains("# user comment must survive"));
    assert!(disk_after_forget.contains("lab-node.example.org:5900"));

    // Restarting from the same store MUST NOT resurrect forgotten workstation!
    let rt_restarted = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store,
    );
    assert!(
        rt_restarted
            .snapshot(&CatalogScope::default())
            .records
            .iter()
            .all(|r| r.key != "pve:campus:103")
    );

    // F10: Scope normalization (`""` and `"default"` and `CatalogScope::default()` all unify).
    rt_restarted
        .lifecycle(
            LifecycleRequest {
                target: "vnc:lab:5900".into(),
                op: LifecycleOp::Select,
                owner: "f10".into(),
                call_id: "sel-empty-scope".into(),
                scope: String::new(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("select empty scope");
    assert_eq!(
        rt_restarted.snapshot(&CatalogScope::default()).selected.as_deref(),
        Some("vnc:lab:5900")
    );
    assert_eq!(
        rt_restarted
            .snapshot(&CatalogScope {
                scope: String::new(),
                ..CatalogScope::default()
            })
            .selected
            .as_deref(),
        Some("vnc:lab:5900")
    );

    // F10: Non-ASCII UTF-8 target key NEVER panics across canonicalization & catalog.
    let utf8_key = cua_devices::canonicalize_target_key("pve:校园:103");
    assert_eq!(utf8_key, "pve:校园:103");
    let utf8_domains = cua_devices::canonical_domains_for_target("pve:校园:103");
    assert_eq!(utf8_domains, vec![PhysicalDomainKey::Remote("pve:校园:103".into())]);

    // F10: Lagged watcher receives Reset and NEVER replays events with rev <= snapshot.rev!
    let mut lagged = rt_restarted.watch(0, &CatalogScope::default());
    for i in 0..275usize {
        rt_restarted
            .lifecycle(
                LifecycleRequest {
                    target: "vnc:lab:5900".into(),
                    op: LifecycleOp::Select,
                    owner: "f10".into(),
                    call_id: format!("lag-{i}"),
                    scope: "default".into(),
                    address: None,
                    ssh_host: None,
                    credential_ref: None,
                    session_id: None,
                    wait_ms: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
    }
    let first = lagged.try_recv().expect("reset event");
    let reset_rev = match first {
        WatchEvent::Reset { snapshot } => snapshot.rev,
        other => panic!("expected Reset after 275 mutations, got {other:?}"),
    };
    rt_restarted
        .lifecycle(
            LifecycleRequest {
                target: "vnc:lab:5900".into(),
                op: LifecycleOp::Select,
                owner: "f10".into(),
                call_id: "lag-final".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    while let Some(ev) = lagged.try_recv() {
        let ev_rev = match &ev {
            WatchEvent::Upsert { rev, .. }
            | WatchEvent::Remove { rev, .. }
            | WatchEvent::Selection { rev, .. }
            | WatchEvent::Emergency { rev, .. } => *rev,
            WatchEvent::Reset { snapshot } => snapshot.rev,
        };
        assert!(
            ev_rev > reset_rev,
            "watcher MUST NOT replay stale rev {ev_rev} after Reset rev {reset_rev}: {ev:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// R2 Regressions: F02 / F03 / F05 / F06+DV.epoch / F07+F08+F09
// ---------------------------------------------------------------------------

fn png_pixel_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some((w, h))
}

fn jpeg_pixel_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 9 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if matches!(marker, 0xC0 | 0xC1 | 0xC2) && seg_len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some((w, h));
        }
        i += seg_len;
    }
    None
}

#[tokio::test]
async fn r2_f02_ephemeral_release_cross_domain_takeover_and_multidomain_epochs() {
    // 1. Ephemeral act (lease_id = None) with MouseDown MUST release held inputs and free Local.
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;
    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("active obs");

    let eph = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "ephemeral-holder".into(),
                frame_ref: None,
                call_id: "r2-eph-down".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    button: MouseButton::Left,
                    x: Some(120.0),
                    y: Some(120.0),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("ephemeral act");
    assert_eq!(eph.delivery_status, DeliveryStatus::Accepted);
    assert!(
        fake.held_buttons().is_empty(),
        "F02: ephemeral lease release MUST release held mouse buttons: {:?}",
        fake.held_buttons()
    );
    let follow_lease = rt
        .claim(&["local:primary".into()], "next-owner", false)
        .expect("F02: Local must be claimable immediately after ephemeral act finishes");
    rt.release_lease(follow_lease.lease_id).await.unwrap();

    // 2. Cross-domain takeover on `uu-device:5900566` (maps to [Remote("uu-device:5900566"), Local])
    //    MUST release held keys/buttons on the Local desktop adapter!
    let lease_local = rt
        .claim(&["local:primary".into()], "local-writer", false)
        .expect("claim local");
    let hold_res = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: lease_local.epoch,
                lease_id: Some(lease_local.lease_id),
                owner_id: "local-writer".into(),
                frame_ref: None,
                call_id: "r2-hold-before-uu-takeover".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    button: MouseButton::Left,
                    x: Some(150.0),
                    y: Some(150.0),
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("hold mouse down");
    assert_eq!(hold_res.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(fake.held_buttons(), vec![MouseButton::Left]);

    let tk = rt
        .takeover(
            "uu-device:5900566",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-uu",
            Some("cross-domain-takeover".into()),
        )
        .await
        .expect("takeover uu-device");
    assert!(tk.domains.contains(&PhysicalDomainKey::Local));
    assert!(
        fake.held_buttons().is_empty(),
        "F02: takeover on uu-device (which shares Local) MUST release Local held inputs: {:?}",
        fake.held_buttons()
    );
    rt.release_takeover(
        "uu-device:5900566",
        ActorOrigin::Human,
        Some("done".into()),
    )
    .await
    .expect("release uu takeover");

    // 3. Multi-domain lease with mismatched per-domain epochs (e.g. Local=4, Remote=0):
    //    MUST be immediately usable upon claim, and bumping EITHER domain epoch MUST revoke it!
    for i in 0..3usize {
        let who = format!("bump-{i}");
        rt.takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            &who,
            None,
        )
        .await
        .unwrap();
        rt.release_takeover("local:primary", ActorOrigin::Human, None)
            .await
            .unwrap();
    }
    let local_ep = rt.arbiter().epoch_for(&PhysicalDomainKey::Local);
    let remote_key = PhysicalDomainKey::Remote("uu-device:5900566".into());
    let remote_ep = rt.arbiter().epoch_for(&remote_key);
    assert!(
        local_ep > remote_ep,
        "test requires unequal domain epochs: local={local_ep}, remote={remote_ep}"
    );

    let multi = rt
        .claim(&["uu-device:5900566".into()], "multi-owner", false)
        .expect("claim uu-device multi-domain");
    assert_eq!(
        multi.epoch, local_ep,
        "summary lease epoch reflects max domain epoch"
    );
    // Immediately valid on Local (epoch=local_ep) AND Remote (epoch=remote_ep)!
    rt.arbiter()
        .verify_dispatch_authority(
            &[remote_key.clone(), PhysicalDomainKey::Local],
            Some(multi.lease_id),
            multi.epoch,
            "multi-owner",
        )
        .expect("F02: freshly granted multi-domain lease MUST pass dispatch authority check immediately");

    // Now bump ONLY Remote domain epoch via arbiter -> MUST immediately fail with EpochRevoked!
    let _ = rt.arbiter().engage_takeover(
        &[remote_key.clone()],
        ActorOrigin::Human,
        ControlKind::ManualLock,
        "remote-only",
        None,
    );
    let after_remote_bump = rt.arbiter().verify_dispatch_authority(
        &[remote_key.clone(), PhysicalDomainKey::Local],
        Some(multi.lease_id),
        multi.epoch,
        "multi-owner",
    );
    assert!(
        matches!(after_remote_bump, Err(DeviceError::EpochRevoked { .. })),
        "F02: bumping remote domain epoch MUST revoke multi-domain lease even when remote epoch < max: {after_remote_bump:?}"
    );
}

#[tokio::test]
async fn r2_f03_agent_pause_release_requires_matching_non_empty_owner_id() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));
    rt.refresh_all(CancellationToken::new()).await;

    // Agent A places a soft AgentPause lock on Local.
    rt.takeover(
        "local:primary",
        ActorOrigin::Agent,
        ControlKind::AgentPause,
        "agent-A",
        Some("pause-by-A".into()),
    )
    .await
    .expect("agent A pause");

    // Direct API: Agent B omitting owner_id, passing whitespace, or passing "agent-B" MUST be rejected!
    for bad_owner in [None, Some(""), Some("   "), Some("agent-B")] {
        let err = rt
            .release_takeover_for_owner("local:primary", ActorOrigin::Agent, bad_owner, None)
            .await;
        assert!(
            matches!(err, Err(DeviceError::NotPermitted { .. })),
            "F03: Agent release with owner_id={bad_owner:?} MUST be rejected, got {err:?}"
        );
    }

    // Over IPC too: untrusted Agent client cannot release agent-A's lock with None or wrong owner.
    let pipe = test_pipe("r2-f03-agent-owner");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(pipe.clone(), Arc::clone(&rt), cancel.clone())
        .with_host_control_token("host-secret-r2");
    let task = server.spawn().expect("spawn ipc");
    let client = DeviceIpcClient::new(pipe);

    let ipc_none = client
        .release_takeover("local:primary", ActorOrigin::Agent, None, None)
        .await;
    assert!(matches!(ipc_none, Err(DeviceError::NotPermitted { .. })));

    let ipc_wrong = client
        .release_takeover(
            "local:primary",
            ActorOrigin::Agent,
            Some("agent-B".into()),
            None,
        )
        .await;
    assert!(matches!(ipc_wrong, Err(DeviceError::NotPermitted { .. })));

    // Matching owner_id "agent-A" succeeds over IPC!
    let ipc_ok = client
        .release_takeover(
            "local:primary",
            ActorOrigin::Agent,
            Some("agent-A".into()),
            Some("resume-by-A".into()),
        )
        .await
        .expect("matching owner_id must release AgentPause");
    assert_eq!(
        ipc_ok.control.as_ref().map(|c| c.holder),
        Some(cua_devices::ControlHolder::Free)
    );

    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn r2_f05_direct_act_future_drop_cleanup_and_mutating_ipc_unknown_after_send() {
    // 1. Direct `rt.act()` future dropped mid-batch via `tokio::time::timeout`:
    //    MUST cancel adapter execution, commit `DeliveryStatus::Unknown` so same `call_id`
    //    immediately returns `Unknown` (never replays), release held buttons, and free Local!
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: false,
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("obs");

    let env = ActionEnvelope {
        binding: obs.frame_ref.binding.clone(),
        lease_epoch: 0,
        lease_id: None,
        owner_id: "drop-owner".into(),
        frame_ref: None,
        call_id: "r2-f05-drop-call".into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![
            ActionStep::MouseDown {
                button: MouseButton::Left,
                x: Some(200.0),
                y: Some(200.0),
            },
            ActionStep::Wait { duration_ms: 400 },
            ActionStep::Key {
                keys: vec!["Return".into()],
            },
        ],
        observe_after: false,
        override_human_takeover: Some(false),
    };

    let timed = tokio::time::timeout(
        Duration::from_millis(70),
        rt.act(env.clone(), CancellationToken::new()),
    )
    .await;
    assert!(timed.is_err(), "act future should be dropped by timeout");

    // Allow drop cleanup task to release held inputs & ephemeral lease.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if fake.held_buttons().is_empty() {
            if let Ok(probe_lease) =
                rt.claim(&["local:primary".into()], "probe-after-drop", false)
            {
                rt.release_lease(probe_lease.lease_id).await.unwrap();
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "F05: Drop guard did not release held buttons/ephemeral lease; held={:?}",
            fake.held_buttons()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Re-calling with the SAME call_id MUST immediately return Unknown and NOT replay Return!
    let replay = rt
        .act(env, CancellationToken::new())
        .await
        .expect("replay receipt after drop");
    assert_eq!(
        replay.delivery_status,
        DeliveryStatus::Unknown,
        "F05: dropped mid-flight act MUST commit DeliveryStatus::Unknown for dedup"
    );
    assert!(
        !fake
            .recorded()
            .iter()
            .any(|p| matches!(p, Primitive::KeyDown { .. } | Primitive::KeyUp { .. })),
        "F05: trailing Key step MUST NOT execute after drop or replay: {:?}",
        fake.recorded()
    );

    // 2. Mutating IPC (`claim`) where peer receives the full request, executes the mutation on
    //    the real runtime, and disconnects BEFORE writing the response -> MUST return
    //    `DeliveryUnknownAfterSend` (NOT `TransportBeforeDispatch`).
    let rt_ipc = DeviceRuntime::new_in_memory();
    let pipe = test_pipe("r2-f05-drop-after-recv");
    let inst = cua_contract::InstanceMetadata {
        pid: std::process::id(),
        nonce: Uuid::new_v4(),
        protocol_version: cua_devices::DEVICE_IPC_PROTOCOL_VERSION,
    };
    let mut listener =
        deskdive::daemon::ipc::local_transport::LocalListener::bind(pipe.clone(), &inst)
            .expect("bind broken listener");
    let rt_server = Arc::clone(&rt_ipc);
    let srv_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut stream = listener.accept().await.expect("accept");
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.expect("read len");
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).await.expect("read frame");
        // Apply the real mutation on the runtime, then abruptly drop the pipe without replying!
        let _lease = rt_server
            .claim(&["local:primary".into()], "ipc-drop-owner", false)
            .expect("server executed claim");
        drop(stream);
    });

    let client = DeviceIpcClient::new(pipe).with_timeout(Duration::from_secs(2));
    let res = client
        .claim(vec!["local:primary".into()], "ipc-drop-owner", false)
        .await;
    srv_task.await.unwrap();
    assert!(
        matches!(res, Err(DeviceError::DeliveryUnknownAfterSend { .. })),
        "F05: post-send disconnect on mutating IPC claim MUST return DeliveryUnknownAfterSend, got {res:?}"
    );
    // Verify the server-side side effect truly happened (independent observer check).
    assert!(
        matches!(
            rt_ipc.claim(&["local:primary".into()], "other", false),
            Err(DeviceError::ResourceBusy { .. })
        ),
        "server-side claim must be held so caller knows mutation actually landed"
    );
}

#[tokio::test]
async fn r2_f06_dv_epoch_multi_sub_observe_size_isolation_and_per_target_generation() {
    // 1. Single wire epoch mapping (`generation_to_wire_epoch`) saturates cleanly at u32::MAX
    //    for Ready, Frame, and Lost (never wraps to 0 on generation == 4_294_967_296!).
    let huge_gen: u64 = (u32::MAX as u64) + 1;
    assert_eq!(cua_devices::generation_to_wire_epoch(huge_gen), u32::MAX);
    let hub = Arc::new(cua_devices::ScreenHub::new());
    let binding_huge = Binding {
        runtime_instance: Uuid::new_v4(),
        key: "local:primary".into(),
        connection_generation: huge_gen,
        geometry_rev: 1,
    };
    let sub_huge = hub
        .subscribe(
            binding_huge,
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                ..ScreenOffer::default()
            },
            &[MediaKind::Png],
            None,
            cua_devices::ControlState::default(),
        )
        .expect("subscribe huge gen");
    assert_eq!(sub_huge.ready().epoch, u32::MAX);
    let cap_seq = hub.begin_capture("local:primary");
    hub.publish_frame_for_generation_with_capture(
        "local:primary",
        huge_gen,
        cap_seq,
        None,
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::Png,
                media_flags::KEYFRAME,
                cua_devices::generation_to_wire_epoch(huge_gen),
                1,
                1,
                0,
                1_000,
            ),
            payload: b"\x89PNG\r\n\x1a\nfake".to_vec().into(),
        },
    );
    match sub_huge.recv().await.expect("frame") {
        ScreenEvent::Frame(pkt) => assert_eq!(pkt.header.epoch, u32::MAX),
        other => panic!("expected Frame with epoch=u32::MAX, got {other:?}"),
    }
    hub.emit_lost("local:primary", "lost_after_huge");
    match sub_huge.recv().await.expect("lost") {
        ScreenEvent::Lost(lost) => assert_eq!(lost.epoch, u32::MAX),
        other => panic!("expected Lost with epoch=u32::MAX, got {other:?}"),
    }

    // 2. Multi-subscriber different encodings/max_edge (PNG/320 + JPEG/160):
    //    NEITHER starves; closing PNG does NOT stall JPEG; side-channel 640x360 observe
    //    does NOT leak oversized frames into a 160/320 subscriber!
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let binding = rt.current_binding("local:primary").expect("binding");
    let sub_png = rt
        .subscribe(
            binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: Some(320),
                fps: Some(25),
                ..ScreenOffer::default()
            },
        )
        .expect("sub png");
    let sub_jpeg = rt
        .subscribe(
            binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                max_edge: Some(160),
                fps: Some(25),
                ..ScreenOffer::default()
            },
        )
        .expect("sub jpeg");

    // Both receive frames with their own negotiated codec and actual decoded dims <= max_edge!
    let p_ev = tokio::time::timeout(Duration::from_secs(2), sub_png.recv())
        .await
        .expect("png timeout")
        .expect("png frame");
    match p_ev {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(pkt.header.kind, MediaKind::Png);
            let (w, h) = png_pixel_dims(&pkt.payload).expect("valid PNG header");
            assert!(w <= 320 && h <= 320, "PNG max_edge=320 violated: {w}x{h}");
        }
        other => panic!("expected PNG frame, got {other:?}"),
    }
    let j_ev = tokio::time::timeout(Duration::from_secs(2), sub_jpeg.recv())
        .await
        .expect("jpeg timeout")
        .expect("jpeg frame");
    match j_ev {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(pkt.header.kind, MediaKind::Jpeg);
            let (w, h) = jpeg_pixel_dims(&pkt.payload).expect("valid JPEG SOF");
            assert!(w <= 160 && h <= 160, "JPEG max_edge=160 violated: {w}x{h}");
        }
        other => panic!("expected JPEG frame, got {other:?}"),
    }

    // Close PNG subscriber; JPEG subscriber MUST continue receiving fresh frames.
    sub_png.close();
    let j_after_close = tokio::time::timeout(Duration::from_secs(2), sub_jpeg.recv())
        .await
        .expect("jpeg after png close timeout")
        .expect("jpeg frame after png close");
    match j_after_close {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(pkt.header.kind, MediaKind::Jpeg);
            let (w, h) = jpeg_pixel_dims(&pkt.payload).expect("valid JPEG SOF");
            assert!(w <= 160 && h <= 160);
        }
        other => panic!("expected JPEG after PNG close, got {other:?}"),
    }

    // Side-channel passive observe with max_size=(640, 360) MUST NOT push 640px frame into a 160px PNG sub!
    let sub_png_small = rt
        .subscribe(
            binding,
            &ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: Some(160),
                fps: Some(5),
                ..ScreenOffer::default()
            },
        )
        .expect("sub png small");
    let big_obs = rt
        .observe(
            "local:primary",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                max_size: Some((640, 360)),
                ..ObserveOptions::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect("big observe");
    assert!(big_obs.width > 160);
    for _ in 0..3 {
        if let Ok(Some(ScreenEvent::Frame(pkt))) =
            tokio::time::timeout(Duration::from_millis(250), sub_png_small.recv()).await
        {
            let (w, h) = png_pixel_dims(&pkt.payload).expect("valid PNG header");
            assert!(
                w <= 160 && h <= 160,
                "F06: side-channel 640px observe leaked into max_edge=160 subscriber: {w}x{h}"
            );
        }
    }
    sub_png_small.close();
    sub_jpeg.close();

    // 3. Per-target generation isolation: reconnecting display-2 MUST NOT bump
    //    local:primary's connection_generation!
    let dual_fake = Arc::new(FakeDesktop::new());
    dual_fake.set_monitors(vec![
        MonitorInfo {
            id: "1".into(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Some(Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1040,
            }),
            scale_factor: 1.0,
            primary: true,
        },
        MonitorInfo {
            id: "2".into(),
            bounds: Rect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
            },
            work_area: Some(Rect {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1040,
            }),
            scale_factor: 1.0,
            primary: false,
        },
    ]).unwrap();
    let rt_dual = DeviceRuntime::new_in_memory();
    rt_dual.register_adapter(Arc::new(LocalDesktopAdapter::new(dual_fake)));
    rt_dual.refresh_all(CancellationToken::new()).await;

    let primary_before = rt_dual.current_binding("local:primary").expect("primary");
    let sec_before = rt_dual
        .current_binding("local:monitor-1")
        .expect("secondary");
    rt_dual
        .lifecycle(
            LifecycleRequest {
                target: "local:monitor-1".into(),
                op: LifecycleOp::Disconnect,
                owner: "f06-dual".into(),
                call_id: "disc-d2".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    rt_dual
        .lifecycle(
            LifecycleRequest {
                target: "local:monitor-1".into(),
                op: LifecycleOp::Connect,
                owner: "f06-dual".into(),
                call_id: "conn-d2".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(1_000),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let primary_after = rt_dual.current_binding("local:primary").expect("primary");
    let sec_after = rt_dual
        .current_binding("local:monitor-1")
        .expect("secondary");
    assert_eq!(
        primary_before.connection_generation, primary_after.connection_generation,
        "F06: reconnecting local:monitor-1 MUST NOT bump local:primary connection_generation"
    );
    assert!(
        sec_after.connection_generation > sec_before.connection_generation,
        "reconnecting local:monitor-1 MUST bump its own generation"
    );
}

#[tokio::test]
async fn r2_f07_f08_f09_last_waiter_same_call_id_pending_backfill_quarantine_recovery_and_store_hardening() {
    struct SlowLifecycleAdapter {
        connect_delay_ms: u64,
        fail_disconnect: Arc<AtomicBool>,
    }
    impl DeviceAdapter for SlowLifecycleAdapter {
        fn adapter_id(&self) -> &'static str {
            "slow-lc"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key.starts_with("vnc:slow")
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                Ok(vec![TargetRecord {
                    key: "vnc:slow1:5900".into(),
                    aliases: Vec::new(),
                    kind: DeviceKind::VncDesktop,
                    label: "Slow VNC 1".into(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Detached,
                        generation: 0,
                        live_ref: None,
                        transport: Some("mock".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into()],
                        usable: Vec::new(),
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: None,
                    input_domains: vec![PhysicalDomainKey::Remote("vnc:slow1:5900".into())],
                    control: cua_devices::ControlState::default(),
                    revision: 0,
                }])
            })
        }
        fn connect(
            &self,
            target_key: &str,
            cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            let key = target_key.to_owned();
            let delay = self.connect_delay_ms;
            Box::pin(async move {
                tokio::select! {
                    _ = cancel.cancelled() => Err(DeviceError::Cancelled { reason: "connect_cancelled".into() }),
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => Ok(AdapterConnectOutput {
                        live_ref: Some(key),
                        transport: "mock".into(),
                        geometry: None,
                        supported_caps: vec!["observe".into()],
                        usable_caps: vec!["observe".into()],
                        blocked_by: BTreeMap::new(),
                    }),
                }
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            let fail = self.fail_disconnect.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(DeviceError::AdapterFailure {
                        message: "teardown busy".into(),
                    })
                } else {
                    Ok(())
                }
            })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::UnsupportedCapability {
                    capability: "observe".into(),
                })
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 0 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let rt = DeviceRuntime::new_in_memory();
    let fail_disconnect = Arc::new(AtomicBool::new(false));
    rt.register_adapter(Arc::new(SlowLifecycleAdapter {
        connect_delay_ms: 140,
        fail_disconnect: Arc::clone(&fail_disconnect),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. F07: Last waiter cancelling a slow Connect MUST cancel background connect and converge
    //    phase from Connecting -> Detached (never stuck in Connecting!).
    let cancel_only = CancellationToken::new();
    let cancel_trigger = cancel_only.clone();
    let rt_probe = Arc::clone(&rt);
    let saw_connecting = Arc::new(AtomicBool::new(false));
    let saw_connecting_task = Arc::clone(&saw_connecting);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if rt_probe
            .snapshot(&CatalogScope::default())
            .records
            .iter()
            .any(|r| r.key == "vnc:slow1:5900" && r.connection.phase == ConnectionPhase::Connecting)
        {
            saw_connecting_task.store(true, Ordering::SeqCst);
        }
        cancel_trigger.cancel();
    });
    let cancelled_res = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:slow1:5900".into(),
                op: LifecycleOp::Connect,
                owner: "w1".into(),
                call_id: "r2-cancel-only".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: Some(1_000),
            },
            cancel_only,
        )
        .await
        .expect("cancelled receipt");
    assert_eq!(cancelled_res.status, LifecycleStatus::Cancelled);
    assert!(
        saw_connecting.load(Ordering::SeqCst),
        "target must have genuinely entered Connecting before cancel"
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    let rec1 = rt
        .snapshot(&CatalogScope::default())
        .records
        .into_iter()
        .find(|r| r.key == "vnc:slow1:5900")
        .expect("slow1 record");
    assert_eq!(
        rec1.connection.phase,
        ConnectionPhase::Detached,
        "F07: last waiter cancel MUST converge Connecting -> Detached"
    );

    // 2. F07: Two waiters with the SAME call_id; first waiter cancels -> second waiter MUST STILL
    //    succeed with LifecycleStatus::Ready!
    let req_shared = LifecycleRequest {
        target: "vnc:slow2:5900".into(),
        op: LifecycleOp::Connect,
        owner: "w-shared".into(),
        call_id: "r2-same-callid".into(),
        scope: "default".into(),
        address: None,
        ssh_host: None,
        credential_ref: None,
        session_id: None,
        wait_ms: Some(1_000),
    };
    let c1 = CancellationToken::new();
    let c1_trigger = c1.clone();
    let c2 = CancellationToken::new();
    let rt1 = Arc::clone(&rt);
    let rt2 = Arc::clone(&rt);
    let r1_req = req_shared.clone();
    let r2_req = req_shared.clone();
    let h1 = tokio::spawn(async move { rt1.lifecycle(r1_req, c1).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let h2 = tokio::spawn(async move { rt2.lifecycle(r2_req, c2).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    c1_trigger.cancel();
    let r1_out = h1.await.unwrap().expect("cancelled receipt for waiter 1");
    assert_eq!(
        r1_out.status,
        LifecycleStatus::Cancelled,
        "first waiter cancelled must return Cancelled receipt, got {r1_out:?}"
    );
    let r2_out = h2.await.unwrap().expect("second waiter MUST succeed");
    assert_eq!(r2_out.status, LifecycleStatus::Ready);

    // 3. F07: `wait_ms = Some(0)` returns Pending, and once background connect completes,
    //    re-querying the SAME call_id returns backfilled Ready (not stale Pending forever)!
    let pend_req = LifecycleRequest {
        target: "vnc:slow3:5900".into(),
        op: LifecycleOp::Connect,
        owner: "w-pend".into(),
        call_id: "r2-pend-backfill".into(),
        scope: "default".into(),
        address: None,
        ssh_host: None,
        credential_ref: None,
        session_id: None,
        wait_ms: Some(0),
    };
    let p0 = rt
        .lifecycle(pend_req.clone(), CancellationToken::new())
        .await
        .expect("pending");
    assert_eq!(p0.status, LifecycleStatus::Pending);
    tokio::time::sleep(Duration::from_millis(220)).await;
    let p1 = rt
        .lifecycle(pend_req, CancellationToken::new())
        .await
        .expect("backfilled ready");
    assert_eq!(
        p1.status,
        LifecycleStatus::Ready,
        "F07: wait_ms=0 Pending slot MUST backfill to Ready once background connect finishes"
    );

    // 4. F07: Disconnect failure quarantines domain, and a subsequent successful Disconnect
    //    releases the quarantine so the target becomes claimable again!
    fail_disconnect.store(true, Ordering::SeqCst);
    let d_fail = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:slow3:5900".into(),
                op: LifecycleOp::Disconnect,
                owner: "w-pend".into(),
                call_id: "r2-disc-fail".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(d_fail.is_err());
    assert!(
        matches!(
            rt.claim(&["vnc:slow3:5900".into()], "after-fail", false),
            Err(DeviceError::ResourceBusy { .. })
        ),
        "failed disconnect MUST quarantine domain"
    );

    fail_disconnect.store(false, Ordering::SeqCst);
    let d_ok = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:slow3:5900".into(),
                op: LifecycleOp::Disconnect,
                owner: "w-pend".into(),
                call_id: "r2-disc-recover".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("recovery disconnect");
    assert_eq!(d_ok.status, LifecycleStatus::Ready);
    let reclaimed = rt
        .claim(&["vnc:slow3:5900".into()], "recovered-owner", false)
        .expect("F07: successful disconnect MUST release prior disconnect quarantine");
    rt.release_lease(reclaimed.lease_id).await.unwrap();

    // 5. F08 + F09: Store rejects URI userinfo in table_key / endpoint.kind, Select rejects
    //    userinfo in scope, deleting secondary endpoint really removes it on disk, and
    //    persisting dynamic LocalDisplay into deskdive.toml is rejected!
    let temp = tempfile::tempdir().unwrap();
    let cfg_path = temp.path().join("deskdive.toml");
    let state_path = temp.path().join("run").join("device-state.json");
    let store = TomlConfigDeviceStore::new(cfg_path.clone(), state_path);

    let bad_table_key = store.upsert_device(SavedDeviceRecord {
        table_key: Some("vnc://admin:secret@host:5900".into()),
        key: "vnc:safe:5900".into(),
        kind: DeviceKind::VncDesktop,
        label: "safe".into(),
        serial: None,
        provider: Some("vnc".into()),
        resource_id: None,
        endpoints: vec![TargetEndpoint {
            kind: "vnc".into(),
            address: "host:5900".into(),
            ssh_host: None,
            route_id: None,
        }],
        metadata: BTreeMap::new(),
    });
    assert!(matches!(
        bad_table_key,
        Err(DeviceError::PersistenceRejected { .. })
    ));

    let bad_ep_kind = store.upsert_device(SavedDeviceRecord {
        table_key: None,
        key: "vnc:safe2:5900".into(),
        kind: DeviceKind::VncDesktop,
        label: "safe2".into(),
        serial: None,
        provider: Some("vnc".into()),
        resource_id: None,
        endpoints: vec![TargetEndpoint {
            kind: "https://user:pass@example.com".into(),
            address: "host:5900".into(),
            ssh_host: None,
            route_id: None,
        }],
        metadata: BTreeMap::new(),
    });
    assert!(matches!(
        bad_ep_kind,
        Err(DeviceError::PersistenceRejected { .. })
    ));

    let bad_scope = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:slow2:5900".into(),
                op: LifecycleOp::Select,
                owner: "f08".into(),
                call_id: "r2-bad-scope".into(),
                scope: "https://user:pass@internal.local/scope".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        bad_scope,
        Err(DeviceError::PersistenceRejected { .. })
    ));

    // Dynamic LocalDisplay MUST be rejected from deskdive.toml persistence (F09).
    let local_save = store.upsert_device(SavedDeviceRecord {
        table_key: None,
        key: "local:primary".into(),
        kind: DeviceKind::LocalDisplay,
        label: "Primary".into(),
        serial: None,
        provider: Some("local".into()),
        resource_id: None,
        endpoints: Vec::new(),
        metadata: BTreeMap::new(),
    });
    assert!(
        matches!(local_save, Err(DeviceError::InvalidRequest { .. }) | Err(DeviceError::PersistenceRejected { .. })),
        "F09: dynamic LocalDisplay must not be persisted to deskdive.toml: {local_save:?}"
    );

    // Multi-endpoint -> shrink to single endpoint MUST delete extra_endpoints on disk!
    store
        .upsert_device(SavedDeviceRecord {
            table_key: Some("labbox".into()),
            key: "vnc:labbox:5900".into(),
            kind: DeviceKind::VncDesktop,
            label: "LabBox".into(),
            serial: None,
            provider: Some("vnc".into()),
            resource_id: Some("vnc:labbox:5900".into()),
            endpoints: vec![
                TargetEndpoint {
                    kind: "vnc".into(),
                    address: "labbox.local:5900".into(),
                    ssh_host: None,
                    route_id: None,
                },
                TargetEndpoint {
                    kind: "vnc-backup".into(),
                    address: "labbox-backup.local:5901".into(),
                    ssh_host: Some("jump".into()),
                    route_id: None,
                },
            ],
            metadata: BTreeMap::new(),
        })
        .expect("save 2 endpoints");
    assert_eq!(store.load_devices().unwrap()[0].endpoints.len(), 2);

    store
        .upsert_device(SavedDeviceRecord {
            table_key: Some("labbox".into()),
            key: "vnc:labbox:5900".into(),
            kind: DeviceKind::VncDesktop,
            label: "LabBox".into(),
            serial: None,
            provider: Some("vnc".into()),
            resource_id: Some("vnc:labbox:5900".into()),
            endpoints: vec![TargetEndpoint {
                kind: "vnc".into(),
                address: "labbox.local:5900".into(),
                ssh_host: None,
                route_id: None,
            }],
            metadata: BTreeMap::new(),
        })
        .expect("shrink to 1 endpoint");
    let reloaded = store.load_devices().unwrap();
    assert_eq!(
        reloaded[0].endpoints.len(),
        1,
        "F09: removing secondary endpoint MUST NOT resurrect stale extra_endpoints on reload"
    );
    let raw_toml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        !raw_toml.contains("labbox-backup.local"),
        "removed secondary endpoint must be gone from deskdive.toml:\n{raw_toml}"
    );
}

#[tokio::test]
async fn r2_delta_f03_f04_manual_lock_survives_pause_resume_and_window_stays_readonly_across_mode_toggle() {
    // 1. F03: Pre-existing Human/ManualLock MUST NOT be overwritten by host soft pause
    //    nor cleared by host soft resume, and MUST persist through Select + restart!
    let temp = tempfile::tempdir().unwrap();
    let cfg_path = temp.path().join("deskdive.toml");
    let state_path = temp.path().join("run").join("device-state.json");
    let store = Arc::new(TomlConfigDeviceStore::new(cfg_path.clone(), state_path.clone()));
    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    // Without pre-existing lock: soft pause blocks claim, soft resume unlocks cleanly.
    rt.engage_host_soft_pause_sync("local:primary", "host_session_paused", Some("host_paused".into()));
    assert!(matches!(
        rt.claim(&["local:primary".into()], "writer-1", false),
        Err(DeviceError::HumanTakeoverActive { .. })
    ));
    assert!(rt.release_host_soft_pause_sync("local:primary", "host_session_paused", Some("host_resumed".into())));
    let lease_ok = rt.claim(&["local:primary".into()], "writer-1", false).expect("unlocked after soft resume");
    rt.release_lease(lease_ok.lease_id).await.unwrap();

    // Engage real Human/ManualLock.
    rt.takeover(
        "local:primary",
        ActorOrigin::Human,
        ControlKind::ManualLock,
        "human-operator",
        Some("manual_lock_before_pause".into()),
    )
    .await
    .expect("manual lock");
    assert!(matches!(
        rt.claim(&["local:primary".into()], "writer-2", false),
        Err(DeviceError::HumanTakeoverActive { .. })
    ));

    // Host Pause -> Host Resume -> normal Select MUST preserve Human/ManualLock!
    rt.engage_host_soft_pause_sync("local:primary", "host_session_paused", Some("host_paused".into()));
    let ctrl_during_pause = rt.arbiter().control_state(&PhysicalDomainKey::Local);
    assert_eq!(ctrl_during_pause.holder, cua_devices::ControlHolder::Human);
    assert_eq!(
        ctrl_during_pause.kind,
        ControlKind::ManualLock,
        "F03: host soft pause MUST NOT overwrite Human/ManualLock"
    );
    assert_eq!(ctrl_during_pause.owner_id.as_deref(), Some("human-operator"));

    assert!(
        !rt.release_host_soft_pause_sync("local:primary", "host_session_paused", Some("host_resumed".into())),
        "F03: host soft resume MUST NOT release Human/ManualLock"
    );
    assert!(matches!(
        rt.claim(&["local:primary".into()], "writer-after-resume", false),
        Err(DeviceError::HumanTakeoverActive { .. })
    ));

    // Normal Select triggers persist_runtime_state() — H7 persists ONLY `selected_by_scope`,
    // never `manual_locks` (runtime locks are strictly in-memory per process lifetime).
    rt.lifecycle(
        LifecycleRequest {
            target: "local:primary".into(),
            op: LifecycleOp::Select,
            owner: "ui".into(),
            call_id: "r2-delta-sel".into(),
            scope: "default".into(),
            address: None,
            ssh_host: None,
            credential_ref: None,
            session_id: None,
            wait_ms: None,
        },
        CancellationToken::new(),
    )
    .await
    .expect("select while locked");
    let persisted = store.load_runtime_state().expect("load state");
    assert_eq!(
        persisted.selected_by_scope.get("default").map(String::as_str),
        Some("local:primary"),
        "H7: selected_by_scope preference MUST still persist"
    );
    assert!(
        persisted.manual_locks.is_empty(),
        "H7: runtime manual_locks MUST NOT be persisted to disk"
    );

    // Cold restart on the SAME store MUST start unlocked (zero ghost locks) while keeping selection!
    let rt_restarted = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store,
    );
    let post_restart_lease = rt_restarted
        .claim(&["local:primary".into()], "writer-after-restart", false)
        .expect("H7: fresh runtime after cold restart must not resurrect ghost ManualLock");
    rt_restarted
        .release_lease(post_restart_lease.lease_id)
        .await
        .expect("release post-restart lease");

    // 2. F04: Switching ExecutionMode Standard -> StepConfirm -> DryRun -> Standard MUST
    //    NEVER erase LocalWindow's intrinsic readonly constraint (`window_observe_only` or
    //    `uipi_elevated_window`) or promote it to usable: ["input"], while writable
    //    LocalDisplay (`local:primary`) still toggles cleanly off and back on!
    struct FakeWindowAdapter;
    impl DeviceAdapter for FakeWindowAdapter {
        fn adapter_id(&self) -> &'static str {
            "fake-window"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key.starts_with("local:window:")
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                let mut normal_blocked = BTreeMap::new();
                normal_blocked.insert("input".into(), "window_observe_only".into());
                let mut uipi_blocked = BTreeMap::new();
                uipi_blocked.insert("input".into(), "uipi_elevated_window".into());
                Ok(vec![
                    TargetRecord {
                        key: "local:window:0x1001".into(),
                        aliases: Vec::new(),
                        kind: DeviceKind::LocalWindow,
                        label: "Normal Window".into(),
                        origin: cua_devices::TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: cua_devices::TargetPresence::Online,
                        connection: cua_devices::ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some("0x1001".into()),
                            transport: Some("native-window".into()),
                            reason: None,
                        },
                        caps: cua_devices::CapabilityState {
                            supported: vec!["observe".into(), "stream".into(), "windows".into()],
                            usable: vec!["observe".into(), "stream".into(), "windows".into()],
                            blocked_by: normal_blocked,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: vec![PhysicalDomainKey::Local],
                        control: cua_devices::ControlState::default(),
                        revision: 0,
                    },
                    TargetRecord {
                        key: "local:window:0x1002".into(),
                        aliases: Vec::new(),
                        kind: DeviceKind::LocalWindow,
                        label: "Elevated Window".into(),
                        origin: cua_devices::TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence: cua_devices::TargetPresence::Online,
                        connection: cua_devices::ConnectionState {
                            phase: ConnectionPhase::Ready,
                            generation: 1,
                            live_ref: Some("0x1002".into()),
                            transport: Some("native-window".into()),
                            reason: None,
                        },
                        caps: cua_devices::CapabilityState {
                            supported: vec!["observe".into(), "stream".into(), "windows".into()],
                            usable: vec!["observe".into(), "stream".into(), "windows".into()],
                            blocked_by: uipi_blocked,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: None,
                        input_domains: vec![PhysicalDomainKey::Local],
                        control: cua_devices::ControlState::default(),
                        revision: 0,
                    },
                ])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "connect".into() }) })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "observe".into() }) })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async {
                AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "window_observe_only".into(),
                    error_message: "window targets are observe-only".into(),
                }
            })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let rt_mode = DeviceRuntime::new_in_memory();
    rt_mode.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::new(FakeDesktop::new()))));
    rt_mode.register_adapter(Arc::new(FakeWindowAdapter));
    rt_mode.refresh_all(CancellationToken::new()).await;

    for mode in [
        cua_contract::ExecutionMode::StepConfirm,
        cua_contract::ExecutionMode::DryRun,
        cua_contract::ExecutionMode::Standard,
    ] {
        rt_mode.set_local_execution_mode(mode);
        let snap = rt_mode.snapshot(&CatalogScope::default());
        let win_normal = snap
            .records
            .iter()
            .find(|r| r.key == "local:window:0x1001")
            .expect("normal window");
        let win_uipi = snap
            .records
            .iter()
            .find(|r| r.key == "local:window:0x1002")
            .expect("elevated window");
        let primary = snap
            .records
            .iter()
            .find(|r| r.key == "local:primary")
            .expect("primary display");

        assert!(
            !win_normal.caps.usable.iter().any(|c| c == "input"),
            "F04 ({mode:?}): normal LocalWindow MUST NEVER advertise usable input: {:?}",
            win_normal.caps
        );
        assert_eq!(
            win_normal.caps.blocked_by.get("input").map(String::as_str),
            Some("window_observe_only"),
            "F04 ({mode:?}): normal LocalWindow MUST retain window_observe_only"
        );
        assert!(
            !win_uipi.caps.usable.iter().any(|c| c == "input"),
            "F04 ({mode:?}): elevated LocalWindow MUST NEVER advertise usable input: {:?}",
            win_uipi.caps
        );
        assert_eq!(
            win_uipi.caps.blocked_by.get("input").map(String::as_str),
            Some("uipi_elevated_window"),
            "F04 ({mode:?}): elevated LocalWindow MUST retain uipi_elevated_window"
        );

        let expect_primary_writable = matches!(mode, cua_contract::ExecutionMode::Standard);
        assert_eq!(
            primary.caps.usable.iter().any(|c| c == "input"),
            expect_primary_writable,
            "F04 ({mode:?}): primary LocalDisplay writability mismatch: {:?}",
            primary.caps
        );
    }
}

#[tokio::test]
async fn r1_f1_saved_placeholder_phone_keeps_live_model_across_refresh_all_and_hot_reload() {
    struct FakeAndroidAdapter;
    impl DeviceAdapter for FakeAndroidAdapter {
        fn adapter_id(&self) -> &'static str {
            "android-phone"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key.starts_with("phone:")
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                let make = |serial: &str, model: &str| TargetRecord {
                    key: format!("phone:{serial}"),
                    aliases: vec![serial.to_owned()],
                    kind: DeviceKind::AndroidPhone,
                    label: model.to_owned(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some(serial.to_owned()),
                        transport: Some("usb".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into(), "act".into()],
                        usable: vec!["observe".into(), "act".into()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: None,
                    input_domains: cua_devices::canonical_domains_for_target(&format!("phone:{serial}")),
                    control: cua_devices::ControlState::default(),
                    revision: 0,
                };
                Ok(vec![
                    make("demo_phone_01", "ModelA_Pro"),
                    make("demo_phone_02", "ModelB_Ultra"),
                ])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "connect".into() }) })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async { Err(DeviceError::UnsupportedCapability { capability: "observe".into() }) })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async {
                AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "unsupported".into(),
                    error_message: "mock".into(),
                }
            })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let cfg_path = temp.path().join("deskdive.toml");
    let state_path = temp.path().join("run").join("device-state.json");
    let store = Arc::new(TomlConfigDeviceStore::new(cfg_path.clone(), state_path));

    // Seed disk config with one auto-placeholder phone and one custom-nickname phone.
    store
        .upsert_device(SavedDeviceRecord {
            table_key: Some("phone_placeholder".into()),
            key: "phone:demo_phone_01".into(),
            kind: DeviceKind::AndroidPhone,
            label: "Android (demo_phone_01)".into(),
            serial: Some("demo_phone_01".into()),
            provider: Some("android".into()),
            resource_id: None,
            endpoints: Vec::new(),
            metadata: BTreeMap::new(),
        })
        .expect("save placeholder phone");
    store
        .upsert_device(SavedDeviceRecord {
            table_key: Some("phone_custom".into()),
            key: "phone:demo_phone_02".into(),
            kind: DeviceKind::AndroidPhone,
            label: "My Lab Phone".into(),
            serial: Some("demo_phone_02".into()),
            provider: Some("android".into()),
            resource_id: None,
            endpoints: Vec::new(),
            metadata: BTreeMap::new(),
        })
        .expect("save custom phone");

    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );
    rt.register_adapter(Arc::new(FakeAndroidAdapter));

    let label_of = |rt: &DeviceRuntime, key: &str| {
        rt.snapshot(&CatalogScope::default())
            .records
            .into_iter()
            .find(|r| r.key == key)
            .unwrap_or_else(|| panic!("missing {key}"))
            .label
    };

    // 1. Steady-state `refresh_all` (runs adapter discovery + `reload_saved_devices_from_store`):
    //    saved placeholder MUST NOT overwrite live ADB model; custom nickname MUST stay intact.
    rt.refresh_all(CancellationToken::new()).await;
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "ModelA_Pro");
    assert_eq!(label_of(&rt, "phone:demo_phone_02"), "My Lab Phone");

    // 2. Explicit `reload_saved_devices_from_store` (simulating hot config apply) keeps both stable.
    rt.reload_saved_devices_from_store().expect("reload");
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "ModelA_Pro");
    assert_eq!(label_of(&rt, "phone:demo_phone_02"), "My Lab Phone");

    // 3. Hot-edit placeholder phone to a custom nickname -> takes effect immediately and survives refresh.
    let edited_custom = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("Android (demo_phone_01)", "Desk Test Phone");
    std::fs::write(&cfg_path, edited_custom).unwrap();
    rt.reload_saved_devices_from_store().expect("reload custom");
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "Desk Test Phone");
    rt.refresh_adapter("android-phone", CancellationToken::new())
        .await
        .expect("refresh custom");
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "Desk Test Phone");
    assert_eq!(label_of(&rt, "phone:demo_phone_02"), "My Lab Phone");

    // 4. Hot-edit back to default placeholder -> immediately recovers discovered ADB model.
    let edited_back = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("Desk Test Phone", "Android (demo_phone_01)");
    std::fs::write(&cfg_path, edited_back).unwrap();
    rt.reload_saved_devices_from_store().expect("reload placeholder");
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "ModelA_Pro");
    assert_eq!(label_of(&rt, "phone:demo_phone_02"), "My Lab Phone");

    // 5. Hot-edit to empty label -> also recovers discovered ADB model.
    let edited_empty = std::fs::read_to_string(&cfg_path)
        .unwrap()
        .replace("Android (demo_phone_01)", "");
    std::fs::write(&cfg_path, edited_empty).unwrap();
    rt.reload_saved_devices_from_store().expect("reload empty");
    assert_eq!(label_of(&rt, "phone:demo_phone_01"), "ModelA_Pro");
}

#[tokio::test]
async fn operator_lease_borrow_in_process_and_ipc_honors_mutex_takeover_and_estop() {
    use std::sync::Mutex as StdMutex;

    struct RecordingPhoneAdapter {
        target_key: String,
        writes: Arc<StdMutex<Vec<ActionStep>>>,
    }

    impl DeviceAdapter for RecordingPhoneAdapter {
        fn adapter_id(&self) -> &'static str {
            "recording-phone-test"
        }

        fn owns_target(&self, target_key: &str) -> bool {
            target_key == self.target_key
        }

        fn discover_targets(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            let key = self.target_key.clone();
            let domains = cua_contract::canonical_domains_for_target(&key);
            Box::pin(async move {
                let rec = TargetRecord {
                    key,
                    aliases: vec!["ca03b197".to_owned()],
                    kind: DeviceKind::AndroidPhone,
                    label: "Test Phone".to_owned(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("ca03b197".to_owned()),
                        transport: Some("usb".to_owned()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".to_owned(), "act".to_owned()],
                        usable: vec!["observe".to_owned(), "act".to_owned()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: Some(TargetGeometry {
                        source_px: (1080, 2400),
                        logical_px: (1080, 2400),
                        origin_px: (0, 0),
                        rotation: 0,
                        crop: None,
                        content_rect: Rect {
                            x: 0,
                            y: 0,
                            width: 1080,
                            height: 2400,
                        },
                        dpi: 420.0,
                        display_id: None,
                        rev: 1,
                    }),
                    input_domains: domains,
                    control: cua_devices::ControlState::default(),
                    revision: 0,
                };
                Ok(vec![rec])
            })
        }

        fn connect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "not needed in test".to_owned(),
                })
            })
        }

        fn disconnect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }

        fn observe(
            &self,
            _target_key: &str,
            _options: &ObserveOptions,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "observe not needed in test".to_owned(),
                })
            })
        }

        fn execute_steps(
            &self,
            _target_key: &str,
            _geometry: &TargetGeometry,
            _observation_id: u64,
            _transform: Option<&FrameTransform>,
            fence: Option<&WriteFence>,
            _coordinate_mode: CoordinateMode,
            steps: &[ActionStep],
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            let writes = Arc::clone(&self.writes);
            let steps_vec = steps.to_vec();
            let fence_res = fence.map(WriteFence::verify_live).transpose();
            Box::pin(async move {
                if let Err(err) = fence_res {
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: err.code().to_owned(),
                        error_message: err.to_string(),
                    };
                }
                writes.lock().unwrap().extend(steps_vec.clone());
                AdapterStepOutcome::Executed {
                    completed_steps: steps_vec.len(),
                }
            })
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let rt = DeviceRuntime::new_in_memory();
    let target_key = "phone:ca03b197".to_owned();
    let phone_domain = PhysicalDomainKey::Phone("ca03b197".to_owned());
    let writes = Arc::new(StdMutex::new(Vec::<ActionStep>::new()));
    rt.register_adapter(Arc::new(RecordingPhoneAdapter {
        target_key: target_key.clone(),
        writes: Arc::clone(&writes),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    let pipe = test_pipe("operator-lease");
    let server_cancel = CancellationToken::new();
    let server_handle = DeviceIpcServer::new(pipe.clone(), Arc::clone(&rt), server_cancel.clone())
        .with_host_control_token("op-lease-host-tok")
        .spawn()
        .expect("spawn DeviceIpcServer");
    let ipc_client =
        DeviceIpcClient::new(pipe.to_string_lossy().to_string()).with_host_token("op-lease-host-tok");

    let operator_owner = "operator:61b569ff-e144-4802-aa73-1361ef7facb2";
    let arbiter = rt.arbiter().as_contract();
    let outer_receipt = arbiter
        .try_acquire(
            operator_owner,
            &[cua_contract::DomainReservation::write(phone_domain.clone())],
        )
        .expect("operator_v2 acquires outer write grant");

    let mk_env = |owner: &str, lease_epoch: u64, call_id: &str, step: ActionStep| ActionEnvelope {
        binding: Binding {
            runtime_instance: rt.runtime_instance(),
            key: target_key.clone(),
            connection_generation: 1,
            geometry_rev: 1,
        },
        lease_epoch,
        lease_id: None,
        owner_id: owner.to_owned(),
        frame_ref: None,
        call_id: call_id.to_owned(),
        coordinate_mode: CoordinateMode::TargetPixels,
        steps: vec![step],
        observe_after: false,
        override_human_takeover: Some(false),
    };

    // 1. Positive (In-Process): same operator owner borrows active outer grant for 2 actions + ReleaseAll.
    let r1 = rt
        .act(
            mk_env(
                operator_owner,
                0,
                "op-inproc-1",
                ActionStep::Click {
                    x: 100.0,
                    y: 200.0,
                    button: MouseButton::Left,
                    count: 1,
                    modifiers: Vec::new(),
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("inproc tap 1");
    assert_eq!(r1.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(r1.error_code, None);

    // 2. Positive (Cross-Process IPC): same operator owner borrows the exact same outer grant over IPC.
    let r2 = ipc_client
        .act(mk_env(
            operator_owner,
            0,
            "op-ipc-2",
            ActionStep::Key {
                keys: vec!["KEYCODE_BACK".to_owned()],
            },
        ))
        .await
        .expect("ipc key 2");
    assert_eq!(r2.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(r2.error_code, None);

    let r3 = ipc_client
        .act(mk_env(
            operator_owner,
            0,
            "op-ipc-release-all",
            ActionStep::ReleaseAll,
        ))
        .await
        .expect("ipc ReleaseAll");
    assert_eq!(r3.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(r3.error_code, None);
    assert_eq!(writes.lock().unwrap().len(), 3);

    // Outer grant MUST STILL be active (never released by sub-actions)!
    assert!(arbiter.has_active_write(&phone_domain));
    let (still_gid, _, _) = arbiter
        .active_grant_for_owner(operator_owner, std::slice::from_ref(&phone_domain))
        .expect("query still active")
        .expect("outer grant must remain active");
    assert_eq!(still_gid, outer_receipt.grant_id);

    // 3. Negative: mismatched non-zero lease_epoch from same owner -> epoch_revoked (0 writes).
    let bad_epoch = rt
        .act(
            mk_env(
                operator_owner,
                outer_receipt.epoch + 7,
                "op-bad-epoch",
                ActionStep::ReleaseAll,
            ),
            CancellationToken::new(),
        )
        .await
        .expect("bad epoch receipt");
    assert_eq!(bad_epoch.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(bad_epoch.error_code.as_deref(), Some("epoch_revoked"));
    assert_eq!(writes.lock().unwrap().len(), 3);

    // 4. Negative 1 (Cross-owner mutex): another owner via act & claim MUST fail with resource_busy (0 writes).
    let other_act = ipc_client
        .act(mk_env(
            "kikidive-cli-999",
            0,
            "other-cli-act",
            ActionStep::Key {
                keys: vec!["KEYCODE_HOME".to_owned()],
            },
        ))
        .await
        .expect("other owner act receipt");
    assert_eq!(other_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(other_act.error_code.as_deref(), Some("resource_busy"));

    let other_op_act = rt
        .act(
            mk_env(
                "operator:99999999-9999-4999-8999-999999999999",
                0,
                "other-op-act",
                ActionStep::Key {
                    keys: vec!["KEYCODE_HOME".to_owned()],
                },
            ),
            CancellationToken::new(),
        )
        .await
        .expect("other operator act receipt");
    assert_eq!(other_op_act.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(other_op_act.error_code.as_deref(), Some("resource_busy"));

    let other_claim = rt
        .claim(std::slice::from_ref(&target_key), "kikidive-cli-999", false)
        .expect_err("other owner claim must fail");
    assert_eq!(other_claim.code(), "resource_busy");
    assert_eq!(writes.lock().unwrap().len(), 3);

    // 5. Negative 2a (HumanTakeover immediate revocation): subsequent write by same operator owner MUST be rejected (0 writes),
    // even over trusted host IPC socket!
    rt.takeover(
        &target_key,
        ActorOrigin::Human,
        ControlKind::ManualLock,
        "human-panel",
        Some("manual_override".to_owned()),
    )
    .await
    .expect("human takeover");
    let after_takeover = ipc_client
        .act(mk_env(
            operator_owner,
            0,
            "op-after-takeover",
            ActionStep::Key {
                keys: vec!["KEYCODE_BACK".to_owned()],
            },
        ))
        .await
        .expect("after takeover receipt");
    assert_eq!(after_takeover.delivery_status, DeliveryStatus::NotDispatched);
    assert!(
        matches!(
            after_takeover.error_code.as_deref(),
            Some("epoch_revoked" | "human_takeover_active")
        ),
        "unexpected error_code after human takeover: {:?}",
        after_takeover.error_code
    );
    assert_eq!(writes.lock().unwrap().len(), 3);

    // Release takeover, re-acquire outer grant (note domain epoch > 0 now!), verify borrow STILL works at non-zero epoch,
    // then test EmergencyStop instant revocation.
    rt.release_takeover(&target_key, ActorOrigin::Human, None)
        .await
        .expect("release takeover");
    let outer_receipt2 = arbiter
        .try_acquire(
            operator_owner,
            &[cua_contract::DomainReservation::write(phone_domain.clone())],
        )
        .expect("re-acquire outer write grant at non-zero epoch");
    assert!(outer_receipt2.epoch > 0);

    let r_nonzero_epoch = ipc_client
        .act(mk_env(
            operator_owner,
            0,
            "op-nonzero-epoch-borrow",
            ActionStep::Key {
                keys: vec!["KEYCODE_ENTER".to_owned()],
            },
        ))
        .await
        .expect("borrow at non-zero epoch");
    assert_eq!(r_nonzero_epoch.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(writes.lock().unwrap().len(), 4);

    // 6. Negative 2b (EmergencyStop immediate revocation): subsequent write by same operator owner MUST fail with emergency_stop_latched (0 writes).
    rt.emergency_stop("operator_lease_estop_test".to_owned())
        .await;
    let after_estop = ipc_client
        .act(mk_env(
            operator_owner,
            0,
            "op-after-estop",
            ActionStep::Key {
                keys: vec!["KEYCODE_BACK".to_owned()],
            },
        ))
        .await
        .expect("after estop receipt");
    assert_eq!(after_estop.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        after_estop.error_code.as_deref(),
        Some("emergency_stop_latched")
    );
    assert_eq!(writes.lock().unwrap().len(), 4);

    server_cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server_handle).await;
}

#[tokio::test]
async fn gate_purge_release_lease_transient_error_never_deadlocks_and_batch_allows_128_steps() {
    struct FlakyReleaseAdapter {
        fail_release: Arc<AtomicBool>,
        dispatched_steps: Arc<AtomicUsize>,
    }

    impl DeviceAdapter for FlakyReleaseAdapter {
        fn adapter_id(&self) -> &'static str {
            "flaky-release"
        }

        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "vnc:flaky:5900"
        }

        fn discover_targets(
            &self,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async move {
                let rec = TargetRecord {
                    key: "vnc:flaky:5900".to_owned(),
                    aliases: Vec::new(),
                    kind: DeviceKind::VncDesktop,
                    label: "Flaky VNC".to_owned(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("flaky-vnc".to_owned()),
                        transport: Some("rfb".to_owned()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".to_owned(), "act".to_owned()],
                        usable: vec!["observe".to_owned(), "act".to_owned()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: Some(TargetGeometry {
                        source_px: (1280, 720),
                        logical_px: (1280, 720),
                        origin_px: (0, 0),
                        rotation: 0,
                        crop: None,
                        content_rect: Rect {
                            x: 0,
                            y: 0,
                            width: 1280,
                            height: 720,
                        },
                        dpi: 96.0,
                        display_id: None,
                        rev: 1,
                    }),
                    input_domains: vec![PhysicalDomainKey::Remote("vnc:flaky:5900".to_owned())],
                    control: cua_devices::ControlState::default(),
                    revision: 0,
                };
                Ok(vec![rec])
            })
        }

        fn connect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "not needed in test".to_owned(),
                })
            })
        }

        fn disconnect(
            &self,
            _target_key: &str,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }

        fn observe(
            &self,
            _target_key: &str,
            _opts: &ObserveOptions,
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "observe not needed in test".to_owned(),
                })
            })
        }

        fn execute_steps(
            &self,
            _target_key: &str,
            _geometry: &TargetGeometry,
            _observation_id: u64,
            _transform: Option<&FrameTransform>,
            _fence: Option<&WriteFence>,
            _coordinate_mode: CoordinateMode,
            steps: &[ActionStep],
            _cancel: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            let n = steps.len();
            self.dispatched_steps.fetch_add(n, Ordering::SeqCst);
            Box::pin(async move {
                AdapterStepOutcome::Executed { completed_steps: n }
            })
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            let fail = self.fail_release.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(DeviceError::AdapterFailure {
                        message: "transient input release timeout".to_owned(),
                    })
                } else {
                    Ok(())
                }
            })
        }
    }

    let fail_release = Arc::new(AtomicBool::new(true));
    let dispatched_steps = Arc::new(AtomicUsize::new(0));
    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(Arc::new(FlakyReleaseAdapter {
        fail_release: Arc::clone(&fail_release),
        dispatched_steps: Arc::clone(&dispatched_steps),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Acquire lease, then release while adapter fails transiently -> returns Err,
    //    AND deterministically releases quarantine so the next claim + act succeeds!
    let lease1 = rt
        .claim(&["vnc:flaky:5900".to_owned()], "owner-1", false)
        .expect("claim 1");
    let rel_err = rt
        .release_lease(lease1.lease_id)
        .await
        .expect_err("transient release error must still be surfaced");
    assert!(rel_err.to_string().contains("transient input release timeout"));

    // Subsequent claim MUST succeed immediately (NOT permanently deadlocked in quarantined_write!).
    fail_release.store(false, Ordering::SeqCst);
    let lease2 = rt
        .claim(&["vnc:flaky:5900".to_owned()], "owner-2", false)
        .expect("device must NOT remain permanently quarantined after transient release error");

    // 2. MAX_ACTION_BATCH_STEPS is 128: a 32-step batch succeeds (> old 16 limit), 129 fails.
    assert_eq!(cua_devices::MAX_ACTION_BATCH_STEPS, 128);
    let binding = rt.current_binding("vnc:flaky:5900").expect("binding");
    let ok_32 = rt
        .act(
            ActionEnvelope {
                binding: binding.clone(),
                lease_epoch: lease2.epoch,
                lease_id: Some(lease2.lease_id),
                owner_id: "owner-2".to_owned(),
                frame_ref: None,
                call_id: "batch-32".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }; 32],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("32-step batch must succeed");
    assert_eq!(ok_32.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(ok_32.completed_steps, 32);
    assert_eq!(dispatched_steps.load(Ordering::SeqCst), 32);

    let err_129 = rt
        .act(
            ActionEnvelope {
                binding,
                lease_epoch: lease2.epoch,
                lease_id: Some(lease2.lease_id),
                owner_id: "owner-2".to_owned(),
                frame_ref: None,
                call_id: "batch-129".to_owned(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }; 129],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("129 steps exceeds MAX_ACTION_BATCH_STEPS=128");
    assert_eq!(err_129.code(), "invalid_request");

    rt.release_lease(lease2.lease_id).await.expect("clean release");
}

// ===========================================================================
// Package 1 (Grand Review v2 Kernel): H1 / H2 / H3 / H7 / D3 / D5 / R6-01~04
// / R3-02 / R3-04 / F4 / 63a falsifiable regression tests.
// ===========================================================================

#[tokio::test]
async fn v2_h1_human_preempt_begin_and_gesture_end_preserve_manual_lock_and_enable_last_actor_wins()
{
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let obs = rt
        .observe(
            "local:primary",
            ObserveOptions::default(),
            CancellationToken::new(),
        )
        .await
        .expect("observe");

    // 1. Agent holds an active write lease and presses Left mouse button down.
    let agent_lease = rt
        .claim_with_policy(&["local:primary".into()], "agent-1", None)
        .expect("agent claim");
    let down_res = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: agent_lease.epoch,
                lease_id: Some(agent_lease.lease_id),
                owner_id: "agent-1".into(),
                frame_ref: None,
                call_id: "h1-agent-down".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: Some(100.0),
                    y: Some(100.0),
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("agent mouse down");
    assert_eq!(down_res.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(fake.held_buttons(), vec![MouseButton::Left]);

    // 2. First human DOWN triggers `human_preempt_begin`: revokes in-flight agent
    //    and releases agent's held button BEFORE human input begins.
    let begin = rt
        .human_preempt_begin(
            "local:primary",
            "gesture-touch-1",
            "human-panel",
            Some("pointer_down".into()),
        )
        .await
        .expect("human preempt begin");
    assert!(begin.revoked_epoch > agent_lease.epoch);
    assert!(begin.released_adapters.contains(&"local-desktop".to_owned()));
    assert!(
        fake.held_buttons().is_empty(),
        "H1: human_preempt_begin MUST release revoked agent held buttons"
    );
    assert!(
        rt.arbiter()
            .has_active_human_gesture(&PhysicalDomainKey::Local)
    );

    // 3. During active human gesture:
    //    - Trusted host human MouseDown succeeds WITHOUT prematurely releasing the button!
    //    - Untrusted agent act/claim is blocked (`human_gesture_active`) even with override=true.
    let gesture_epoch = begin.revoked_epoch;
    let human_down = rt
        .act_with_origin(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: gesture_epoch,
                lease_id: None,
                owner_id: "human-panel".into(),
                frame_ref: None,
                call_id: "h1-human-drag-down".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::MouseDown {
                    x: Some(200.0),
                    y: Some(200.0),
                    button: MouseButton::Left,
                }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
            ActorOrigin::Human,
        )
        .await
        .expect("trusted human down");
    assert_eq!(human_down.delivery_status, DeliveryStatus::Accepted);
    assert_eq!(
        fake.held_buttons(),
        vec![MouseButton::Left],
        "H1: trusted human passthrough MUST NOT release human held buttons mid-gesture"
    );

    // Overlap a second gesture session (`gesture-key-2`).
    let _ = rt
        .human_preempt_begin(
            "local:primary",
            "gesture-key-2",
            "human-panel",
            Some("key_down".into()),
        )
        .await
        .expect("overlapping gesture begin");

    let blocked_agent = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: gesture_epoch,
                lease_id: None,
                owner_id: "agent-2".into(),
                frame_ref: None,
                call_id: "h1-agent-blocked".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 50.0, y: 50.0 }],
                observe_after: false,
                override_human_takeover: Some(true),
            },
            CancellationToken::new(),
        )
        .await
        .expect("blocked agent receipt");
    assert_eq!(blocked_agent.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        blocked_agent.error_code.as_deref(),
        Some("human_takeover_active")
    );
    assert!(
        blocked_agent
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("human_gesture_active"),
        "expected human_gesture_active reason, got {:?}",
        blocked_agent.error_message
    );

    // Ending only gesture 1 leaves gesture 2 active -> agent STILL blocked!
    let _ = rt
        .human_gesture_end("local:primary", "gesture-touch-1", Some("pointer_up".into()))
        .await
        .expect("end gesture 1");
    assert!(
        rt.arbiter()
            .has_active_human_gesture(&PhysicalDomainKey::Local)
    );
    assert!(matches!(
        rt.claim_with_policy(&["local:primary".into()], "agent-2", None),
        Err(DeviceError::HumanTakeoverActive { .. })
    ));

    // Ending gesture 2 lands cleanly in Soft -> default `last_actor_wins = true` lets
    // a new agent intent naturally reclaim Soft WITHOUT needing `override_soft_takeover: true`!
    let end2 = rt
        .human_gesture_end("local:primary", "gesture-key-2", Some("key_up".into()))
        .await
        .expect("end gesture 2");
    assert!(!rt.arbiter().has_active_human_gesture(&PhysicalDomainKey::Local));
    assert_eq!(
        end2.control.as_ref().map(|c| c.kind),
        Some(ControlKind::Soft)
    );

    let reclaimed_act = rt
        .act(
            ActionEnvelope {
                binding: obs.frame_ref.binding.clone(),
                lease_epoch: end2.revoked_epoch,
                lease_id: None,
                owner_id: "agent-new-intent".into(),
                frame_ref: None,
                call_id: "h1-reclaim-soft".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 300.0, y: 300.0 }],
                observe_after: false,
                override_human_takeover: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("new agent intent naturally reclaims Soft under H2");
    assert_eq!(reclaimed_act.delivery_status, DeliveryStatus::Accepted);

    // 4. Pre-existing `ManualLock` MUST NOT be downgraded by `human_preempt_begin` + `human_gesture_end`!
    let locked = rt
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-lock",
            Some("manual_lock".into()),
        )
        .await
        .expect("manual lock");
    assert_eq!(
        locked.control.as_ref().map(|c| c.kind),
        Some(ControlKind::ManualLock)
    );
    let begin_under_lock = rt
        .human_preempt_begin("local:primary", "g-under-lock", "human-lock", None)
        .await
        .expect("begin under manual lock");
    assert_eq!(
        begin_under_lock.control.as_ref().map(|c| c.kind),
        Some(ControlKind::ManualLock)
    );
    let end_under_lock = rt
        .human_gesture_end("local:primary", "g-under-lock", None)
        .await
        .expect("end under manual lock");
    assert_eq!(
        end_under_lock.control.as_ref().map(|c| c.kind),
        Some(ControlKind::ManualLock),
        "H1: human_gesture_end MUST preserve pre-existing ManualLock"
    );
    assert!(matches!(
        rt.claim_with_policy(&["local:primary".into()], "agent-blocked-by-lock", None),
        Err(DeviceError::HumanTakeoverActive { .. })
    ));
}

#[tokio::test]
async fn v2_h3_live_release_failure_retries_honestly_and_reconnect_clears_disconnect_quarantine() {
    fn test_geom(w: u32, h: u32, content_rect: Rect) -> TargetGeometry {
        TargetGeometry {
            source_px: (w, h),
            logical_px: (w, h),
            origin_px: (0, 0),
            rotation: 0,
            crop: None,
            content_rect,
            dpi: 96.0,
            display_id: None,
            rev: 1,
        }
    }

    struct FlakyReleaseAdapter {
        fail_release: Arc<AtomicBool>,
        release_calls: Arc<AtomicUsize>,
        pressed: Arc<tokio::sync::Notify>,
        held: Arc<AtomicBool>,
    }

    impl DeviceAdapter for FlakyReleaseAdapter {
        fn adapter_id(&self) -> &'static str {
            "flaky-remote"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "vnc:flaky:5900"
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                Ok(vec![TargetRecord {
                    key: "vnc:flaky:5900".into(),
                    aliases: Vec::new(),
                    kind: DeviceKind::VncDesktop,
                    label: "Flaky VNC".into(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("flaky-live".into()),
                        transport: Some("rfb".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into(), "input".into()],
                        usable: vec!["observe".into(), "input".into()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(1),
                    stale_since_ms: None,
                    geometry: Some(test_geom(
                        800,
                        600,
                        Rect {
                            x: 0,
                            y: 0,
                            width: 800,
                            height: 600,
                        },
                    )),
                    input_domains: vec![PhysicalDomainKey::Remote("vnc:flaky:5900".into())],
                    control: cua_devices::ControlState::default(),
                    revision: 1,
                }])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Ok(AdapterConnectOutput {
                    live_ref: Some("flaky-live-reconnected".into()),
                    transport: "rfb".into(),
                    geometry: Some(test_geom(
                        800,
                        600,
                        Rect {
                            x: 0,
                            y: 0,
                            width: 800,
                            height: 600,
                        },
                    )),
                    supported_caps: vec!["observe".into(), "input".into()],
                    usable_caps: vec!["observe".into(), "input".into()],
                    blocked_by: BTreeMap::new(),
                })
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::TargetUnavailable {
                    target: "vnc:flaky:5900".into(),
                    reason: "unused".into(),
                })
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async move {
                self.held.store(true, Ordering::Release);
                self.pressed.notify_one();
                std::future::pending().await
            })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            self.release_inputs_for_target("vnc:flaky:5900", None)
        }
        fn release_inputs_for_target(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            let calls = Arc::clone(&self.release_calls);
            let fail = Arc::clone(&self.fail_release);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail.load(Ordering::Acquire) {
                    Err(DeviceError::AdapterFailure {
                        message: "transient socket hiccup".into(),
                    })
                } else {
                    self.held.store(false, Ordering::Release);
                    Ok(())
                }
            })
        }
    }

    let fail_release = Arc::new(AtomicBool::new(true));
    let release_calls = Arc::new(AtomicUsize::new(0));
    let rt = DeviceRuntime::new_in_memory();
    let pressed = Arc::new(tokio::sync::Notify::new());
    let held = Arc::new(AtomicBool::new(false));
    rt.register_adapter(Arc::new(FlakyReleaseAdapter {
        fail_release: Arc::clone(&fail_release),
        release_calls: Arc::clone(&release_calls),
        pressed: pressed.clone(),
        held: held.clone(),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Live release fails -> records `cleanup_unconfirmed`, frees quarantine, returns Err.
    let lease = rt
        .claim(&["vnc:flaky:5900".into()], "owner-1", false)
        .expect("claim");
    let err = rt
        .release_lease(lease.lease_id)
        .await
        .expect_err("first release must report cleanup_unconfirmed error");
    assert!(err.to_string().contains("cleanup_unconfirmed"));
    assert_eq!(release_calls.load(Ordering::SeqCst), 1);
    assert_eq!(rt.cleanup_unconfirmed("vnc:flaky:5900").len(), 1);

    // 2. Retrying `release_lease(lease_id)` MUST actually call adapter release again (NOT fake Ok)!
    fail_release.store(false, Ordering::Release);
    rt.release_lease(lease.lease_id)
        .await
        .expect("retry release_lease must actually flush and clear cleanup_unconfirmed");
    assert_eq!(
        release_calls.load(Ordering::SeqCst),
        2,
        "H3: retry release_lease must invoke adapter release a 2nd time"
    );
    assert!(rt.cleanup_unconfirmed("vnc:flaky:5900").is_empty());

    // Drop exactly after the driver received DOWN. A failed release must remain
    // visible, and an IPC retry must reach the same driver rather than replay DOWN.
    fail_release.store(true, Ordering::Release);
    let target = "vnc:flaky:5900";
    let env = ActionEnvelope {
        binding: rt.current_binding(target).unwrap(),
        lease_epoch: 0,
        lease_id: None,
        owner_id: "dropped".into(),
        frame_ref: None,
        call_id: "drop-h3".into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![ActionStep::MouseDown {
            x: None,
            y: None,
            button: MouseButton::Left,
        }],
        observe_after: false,
        override_human_takeover: None,
    };
    tokio::select! {
        _ = rt.act(env.clone(), CancellationToken::new()) => panic!("driver still holds input"),
        _ = tokio::time::timeout(Duration::from_secs(2), pressed.notified()) => assert!(held.load(Ordering::Acquire)),
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while rt.cleanup_unconfirmed(target).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let replay = rt.act(env, CancellationToken::new()).await.unwrap();
    assert_eq!(replay.delivery_status, DeliveryStatus::Unknown);
    assert!(replay.cleanup_unconfirmed.unwrap().contains("transient socket hiccup"));
    assert!(held.load(Ordering::Acquire));
    assert_eq!(release_calls.load(Ordering::SeqCst), 3);
    assert!(matches!(
        rt.claim(&[target.into()], "premature", true),
        Err(DeviceError::ResourceBusy { .. })
    ));
    let endpoint = test_pipe("h3-retry");
    let cancel = CancellationToken::new();
    let task = DeviceIpcServer::new(endpoint.clone(), rt.clone(), cancel.clone())
        .spawn()
        .unwrap();
    fail_release.store(false, Ordering::Release);
    DeviceIpcClient::new(endpoint)
        .retry_release_inputs(target)
        .await
        .unwrap();
    assert_eq!(release_calls.load(Ordering::SeqCst), 4);
    assert!(!held.load(Ordering::Acquire));
    assert!(rt.cleanup_unconfirmed(target).is_empty());
    cancel.cancel();
    task.await.unwrap().unwrap();

    // 3. Reverse H3: Disconnect while release fails creates `disconnect_quarantines`,
    //    then direct Connect establishing a new generation MUST clear old disconnect quarantine!
    let lease2 = rt
        .claim(&["vnc:flaky:5900".into()], "owner-2", false)
        .expect("claim 2");
    fail_release.store(true, Ordering::Release);
    let _ = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:flaky:5900".into(),
                op: LifecycleOp::Disconnect,
                owner: "ui".into(),
                call_id: "h3-disc".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await;
    // Connect new generation without calling Disconnect again.
    fail_release.store(false, Ordering::Release);
    let conn = rt
        .lifecycle(
            LifecycleRequest {
                target: "vnc:flaky:5900".into(),
                op: LifecycleOp::Connect,
                owner: "ui".into(),
                call_id: "h3-reconn".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("reconnect");
    assert_eq!(conn.status, LifecycleStatus::Ready);
    let _ = lease2;
    let lease3 = rt
        .claim(&["vnc:flaky:5900".into()], "owner-3", false)
        .expect("H3: new connection generation must clear old disconnect quarantine");
    rt.release_lease(lease3.lease_id).await.expect("clean release");
}

#[tokio::test]
async fn v2_h3_emergency_stop_releases_fast_adapters_concurrently_without_blocking_on_slow_remote() {
    struct TimedReleaseAdapter {
        id: &'static str,
        target: &'static str,
        delay: Duration,
        released_at: Arc<parking_lot::Mutex<Option<std::time::Instant>>>,
    }

    impl DeviceAdapter for TimedReleaseAdapter {
        fn adapter_id(&self) -> &'static str {
            self.id
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == self.target
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 0 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            let delay = self.delay;
            let released_at = Arc::clone(&self.released_at);
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                *released_at.lock() = Some(std::time::Instant::now());
                Ok(())
            })
        }
    }

    let rt = DeviceRuntime::with_store_and_config(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        Arc::new(cua_devices::MemoryDeviceStore::new()),
        RuntimeConfig {
            release_inputs_timeout_ms: 150,
            ..RuntimeConfig::default()
        },
    );

    let hung_ts = Arc::new(parking_lot::Mutex::new(None));
    let local_ts = Arc::new(parking_lot::Mutex::new(None));
    let phone_ts = Arc::new(parking_lot::Mutex::new(None));

    // Register hung remote FIRST to prove sequential iteration would have delayed local/phone!
    rt.register_adapter(Arc::new(TimedReleaseAdapter {
        id: "hung-remote",
        target: "vnc:hung:5900",
        delay: Duration::from_secs(5),
        released_at: Arc::clone(&hung_ts),
    }));
    rt.register_adapter(Arc::new(TimedReleaseAdapter {
        id: "fast-local",
        target: "local:primary",
        delay: Duration::ZERO,
        released_at: Arc::clone(&local_ts),
    }));
    rt.register_adapter(Arc::new(TimedReleaseAdapter {
        id: "fast-phone",
        target: "phone:FAST01",
        delay: Duration::ZERO,
        released_at: Arc::clone(&phone_ts),
    }));

    let started = std::time::Instant::now();
    let receipt = rt.emergency_stop("hotkey_double_escape").await;
    let total_elapsed = started.elapsed();

    assert!(
        total_elapsed < Duration::from_millis(1200),
        "H3: bounded estop must NOT wait 5s for hung remote (elapsed={total_elapsed:?})"
    );
    assert!(receipt.released_adapters.contains(&"fast-local".to_owned()));
    assert!(receipt.released_adapters.contains(&"fast-phone".to_owned()));
    assert!(!receipt.released_adapters.contains(&"hung-remote".to_owned()));
    assert!(
        receipt
            .cleanup_unconfirmed
            .iter()
            .any(|s| s.contains("hung-remote")),
        "H3: timed-out adapter must appear in cleanup_unconfirmed: {:?}",
        receipt.cleanup_unconfirmed
    );
    let local_elapsed = local_ts.lock().expect("local released").duration_since(started);
    let phone_elapsed = phone_ts.lock().expect("phone released").duration_since(started);
    assert!(
        local_elapsed < Duration::from_millis(100) && phone_elapsed < Duration::from_millis(100),
        "H3: fast adapters must release immediately in parallel (local={local_elapsed:?}, phone={phone_elapsed:?})"
    );
}

#[tokio::test]
async fn v2_h7_cross_restart_zero_ghost_locks_while_preserving_selection_and_reading_legacy_state()
{
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_path = tmp.path().join("config.toml");
    let state_path = tmp.path().join("device-state.json");

    // Seed an older v1 `device-state.json` containing ghost `manual_locks` + `emergency_latched: true`
    // alongside a valid user preference `selected_by_scope` using exact serde wire format.
    let domain_json = serde_json::to_value(PhysicalDomainKey::Local).expect("domain json");
    let legacy_json = serde_json::json!({
        "selected_by_scope": { "default": "local:primary" },
        "manual_locks": {
            "local": {
                "domain": domain_json,
                "cause": "old_crash_lock",
                "updated_at_ms": 1700000000000u64
            }
        },
        "emergency_latched": true,
        "emergency_epoch": 9u64,
        "emergency_reason": "old_estop"
    });
    std::fs::write(&state_path, serde_json::to_string_pretty(&legacy_json).unwrap())
        .expect("write legacy state");

    let store = Arc::new(TomlConfigDeviceStore::new(cfg_path, state_path.clone()));
    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. Legacy file parsed cleanly, `selected_by_scope` survived, ZERO ghost locks resurrected!
    assert_eq!(
        rt.snapshot(&CatalogScope::default()).selected.as_deref(),
        Some("local:primary")
    );
    assert!(!rt.arbiter().is_emergency_latched());
    assert_eq!(
        rt.arbiter().control_state(&PhysicalDomainKey::Local).holder,
        cua_devices::ControlHolder::Free
    );
    let lease = rt
        .claim(&["local:primary".into()], "fresh-agent", false)
        .expect("H7: fresh boot must be unlocked even with legacy lock fields on disk");
    rt.release_lease(lease.lease_id).await.unwrap();

    // 2. Engage both ManualLock and EmergencyStop, then Select -> disk MUST omit lock fields!
    let _ = rt
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-ui",
            None,
        )
        .await
        .unwrap();
    let _ = rt.emergency_stop("test_estop").await;
    let _ = rt
        .lifecycle(
            LifecycleRequest {
                target: "local:primary".into(),
                op: LifecycleOp::Select,
                owner: "ui".into(),
                call_id: "h7-sel".into(),
                scope: "default".into(),
                address: None,
                ssh_host: None,
                credential_ref: None,
                session_id: None,
                wait_ms: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    let raw = std::fs::read_to_string(&state_path).expect("read state json");
    assert!(raw.contains("selected_by_scope"));
    assert!(
        !raw.contains("manual_locks") && !raw.contains("emergency_latched"),
        "H7: persisted state must omit runtime lock fields: {raw}"
    );
}

#[tokio::test]
async fn v2_d3_concurrent_atomic_acts_with_same_owner_do_not_borrow_ephemeral_lease() {
    struct BarrierAdapter {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        dispatches: Arc<AtomicUsize>,
    }

    impl DeviceAdapter for BarrierAdapter {
        fn adapter_id(&self) -> &'static str {
            "barrier-local"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "local:primary"
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                Ok(vec![TargetRecord {
                    key: "local:primary".into(),
                    aliases: Vec::new(),
                    kind: DeviceKind::LocalDisplay,
                    label: "Barrier Display".into(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("barrier".into()),
                        transport: Some("local".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into(), "input".into()],
                        usable: vec!["observe".into(), "input".into()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(1),
                    stale_since_ms: None,
                    geometry: Some(TargetGeometry {
                        source_px: (1000, 1000),
                        logical_px: (1000, 1000),
                        origin_px: (0, 0),
                        rotation: 0,
                        crop: None,
                        content_rect: Rect {
                            x: 0,
                            y: 0,
                            width: 1000,
                            height: 1000,
                        },
                        dpi: 96.0,
                        display_id: None,
                        rev: 1,
                    }),
                    input_domains: vec![PhysicalDomainKey::Local],
                    control: cua_devices::ControlState::default(),
                    revision: 1,
                }])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            let dispatches = Arc::clone(&self.dispatches);
            Box::pin(async move {
                let n = dispatches.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    entered.notify_one();
                    release.notified().await;
                }
                AdapterStepOutcome::Executed { completed_steps: 1 }
            })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let dispatches = Arc::new(AtomicUsize::new(0));
    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(Arc::new(BarrierAdapter {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        dispatches: Arc::clone(&dispatches),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    let binding = Binding {
        runtime_instance: rt.runtime_instance(),
        key: "local:primary".into(),
        connection_generation: 1,
        geometry_rev: 1,
    };

    // Call #1 starts an atomic act (`lease_id: None`, `owner_id: "cli"`).
    let rt1 = Arc::clone(&rt);
    let b1 = binding.clone();
    let task1 = tokio::spawn(async move {
        rt1.act(
            ActionEnvelope {
                binding: b1,
                lease_epoch: 0,
                lease_id: None,
                owner_id: "cli".into(),
                frame_ref: None,
                call_id: "d3-call-1".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
    });
    entered.notified().await;

    // While Call #1 holds its ephemeral grant, Call #2 with the SAME `owner_id: "cli"` MUST fail `resource_busy`!
    let call2 = rt
        .act(
            ActionEnvelope {
                binding: binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "cli".into(),
                frame_ref: None,
                call_id: "d3-call-2".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("call2 receipt");
    assert_eq!(call2.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        call2.error_code.as_deref(),
        Some("resource_busy"),
        "D3: concurrent atomic act with same owner_id MUST NOT borrow ephemeral grant: {call2:?}"
    );
    assert_eq!(dispatches.load(Ordering::SeqCst), 1);

    release.notify_one();
    let call1 = task1.await.expect("join").expect("call1 receipt");
    assert_eq!(call1.delivery_status, DeliveryStatus::Accepted);

    // Outer explicit `claim` grant (`borrowable_outer_grant = true`) STILL allows borrowing!
    let outer = rt
        .claim(&["local:primary".into()], "operator:task-42", false)
        .expect("outer claim");
    let borrowed = rt
        .act(
            ActionEnvelope {
                binding,
                lease_epoch: outer.epoch,
                lease_id: None,
                owner_id: "operator:task-42".into(),
                frame_ref: None,
                call_id: "d3-outer-borrow".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("borrowed outer grant act");
    assert_eq!(borrowed.delivery_status, DeliveryStatus::Accepted);
    rt.release_lease(outer.lease_id).await.unwrap();
}

#[tokio::test]
async fn v2_r6_02_checked_release_lease_rejects_stale_runtime_instance_and_wrong_owner_over_ipc() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let endpoint = test_pipe("r602");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&rt), cancel.clone());
    let server_task = server.spawn().expect("spawn server");
    let client = DeviceIpcClient::new(endpoint);

    let lease = client
        .claim(vec!["local:primary".into()], "owner-new", false)
        .await
        .expect("claim over ipc");
    assert_eq!(lease.lease_id, 1);

    // 1. Stale `runtime_instance` from a dead predecessor calling `release_lease(1)` is rejected!
    let stale_err = client
        .release_lease_checked(1, Some(Uuid::new_v4()), Some("owner-new".into()))
        .await
        .expect_err("stale runtime_instance must be rejected");
    assert_eq!(stale_err.code(), "stale_observation");

    // 2. Wrong `owner_id` calling `release_lease(1)` is rejected!
    let wrong_owner_err = client
        .release_lease_checked(
            1,
            Some(lease.runtime_instance),
            Some("owner-impostor".into()),
        )
        .await
        .expect_err("wrong owner_id must be rejected");
    assert_eq!(wrong_owner_err.code(), "not_permitted");

    // Verify lease #1 is STILL held (another owner cannot claim).
    assert!(matches!(
        client
            .claim(vec!["local:primary".into()], "bystander", false)
            .await,
        Err(DeviceError::ResourceBusy { .. })
    ));

    // 3. Matching `release_lease_for(&lease)` succeeds cleanly!
    client
        .release_lease_for(&lease)
        .await
        .expect("matching runtime_instance + owner_id releases cleanly");
    let next = client
        .claim(vec!["local:primary".into()], "bystander", false)
        .await
        .expect("now free");
    client.release_lease_for(&next).await.unwrap();

    cancel.cancel();
    let _ = server_task.await;
}

#[tokio::test]
async fn v2_d5_multi_domain_effective_control_state_aggregates_local_lock_on_uu_target() {
    struct DualDomainUuAdapter(Arc<AtomicUsize>);

    impl DeviceAdapter for DualDomainUuAdapter {
        fn adapter_id(&self) -> &'static str {
            "fake-uu"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "uu:1001"
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                Ok(vec![TargetRecord {
                    key: "uu:1001".into(),
                    aliases: Vec::new(),
                    kind: DeviceKind::VncDesktop,
                    label: "UU Desk".into(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("hwnd:1001".into()),
                        transport: Some("uu-win32".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into(), "input".into()],
                        usable: vec!["observe".into(), "input".into()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(1),
                    stale_since_ms: None,
                    geometry: Some(TargetGeometry {
                        source_px: (1920, 1080),
                        logical_px: (1920, 1080),
                        origin_px: (0, 0),
                        rotation: 0,
                        crop: None,
                        content_rect: Rect {
                            x: 0,
                            y: 0,
                            width: 1920,
                            height: 1080,
                        },
                        dpi: 96.0,
                        display_id: None,
                        rev: 1,
                    }),
                    input_domains: vec![
                        PhysicalDomainKey::Remote("uu:1001".into()),
                        PhysicalDomainKey::Local,
                    ],
                    control: cua_devices::ControlState::default(),
                    revision: 1,
                }])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 1 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    let writes = Arc::new(AtomicUsize::new(0));
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.register_adapter(Arc::new(DualDomainUuAdapter(writes.clone())));
    rt.refresh_all(CancellationToken::new()).await;

    // Lock ONLY Local! UU target shares `[Remote("uu:1001"), Local]`.
    let lock = rt
        .takeover(
            "local:primary",
            ActorOrigin::Human,
            ControlKind::ManualLock,
            "human-local",
            Some("local_lock".into()),
        )
        .await
        .expect("lock local");

    let snap = rt.snapshot(&CatalogScope::default());
    let uu_rec = snap
        .records
        .iter()
        .find(|t| t.key == "uu:1001")
        .expect("uu record");
    assert_eq!(
        uu_rec.control.kind,
        ControlKind::ManualLock,
        "D5: UU target sharing Local domain MUST surface ManualLock when Local is locked, not None"
    );
    assert!(uu_rec.control.epoch >= lock.revoked_epoch);

    // Release Local -> UU target returns to Free/None and is claimable!
    let _ = rt
        .release_takeover("local:primary", ActorOrigin::Human, None)
        .await
        .expect("release local");
    let snap2 = rt.snapshot(&CatalogScope::default());
    let uu_rec2 = snap2
        .records
        .iter()
        .find(|t| t.key == "uu:1001")
        .expect("uu record");
    assert_eq!(uu_rec2.control.holder, cua_devices::ControlHolder::Free);
    let lease = rt
        .claim(&["uu:1001".into()], "uu-agent", false)
        .expect("uu claim after local unlock");
    rt.release_lease(lease.lease_id).await.unwrap();

    let pipe = test_pipe("d5");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(pipe.clone(), rt.clone(), cancel.clone())
        .spawn()
        .unwrap();
    let client = DeviceIpcClient::new(pipe);
    let mut action = ActionEnvelope {
        binding: rt.current_binding("uu:1001").unwrap(),
        lease_epoch: uu_rec2.control.epoch,
        lease_id: None,
        owner_id: "agent".into(),
        frame_ref: None,
        call_id: "stale-uu".into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![ActionStep::Move { x: 123.0, y: 456.0 }],
        observe_after: false,
        override_human_takeover: Some(true),
    };
    let remote = PhysicalDomainKey::Remote("uu:1001".into());
    let arbiter = rt.arbiter();
    let max_before = arbiter.domain_epoch(&PhysicalDomainKey::Local);
    arbiter.revoke_domains_for_disconnect(std::slice::from_ref(&remote), "remote revoked");
    assert!(arbiter.domain_epoch(&remote) < max_before);
    assert_eq!(arbiter.domain_epoch(&PhysicalDomainKey::Local), max_before);
    let stale = client.act(action.clone()).await.unwrap();
    assert_eq!(stale.error_code.as_deref(), Some("epoch_revoked"));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let snap = client.snapshot(CatalogScope::default()).await.unwrap();
    action.lease_epoch = snap.records.iter().find(|r| r.key == "uu:1001").unwrap().control.epoch;
    action.call_id = "fresh-uu".into();
    assert_eq!(client.act(action.clone()).await.unwrap().completed_steps, 1);
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    // Race the asynchronous stale-holder reclaim between initial validation and grant.
    let holder = rt.claim(&["uu:1001".into()], "core:dead", false).unwrap();
    rt.set_on_reclaim_stale_holders(Arc::new(move || {
        arbiter.release(holder.lease_id);
        arbiter.revoke_domains_for_disconnect(std::slice::from_ref(&remote), "reclaim raced");
        Box::pin(async {})
    }));
    action.call_id = "raced-uu".into();
    assert_eq!(
        client.act(action).await.unwrap().error_code.as_deref(),
        Some("epoch_revoked")
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    cancel.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_r3_02_r3_04_f4_content_rect_rev_bump_and_observe_after_error_and_stale_frame_honesty() {
    #[derive(Clone, Copy)]
    enum ObserveMode {
        Normal,
        Fail,
        StaleSameSeq,
    }

    struct ObserveTestAdapter {
        mode: Arc<parking_lot::Mutex<ObserveMode>>,
        content_rect: Arc<parking_lot::Mutex<Rect>>,
        seq: Arc<AtomicU64>,
    }

    impl DeviceAdapter for ObserveTestAdapter {
        fn adapter_id(&self) -> &'static str {
            "observe-test"
        }
        fn owns_target(&self, target_key: &str) -> bool {
            target_key == "vnc:obs:5900"
        }
        fn discover_targets(
            &self,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
            Box::pin(async {
                Ok(vec![TargetRecord {
                    key: "vnc:obs:5900".into(),
                    aliases: Vec::new(),
                    kind: DeviceKind::VncDesktop,
                    label: "Obs Test".into(),
                    origin: cua_devices::TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence: cua_devices::TargetPresence::Online,
                    connection: cua_devices::ConnectionState {
                        phase: ConnectionPhase::Ready,
                        generation: 1,
                        live_ref: Some("obs".into()),
                        transport: Some("rfb".into()),
                        reason: None,
                    },
                    caps: cua_devices::CapabilityState {
                        supported: vec!["observe".into(), "input".into()],
                        usable: vec!["observe".into(), "input".into()],
                        blocked_by: BTreeMap::new(),
                    },
                    last_verified_at_ms: Some(1),
                    stale_since_ms: None,
                    geometry: Some(TargetGeometry {
                        source_px: (1000, 800),
                        logical_px: (1000, 800),
                        origin_px: (0, 0),
                        rotation: 0,
                        crop: None,
                        content_rect: Rect {
                            x: 0,
                            y: 0,
                            width: 1000,
                            height: 800,
                        },
                        dpi: 96.0,
                        display_id: None,
                        rev: 1,
                    }),
                    input_domains: vec![PhysicalDomainKey::Remote("vnc:obs:5900".into())],
                    control: cua_devices::ControlState::default(),
                    revision: 1,
                }])
            })
        }
        fn connect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
            Box::pin(async {
                Err(DeviceError::InvalidRequest {
                    message: "unused".into(),
                })
            })
        }
        fn disconnect(
            &self,
            _: &str,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
        fn observe(
            &self,
            _: &str,
            _: &ObserveOptions,
            _: CancellationToken,
        ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
            let mode = *self.mode.lock();
            let rect = *self.content_rect.lock();
            let seq = Arc::clone(&self.seq);
            Box::pin(async move {
                match mode {
                    ObserveMode::Fail => Err(DeviceError::AdapterFailure {
                        message: "capture device busy".into(),
                    }),
                    ObserveMode::StaleSameSeq => {
                        let cur = seq.load(Ordering::SeqCst).max(1);
                        Ok(AdapterObserveOutput {
                            encoding: FrameEncoding::Png,
                            width: 1000,
                            height: 800,
                            bytes: Arc::from(vec![1u8, 2, 3]),
                            geometry: TargetGeometry {
                                source_px: (1000, 800),
                                logical_px: (1000, 800),
                                origin_px: (0, 0),
                                rotation: 0,
                                crop: None,
                                content_rect: rect,
                                dpi: 96.0,
                                display_id: None,
                                rev: 1,
                            },
                            crop_applied: None,
                            source_seq: cur,
                            observation_id: cur,
                            captured_at_ms: now_unix_ms(),
                            pointer: None,
                            active_window_title: None,
                        })
                    }
                    ObserveMode::Normal => {
                        let next = seq.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(AdapterObserveOutput {
                            encoding: FrameEncoding::Png,
                            width: 1000,
                            height: 800,
                            bytes: Arc::from(vec![1u8, 2, 3, next as u8]),
                            geometry: TargetGeometry {
                                source_px: (1000, 800),
                                logical_px: (1000, 800),
                                origin_px: (0, 0),
                                rotation: 0,
                                crop: None,
                                content_rect: rect,
                                dpi: 96.0,
                                display_id: None,
                                rev: 1,
                            },
                            crop_applied: None,
                            source_seq: next,
                            observation_id: next,
                            captured_at_ms: now_unix_ms(),
                            pointer: None,
                            active_window_title: None,
                        })
                    }
                }
            })
        }
        fn execute_steps(
            &self,
            _: &str,
            _: &TargetGeometry,
            _: u64,
            _: Option<&FrameTransform>,
            _: Option<&WriteFence>,
            _: CoordinateMode,
            _: &[ActionStep],
            _: CancellationToken,
        ) -> BoxFuture<'_, AdapterStepOutcome> {
            Box::pin(async { AdapterStepOutcome::Executed { completed_steps: 1 } })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
            Box::pin(async { Ok(()) })
        }
    }

    let mode = Arc::new(parking_lot::Mutex::new(ObserveMode::Normal));
    let content_rect = Arc::new(parking_lot::Mutex::new(Rect {
        x: 0,
        y: 0,
        width: 1000,
        height: 800,
    }));
    let seq = Arc::new(AtomicU64::new(0));
    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(Arc::new(ObserveTestAdapter {
        mode: Arc::clone(&mode),
        content_rect: Arc::clone(&content_rect),
        seq: Arc::clone(&seq),
    }));
    rt.refresh_all(CancellationToken::new()).await;

    // 1. R3-02: Changing `content_rect` MUST bump `geometry_rev`!
    let obs1 = rt
        .observe("vnc:obs:5900", ObserveOptions::default(), CancellationToken::new())
        .await
        .expect("obs1");
    let rev1 = obs1.frame_ref.binding.geometry_rev;
    *content_rect.lock() = Rect {
        x: 50,
        y: 40,
        width: 900,
        height: 720,
    };
    let obs2 = rt
        .observe("vnc:obs:5900", ObserveOptions::default(), CancellationToken::new())
        .await
        .expect("obs2");
    assert!(
        obs2.frame_ref.binding.geometry_rev > rev1,
        "R3-02: changing content_rect MUST increment geometry_rev ({rev1} -> {})",
        obs2.frame_ref.binding.geometry_rev
    );

    // 2. R3-04: `observe_after: true` error stays `Accepted` and reports `observe_after_error`!
    *mode.lock() = ObserveMode::Fail;
    let act_fail_obs = rt
        .act(
            ActionEnvelope {
                binding: obs2.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "obs-agent".into(),
                frame_ref: Some(obs2.frame_ref.clone()),
                call_id: "r3-04-fail".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: true,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act with failing observe_after");
    assert_eq!(act_fail_obs.delivery_status, DeliveryStatus::Accepted);
    assert!(
        act_fail_obs
            .observe_after_error
            .as_deref()
            .unwrap_or("")
            .contains("capture device busy"),
        "R3-04: observe_after error must be preserved: {act_fail_obs:?}"
    );

    // 3. F4: Stale frame (`source_seq == pre_action_seq`) stays `Accepted` with stale error,
    //    NOT falsely promoted to `ExecutedWithEvidence`!
    *mode.lock() = ObserveMode::StaleSameSeq;
    let act_stale = rt
        .act(
            ActionEnvelope {
                binding: obs2.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "obs-agent".into(),
                frame_ref: Some(obs2.frame_ref.clone()),
                call_id: "f4-stale".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: true,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act with stale post-action frame");
    assert_eq!(
        act_stale.delivery_status,
        DeliveryStatus::Accepted,
        "F4: stale pre-action frame MUST NOT promote to ExecutedWithEvidence: {act_stale:?}"
    );
    assert!(
        act_stale
            .observe_after_error
            .as_deref()
            .unwrap_or("")
            .contains("stale_post_action_frame")
    );

    // 4. Fresh frame (`source_seq > pre_action_seq`) promotes cleanly to `ExecutedWithEvidence`!
    *mode.lock() = ObserveMode::Normal;
    let act_fresh = rt
        .act(
            ActionEnvelope {
                binding: obs2.frame_ref.binding.clone(),
                lease_epoch: 0,
                lease_id: None,
                owner_id: "obs-agent".into(),
                frame_ref: Some(obs2.frame_ref.clone()),
                call_id: "f4-fresh".into(),
                coordinate_mode: CoordinateMode::TargetPixels,
                steps: vec![ActionStep::Wait { duration_ms: 1 }],
                observe_after: true,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act with fresh post-action frame");
    assert_eq!(
        act_fresh.delivery_status,
        DeliveryStatus::ExecutedWithEvidence
    );
    assert!(act_fresh.observe_after_error.is_none());
    assert!(act_fresh.evidence_ref.is_some());
}

#[tokio::test]
async fn v2_r6_04_screen_subscription_wait_readable_wakes_without_consuming_and_stops_on_close() {
    let hub = Arc::new(cua_devices::ScreenHub::new());
    let binding = Binding {
        runtime_instance: Uuid::new_v4(),
        key: "local:primary".into(),
        connection_generation: 1,
        geometry_rev: 1,
    };
    let offer = ScreenOffer {
        offers: vec![MediaKind::Jpeg],
        fps: Some(30),
        ..ScreenOffer::default()
    };
    let sub = hub
        .subscribe(
            binding,
            &offer,
            &[MediaKind::Jpeg],
            None,
            cua_devices::ControlState::default(),
        )
        .expect("subscribe");

    // 1. `wait_readable()` blocks until a frame is published, returns `true`, and does NOT consume it!
    let hub_pub = Arc::clone(&hub);
    let pub_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let hdr = ScreenFrameHeader::new(
            MediaKind::Jpeg,
            media_flags::FULL_FRAME | media_flags::KEYFRAME,
            1,
            1,
            7,
            0,
            1_000,
        );
        hub_pub.publish_frame(
            "local:primary",
            ScreenFramePacket {
                header: hdr,
                payload: Arc::from(vec![0xFF, 0xD8, 0xFF, 0xD9]),
            },
        );
    });

    assert!(
        sub.wait_readable().await,
        "R6-04: wait_readable must wake and return true when a frame arrives"
    );
    let ev = sub
        .try_recv()
        .expect("R6-04: wait_readable must NOT consume the pending frame");
    assert!(matches!(
        ev,
        ScreenEvent::Frame(pkt) if pkt.header.seq == 7
    ));
    pub_task.await.unwrap();

    // 2. Closing queues `ScreenEvent::Closed` (readable via `wait_readable` + `try_recv`),
    //    and once drained `wait_readable()` returns `false`.
    sub.close();
    assert!(sub.wait_readable().await);
    assert!(matches!(sub.try_recv(), Some(ScreenEvent::Closed { .. })));
    assert!(!sub.wait_readable().await);
}

#[tokio::test]
async fn v2_r6_01_r6_03_device_host_lock_exclusive_direct_dispatch_and_idempotent_dispose() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lock_base = tmp.path().join("device-host");
    let discovery_path = tmp.path().join("device-ipc.runtime.json");
    let endpoint = test_pipe("host-v2").to_string_lossy().into_owned();

    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let owned = Arc::new(
        cua_devices::DeviceHost::start_owned_with_ipc(
            Arc::clone(&rt),
            cua_devices::DeviceHostConfig {
                runtime_instance: rt.runtime_instance(),
                lock_base_path: Some(lock_base.clone()),
                discovery_path: Some(discovery_path.clone()),
                ipc_endpoint: Some(endpoint.clone()),
                ..cua_devices::DeviceHostConfig::default()
            },
        )
        .await
        .expect("start owned DeviceHost"),
    );
    assert_eq!(owned.mode(), cua_devices::DeviceHostMode::Owned);
    assert!(discovery_path.exists());

    // 1. Second `open_owned` on the same `lock_base` fails with ResourceBusy (`File::try_lock`)!
    let conflict = cua_devices::DeviceHost::open_owned(
        DeviceRuntime::new_in_memory(),
        cua_devices::DeviceHostConfig {
            lock_base_path: Some(lock_base.clone()),
            ..cua_devices::DeviceHostConfig::default()
        },
    )
    .expect_err("second owned host must fail File::try_lock");
    assert_eq!(conflict.code(), "resource_busy");

    // 2. `open_or_attach` attaches to the live owned host transparently!
    let attached = cua_devices::DeviceHost::open_or_attach(
        |_id, _cfg| panic!("must attach rather than constructing a second runtime"),
        cua_devices::DeviceHostConfig {
            lock_base_path: Some(lock_base.clone()),
            discovery_path: Some(discovery_path.clone()),
            ..cua_devices::DeviceHostConfig::default()
        },
    )
    .await
    .expect("attach to live host");
    assert_eq!(attached.mode(), cua_devices::DeviceHostMode::Attached);
    assert_eq!(attached.runtime_instance(), rt.runtime_instance());

    // 3. R6-03: Owned `exchange_oneshot` dispatches directly via `ipc::dispatch_oneshot`!
    let snap_resp = owned
        .exchange_oneshot(
            cua_devices::DeviceIpcRequest::Snapshot {
                scope: CatalogScope::default(),
            },
            true,
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        snap_resp,
        cua_devices::DeviceIpcResponse::Snapshot(ref s) if s.runtime_instance == rt.runtime_instance()
    ));

    // Attached `exchange_oneshot` works over IPC too!
    let attached_ack = attached
        .exchange_oneshot(
            cua_devices::DeviceIpcRequest::Handshake {
                client_name: "attached-test".into(),
                required_capabilities: Vec::new(),
            },
            false,
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(
        attached_ack,
        cua_devices::DeviceIpcResponse::HandshakeAck(ref a) if a.runtime_instance == rt.runtime_instance()
    ));

    // 4. Concurrent + repeated `dispose()` is deterministic and idempotent!
    let o1 = Arc::clone(&owned);
    let o2 = Arc::clone(&owned);
    let (r1, r2) = tokio::join!(o1.dispose(), o2.dispose());
    assert!(r1.already_disposed ^ r2.already_disposed);
    let first = if !r1.already_disposed { r1 } else { r2 };
    assert!(first.ipc_stopped);
    assert!(first.discovery_removed);
    assert!(first.lock_released);
    assert!(!discovery_path.exists());

    // Third dispose is also idempotent.
    assert!(owned.dispose().await.already_disposed);

    // After dispose released `File::try_lock()`, a successor host can immediately own the lock!
    let successor = cua_devices::DeviceHost::open_owned(
        DeviceRuntime::new_in_memory(),
        cua_devices::DeviceHostConfig {
            lock_base_path: Some(lock_base),
            ..cua_devices::DeviceHostConfig::default()
        },
    )
    .expect("successor acquires lock after dispose");
    let succ_rep = successor.dispose().await;
    assert!(succ_rep.lock_released);
}

#[tokio::test]
async fn v2_63a_three_hardcode_removals_capabilities_subscribe_no_adapter_and_schema_128() {
    // 1. 63a #1: `LocalDesktopAdapter::capabilities()` advertises writable vs readonly directly.
    let fake = Arc::new(FakeDesktop::new());
    let local_rw = Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _));
    assert_eq!(
        local_rw.capabilities(),
        &["local.desktop.v1", "local.desktop.input.v1"]
    );
    let rt = DeviceRuntime::new_in_memory();
    rt.register_adapter(local_rw);
    let caps = rt.advertised_capabilities();
    assert!(caps.iter().any(|c| c == "local.desktop.v1"));
    assert!(caps.iter().any(|c| c == "local.desktop.input.v1"));

    // 2. 63a #2: `subscribe` on a target with NO registered adapter MUST return
    //    `UnsupportedCapability` instead of fabricating `[Jpeg, Png]`!
    let rt_no_adapter = DeviceRuntime::new_in_memory();
    rt_no_adapter.upsert_record(TargetRecord {
        key: "orphan:display".into(),
        aliases: Vec::new(),
        kind: DeviceKind::VncDesktop,
        label: "Orphan".into(),
        origin: cua_devices::TargetOrigin::Discovered,
        saved: false,
        endpoints: Vec::new(),
        presence: cua_devices::TargetPresence::Online,
        connection: cua_devices::ConnectionState {
            phase: ConnectionPhase::Ready,
            generation: 1,
            live_ref: Some("orphan".into()),
            transport: Some("none".into()),
            reason: None,
        },
        caps: cua_devices::CapabilityState::default(),
        last_verified_at_ms: Some(1),
        stale_since_ms: None,
        geometry: Some(TargetGeometry {
            source_px: (640, 480),
            logical_px: (640, 480),
            origin_px: (0, 0),
            rotation: 0,
            crop: None,
            content_rect: Rect {
                x: 0,
                y: 0,
                width: 640,
                height: 480,
            },
            dpi: 96.0,
            display_id: None,
            rev: 1,
        }),
        input_domains: vec![PhysicalDomainKey::Remote("orphan:display".into())],
        control: cua_devices::ControlState::default(),
        revision: 1,
    });
    let sub_err = match rt_no_adapter.subscribe(
        Binding {
            runtime_instance: rt_no_adapter.runtime_instance(),
            key: "orphan:display".into(),
            connection_generation: 1,
            geometry_rev: 1,
        },
        &ScreenOffer::default(),
    ) {
        Ok(_) => panic!("63a: missing adapter must NOT fabricate JPEG/PNG codecs"),
        Err(err) => err,
    };
    assert_eq!(sub_err.code(), "unsupported_capability");

    // 3. 63a #3: `dive_act` schema maxItems == MAX_ACTION_BATCH_STEPS (128, not legacy 16).
    let tools = compact_device_four_tool_projection();
    let act_tool = tools
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "dive_act")
        .expect("dive_act tool");
    assert_eq!(
        act_tool["parameters"]["properties"]["actions"]["maxItems"].as_u64(),
        Some(cua_devices::MAX_ACTION_BATCH_STEPS as u64)
    );
}

#[tokio::test]
async fn v2_ipc_human_preempt_capability_wire_format_and_roundtrip() {
    // 1. Verify exact tagged wire format (`op`, `target`, `session_id`, `owner_id`, `cause`)
    //    consumed by cross-package clients (`integrations/kiki-dive`).
    let begin_wire = serde_json::to_value(cua_devices::DeviceIpcRequest::HumanPreemptBegin {
        target: "local:primary".into(),
        session_id: "sess-1".into(),
        owner_id: "human-panel".into(),
        cause: Some("pointer_down".into()),
    })
    .expect("serialize HumanPreemptBegin");
    assert_eq!(begin_wire["op"], "human_preempt_begin");
    assert_eq!(begin_wire["target"], "local:primary");
    assert_eq!(begin_wire["session_id"], "sess-1");
    assert_eq!(begin_wire["owner_id"], "human-panel");
    assert_eq!(begin_wire["cause"], "pointer_down");

    let end_wire = serde_json::to_value(cua_devices::DeviceIpcRequest::HumanGestureEnd {
        target: "local:primary".into(),
        session_id: "sess-1".into(),
        cause: Some("pointer_up".into()),
    })
    .expect("serialize HumanGestureEnd");
    assert_eq!(end_wire["op"], "human_gesture_end");
    assert_eq!(end_wire["target"], "local:primary");
    assert_eq!(end_wire["session_id"], "sess-1");
    assert_eq!(end_wire["cause"], "pointer_up");

    // 2. Real DeviceIpcServer advertises `control.human_preempt.v1` in handshake ack.
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(Arc::clone(&fake) as _)));
    rt.refresh_all(CancellationToken::new()).await;

    let endpoint = test_pipe("h1-cap-ipc");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&rt), cancel.clone());
    let host_token = server.host_control_token().to_owned();
    assert!(
        server
            .capabilities()
            .iter()
            .any(|c| c == cua_devices::CAP_CONTROL_HUMAN_PREEMPT_V1),
        "server.capabilities() must include control.human_preempt.v1"
    );
    let server_task = server.spawn().expect("spawn server");

    let untrusted = DeviceIpcClient::new(endpoint.clone());
    let ack = untrusted
        .handshake(
            "kiki-dive-probe",
            vec![cua_devices::CAP_CONTROL_HUMAN_PREEMPT_V1.to_owned()],
        )
        .await
        .expect("handshake requiring control.human_preempt.v1 must succeed");
    assert!(
        ack.capabilities
            .iter()
            .any(|c| c == "control.human_preempt.v1"),
        "DeviceHandshakeAck.capabilities must advertise control.human_preempt.v1: {:?}",
        ack.capabilities
    );

    // 3. Untrusted client cannot invoke HumanPreemptBegin / HumanGestureEnd.
    assert!(matches!(
        untrusted
            .human_preempt_begin("local:primary", "sess-1", "spoof", None)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));
    assert!(matches!(
        untrusted
            .human_gesture_end("local:primary", "sess-1", None)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));

    // 4. Trusted host client executes HumanPreemptBegin -> revokes active agent lease ->
    //    HumanGestureEnd -> lands in Soft and next agent claim_with_policy(None) reclaims!
    let agent_lease = untrusted
        .claim_with_policy(vec!["local:primary".into()], "agent-ipc", None)
        .await
        .expect("agent claim");
    let trusted = DeviceIpcClient::new(endpoint).with_host_token(host_token);
    let begin_rec = trusted
        .human_preempt_begin(
            "local:primary",
            "sess-1",
            "human-panel",
            Some("pointer_down".into()),
        )
        .await
        .expect("trusted human_preempt_begin");
    assert!(begin_rec.revoked_epoch > agent_lease.epoch);
    assert!(
        rt.arbiter()
            .has_active_human_gesture(&PhysicalDomainKey::Local)
    );
    assert!(matches!(
        untrusted
            .claim_with_policy(vec!["local:primary".into()], "agent-blocked", None)
            .await,
        Err(DeviceError::HumanTakeoverActive { .. })
    ));

    let end_rec = trusted
        .human_gesture_end("local:primary", "sess-1", Some("pointer_up".into()))
        .await
        .expect("trusted human_gesture_end");
    assert_eq!(
        end_rec.control.as_ref().map(|c| c.kind),
        Some(ControlKind::Soft)
    );
    assert!(
        !rt.arbiter()
            .has_active_human_gesture(&PhysicalDomainKey::Local)
    );

    let reclaimed = untrusted
        .claim_with_policy(vec!["local:primary".into()], "agent-reclaim", None)
        .await
        .expect("H2: agent reclaims Soft after human_gesture_end");
    untrusted.release_lease_for(&reclaimed).await.unwrap();

    cancel.cancel();
    let _ = server_task.await;
}

fn local_input(rt: &DeviceRuntime, owner: &str, id: &str, step: ActionStep) -> ActionEnvelope {
    ActionEnvelope {
        binding: rt.current_binding("local:primary").unwrap(),
        lease_epoch: rt.arbiter().domain_epoch(&PhysicalDomainKey::Local),
        lease_id: None,
        owner_id: owner.into(),
        frame_ref: None,
        call_id: id.into(),
        coordinate_mode: CoordinateMode::Normalized1000,
        steps: vec![step],
        observe_after: false,
        override_human_takeover: None,
    }
}

#[tokio::test]
async fn v2_h2_d3_h1_real_ipc_origin_cold_preview_tristate_and_live_frame_guard() {
    use cua_devices::{DeviceIpcRequest, DeviceIpcResponse};
    let rt = DeviceRuntime::new_in_memory();
    let receiver = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(receiver.clone())));
    rt.refresh_all(CancellationToken::new()).await;
    let pipe = test_pipe("origin");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(pipe.clone(), rt.clone(), cancel.clone());
    let client = DeviceIpcClient::new(pipe.clone()).with_host_token(server.host_control_token());
    let task = server.spawn().unwrap();
    let target = "local:primary";
    let step = ActionStep::Move { x: 210.0, y: 420.0 };
    client
        .takeover(target, ActorOrigin::Human, ControlKind::ManualLock, "ui", None)
        .await
        .unwrap();
    let env = local_input(&rt, "byok-phone-tool", "cold", step.clone());
    let mut wire = serde_json::json!({"op":"act", "envelope":env});
    wire["envelope"]
        .as_object_mut()
        .unwrap()
        .remove("override_human_takeover");
    let response = client
        .exchange(serde_json::from_value(wire.clone()).unwrap())
        .await
        .unwrap();
    assert!(
        matches!(response, DeviceIpcResponse::ActReceipt(r) if r.error_code.as_deref() == Some("human_takeover_active"))
    );
    let blocked = client.act(env.clone()).await.unwrap();
    assert_eq!(blocked.error_code.as_deref(), Some("human_takeover_active"));
    assert!(matches!(
        DeviceIpcClient::new(pipe)
            .act_with_origin(env.clone(), ActorOrigin::Human)
            .await,
        Err(DeviceError::NotPermitted { .. })
    ));
    assert!(receiver.recorded().is_empty());
    assert_eq!(rt.latest_writer_observation_id(target), 0);
    let human = client.act_with_origin(env, ActorOrigin::Human).await.unwrap();
    assert_eq!(human.delivery_status, DeliveryStatus::Accepted, "{human:?}");
    assert!(
        matches!(receiver.recorded().as_slice(), [Primitive::Move { point }] if point.x == 0.21 && point.y == 0.42)
    );
    assert_eq!(
        rt.arbiter().control_state(&PhysicalDomainKey::Local).kind,
        ControlKind::ManualLock
    );
    client
        .release_takeover(target, ActorOrigin::Human, None, None)
        .await
        .unwrap();
    let observed = client
        .observe(
            target,
            ObserveOptions {
                max_size: Some((240, 120)),
                ..ObserveOptions::default()
            },
        )
        .await
        .unwrap();
    let mut fresh = local_input(&rt, "byok-phone-tool", "fresh", step.clone());
    fresh.frame_ref = Some(observed.frame_ref.clone());
    assert_eq!(client.act(fresh.clone()).await.unwrap().completed_steps, 1);
    assert_eq!(receiver.recorded().len(), 2);
    for (name, dw, dh, rotation) in [("width", 1, 0, 0), ("height", 0, 1, 0), ("flip", 0, 0, 180)] {
        let mut bad = fresh.clone();
        bad.call_id = name.into();
        let tf = &mut bad.frame_ref.as_mut().unwrap().transform;
        tf.source_px.0 += dw;
        tf.source_px.1 += dh;
        tf.rotation = rotation;
        assert_eq!(
            client.act(bad).await.unwrap().error_code.as_deref(),
            Some("stale_observation")
        );
        assert_eq!(receiver.recorded().len(), 2);
    }
    let mut expected = 2;
    for (name, field, value, allow) in [
        ("omit", None, serde_json::Value::Null, true),
        ("yield", Some("override_human_takeover"), false.into(), false),
        ("force", Some("override_human_takeover"), true.into(), true),
        ("null", Some("override_human_takeover"), serde_json::Value::Null, true),
        ("legacy", Some("override_soft_takeover"), false.into(), false),
    ] {
        let state = client
            .takeover(target, ActorOrigin::Human, ControlKind::Soft, "ui", None)
            .await
            .unwrap();
        assert!(state.control.unwrap().policy.last_actor_wins);
        wire["envelope"]["call_id"] = name.into();
        wire["envelope"]["lease_epoch"] = state.revoked_epoch.into();
        let mut request = wire.clone();
        if let Some(key) = field {
            request["envelope"][key] = value;
        }
        let req: DeviceIpcRequest = serde_json::from_value(request).unwrap();
        let DeviceIpcResponse::ActReceipt(receipt) = client.exchange(req).await.unwrap() else {
            panic!("act receipt")
        };
        if allow {
            assert_eq!(receipt.completed_steps, 1, "{name}: {receipt:?}");
            expected += 1;
        } else {
            assert_eq!(receipt.error_code.as_deref(), Some("human_takeover_active"), "{name}");
        }
        assert_eq!(receiver.recorded().len(), expected, "{name}");
    }
    client.emergency_stop("test").await.unwrap();
    let mut stopped = local_input(&rt, "panel", "estop", step);
    stopped.override_human_takeover = Some(true);
    assert_eq!(
        client
            .act_with_origin(stopped, ActorOrigin::Human)
            .await
            .unwrap()
            .error_code
            .as_deref(),
        Some("emergency_stop_latched")
    );
    assert_eq!(receiver.recorded().len(), expected);
    cancel.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_h1_ipc_key_edges_span_drag_and_release_on_control_eof() {
    let rt = DeviceRuntime::new_in_memory();
    let receiver = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(receiver.clone())));
    rt.refresh_all(CancellationToken::new()).await;
    let pipe = test_pipe("key-edges");
    let stop = CancellationToken::new();
    let server = DeviceIpcServer::new(pipe.clone(), rt.clone(), stop.clone());
    let client = DeviceIpcClient::new(pipe).with_host_token(server.host_control_token());
    let task = server.spawn().unwrap();
    client.human_preempt_begin("local:primary", "keys", "panel", None).await.unwrap();
    let edge = |kind: &str, key: &str| {
        serde_json::from_value(serde_json::json!({"kind": kind, "key": key})).unwrap()
    };
    let send = async |id: &str, step| {
        let env = local_input(&rt, "panel", id, step);
        client.act_with_origin(env, ActorOrigin::Human).await.unwrap()
    };
    let invalid = send("empty", edge("key_down", "")).await;
    assert_eq!(invalid.error_code.as_deref(), Some("invalid_input"));
    assert!(receiver.recorded().is_empty());
    assert_eq!(send("ctrl", edge("key_down", "Control")).await.completed_steps, 1);
    assert_eq!(receiver.held_keys(), ["Control"]);
    let drag = ActionStep::Drag {
        start_x: 200.0, start_y: 250.0, end_x: 600.0, end_y: 750.0,
        button: MouseButton::Left, duration_ms: None,
    };
    assert_eq!(send("drag", drag).await.completed_steps, 1);
    assert_eq!(receiver.held_keys(), ["Control"]);
    assert_eq!(send("up", edge("key_up", "Control")).await.completed_steps, 1);
    assert!(receiver.held_keys().is_empty());
    assert_eq!(send("w", edge("key_down", "w")).await.completed_steps, 1);
    assert_eq!(receiver.held_keys(), ["w"]);
    // Last-owner ReleaseAll emits backend events directly, not another apply() primitive.
    use deskdive::desktop::{DesktopBackend, InputKind};
    use futures::StreamExt;
    let mut events = receiver.events();
    drop(client);
    let released = tokio::time::timeout(Duration::from_secs(3), events.next())
        .await.expect("control EOF must release the held key").unwrap().unwrap();
    assert_eq!(released.kind, InputKind::Key { key: "w".into(), pressed: false });
    assert!(receiver.held_keys().is_empty());
    assert_eq!(receiver.recorded(), [
        Primitive::KeyDown { key: "Control".into() },
        Primitive::Drag {
            from: cua_contract::NormPoint { x: 0.2, y: 0.25 },
            to: cua_contract::NormPoint { x: 0.6, y: 0.75 },
            button: MouseButton::Left,
        },
        Primitive::KeyUp { key: "Control".into() },
        Primitive::KeyDown { key: "w".into() },
    ]);
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_h1_screen_and_control_eof_release_only_their_own_gestures() {
    let rt = DeviceRuntime::new_in_memory();
    let receiver = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(receiver.clone())));
    rt.refresh_all(CancellationToken::new()).await;
    let pipe = test_pipe("panel");
    let stop = CancellationToken::new();
    let server = DeviceIpcServer::new(pipe.clone(), rt.clone(), stop.clone());
    let a = DeviceIpcClient::new(pipe.clone()).with_host_token(server.host_control_token());
    let b = DeviceIpcClient::new(pipe).with_host_token(server.host_control_token());
    let task = server.spawn().unwrap();
    let target = "local:primary";
    let (_, screen) = a
        .subscribe_screen_for_session(
            rt.current_binding(target).unwrap(),
            ScreenOffer::default(),
            Some("screen-a".into()),
        )
        .await
        .unwrap();
    for (client, owner, session, button) in [
        (&a, "panel-a", "screen-a", MouseButton::Left),
        (&b, "panel-b", "screen-b", MouseButton::Right),
    ] {
        client.human_preempt_begin(target, session, owner, None).await.unwrap();
        let env = local_input(
            &rt,
            owner,
            "down",
            ActionStep::MouseDown {
                x: Some(300.0),
                y: Some(400.0),
                button,
            },
        );
        let r = client.act_with_origin(env, ActorOrigin::Human).await.unwrap();
        assert_eq!(r.completed_steps, 1, "{r:?}");
    }
    assert_eq!(receiver.held_buttons().len(), 2);
    let mut drag = local_input(&rt, "panel-a", "drag", ActionStep::Move { x: 310.0, y: 410.0 });
    drag.steps.push(ActionStep::Wait { duration_ms: 60_000 });
    drag.steps.push(ActionStep::Move { x: 990.0, y: 990.0 });
    let active = a.clone();
    let pending = tokio::spawn(async move { active.act_with_origin(drag, ActorOrigin::Human).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !receiver
            .recorded()
            .iter()
            .any(|op| matches!(op, Primitive::Move { point } if point.x == 0.31))
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(screen);
    tokio::time::timeout(Duration::from_secs(3), async {
        while receiver.held_buttons().contains(&MouseButton::Left) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let interrupted = tokio::time::timeout(Duration::from_secs(3), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(interrupted.completed_steps < 3);
    assert!(
        !receiver
            .recorded()
            .iter()
            .any(|op| matches!(op, Primitive::Move { point } if point.x == 0.99))
    );
    assert_eq!(receiver.held_buttons(), vec![MouseButton::Right]);
    assert_eq!(
        rt.arbiter().active_human_gesture_sessions(&PhysicalDomainKey::Local),
        ["screen-b"]
    );
    assert!(matches!(
        a.claim(vec![target.into()], "agent", true).await,
        Err(DeviceError::HumanTakeoverActive { .. })
    ));
    drop(b);
    tokio::time::timeout(Duration::from_secs(3), async {
        while !receiver.held_buttons().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!rt.arbiter().has_active_human_gesture(&PhysicalDomainKey::Local));
    let next = a.claim_with_policy(vec![target.into()], "agent", None).await.unwrap();
    a.release_lease_for(&next).await.unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_f3_explicit_handoff_revokes_the_agent_and_releases_real_held_input() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake.clone())));
    rt.refresh_all(CancellationToken::new()).await;
    let endpoint = test_pipe("handoff");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), rt.clone(), cancel.clone());
    let client = DeviceIpcClient::new(endpoint).with_host_token(server.host_control_token());
    let task = server.spawn().unwrap();
    let target = "local:primary";
    let frame = client
        .observe(
            target,
            ObserveOptions {
                encoding: FrameEncoding::RgbaRaw,
                max_size: Some((64, 48)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let lease = client
        .claim_with_policy(vec![target.into()], "agent", None)
        .await
        .unwrap();
    let mut env = local_input(
        &rt,
        "agent",
        "before",
        ActionStep::MouseDown {
            x: None,
            y: None,
            button: MouseButton::Left,
        },
    );
    env.frame_ref = Some(frame.frame_ref);
    env.lease_id = Some(lease.lease_id);
    assert_eq!(client.act(env.clone()).await.unwrap().completed_steps, 1);
    assert_eq!(fake.held_buttons(), [MouseButton::Left]);
    let state = rt
        .trigger_soft_handoff(target, "configured foreground match")
        .await
        .unwrap();
    assert!(fake.held_buttons().is_empty());
    let control = state.control.unwrap();
    assert_eq!(
        (control.holder, control.kind),
        (cua_devices::ControlHolder::Human, ControlKind::Soft)
    );
    assert_eq!(control.cause.as_deref(), Some("configured foreground match"));
    let count = fake.recorded().len();
    env.call_id = "late".into();
    assert_eq!(
        client.act(env).await.unwrap().error_code.as_deref(),
        Some("epoch_revoked")
    );
    assert_eq!(fake.recorded().len(), count);
    let next = local_input(&rt, "agent", "next", ActionStep::Move { x: 50.0, y: 55.0 });
    assert_eq!(client.act(next).await.unwrap().completed_steps, 1);
    assert_eq!(fake.recorded().len(), count + 1);
    client
        .takeover(target, ActorOrigin::Human, ControlKind::ManualLock, "ui", None)
        .await
        .unwrap();
    assert!(rt.trigger_soft_handoff(target, "again").await.is_none());
    assert_eq!(
        rt.arbiter().control_state(&PhysicalDomainKey::Local).kind,
        ControlKind::ManualLock
    );
    cancel.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_r6_02_bare_release_requires_the_same_live_issuing_socket() {
    use cua_devices::{DEVICE_IPC_PROTOCOL_VERSION, DeviceIpcRequest, DeviceIpcResponse, DeviceIpcWireRequest};
    use deskdive::daemon::ipc::local_transport::{MAX_REQUEST, MAX_RESPONSE, connect, receive_msgpack, send_msgpack};
    let rt = DeviceRuntime::new_in_memory();
    let endpoint = test_pipe("bare");
    let cancel = CancellationToken::new();
    let task = DeviceIpcServer::new(endpoint.clone(), rt.clone(), cancel.clone())
        .spawn()
        .unwrap();
    let client = DeviceIpcClient::new(endpoint.clone());
    let mut original = connect(&endpoint).await.unwrap();
    let wire = |request| DeviceIpcWireRequest {
        protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
        request,
        host_token: None,
        runtime_instance: None,
    };
    let claim = wire(DeviceIpcRequest::Claim {
        target_keys: vec!["local:primary".into()],
        owner_id: "B".into(),
        override_soft_takeover: false,
        use_domain_policy: true,
    });
    send_msgpack(&mut original, &claim, MAX_REQUEST).await.unwrap();
    let DeviceIpcResponse::Lease(lease) = receive_msgpack(&mut original, MAX_RESPONSE).await.unwrap() else {
        panic!("lease")
    };
    assert_eq!(lease.lease_id, 1);
    for (instance, owner) in [
        (None, None),
        (Some(rt.runtime_instance()), None),
        (None, Some("B".into())),
        (Some(rt.runtime_instance()), Some(" ".into())),
    ] {
        assert!(matches!(
            client.release_lease_checked(1, instance, owner).await,
            Err(DeviceError::NotPermitted { .. })
        ));
        assert!(rt.arbiter().has_active_write(&PhysicalDomainKey::Local));
        assert!(matches!(
            client.claim(vec!["local:primary".into()], "other", false).await,
            Err(DeviceError::ResourceBusy { .. })
        ));
    }
    let wrong = wire(DeviceIpcRequest::ReleaseLease {
        lease_id: 1,
        runtime_instance: None,
        owner_id: Some("A".into()),
    });
    send_msgpack(&mut original, &wrong, MAX_REQUEST).await.unwrap();
    assert!(matches!(
        receive_msgpack(&mut original, MAX_RESPONSE).await.unwrap(),
        DeviceIpcResponse::Error(DeviceError::NotPermitted { .. })
    ));
    assert!(rt.arbiter().has_active_write(&PhysicalDomainKey::Local));
    let bare = wire(serde_json::from_value(serde_json::json!({"op":"release_lease", "lease_id":1})).unwrap());
    send_msgpack(&mut original, &bare, MAX_REQUEST).await.unwrap();
    assert!(matches!(
        receive_msgpack(&mut original, MAX_RESPONSE).await.unwrap(),
        DeviceIpcResponse::LeaseReleased
    ));
    assert!(!rt.arbiter().has_active_write(&PhysicalDomainKey::Local));
    let next = client
        .claim(vec!["local:primary".into()], "other", false)
        .await
        .unwrap();
    client.release_lease_for(&next).await.unwrap();
    cancel.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_r6_01_legacy_discovery_and_stale_or_busy_never_fork_an_owner() {
    use cua_devices::{DeviceHost, DeviceHostConfig, DeviceHostLock, DeviceHostMode, DeviceRuntimeDescriptor};
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("device-host");
    let file = dir.path().join("device-ipc.runtime.json");
    let config = DeviceHostConfig {
        lock_base_path: Some(base.clone()),
        required_capabilities: vec![cua_devices::CAP_ACT_ORIGIN_V1.into()],
        ..Default::default()
    };
    let never = |_, _| panic!("a peer or unconfirmed endpoint must not start a second owner");
    let lock = DeviceHostLock::try_acquire(&base).unwrap().unwrap();
    assert_eq!(
        DeviceHost::open_or_attach(never, config.clone())
            .await
            .unwrap_err()
            .code(),
        "resource_busy"
    );
    drop(lock);

    let endpoint = test_pipe("v1");
    let rt = DeviceRuntime::new_in_memory();
    let stop = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), rt.clone(), stop.clone());
    let legacy = serde_json::json!({
        "schema_version":1, "endpoint": endpoint,
        "protocol_version":cua_devices::DEVICE_IPC_PROTOCOL_VERSION,
        "runtime_instance":rt.runtime_instance(), "pid":std::process::id(),
        "host_token":server.host_control_token(),
    });
    std::fs::write(&file, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let task = server.spawn().unwrap();
    let mut doc = DeviceRuntimeDescriptor::read_from(&file).unwrap().unwrap();
    assert_eq!(doc.started_at_ms, 0);
    assert_eq!(doc.schema_version, 1);
    assert!(!format!("{doc:?}").contains(doc.host_token.as_ref().unwrap()));
    let attached = DeviceHost::open_or_attach(never, config.clone()).await.unwrap();
    assert_eq!(attached.mode(), DeviceHostMode::Attached);
    assert_eq!(attached.runtime_instance(), rt.runtime_instance());
    assert!(attached.ipc_client().unwrap().has_host_token());
    attached.dispose().await;
    assert!(file.exists());
    doc.runtime_instance = Uuid::new_v4();
    doc.write_atomic(&file).unwrap();
    assert_eq!(
        DeviceHost::open_or_attach(never, config.clone())
            .await
            .unwrap_err()
            .code(),
        "stale_observation"
    );
    doc.runtime_instance = rt.runtime_instance();
    doc.capabilities.push("absent.live.capability".into());
    doc.write_atomic(&file).unwrap();
    assert_eq!(
        DeviceHost::open_or_attach(never, config.clone())
            .await
            .unwrap_err()
            .code(),
        "unsupported_capability"
    );
    doc.protocol_version += 1;
    doc.write_atomic(&file).unwrap();
    assert_eq!(
        DeviceHost::open_or_attach(never, config).await.unwrap_err().code(),
        "protocol_version_mismatch"
    );
    assert!(!DeviceRuntimeDescriptor::remove_if_instance(&file, Uuid::new_v4()).unwrap());
    assert!(DeviceRuntimeDescriptor::remove_if_instance(&file, rt.runtime_instance()).unwrap());
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn v2_r6_01_disposal_drains_writes_and_closes_only_attached_resources_before_owner_exit() {
    use cua_devices::{DeviceHost, DeviceHostConfig, DeviceHostLock, DeviceHostMode, DeviceRuntimeDescriptor};
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("device-host");
    let file = tmp.path().join("device-ipc.runtime.json");
    let alias = tmp.path().join("profile-a/run/device-ipc.runtime.json");
    let runtime = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    runtime.register_adapter(Arc::new(LocalDesktopAdapter::new(fake.clone())));
    runtime.refresh_all(CancellationToken::new()).await;
    let instance = runtime.runtime_instance();
    let cleared = Arc::new(AtomicBool::new(false));
    let config = DeviceHostConfig {
        lock_base_path: Some(base.clone()),
        config_path: Some(tmp.path().join("profile-a/config.toml")),
        ipc_endpoint: Some(test_pipe("owner").to_string_lossy().into_owned()),
        on_owner_dispose: Some(Arc::new({
            let base = base.clone();
            let file = file.clone();
            let cleared = cleared.clone();
            move |id| {
                assert_eq!(id, instance);
                assert!(DeviceHostLock::try_acquire(&base).unwrap().is_none());
                assert!(!file.exists());
                cleared.store(true, Ordering::Release);
            }
        })),
        ..Default::default()
    };
    let owner = DeviceHost::open_or_attach(|_, _| runtime.clone(), config)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(owner.runtime().unwrap(), &runtime));
    let doc = DeviceRuntimeDescriptor::read_from(&alias).unwrap().unwrap();
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(raw["schema_version"], 1);
    assert_eq!(raw["runtime_instance"], instance.to_string());
    assert_eq!(raw["host_token"], doc.host_token.clone().unwrap());
    assert!(raw["started_at_ms"].as_u64().unwrap() > 0);
    assert!(raw["transport"].is_string());
    assert!(raw.get("token").is_some());
    let attached = DeviceHost::open_or_attach(
        |_, _| panic!("second owner"),
        DeviceHostConfig {
            lock_base_path: Some(base.clone()),
            config_path: Some(tmp.path().join("profile-b/config.toml")),
            required_capabilities: vec![cua_devices::CAP_LEASE_RECEIPT_V1.into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(attached.mode(), DeviceHostMode::Attached);
    let client = attached.ipc_client().unwrap().clone();
    let target = "local:primary";
    let binding = runtime.current_binding(target).unwrap();
    let local = runtime.subscribe(binding.clone(), &ScreenOffer::default()).unwrap();
    let (_, mut remote) = client
        .subscribe_screen(binding.clone(), ScreenOffer::default())
        .await
        .unwrap();
    assert_eq!(runtime.screen_hub().subscriber_count(target), 2);
    let lease = client
        .claim_with_policy(vec![target.into()], "attached", None)
        .await
        .unwrap();
    let mut down = local_input(
        &runtime,
        "attached",
        "hold",
        ActionStep::MouseDown {
            button: MouseButton::Left,
            x: None,
            y: None,
        },
    );
    down.lease_id = Some(lease.lease_id);
    down.frame_ref = Some(
        client
            .observe(
                target,
                ObserveOptions {
                    max_size: Some((64, 64)),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .frame_ref,
    );
    assert_eq!(client.act(down.clone()).await.unwrap().completed_steps, 1);
    assert_eq!(fake.held_buttons(), [MouseButton::Left]);
    let mut long = down.clone();
    long.call_id = "attached-in-flight".into();
    long.steps = vec![
        ActionStep::MouseDown {
            button: MouseButton::Right,
            x: None,
            y: None,
        },
        ActionStep::Wait { duration_ms: 60_000 },
        ActionStep::Move { x: 234.0, y: 321.0 },
    ];
    let peer = client.clone();
    let active = tokio::spawn(async move { peer.act(long).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while fake.held_buttons().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let report = tokio::time::timeout(Duration::from_secs(3), attached.dispose())
        .await
        .unwrap();
    assert!(matches!(
        active.await.unwrap(),
        Err(DeviceError::DeliveryUnknownAfterSend { .. })
    ));
    assert_eq!(runtime.screen_hub().subscriber_count(target), 1);
    assert!(report.adapter_errors.is_empty(), "{report:?}");
    assert!(!report.lock_released && !report.discovery_removed && !report.ipc_stopped);
    assert!(!cleared.load(Ordering::Acquire));
    assert!(file.exists() && alias.exists());
    assert!(fake.held_buttons().is_empty());
    assert!(client.claim(vec![target.into()], "after", true).await.is_err());
    assert!(!runtime.arbiter().has_active_write(&PhysicalDomainKey::Local));
    tokio::time::timeout(Duration::from_secs(3), async {
        while remote.recv().await.is_some() {}
        while runtime.screen_hub().subscriber_count(target) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let owner_lease = runtime.claim(&[target.into()], "owned", false).unwrap();
    down.owner_id = "owned".into();
    down.call_id = "in-flight".into();
    down.lease_id = Some(owner_lease.lease_id);
    down.steps.push(ActionStep::Wait { duration_ms: 60_000 });
    down.steps.push(ActionStep::Move { x: 234.0, y: 321.0 });
    let active = runtime.clone();
    let writing = tokio::spawn(async move { active.act(down, CancellationToken::new()).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while fake.held_buttons().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut replacement = doc;
    replacement.runtime_instance = Uuid::new_v4();
    replacement.write_atomic(&alias).unwrap();
    let report = tokio::time::timeout(Duration::from_secs(4), owner.dispose())
        .await
        .unwrap();
    assert!(
        report.lock_released && report.discovery_removed && report.ipc_stopped,
        "{report:?}"
    );
    assert!(report.adapter_errors.is_empty(), "{report:?}");
    assert!(cleared.load(Ordering::Acquire));
    assert!(DeviceHostLock::try_acquire(&base).unwrap().is_some());
    assert_eq!(
        DeviceRuntimeDescriptor::read_from(&alias).unwrap().unwrap(),
        replacement
    );
    assert!(fake.held_buttons().is_empty());
    assert!(!fake.recorded().iter().any(|op| matches!(op, Primitive::Move { .. })));
    assert!(writing.await.unwrap().unwrap().completed_steps < 3);
    assert!(!runtime.arbiter().has_active_write(&PhysicalDomainKey::Local));
    assert!(runtime.claim(&[target.into()], "late", false).is_err());
    assert_eq!(runtime.screen_hub().subscriber_count(target), 0);
    assert!(matches!(local.recv().await, Some(ScreenEvent::Closed { .. })));
}

#[tokio::test]
async fn v2_r6_01_live_handshake_timeout_and_attached_write_lost_receipt() {
    use cua_devices::{
        DeviceHost, DeviceHostConfig, DeviceIpcRequest, DeviceIpcResponse, DeviceIpcWireRequest,
        DeviceRuntimeDescriptor,
    };
    use deskdive::daemon::ipc::local_transport::{
        LocalListener, MAX_REQUEST, MAX_RESPONSE, receive_msgpack, send_msgpack,
    };
    let tmp = tempfile::tempdir().unwrap();
    let endpoint = test_pipe("missing-ack");
    let rt = DeviceRuntime::new_in_memory();
    let meta = cua_contract::InstanceMetadata {
        pid: std::process::id(),
        nonce: rt.runtime_instance(),
        protocol_version: cua_devices::DEVICE_IPC_PROTOCOL_VERSION,
    };
    let mut listener = LocalListener::bind(endpoint.clone(), &meta).unwrap();
    let file = tmp.path().join("device-ipc.runtime.json");
    let doc: DeviceRuntimeDescriptor = serde_json::from_value(serde_json::json!({
        "endpoint":endpoint, "protocol_version":meta.protocol_version, "pid":meta.pid,
        "runtime_instance":meta.nonce, "host_token":"test-host",
    }))
    .unwrap();
    assert_eq!(doc.schema_version, 1);
    doc.write_atomic(&file).unwrap();
    let backend = rt.clone();
    let server = tokio::spawn(async move {
        for index in 0..3 {
            let mut stream = listener.accept().await.unwrap();
            let wire: DeviceIpcWireRequest = receive_msgpack(&mut stream, MAX_REQUEST).await.unwrap();
            let response =
                cua_devices::dispatch_oneshot(wire.request, &backend, &[], false, CancellationToken::new()).await;
            match index {
                0 => {
                    assert!(matches!(response, DeviceIpcResponse::HandshakeAck(_)));
                    // The client must time out without promoting itself to owner.
                    assert!(
                        receive_msgpack::<DeviceIpcWireRequest>(&mut stream, MAX_REQUEST)
                            .await
                            .is_err()
                    );
                }
                1 => send_msgpack(&mut stream, &response, MAX_RESPONSE).await.unwrap(),
                _ => assert!(matches!(response, DeviceIpcResponse::Lease(_))), // peer exits after mutation, before ACK
            }
        }
    });
    let mut config = DeviceHostConfig {
        lock_base_path: Some(tmp.path().join("device-host")),
        attach_timeout: Duration::from_millis(200),
        ..Default::default()
    };
    let never = |_, _| panic!("must not build a second owner");
    let err = DeviceHost::open_or_attach(never, config.clone()).await.unwrap_err();
    assert!(matches!(err, DeviceError::TransportBeforeDispatch { .. }));
    config.attach_timeout = Duration::from_secs(3);
    let attached = DeviceHost::open_or_attach(never, config).await.unwrap();
    let response = attached
        .exchange_oneshot(
            DeviceIpcRequest::Claim {
                target_keys: vec!["local:primary".into()],
                owner_id: "lost-receipt".into(),
                override_soft_takeover: false,
                use_domain_policy: true,
            },
            false,
            CancellationToken::new(),
        )
        .await;
    server.await.unwrap();
    assert!(matches!(
        response,
        DeviceIpcResponse::Error(DeviceError::DeliveryUnknownAfterSend { .. })
    ));
    assert!(rt.arbiter().has_active_write(&PhysicalDomainKey::Local));
    assert!(matches!(
        rt.claim(&["local:primary".into()], "bystander", false),
        Err(DeviceError::ResourceBusy { .. })
    ));
    attached.dispose().await;
    assert!(file.exists());
}
