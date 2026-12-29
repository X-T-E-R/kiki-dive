//! Minimal model-free Rust consumer end-to-end verification (63A §9 Wave 0).
//!
//! Links ONLY `cua-devices` + `cua-contract` + `deskdive::desktop::FakeDesktop`
//! (zero LLM/brain, zero browser, zero rmcp, zero UI, zero popups, zero real input).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use cua_contract::{MonitorInfo, PhysicalDomainKey, Rect};
use cua_devices::{
    ActionEnvelope, ActionStep, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    Binding, CatalogScope, ConnectionPhase, CoordinateMode, DEVICE_IPC_PROTOCOL_VERSION,
    DeliveryStatus, DeviceAdapter, DeviceError, DeviceIpcClient, DeviceIpcServer, DeviceKind,
    DeviceRuntime, DeviceStore, FrameEncoding, FrameTransform, LifecycleOp, LifecycleRequest,
    LifecycleStatus, LocalDesktopAdapter, MediaKind, ObserveOptions, SavedDeviceRecord,
    ScreenEvent, ScreenFrameHeader, ScreenFramePacket, ScreenOffer, TargetGeometry, TargetRecord,
    TomlConfigDeviceStore, WatchEvent, WriteFence, media_flags, now_unix_ms,
};
use deskdive::desktop::FakeDesktop;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn test_pipe(label: &str) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        std::path::PathBuf::from(format!(
            r"\\.\pipe\cua-devices-test-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ))
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!(
            "cua-devices-test-{label}-{}-{}.sock",
            std::process::id(),
            Uuid::new_v4()
        ))
    }
}

struct SlowMockAdapter {
    target_key: String,
    connect_calls: Arc<AtomicUsize>,
    delay: Duration,
}

impl DeviceAdapter for SlowMockAdapter {
    fn adapter_id(&self) -> &'static str {
        "slow-mock"
    }

    fn owns_target(&self, target_key: &str) -> bool {
        target_key == self.target_key
    }

    fn supported_codecs(&self) -> &'static [MediaKind] {
        &[MediaKind::H264AnnexB, MediaKind::RectV1, MediaKind::Jpeg]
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
        let calls = Arc::clone(&self.connect_calls);
        let delay = self.delay;
        let key = target_key.to_owned();
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(DeviceError::Cancelled { reason: "connect cancelled".into() }),
                () = tokio::time::sleep(delay) => Ok(AdapterConnectOutput {
                    live_ref: Some(format!("live:{key}")),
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
                    supported_caps: vec!["observe".into(), "input".into(), "stream".into()],
                    usable_caps: vec!["observe".into(), "input".into(), "stream".into()],
                    blocked_by: Default::default(),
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
        let passive = options.passive;
        Box::pin(async move {
            Ok(AdapterObserveOutput {
                observation_id: if passive { 0 } else { 1 },
                source_seq: 1,
                captured_at_ms: now_unix_ms(),
                encoding: enc,
                width: 1024,
                height: 768,
                geometry: TargetGeometry {
                    rev: 1,
                    source_px: (1024, 768),
                    logical_px: (1024, 768),
                    origin_px: (0, 0),
                    crop: None,
                    content_rect: Rect {
                        x: 0,
                        y: 0,
                        width: 1024,
                        height: 768,
                    },
                    rotation: 0,
                    dpi: 1.0,
                    display_id: None,
                },
                bytes: Arc::from(&[0xFF, 0xD8, 0xFF, 0xD9][..]),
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
        Box::pin(async move {
            AdapterStepOutcome::Executed {
                completed_steps: n,
            }
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn minimal_consumer_lifecycle_coalescing_dedup_disconnect_vs_forget_and_watch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("deskdive.toml");
    std::fs::write(
        &cfg_path,
        "version = 1\n\n[control]\nexecution_mode = \"standard\"\n# keep my comment\n",
    )
    .expect("seed toml");
    let store = Arc::new(TomlConfigDeviceStore::for_config_path(cfg_path.clone()));
    let rt = DeviceRuntime::with_store(
        Uuid::new_v4(),
        Arc::new(cua_devices::UnifiedDomainArbiter::new()),
        store.clone(),
    );

    // Reject persisting secrets into DeviceStore.
    let mut bad_secret = SavedDeviceRecord {
        table_key: None,
        key: "vnc:10.0.0.9:5900".into(),
        kind: DeviceKind::VncDesktop,
        label: "Lab VNC".into(),
        serial: None,
        provider: Some("vnc".into()),
        resource_id: Some("vnc:10.0.0.9:5900".into()),
        endpoints: Vec::new(),
        metadata: Default::default(),
    };
    bad_secret
        .metadata
        .insert("vnc_password".into(), "supersecret".into());
    assert!(matches!(
        rt.save_device(bad_secret),
        Err(DeviceError::PersistenceRejected { .. })
    ));

    // Save valid non-secret device; verify unrelated TOML keys/comments stay untouched.
    let saved = SavedDeviceRecord {
        table_key: None,
        key: "pve:campus:103".into(),
        kind: DeviceKind::PveVm,
        label: "demo-vm-xp".into(),
        serial: None,
        provider: Some("pve".into()),
        resource_id: Some("pve:campus:103".into()),
        endpoints: Vec::new(),
        metadata: Default::default(),
    };
    rt.save_device(saved).expect("save non-secret device");
    let toml_after = std::fs::read_to_string(&cfg_path).expect("read toml");
    assert!(toml_after.contains("execution_mode = \"standard\""));
    assert!(toml_after.contains("# keep my comment"));
    assert!(toml_after.contains("demo-vm-xp"));

    let connect_calls = Arc::new(AtomicUsize::new(0));
    rt.register_adapter(Arc::new(SlowMockAdapter {
        target_key: "pve:campus:103".into(),
        connect_calls: Arc::clone(&connect_calls),
        delay: Duration::from_millis(80),
    }));

    // L0 snapshot returns instantly without invoking connect.
    let snap = rt.snapshot(&CatalogScope::default());
    assert_eq!(snap.records.len(), 1);
    assert_eq!(snap.records[0].connection.phase, ConnectionPhase::Detached);
    assert_eq!(connect_calls.load(Ordering::SeqCst), 0);

    // Watch from current rev.
    let mut watcher = rt.watch(snap.rev, &CatalogScope::default());

    // Coalesce two concurrent connects on the same target + test explicit pending (`wait_ms: Some(0)`).
    let req_pending = LifecycleRequest {
        target: "pve:campus:103".into(),
        op: LifecycleOp::Connect,
        owner: "caller-1".into(),
        call_id: "conn-1".into(),
        scope: "default".into(),
        address: None,
        ssh_host: None,
        credential_ref: None,
        session_id: None,
        wait_ms: Some(0),
    };
    let r_pending = rt
        .lifecycle(req_pending, CancellationToken::new())
        .await
        .expect("pending connect");
    assert_eq!(r_pending.status, LifecycleStatus::Pending);

    // Second caller coalesces onto the SAME in-flight operation_id and awaits completion.
    let req_wait = LifecycleRequest {
        target: "pve:campus:103".into(),
        op: LifecycleOp::Connect,
        owner: "caller-2".into(),
        call_id: "conn-2".into(),
        scope: "default".into(),
        address: None,
        ssh_host: None,
        credential_ref: None,
        session_id: None,
        wait_ms: Some(2_000),
    };
    let r_ready = rt
        .lifecycle(req_wait.clone(), CancellationToken::new())
        .await
        .expect("coalesced ready");
    assert_eq!(r_ready.status, LifecycleStatus::Ready);
    assert!(r_ready.coalesced);
    assert_eq!(r_ready.operation_id, r_pending.operation_id);
    assert_eq!(connect_calls.load(Ordering::SeqCst), 1);

    // `(owner, call_id)` dedup: same payload -> deduplicated true, no second connect.
    let r_dup = rt
        .lifecycle(req_wait, CancellationToken::new())
        .await
        .expect("dedup");
    assert!(r_dup.deduplicated);
    assert_eq!(connect_calls.load(Ordering::SeqCst), 1);

    // Same `(owner, call_id)` with DIFFERENT payload -> CallIdPayloadMismatch.
    let r_mismatch = rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:campus:103".into(),
                op: LifecycleOp::Disconnect,
                owner: "caller-2".into(),
                call_id: "conn-2".into(),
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
    assert!(matches!(
        r_mismatch,
        Err(DeviceError::CallIdPayloadMismatch { .. })
    ));

    // Watch received Connecting -> Ready upserts (verify BOTH phases, not just first event).
    let mut seen_connecting = false;
    let mut seen_ready = false;
    while let Some(ev) = watcher.try_recv() {
        if let WatchEvent::Upsert { record, .. } = ev {
            if record.key == "pve:campus:103" {
                if record.connection.phase == ConnectionPhase::Connecting {
                    seen_connecting = true;
                }
                if record.connection.phase == ConnectionPhase::Ready {
                    seen_ready = true;
                }
            }
        }
    }
    assert!(seen_connecting, "watch must observe Connecting upsert");
    assert!(seen_ready, "watch must observe Ready upsert");

    // Disconnect preserves `saved == true` in store and catalog.
    let r_disc = rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:campus:103".into(),
                op: LifecycleOp::Disconnect,
                owner: "caller-3".into(),
                call_id: "disc-1".into(),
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
    assert_eq!(r_disc.status, LifecycleStatus::Ready);
    assert!(r_disc.record.as_ref().is_some_and(|r| r.saved));
    assert_eq!(store.load_devices().expect("load").len(), 1);

    // ONLY `forget` deletes from DeviceStore and removes from catalog.
    let r_forget = rt
        .lifecycle(
            LifecycleRequest {
                target: "pve:campus:103".into(),
                op: LifecycleOp::Forget,
                owner: "caller-3".into(),
                call_id: "forget-1".into(),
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
        .expect("forget");
    assert_eq!(r_forget.status, LifecycleStatus::Ready);
    assert!(store.load_devices().expect("load").is_empty());
    assert!(rt.snapshot(&CatalogScope::default()).records.is_empty());
}

#[tokio::test]
async fn screen_v2_backpressure_isolation_h264_rect_and_lost_freeze() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(FakeDesktop::new());
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));
    rt.refresh_all(CancellationToken::new()).await;

    let binding = rt.current_binding("local:primary").expect("binding");
    let hub = rt.screen_hub();

    // 1. Slow JPEG viewer (buffer=2) vs fast JPEG viewer (buffer=16).
    let slow_jpeg = rt
        .subscribe(
            binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                max_buffered_frames: 2,
                max_buffered_bytes: 0,
                ..ScreenOffer::default()
            },
        )
        .expect("slow jpeg");
    let fast_jpeg = rt
        .subscribe(
            binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::Jpeg],
                max_buffered_frames: 16,
                max_buffered_bytes: 0,
                ..ScreenOffer::default()
            },
        )
        .expect("fast jpeg");

    for seq in 1..=6u32 {
        let pkt = ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::Jpeg, media_flags::FULL_FRAME, 1, 1, seq, 0, u64::from(seq) * 16_666),
            payload: Arc::from(vec![seq as u8; 32].into_boxed_slice()),
        };
        hub.publish_frame("local:primary", pkt);
    }

    // Slow consumer dropped oldest (1..=4), kept newest (5, 6); fast consumer kept all 6!
    assert_eq!(slow_jpeg.stats().dropped_frames, 4);
    assert_eq!(fast_jpeg.stats().dropped_frames, 0);
    let mut slow_seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = slow_jpeg.try_recv() {
        slow_seqs.push(p.header.seq);
    }
    assert_eq!(slow_seqs, vec![5, 6]);
    let mut fast_seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = fast_jpeg.try_recv() {
        fast_seqs.push(p.header.seq);
    }
    assert_eq!(fast_seqs, vec![1, 2, 3, 4, 5, 6]);

    // Unsubscribing slow consumer never disconnects device or harms fast consumer.
    drop(slow_jpeg);
    assert_eq!(hub.subscriber_count("local:primary"), 1);
    assert_eq!(
        rt.snapshot(&CatalogScope::default()).records[0].connection.phase,
        ConnectionPhase::Ready
    );

    // 2. H.264 consumer backpressure drops P-frames until next CONFIG+KEYFRAME.
    let h264_sub = hub
        .subscribe(
            binding.clone(),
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
        .expect("h264 subscribe");
    // Seq 1: IDR, Seq 2: P (causes overflow -> drops & enters awaiting_keyframe),
    // Seq 3: P (dropped while awaiting keyframe), Seq 4: CONFIG+KEYFRAME (resumes!).
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::H264AnnexB,
                media_flags::CONFIG | media_flags::KEYFRAME,
                1,
                1,
                1,
                0,
                100,
            ),
            payload: Arc::from(&[0, 0, 0, 1, 0x67][..]),
        },
    );
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::NONE, 1, 1, 2, 1, 200),
            payload: Arc::from(&[0, 0, 0, 1, 0x41][..]),
        },
    );
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::H264AnnexB, media_flags::NONE, 1, 1, 3, 2, 300),
            payload: Arc::from(&[0, 0, 0, 1, 0x41][..]),
        },
    );
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(
                MediaKind::H264AnnexB,
                media_flags::CONFIG | media_flags::KEYFRAME,
                1,
                1,
                4,
                0,
                400,
            ),
            payload: Arc::from(&[0, 0, 0, 1, 0x65][..]),
        },
    );
    assert!(h264_sub.stats().keyframe_requests >= 1);
    let mut h264_seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = h264_sub.try_recv() {
        h264_seqs.push(p.header.seq);
    }
    assert_eq!(h264_seqs, vec![4]);

    // 3. RectV1 consumer rejects broken `base_seq` chain and requests full frame.
    let rect_sub = hub
        .subscribe(
            binding.clone(),
            &ScreenOffer {
                offers: vec![MediaKind::RectV1],
                max_buffered_frames: 8,
                max_buffered_bytes: 0,
                ..ScreenOffer::default()
            },
            &[MediaKind::RectV1],
            None,
            Default::default(),
        )
        .expect("rect subscribe");
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::FULL_FRAME, 1, 1, 10, 0, 1000),
            payload: Arc::from(&[1, 2, 3][..]),
        },
    );
    // Gap: base_seq=11 when last delivered was 10 -> rejected & requests full frame!
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::NONE, 1, 1, 12, 11, 2000),
            payload: Arc::from(&[4, 5, 6][..]),
        },
    );
    // Subsequent full frame seq=13 accepted!
    hub.publish_frame(
        "local:primary",
        ScreenFramePacket {
            header: ScreenFrameHeader::new(MediaKind::RectV1, media_flags::FULL_FRAME, 1, 1, 13, 0, 3000),
            payload: Arc::from(&[7, 8, 9][..]),
        },
    );
    assert_eq!(rect_sub.stats().full_frame_requests, 1);
    let mut rect_seqs = Vec::new();
    while let Some(ScreenEvent::Frame(p)) = rect_sub.try_recv() {
        rect_seqs.push(p.header.seq);
    }
    assert_eq!(rect_seqs, vec![10, 13]);

    // 4. Device lost freezes last frame, delivers Lost event, and rejects old-geometry `act`.
    let lost = hub.emit_lost("local:primary", "usb_detached");
    assert_eq!(lost.reason, "usb_detached");
    assert!(hub.frozen_last_frame("local:primary").is_some());
    assert!(matches!(fast_jpeg.try_recv(), Some(ScreenEvent::Lost(_))));

    let act_after_lost = rt
        .act(
            ActionEnvelope {
                binding,
                lease_epoch: 0,
                lease_id: None,
                owner_id: "consumer".into(),
                frame_ref: None,
                call_id: "after-lost-1".into(),
                coordinate_mode: CoordinateMode::Normalized1000,
                steps: vec![ActionStep::Move { x: 500.0, y: 500.0 }],
                observe_after: false,
                override_human_takeover: Some(false),
            },
            CancellationToken::new(),
        )
        .await
        .expect("act returns structured receipt");
    assert_eq!(act_after_lost.delivery_status, DeliveryStatus::NotDispatched);
    assert_eq!(
        act_after_lost.error_code.as_deref(),
        Some("stale_observation")
    );
}

#[tokio::test]
async fn versioned_device_ipc_handshake_mismatch_and_screen_v2_stream() {
    let rt = DeviceRuntime::new_in_memory();
    let fake = Arc::new(
        FakeDesktop::with_monitors(vec![
            MonitorInfo {
                id: r"\\.\DISPLAY1".into(),
                bounds: Rect { x: 0, y: 0, width: 3840, height: 2160 },
                scale_factor: 2.0,
                primary: true,
                work_area: None,
            },
            MonitorInfo {
                id: r"\\.\DISPLAY2".into(),
                bounds: Rect { x: 3840, y: -709, width: 2560, height: 1600 },
                scale_factor: 2.25,
                primary: false,
                work_area: None,
            },
        ])
        .expect("fake multi-monitor"),
    );
    rt.register_adapter(Arc::new(LocalDesktopAdapter::new(fake)));
    rt.refresh_all(CancellationToken::new()).await;

    let endpoint = test_pipe("ipc");
    let cancel = CancellationToken::new();
    let server = DeviceIpcServer::new(endpoint.clone(), Arc::clone(&rt), cancel.clone());
    let server_task = server.spawn().expect("spawn device ipc");

    // 1. Handshake with matching version succeeds and returns shared runtime_instance.
    let client = DeviceIpcClient::new(endpoint.clone());
    let ack = client
        .handshake("minimal-rust-consumer", vec!["screen.dive_screen_v2".into()])
        .await
        .expect("handshake ok");
    assert_eq!(ack.protocol_version, DEVICE_IPC_PROTOCOL_VERSION);
    assert_eq!(ack.runtime_instance, rt.runtime_instance());

    // 2. Version mismatch explicitly returns `ProtocolVersionMismatch`.
    let bad_ver = DeviceIpcClient::new(endpoint.clone())
        .with_protocol_version(999)
        .handshake("old-client", Vec::new())
        .await;
    assert!(matches!(
        bad_ver,
        Err(DeviceError::ProtocolVersionMismatch {
            client_version: 999,
            server_version: 1
        })
    ));

    // 3. Missing required capability explicitly returns `UnsupportedCapability`.
    let missing_cap = client
        .handshake("future-client", vec!["nonexistent.quantum.v9".into()])
        .await;
    assert!(matches!(
        missing_cap,
        Err(DeviceError::UnsupportedCapability { .. })
    ));

    // 4. Snapshot over IPC preserves multi-monitor 4K + negative origin geometry.
    let snap = client
        .snapshot(CatalogScope::default())
        .await
        .expect("snapshot over ipc");
    assert_eq!(snap.records.len(), 2);
    let primary = snap
        .records
        .iter()
        .find(|r| r.key == "local:primary")
        .expect("primary");
    assert_eq!(primary.geometry.as_ref().unwrap().source_px, (3840, 2160));
    let secondary = snap
        .records
        .iter()
        .find(|r| r.key == "local:monitor-1")
        .expect("secondary");
    assert_eq!(secondary.geometry.as_ref().unwrap().origin_px, (3840, -709));

    // 5. Subscribe to `dive.screen.v2` over IPC and receive real 32B BE media packet
    //    WITHOUT manually calling observe (F06: shared passive producer pushes frames on demand)!
    let binding = Binding {
        runtime_instance: ack.runtime_instance,
        key: "local:primary".into(),
        connection_generation: primary.connection.generation,
        geometry_rev: primary.geometry.as_ref().unwrap().rev,
    };
    let (ready, mut rx) = client
        .subscribe_screen(
            binding,
            ScreenOffer {
                offers: vec![MediaKind::Png],
                max_edge: Some(320),
                fps: Some(10),
                ..ScreenOffer::default()
            },
        )
        .await
        .expect("subscribe screen over ipc");
    assert_eq!(ready.actual_codec, MediaKind::Png);

    let streamed = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("receive auto-produced frame before timeout without calling observe")
        .expect("stream event");
    match streamed {
        ScreenEvent::Frame(pkt) => {
            assert_eq!(pkt.header.magic, *b"KD");
            assert_eq!(pkt.header.version, 2);
            assert_eq!(pkt.header.header_bytes, 32);
            assert_eq!(pkt.header.kind, MediaKind::Png);
            assert_eq!(&pkt.payload[0..4], b"\x89PNG");
        }
        other => panic!("expected ScreenEvent::Frame, got {other:?}"),
    }

    // F06: Dropping the IPC subscriber closes the peer socket and promptly unregisters
    // the server-side subscriber (zero idle hang).
    drop(rx);
    let hub = rt.screen_hub();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while hub.subscriber_count("local:primary") > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "server subscriber_count did not drop to 0 after IPC client disconnected"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Also verify passive observe over IPC returns valid PNG with observation_id == 0.
    let obs = client
        .observe(
            "local:primary",
            ObserveOptions {
                passive: true,
                encoding: FrameEncoding::Png,
                max_size: Some((320, 180)),
                ..ObserveOptions::default()
            },
        )
        .await
        .expect("passive observe over ipc");
    assert_eq!(obs.frame_ref.observation_id, 0);
    assert!(obs.frame_ref.passive);
    assert_eq!(&obs.bytes[0..4], b"\x89PNG");

    // Verify canonical domain check on UU target.
    assert_eq!(
        cua_devices::canonical_domains_for_target("uu-device:5900566"),
        vec![
            PhysicalDomainKey::Remote("uu-device:5900566".into()),
            PhysicalDomainKey::Local
        ]
    );

    cancel.cancel();
    let _ = server_task.await;
}
