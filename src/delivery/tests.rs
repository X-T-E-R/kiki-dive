use std::collections::BTreeSet;
use std::sync::Arc;

use cua_brain::catalog::{
    DiveToolCatalog, InvocationScope, SendArtifactArgs, SendUserMessageArgs, TOOL_SEND_USER_MESSAGE,
    ToolCapability, ToolChannel, ViewFilter,
};
use kiki_dive_contract::{
    ArtifactKind, BacklogPolicy, DeliveryMode, DeliverySeverity, EffectiveDelivery,
    TtsBackendKind, UserMessageItem, UserMessageWindow,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::audio::{AudioBackend, AudioDuplexGate, MockAudio};
use crate::models::tts::{MockSynthBehavior, MockSynthesizer, TtsSynthesisRequest};

use super::*;

fn base_config(mode: DeliveryMode, backlog: BacklogPolicy) -> EffectiveDelivery {
    let mut cfg = EffectiveDelivery::default();
    cfg.configured_mode = mode;
    cfg.mode = mode;
    cfg.backlog = backlog;
    if mode != DeliveryMode::TextOnly {
        cfg.tts.backend = TtsBackendKind::OpenAiCompatible;
    }
    cfg
}

fn msg_req(
    session: &str,
    call_key: &str,
    text: &str,
    continue_work: bool,
    severity: DeliverySeverity,
) -> DeliverySubmitRequest {
    DeliverySubmitRequest {
        session_id: session.into(),
        task_id: "task-1".into(),
        input_segment_id: "seg-1".into(),
        call_key: call_key.into(),
        payload: DeliverySubmitPayload::Message(SendUserMessageArgs {
            text: text.into(),
            continue_work,
            severity,
        }),
    }
}

async fn yield_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn admission_is_zero_ms_non_blocking_when_synth_never_ready() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
    let cfg = base_config(DeliveryMode::AsyncTextFirst, BacklogPolicy::Queue);

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio),
        gate,
        Some(synth.clone()),
        Some(clock.clone()),
        cfg.clone(),
        TtsSynthesisRequest::default(),
    );

    // Invoke via real DiveToolCatalog -> FrozenToolView -> ArcDeliveryPort!
    let catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: BTreeSet::from([ToolCapability::HostDelivery]),
        user_grants: BTreeSet::from([ToolCapability::HostDelivery]),
        is_root_session: true,
    });

    let scope1 = InvocationScope::new(
        "s0",
        "t1",
        "seg1",
        "call-1",
        ToolChannel::Zenpi,
        svc.authority_epoch(),
        true,
        BTreeSet::from([ToolCapability::HostDelivery]),
        cfg.clone(),
        CancellationToken::new(),
        Some(Arc::new(ArcDeliveryPort(Arc::clone(&svc)))),
    );
    let r1 = view
        .invoke(
            TOOL_SEND_USER_MESSAGE,
            &scope1,
            serde_json::json!({"text": "第一步", "continue_work": true}),
        )
        .await
        .unwrap();
    assert_eq!(r1, serde_json::json!({"accepted": true, "id": "1"}));

    // Clock did not advance at all, synth future is still PendingForever, yet next call succeeds immediately.
    let scope2 = InvocationScope::new(
        "s0",
        "t1",
        "seg1",
        "call-2",
        ToolChannel::Zenpi,
        svc.authority_epoch(),
        true,
        BTreeSet::from([ToolCapability::HostDelivery]),
        cfg,
        CancellationToken::new(),
        Some(Arc::new(ArcDeliveryPort(Arc::clone(&svc)))),
    );
    let r2 = view
        .invoke(
            TOOL_SEND_USER_MESSAGE,
            &scope2,
            serde_json::json!({"text": "全部完成", "continue_work": false}),
        )
        .await
        .unwrap();
    assert_eq!(r2, serde_json::json!({"accepted": true, "id": "2"}));
    assert_eq!(clock.now_ms(), 0);
    assert_eq!(svc.visible_window("s0").items.len(), 2);
}

#[tokio::test]
async fn out_of_order_1800ms_400ms_sync_with_audio_2000ms_and_3000ms_and_hung_head() {
    // 1. SyncWithAudio with default 2000ms hold timeout:
    //    #1 arrives at 0ms, ready at 1800ms, first audible at 1820ms, drains at 2420ms.
    //    #2 arrives at 100ms, ready at 500ms (out-of-order ready!).
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
        let gate1 = Arc::new(Notify::new());
        let gate2 = Arc::new(Notify::new());
        synth.insert_for_text(
            "消息一",
            MockSynthBehavior::Gated {
                gate: Arc::clone(&gate1),
                chunks: vec![vec![1_000i16; 960]],
            },
        );
        synth.insert_for_text(
            "消息二",
            MockSynthBehavior::Gated {
                gate: Arc::clone(&gate2),
                chunks: vec![vec![2_000i16; 960]],
            },
        );

        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        cfg.sync_hold_timeout_ms = 2_000;
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );

        // t=0: admit #1
        svc.submit(msg_req("s1", "k1", "消息一", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        assert!(svc.visible_window("s1").items.is_empty());

        // t=100: admit #2
        clock.set_ms(100);
        svc.submit(msg_req("s1", "k2", "消息二", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;

        // t=500: #2 synth ready FIRST while #1 is still synthesizing!
        clock.set_ms(500);
        gate2.notify_one();
        yield_tasks().await;
        svc.tick().await;
        // #2 MUST NOT jump ahead of #1 on speaker or display!
        assert!(audio.keyed_playback().is_empty());
        assert!(svc.visible_window("s1").items.is_empty());

        // t=1800: #1 synth ready -> enqueued to device (`Starting`), NOT visible yet!
        clock.set_ms(1_800);
        gate1.notify_one();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;
        let queued_samples: usize = audio.keyed_playback().iter().map(|(_, p)| p.len()).sum();
        assert_eq!(queued_samples, 960);
        assert!(svc.visible_window("s1").items.is_empty());

        // t=1820: Hardware renderer renders #1's first audible packet -> #1 becomes visible ONCE!
        // Keep #1 playing (600 ms tail) until 2420ms so #1 still holds the playback gate at t=2100.
        clock.set_ms(1_820);
        let rendered = audio.render_next_packet(1_820_000_000).unwrap();
        assert_eq!(rendered.1[0], 1_000);
        audio
            .play_keyed_24k(rendered.0.unwrap(), vec![1_000; 480])
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        let win = svc.visible_window("s1");
        assert_eq!(win.items.len(), 1);
        assert_eq!(win.items[0].id(), "1");

        // t=2100 (100 + 2000): #2's sync_hold_timeout_ms expires -> #2 releases text!
        clock.set_ms(2_100);
        svc.tick().await;
        let win = svc.visible_window("s1");
        assert_eq!(win.items.len(), 2);
        assert_eq!(win.items[1].id(), "2");

        // t=2440: #1 finishes draining -> #2 starts playing -> fires first audible -> MUST NOT double-show!
        clock.set_ms(2_440);
        audio.take_playback();
        svc.tick().await;
        yield_tasks().await;
        let queued_samples2: usize = audio.keyed_playback().iter().map(|(_, p)| p.len()).sum();
        assert_eq!(queued_samples2, 960);
        let rendered2 = audio.render_next_packet(2_440_000_000).unwrap();
        assert_eq!(rendered2.1[0], 2_000);
        yield_tasks().await;
        svc.tick().await;

        let snaps = svc.tracked_snapshots();
        let s2 = snaps.iter().find(|e| e.id == 2).unwrap();
        assert_eq!(s2.shown_count, 1, "late audio must NEVER double-show text");
        assert_eq!(s2.play_count, 1, "late audio within start_deadline still plays");
    }

    // 2. SyncWithAudio with 3000ms timeout: #2 waits for its own first audible at 2440ms!
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        cfg.sync_hold_timeout_ms = 3_000;

        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );
        svc.submit(msg_req("s2", "k1", "一", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        clock.set_ms(100);
        svc.submit(msg_req("s2", "k2", "二", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;
        while audio.render_next_packet(1_820_000_000).is_some() {}
        yield_tasks().await;
        // Advance to t=2100: #1 is visible, #2 starts on device (`Starting`),
        // and #2 is NOT prematurely shown at t=2100 (< 3100)!
        clock.set_ms(2_100);
        svc.tick().await;
        yield_tasks().await;
        assert_eq!(svc.visible_window("s2").items.len(), 1);
        let _ = audio.render_next_packet(2_440_000_000).unwrap();
        clock.set_ms(2_440);
        yield_tasks().await;
        svc.tick().await;
        assert_eq!(svc.visible_window("s2").items.len(), 2);
    }

    // 3. Hung #1 releases text at 2000/2100ms AND releases playback gate at start_deadline (8000ms) so #2 plays!
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
        synth.insert_for_text("卡住", MockSynthBehavior::PendingForever);
        synth.insert_for_text("正常", MockSynthBehavior::Immediate(vec![vec![3_000i16; 960]]));
        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        cfg.sync_hold_timeout_ms = 2_000;
        cfg.tts.first_pcm_timeout_ms = 9_000;
        cfg.tts.start_deadline_ms = 8_000;

        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );
        svc.submit(msg_req("s3", "k1", "卡住", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        clock.set_ms(100);
        svc.submit(msg_req("s3", "k2", "正常", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;

        clock.set_ms(2_100);
        svc.tick().await;
        assert_eq!(svc.visible_window("s3").items.len(), 2);
        assert!(audio.keyed_playback().is_empty());

        // At 8000ms, #1 hits start_deadline_ms and releases playback gate -> #2 plays!
        clock.set_ms(8_000);
        svc.tick().await;
        yield_tasks().await;
        let queued3: usize = audio.keyed_playback().iter().map(|(_, p)| p.len()).sum();
        assert_eq!(queued3, 960);
        assert_eq!(audio.keyed_playback()[0].1[0], 3_000);
    }
}

#[tokio::test]
async fn five_steps_three_progress_supersede_queue_ttl_and_alert_protection() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));

    let cfg = base_config(DeliveryMode::AsyncTextFirst, BacklogPolicy::SupersedeProgress);
    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        gate,
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // P1 arrives and starts playing (already started -> MUST NOT be superseded!).
    svc.submit(msg_req("s1", "p1", "进度1", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;
    svc.tick().await;
    let pkt1 = audio.render_next_packet(10_000_000).unwrap();
    // Keep P1 playing on mock device.
    audio
        .play_keyed_24k(pkt1.0.unwrap(), vec![1_000; 480])
        .await
        .unwrap();
    yield_tasks().await;
    svc.tick().await;

    // Alert arrives (protected -> NEVER superseded!).
    clock.set_ms(100);
    svc.submit(msg_req("s1", "a1", "告警", true, DeliverySeverity::Alert))
        .await
        .unwrap();

    // P2 arrives while P1 is playing (unstarted progress, outside progress_min_interval_ms=500).
    clock.set_ms(600);
    svc.submit(msg_req("s1", "p2", "进度2", true, DeliverySeverity::Normal))
        .await
        .unwrap();

    // Other session's progress must NOT be superseded by s1.
    svc.submit(msg_req("s_other", "po", "他会话进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();

    // P3 arrives in same segment -> supersedes P2, leaves P1, Alert, and s_other untouched!
    clock.set_ms(1_200);
    svc.submit(msg_req("s1", "p3", "进度3", true, DeliverySeverity::Normal))
        .await
        .unwrap();

    let snaps = svc.tracked_snapshots();
    assert_eq!(
        snaps.iter().find(|e| e.session_id == "s1" && e.id == 1).unwrap().audio_stage,
        AudioStage::Playing
    );
    assert!(
        !matches!(
            snaps.iter().find(|e| e.session_id == "s1" && e.id == 2).unwrap().audio_stage,
            AudioStage::Terminal(AudioTerminalReason::Superseded)
        ),
        "Alert must never be superseded"
    );
    assert_eq!(
        snaps.iter().find(|e| e.session_id == "s1" && e.id == 3).unwrap().audio_stage,
        AudioStage::Terminal(AudioTerminalReason::Superseded)
    );
    assert!(
        !matches!(
            snaps.iter().find(|e| e.session_id == "s_other" && e.id == 1).unwrap().audio_stage,
            AudioStage::Terminal(AudioTerminalReason::Superseded)
        ),
        "Other session must not be superseded"
    );

    // Final F arrives -> supersedes unstarted P3!
    clock.set_ms(1_300);
    svc.submit(msg_req("s1", "f1", "最终结果", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    let snaps2 = svc.tracked_snapshots();
    assert_eq!(
        snaps2.iter().find(|e| e.session_id == "s1" && e.id == 4).unwrap().audio_stage,
        AudioStage::Terminal(AudioTerminalReason::Superseded)
    );
}

#[tokio::test]
async fn audio_only_promotes_protected_on_failure_and_keeps_original_id_order() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Fail("upstream 503".into()));
    let cfg = base_config(DeliveryMode::AudioOnly, BacklogPolicy::Queue);

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio),
        gate,
        Some(synth),
        Some(clock),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // #1 ordinary progress fails -> stays HistoryOnly
    svc.submit(msg_req("sa", "k1", "普通进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    // #2 alert fails -> promoted to Visible
    svc.submit(msg_req("sa", "k2", "重要告警", true, DeliverySeverity::Alert))
        .await
        .unwrap();
    // #3 final fails -> promoted to Visible
    svc.submit(msg_req("sa", "k3", "最终结论", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;

    let win = svc.visible_window("sa");
    assert_eq!(
        win.items,
        vec![
            UserMessageItem::Alert {
                id: "2".into(),
                text: "重要告警".into(),
            },
            UserMessageItem::Final {
                id: "3".into(),
                text: "最终结论".into(),
            },
        ]
    );
}

#[tokio::test]
async fn active_backpressure_does_not_trip_stream_idle_timeout() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();

    // #1 never ready (blocks playback gate); #2 pushes two chunks that exceed buffered_ms_per_job (240ms = 5760 samples)
    let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
    synth.insert_for_text("head", MockSynthBehavior::PendingForever);
    let g2a = Arc::new(Notify::new());
    let g2b = Arc::new(Notify::new());
    synth.insert_for_text(
        "backpressured",
        MockSynthBehavior::StepGated(vec![
            (Arc::clone(&g2a), vec![500i16; 4_000]),
            (Arc::clone(&g2b), vec![500i16; 4_000]),
        ]),
    );

    let mut cfg = base_config(DeliveryMode::AsyncTextFirst, BacklogPolicy::Queue);
    cfg.tts.buffered_ms_per_job = 240; // 5760 samples
    cfg.tts.stream_idle_timeout_ms = 2_000;
    cfg.tts.start_deadline_ms = 20_000;
    cfg.tts.first_pcm_timeout_ms = 20_000;

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio),
        gate,
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    svc.submit(msg_req("sb", "k1", "head", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    svc.submit(msg_req("sb", "k2", "backpressured", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;

    // Release both chunks of #2 so chunk 2 blocks on active backpressure.
    g2a.notify_one();
    yield_tasks().await;
    g2b.notify_one();
    yield_tasks().await;

    // Advance past stream_idle_timeout_ms (2000ms -> 5000ms) while backpressured.
    clock.set_ms(5_000);
    svc.tick().await;
    let s2 = svc
        .tracked_snapshots()
        .into_iter()
        .find(|e| e.id == 2)
        .unwrap();
    assert!(s2.backpressured);
    assert_ne!(
        s2.audio_stage,
        AudioStage::Terminal(AudioTerminalReason::StreamIdleTimeout)
    );
}

#[tokio::test]
async fn emergency_stop_and_barge_in_prevent_resurrection_and_preserve_protected_text() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_500i16; 960]]));
    let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        gate,
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // Held progress + held final
    svc.submit(msg_req("se", "k1", "进行中", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    svc.submit(msg_req("se", "k2", "关键结论", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;
    svc.tick().await;
    assert!(svc.visible_window("se").items.is_empty());

    // Esc×2 / Stop while held/starting!
    svc.emergency_stop().await;
    assert!(audio.flush_count() >= 1);

    // Protected Final becomes visible silently (once), held progress moves to HistoryOnly!
    let win = svc.visible_window("se");
    assert_eq!(
        win.items,
        vec![UserMessageItem::Final {
            id: "2".into(),
            text: "关键结论".into(),
        }]
    );

    // Late tick / late callbacks cannot resurrect old audio or double-show text!
    clock.set_ms(5_000);
    svc.tick().await;
    let snaps = svc.tracked_snapshots();
    assert_eq!(snaps.iter().find(|e| e.id == 1).unwrap().text_state, TextGateState::HistoryOnly);
    assert_eq!(snaps.iter().find(|e| e.id == 2).unwrap().shown_count, 1);
    assert_eq!(snaps.iter().find(|e| e.id == 2).unwrap().play_count, 0);
}

#[tokio::test]
async fn sqlite_restart_recovery_restores_protected_without_replaying_audio() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("resident_delivery.sqlite3");
    let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);

    // First daemon run: admit held progress, held final, and artifact, then crash before audio renders.
    {
        let store = DeliveryStore::open(&db).unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio),
            gate,
            Some(synth),
            Some(ManualDeliveryClock::new(10)),
            cfg.clone(),
            TtsSynthesisRequest::default(),
        );
        svc.submit(msg_req("sr", "c1", "未亮进度", true, DeliverySeverity::Normal))
            .await
            .unwrap();
        svc.submit(msg_req("sr", "c2", "崩溃前结论", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        svc.submit(DeliverySubmitRequest {
            session_id: "sr".into(),
            task_id: "t1".into(),
            input_segment_id: "seg1".into(),
            call_key: "c3".into(),
            payload: DeliverySubmitPayload::Artifact(SendArtifactArgs {
                title: "diff.patch".into(),
                kind: ArtifactKind::Diff,
                content: "+new line\n".into(),
                language: Some("diff".into()),
            }),
        })
        .await
        .unwrap();
        svc.store().shutdown();
    }

    // Second daemon run after restart.
    let store2 = DeliveryStore::open(&db).unwrap();
    let hub2 = RuntimeEventHub::default();
    let audio2 = Arc::new(MockAudio::new());
    let gate2 = AudioDuplexGate::new();
    let synth2 = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
    let svc2 = UserMessageDeliveryService::new(
        store2,
        hub2.clone(),
        Some(audio2),
        gate2,
        Some(synth2.clone()),
        Some(ManualDeliveryClock::new(100)),
        cfg,
        TtsSynthesisRequest::default(),
    );

    svc2.recover_after_restart().await.unwrap();
    let win = svc2.visible_window("sr");
    assert_eq!(
        win.items,
        vec![
            UserMessageItem::Final {
                id: "2".into(),
                text: "崩溃前结论".into(),
            },
            UserMessageItem::Artifact {
                id: "3".into(),
                title: "diff.patch".into(),
            },
        ]
    );
    // Old audio must NEVER replay on restart!
    assert_eq!(synth2.open_count(), 0);
    // Replay same call key after restart returns exact same id; different args returns id_conflict!
    let replay = svc2
        .submit(msg_req("sr", "c2", "崩溃前结论", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(replay.id, "2");
    let conflict = svc2
        .submit(msg_req("sr", "c2", "篡改内容", false, DeliverySeverity::Normal))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), "id_conflict");
}

#[tokio::test]
async fn r1_l2_tts_sanitizes_url_queries_and_secrets_before_synthesizer() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
    let cfg = base_config(DeliveryMode::AsyncTextFirst, BacklogPolicy::Queue);

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio),
        gate,
        Some(synth.clone()),
        Some(clock),
        cfg,
        TtsSynthesisRequest::default(),
    );

    let raw = "结果如下:\n  https://example.test/api?token=sk-secret999999999999\n  done";
    svc.submit(msg_req("s-san", "k1", raw, false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;

    let spoken = synth.opened_texts();
    assert_eq!(spoken.len(), 1);
    assert!(
        !spoken[0].contains("sk-secret") && !spoken[0].contains("?token="),
        "TTS outbound text leaked URL query or secret: {:?}",
        spoken[0]
    );
    assert!(spoken[0].contains("https://example.test/api"));
    assert!(spoken[0].contains("\n  "));
}

#[tokio::test]
async fn r1_l3_streaming_pcm_pump_drains_all_chunks_and_cross_stage_idle_timeout_frees_gate() {
    // Part A: 2 chunks (960 samples value 1000, then 960 samples value 2000 after first audible renders)
    // must ALL be streamed to the device and drain cleanly to Completed.
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let g1 = Arc::new(Notify::new());
        let g2 = Arc::new(Notify::new());
        let synth = MockSynthesizer::new(MockSynthBehavior::StepGated(vec![
            (Arc::clone(&g1), vec![1_000i16; 960]),
            (Arc::clone(&g2), vec![2_000i16; 960]),
        ]));
        let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );

        svc.submit(msg_req("s-stream", "k1", "分段播放", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        g1.notify_one();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;

        // Render first batch of samples (value 1000) -> enters Playing.
        let mut rendered_samples = Vec::new();
        while let Some((_, pkt)) = audio.render_next_packet(10_000_000) {
            rendered_samples.extend_from_slice(&pkt);
        }
        assert_eq!(rendered_samples.len(), 960);
        assert!(rendered_samples.iter().all(|&s| s == 1_000));
        clock.set_ms(160);
        svc.tick().await;
        assert_eq!(svc.tracked_snapshots()[0].audio_stage, AudioStage::Playing);

        // Release second chunk (value 2000) while already Playing -> pump must stream it!
        g2.notify_one();
        for _ in 0..8 {
            yield_tasks().await;
            svc.tick().await;
        }
        while let Some((_, pkt)) = audio.render_next_packet(180_000_000) {
            rendered_samples.extend_from_slice(&pkt);
        }
        assert_eq!(
            rendered_samples.len(),
            1_920,
            "streaming pump must deliver subsequent chunks after first audible"
        );
        assert!(rendered_samples[960..].iter().all(|&s| s == 2_000));

        clock.set_ms(220);
        svc.tick().await;
        assert_eq!(
            svc.tracked_snapshots()[0].audio_stage,
            AudioStage::Terminal(AudioTerminalReason::Completed)
        );
    }

    // Part B: Mid-stream stall AFTER entering Playing exceeds stream_idle_timeout_ms ->
    // terminates #1 with StreamIdleTimeout and lets #2 play!
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let g1 = Arc::new(Notify::new());
        let g2_never = Arc::new(Notify::new());
        let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![3_000i16; 960]]));
        synth.insert_for_text(
            "会卡住的流",
            MockSynthBehavior::StepGated(vec![
                (Arc::clone(&g1), vec![1_000i16; 960]),
                (Arc::clone(&g2_never), vec![2_000i16; 960]),
            ]),
        );
        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        cfg.tts.stream_idle_timeout_ms = 2_000;
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );

        svc.submit(msg_req("s-stall", "k1", "会卡住的流", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        svc.submit(msg_req("s-stall", "k2", "第二句", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        g1.notify_one();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;
        while audio.render_next_packet(10_000_000).is_some() {}
        clock.set_ms(50);
        svc.tick().await;
        assert_eq!(
            svc.tracked_snapshots().iter().find(|e| e.id == 1).unwrap().audio_stage,
            AudioStage::Playing
        );

        // Advance past stream_idle_timeout_ms (2000ms) while Playing and NOT backpressured!
        clock.set_ms(2_200);
        svc.tick().await;
        yield_tasks().await;
        assert_eq!(
            svc.tracked_snapshots().iter().find(|e| e.id == 1).unwrap().audio_stage,
            AudioStage::Terminal(AudioTerminalReason::StreamIdleTimeout)
        );
        // Gate is freed -> #2 starts and queues its 3000-amplitude samples!
        svc.tick().await;
        yield_tasks().await;
        let rendered2 = audio.render_next_packet(2_220_000_000).unwrap();
        assert_eq!(rendered2.1[0], 3_000);
    }

    // Part C: t171 zero timeouts disable hard cutoffs cleanly.
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        cfg.sync_hold_timeout_ms = 0;
        cfg.tts.first_pcm_timeout_ms = 0;
        cfg.tts.stream_idle_timeout_ms = 0;
        cfg.tts.start_deadline_ms = 0;
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );
        svc.submit(msg_req("s-zero", "k1", "无限等待", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        clock.set_ms(120_000);
        svc.tick().await;
        let snap = &svc.tracked_snapshots()[0];
        assert_eq!(snap.audio_stage, AudioStage::Synthesizing);
        assert_eq!(snap.text_state, TextGateState::Held);
    }
}

#[tokio::test]
async fn r1_l4_first_audible_honors_playback_ns_and_superseded_starting_renders_zero_samples() {
    // Part A: Hardware callback reports playback_ns = 120ms while clock is 0ms -> text stays held until 120ms!
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
        let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );

        svc.submit(msg_req("s-ts", "k1", "按时亮字", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;

        let _ = audio.render_next_packet(120_000_000).unwrap();
        yield_tasks().await;
        svc.tick().await;
        assert!(
            svc.visible_window("s-ts").items.is_empty(),
            "text must NOT appear at t=0 when playback_ns is 120ms"
        );

        clock.set_ms(119);
        svc.tick().await;
        assert!(svc.visible_window("s-ts").items.is_empty());

        clock.set_ms(120);
        svc.tick().await;
        assert_eq!(svc.visible_window("s-ts").items.len(), 1);
        assert_eq!(svc.tracked_snapshots()[0].shown_count, 1);
    }

    // Part B: Progress #1 enters Starting (packets queued on device), then Final #2 supersedes it
    // before #1 renders -> renderer MUST skip #1's cancelled key with ZERO non-silent samples!
    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open_in_memory().unwrap();
        let hub = RuntimeEventHub::default();
        let audio = Arc::new(MockAudio::new());
        let gate = AudioDuplexGate::new();
        let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![2_222i16; 960]]));
        synth.insert_for_text(
            "旧进度",
            MockSynthBehavior::Immediate(vec![vec![1_111i16; 960]]),
        );
        let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::SupersedeProgress);
        cfg.progress_min_interval_ms = 0;
        let svc = UserMessageDeliveryService::new(
            store,
            hub,
            Some(audio.clone()),
            gate,
            Some(synth),
            Some(clock.clone()),
            cfg,
            TtsSynthesisRequest::default(),
        );

        svc.submit(msg_req("s-sup", "p1", "旧进度", true, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;
        assert_eq!(svc.tracked_snapshots()[0].audio_stage, AudioStage::Starting);

        // Final arrives before renderer outputs #1 -> supersedes #1 and cancels its playback key!
        svc.submit(msg_req("s-sup", "f1", "新结论", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;

        let mut rendered_values = Vec::new();
        while let Some((_, pkt)) = audio.render_next_packet(50_000_000) {
            rendered_values.push(pkt[0]);
        }
        assert!(
            !rendered_values.contains(&1_111),
            "superseded Starting entry must NEVER render non-silent samples: {rendered_values:?}"
        );
        assert!(
            rendered_values.contains(&2_222),
            "final entry must render cleanly: {rendered_values:?}"
        );
    }
}

#[tokio::test]
async fn r1_l5_session_barge_in_isolates_other_sessions() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let g_one = Arc::new(Notify::new());
    let g_two = Arc::new(Notify::new());
    let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
    synth.insert_for_text(
        "会话一结论",
        MockSynthBehavior::Gated {
            gate: Arc::clone(&g_one),
            chunks: vec![vec![1_000i16; 960]],
        },
    );
    synth.insert_for_text(
        "会话二结论",
        MockSynthBehavior::Gated {
            gate: Arc::clone(&g_two),
            chunks: vec![vec![2_000i16; 960]],
        },
    );
    let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        gate,
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    svc.submit(msg_req("one", "k1", "会话一结论", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    svc.submit(msg_req("two", "k2", "会话二结论", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;

    // Barge-in ONLY session "one" -> "one" is Interrupted (text promoted), "two" stays untouched!
    svc.barge_in("one").await;
    let snaps = svc.tracked_snapshots();
    assert_eq!(
        snaps.iter().find(|e| e.session_id == "one").unwrap().audio_stage,
        AudioStage::Terminal(AudioTerminalReason::Interrupted)
    );
    assert_eq!(svc.visible_window("one").items.len(), 1);
    assert!(
        !matches!(
            snaps.iter().find(|e| e.session_id == "two").unwrap().audio_stage,
            AudioStage::Terminal(_)
        ),
        "session two must NOT be interrupted by barge_in(one)"
    );

    // Session "two" continues synthesis and plays cleanly!
    g_two.notify_one();
    yield_tasks().await;
    svc.tick().await;
    yield_tasks().await;
    let rendered = audio.render_next_packet(20_000_000).unwrap();
    assert_eq!(rendered.1[0], 2_000);
}

#[tokio::test]
async fn r1_l6_serialized_admission_capacity_full_replay_and_coalesced_call_keys() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let audio = Arc::new(MockAudio::new());
    let gate = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    cfg.pending_limit = 2;
    cfg.protected_reserve = 1;
    cfg.progress_dedupe_ms = 2_000;
    cfg.progress_min_interval_ms = 500;

    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio),
        gate,
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // Concurrent join! of 3 protected Finals with pending_limit=2: strictly 2 succeed, 1 QueueFull!
    let (r1, r2, r3) = tokio::join!(
        svc.submit(msg_req("sc", "c1", "一", false, DeliverySeverity::Normal)),
        svc.submit(msg_req("sc", "c2", "二", false, DeliverySeverity::Normal)),
        svc.submit(msg_req("sc", "c3", "三", false, DeliverySeverity::Normal)),
    );
    let results = [r1, r2, r3];
    let ok_count = results.iter().filter(|r| r.is_ok()).count();
    let qf_count = results
        .iter()
        .filter(|r| matches!(r, Err(e) if e.code() == "queue_full"))
        .count();
    assert_eq!(ok_count, 2, "pending_limit=2 must never be breached concurrently");
    assert_eq!(qf_count, 1);

    // Replaying an already-accepted call_key while queue is FULL must return original id, NOT QueueFull!
    let replay = svc
        .submit(msg_req("sc", "c1", "一", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(replay.id, results[0].as_ref().unwrap().id);
    // Reusing call_key with different args while full returns IdConflict!
    let conflict = svc
        .submit(msg_req("sc", "c1", "篡改", false, DeliverySeverity::Normal))
        .await
        .unwrap_err();
    assert_eq!(conflict.code(), "id_conflict");

    // Coalesced call_key idempotency across dedupe window + progress_min_interval_ms enforcement:
    let store2 = DeliveryStore::open_in_memory().unwrap();
    let mut cfg2 = base_config(DeliveryMode::TextOnly, BacklogPolicy::Queue);
    cfg2.progress_dedupe_ms = 2_000;
    cfg2.progress_min_interval_ms = 500;
    let svc2 = UserMessageDeliveryService::new(
        store2,
        RuntimeEventHub::default(),
        Some(Arc::new(MockAudio::new())),
        AudioDuplexGate::new(),
        Some(MockSynthesizer::new(MockSynthBehavior::PendingForever)),
        Some(clock.clone()),
        cfg2,
        TtsSynthesisRequest::default(),
    );
    let a1 = svc2
        .submit(msg_req("sd", "k1", "相同进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    let a2 = svc2
        .submit(msg_req("sd", "k2", "相同进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(a1.id, "1");
    assert_eq!(a2.id, "1", "same-text progress coalesces within progress_dedupe_ms");

    // Different-text progress in queue mode within progress_min_interval_ms=500 is NOT
    // coalesced into the old id, while same-text progress coalesces and Alert is NEVER throttled.
    clock.set_ms(200);
    let a3 = svc2
        .submit(msg_req("sd", "k3", "高频进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(
        a3.id, "2",
        "distinct progress body in queue mode must keep its own id instead of coalescing into old id"
    );
    let a3_same = svc2
        .submit(msg_req("sd", "k3b", "高频进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(a3_same.id, "2", "same-text progress coalesces within progress_min_interval_ms");
    let alert = svc2
        .submit(msg_req("sd", "k_alert", "紧急告警", true, DeliverySeverity::Alert))
        .await
        .unwrap();
    assert_eq!(alert.id, "3", "Alert must NEVER be throttled by progress_min_interval_ms");

    // After 2100ms (past progress_dedupe_ms), replaying k2 STILL returns id=1 (idempotent)!
    clock.set_ms(2_100);
    let a2_replay = svc2
        .submit(msg_req("sd", "k2", "相同进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(
        a2_replay.id, "1",
        "coalesced call_key replay past dedupe window must keep original id"
    );
}

#[tokio::test]
async fn r1_l7_audio_only_unplayed_protected_promotes_once_on_restart_and_cursor_paginates() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("audio_only_recovery.sqlite3");
    let cfg = base_config(DeliveryMode::AudioOnly, BacklogPolicy::Queue);

    {
        let clock = ManualDeliveryClock::new(0);
        let store = DeliveryStore::open(&db).unwrap();
        let audio = Arc::new(MockAudio::new());
        let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
        synth.insert_for_text("未播结论", MockSynthBehavior::PendingForever);
        let svc = UserMessageDeliveryService::new(
            store,
            RuntimeEventHub::default(),
            Some(audio.clone()),
            AudioDuplexGate::new(),
            Some(synth),
            Some(clock.clone()),
            cfg.clone(),
            TtsSynthesisRequest::default(),
        );

        // #1: audio_only protected Final that finishes playing cleanly -> transitions to HistoryOnly.
        svc.submit(msg_req("sa", "k1", "已播结论", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        yield_tasks().await;
        svc.tick().await;
        yield_tasks().await;
        while audio.render_next_packet(10_000_000).is_some() {}
        clock.set_ms(50);
        svc.tick().await;
        yield_tasks().await;
        assert_eq!(
            svc.tracked_snapshots()[0].audio_stage,
            AudioStage::Terminal(AudioTerminalReason::Completed)
        );

        // #2: audio_only protected Final whose synthesis never finishes before crash -> AudioPending.
        svc.submit(msg_req("sa", "k2", "未播结论", false, DeliverySeverity::Normal))
            .await
            .unwrap();
        // #3: another visible artifact to test cursor pagination.
        svc.submit(DeliverySubmitRequest {
            session_id: "sa".into(),
            task_id: "t1".into(),
            input_segment_id: "seg1".into(),
            call_key: "k3".into(),
            payload: DeliverySubmitPayload::Artifact(SendArtifactArgs {
                title: "note.md".into(),
                kind: ArtifactKind::Markdown,
                content: "body".into(),
                language: None,
            }),
        })
        .await
        .unwrap();
        // Wait briefly for async visibility update of #1 to settle before shutdown.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        svc.store().shutdown();
    }

    // Reopen SQLite after restart.
    let store2 = DeliveryStore::open(&db).unwrap();
    let svc2 = UserMessageDeliveryService::new(
        store2,
        RuntimeEventHub::default(),
        Some(Arc::new(MockAudio::new())),
        AudioDuplexGate::new(),
        Some(MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]))),
        Some(ManualDeliveryClock::new(100)),
        cfg,
        TtsSynthesisRequest::default(),
    );
    svc2.recover_after_restart().await.unwrap();

    // Only unplayed #2 (promoted from AudioPending) and artifact #3 are visible; cleanly-spoken #1 is NOT popped!
    let win = svc2.visible_window("sa");
    let visible_ids: Vec<&str> = win.items.iter().map(UserMessageItem::id).collect();
    assert_eq!(visible_ids, vec!["2", "3"]);

    // Cursor pagination (`before_id`): fetch last 2 -> ["2", "3"], then before_id=2 -> ["1"]!
    let page1 = svc2.list_history_before("sa".into(), None, 2).await.unwrap();
    assert_eq!(
        page1.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["2", "3"]
    );
    let page2 = svc2.list_history_before("sa".into(), Some(2), 2).await.unwrap();
    assert_eq!(
        page2.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["1"]
    );
}

#[tokio::test]
async fn r1_l8_event_bus_isolates_local_public_seq_from_remote_user_message_watermark() {
    use divekit_contract::OverlaySessionState;
    use kiki_dive_contract::RuntimeEventPayload;

    let daemon_hub = RuntimeEventHub::default();
    let console_hub = RuntimeEventHub::default();

    // Advance console local public seq to 3 before any daemon user.message arrives.
    for _ in 0..3 {
        console_hub.publish(
            "local-console",
            None,
            RuntimeEventPayload::SessionState {
                state: OverlaySessionState::Idle,
                reason: None,
            },
        );
    }

    // Subscribing on console for a session with no messages yet MUST yield seq == 0 (NOT 3)!
    let (mut rx, snap) = console_hub.subscribe_with_session_snapshot("sess-r");
    assert_eq!(snap.seq, 0);
    let mut watermark = snap.seq;

    // Daemon publishes first visible window (seq == 1) and console relays it verbatim.
    let daemon_evt = daemon_hub.publish_user_message_window(
        "sess-r",
        UserMessageWindow {
            items: vec![UserMessageItem::Final {
                id: "1".into(),
                text: "首条可见".into(),
            }],
        },
    );
    assert_eq!(daemon_evt.seq, 1);
    console_hub.forward_daemon_event(daemon_evt);

    let forwarded = rx.recv().await.unwrap();
    assert!(
        forwarded.seq > watermark,
        "remote seq=1 must pass watermark={watermark}"
    );
    watermark = forwarded.seq;
    assert_eq!(watermark, 1);

    // Simulate daemon restart: console calls begin_remote_epoch() -> remote epoch advances
    // and cached snapshot resets so restarted daemon's seq=1 is accepted cleanly!
    let mut epoch_rx = console_hub.subscribe_remote_epoch();
    console_hub.begin_remote_epoch();
    epoch_rx.changed().await.unwrap();
    let (_rx2, reset_snap) = console_hub.subscribe_with_session_snapshot("sess-r");
    assert_eq!(reset_snap.seq, 0);
}

#[tokio::test]
async fn r2_l1_inflight_revocation_and_mute_during_store_wait_zero_http_post() {
    use cua_brain::catalog::{
        DiveToolCatalog, InvocationScope, TOOL_SEND_USER_MESSAGE, ToolCapability, ToolChannel,
        ViewFilter,
    };
    use divekit_contract::ExecutionEpoch;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let srv_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });

    let catalog = DiveToolCatalog::with_builtin_delivery().unwrap();
    let mut caps = BTreeSet::new();
    caps.insert(ToolCapability::HostDelivery);
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });

    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    cfg.tts.backend = TtsBackendKind::OpenAiCompatible;
    let mut tts_req = TtsSynthesisRequest::default();
    tts_req.backend = TtsBackendKind::OpenAiCompatible;
    tts_req.endpoint = Some(format!("http://{addr}/v1/audio/speech"));
    tts_req.local_only = true;
    tts_req.verified_pcm_24k_stream = true;

    // Case A: Fire latch_host_stop at the first real Pending (waiting on SQLite worker).
    {
        let store = DeliveryStore::open_in_memory().unwrap();
        let svc = UserMessageDeliveryService::new(
            store,
            RuntimeEventHub::default(),
            Some(Arc::new(MockAudio::new())),
            AudioDuplexGate::new(),
            Some(Arc::new(
                crate::models::tts::OpenAiCompatibleTts::new(None).unwrap(),
            )),
            Some(ManualDeliveryClock::new(0)),
            cfg.clone(),
            tts_req.clone(),
        );
        let port: Arc<dyn cua_brain::catalog::DeliveryPort> =
            Arc::new(crate::delivery::ArcDeliveryPort(Arc::clone(&svc)));
        let svc_chk = Arc::clone(&svc);
        let epoch = svc.authority_epoch();
        let scope = InvocationScope::new(
            "s-inflight-stop",
            "t1",
            "seg1",
            "k-stop-1",
            ToolChannel::Zenpi,
            epoch,
            true,
            caps.clone(),
            cfg.clone(),
            CancellationToken::new(),
            Some(port),
        )
        .with_live_revocation_check(Arc::new(move || {
            svc_chk.is_stopped_latched() || svc_chk.authority_epoch() != epoch
        }));

        let fut = view.invoke(
            TOOL_SEND_USER_MESSAGE,
            &scope,
            serde_json::json!({"text": "撤权拦截测试", "continue_work": false}),
        );
        tokio::pin!(fut);
        // Poll once to hit the first real Pending inside SQLite lookup/admit.
        let waker = futures::task::noop_waker_ref();
        let mut cx = std::task::Context::from_waker(waker);
        let first_poll = fut.as_mut().poll(&mut cx);
        assert!(first_poll.is_pending(), "expected first poll to pause on SQLite channel");

        // Trigger real host E-stop BEFORE resuming the future.
        svc.latch_host_stop(ExecutionEpoch(epoch.0 + 1), true);
        assert!(scope.is_revoked());
        let res = fut.await;
        assert!(
            matches!(res, Err(ref e) if e.code() == "closed"),
            "in-flight revoked invocation must fail with closed, got {res:?}"
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "revoked in-flight submit must trigger 0 HTTP TTS requests"
        );
    }

    // Case B: Fire set_speech_muted(true) at the first real Pending -> text accepted, 0 HTTP POST.
    {
        let store = DeliveryStore::open_in_memory().unwrap();
        let svc = UserMessageDeliveryService::new(
            store,
            RuntimeEventHub::default(),
            Some(Arc::new(MockAudio::new())),
            AudioDuplexGate::new(),
            Some(Arc::new(
                crate::models::tts::OpenAiCompatibleTts::new(None).unwrap(),
            )),
            Some(ManualDeliveryClock::new(0)),
            cfg.clone(),
            tts_req.clone(),
        );
        let port: Arc<dyn cua_brain::catalog::DeliveryPort> =
            Arc::new(crate::delivery::ArcDeliveryPort(Arc::clone(&svc)));
        let epoch = svc.authority_epoch();
        let scope = InvocationScope::new(
            "s-inflight-mute",
            "t1",
            "seg1",
            "k-mute-1",
            ToolChannel::Zenpi,
            epoch,
            true,
            caps,
            cfg,
            CancellationToken::new(),
            Some(port),
        );

        let fut = view.invoke(
            TOOL_SEND_USER_MESSAGE,
            &scope,
            serde_json::json!({"text": "静音拦截测试", "continue_work": false}),
        );
        tokio::pin!(fut);
        let waker = futures::task::noop_waker_ref();
        let mut cx = std::task::Context::from_waker(waker);
        let first_poll = fut.as_mut().poll(&mut cx);
        assert!(first_poll.is_pending());

        svc.set_speech_muted(true);
        let res = fut.await;
        assert!(res.is_ok(), "muted submit still preserves safe text delivery: {res:?}");
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            http_hits.load(Ordering::SeqCst),
            0,
            "muted in-flight submit must trigger 0 HTTP TTS requests"
        );
        assert_eq!(svc.visible_window("s-inflight-mute").items.len(), 1);
    }

    srv_task.abort();
}

#[tokio::test]
async fn r2_l1_resume_unlocks_duplex_gate_and_normal_rotation_does_not_latch_estop() {
    use divekit_contract::ExecutionEpoch;

    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let duplex = AudioDuplexGate::new();
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_800i16; 960]]));
    let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio.clone()),
        duplex.clone(),
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // 1. Non-latched rotation MUST NOT lock AudioDuplexGate into EmergencyStopped.
    svc.latch_host_stop(ExecutionEpoch(2), false);
    assert!(!svc.is_stopped_latched());
    svc.submit(msg_req("s-rot", "k1", "普通换代后发声", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..8 {
        tokio::task::yield_now().await;
        svc.tick().await;
    }
    assert!(
        !audio.playback().is_empty(),
        "normal epoch rotation must still allow new utterance to speak"
    );

    // 2. True E-stop latches both service and duplex gate; explicit resume unlocks both!
    let _ = audio.take_playback();
    svc.latch_host_stop(ExecutionEpoch(3), true);
    assert!(svc.is_stopped_latched());
    assert!(
        svc.submit(msg_req("s-rot", "k2", "急停期间拒收", false, DeliverySeverity::Normal))
            .await
            .is_err()
    );

    clock.set_ms(500);
    svc.resume_host_authority(ExecutionEpoch(4));
    assert!(!svc.is_stopped_latched());
    svc.submit(msg_req("s-rot", "k3", "恢复后新代发声", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..10 {
        tokio::task::yield_now().await;
        svc.tick().await;
    }
    assert!(
        !audio.playback().is_empty(),
        "recovered epoch must pass AudioDuplexGate and play audible samples (not GateDenied)"
    );
}

#[tokio::test]
async fn r2_l2_exceeded_budget_does_not_preblock_openai_tts_and_records_unpriced() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let http_hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&http_hits);
    let srv_task = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 2048];
            let _ = sock.read(&mut buf).await;
            let pcm: Vec<u8> = vec![1_500i16; 960]
                .into_iter()
                .flat_map(i16::to_le_bytes)
                .collect();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: audio/pcm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm.len()
            );
            let _ = sock.write_all(header.as_bytes()).await;
            let _ = sock.write_all(&pcm).await;
        }
    });

    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    cfg.tts.backend = TtsBackendKind::OpenAiCompatible;
    let mut tts_req = TtsSynthesisRequest::default();
    tts_req.backend = TtsBackendKind::OpenAiCompatible;
    tts_req.endpoint = Some(format!("http://{addr}/v1/audio/speech"));
    tts_req.local_only = true;
    tts_req.verified_pcm_24k_stream = true;

    // 1. Exceeded BudgetGuard / SessionMeter must NOT pre-block outbound TTS (GAP-13: accounting only).
    let over_meter = crate::models::SessionMeter::new(Some(1));
    over_meter.record_micro_usd(100);
    assert!(over_meter.exceeded(), "precondition: meter starts over limit");
    let svc_over = UserMessageDeliveryService::new(
        DeliveryStore::open_in_memory().unwrap(),
        RuntimeEventHub::default(),
        Some(Arc::new(MockAudio::new())),
        AudioDuplexGate::new(),
        Some(Arc::new(crate::models::tts::OpenAiCompatibleTts::new(None).unwrap())),
        Some(ManualDeliveryClock::new(0)),
        cfg.clone(),
        tts_req.clone(),
    );
    svc_over.bind_session_budget(Some(crate::models::BudgetGuard::new(|| true)));
    svc_over.bind_session_meter(Some(over_meter.clone()));
    svc_over
        .submit(msg_req("s-budget", "k1", "超预算仍播报", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(15)).await;
        svc_over.tick().await;
        if http_hits.load(Ordering::SeqCst) >= 1 && over_meter.has_unknown() {
            break;
        }
    }
    assert_eq!(
        http_hits.load(Ordering::SeqCst),
        1,
        "exceeded budget must not pre-block outbound TTS (GAP-13 accounting-only)"
    );
    assert!(
        over_meter.has_unknown(),
        "outbound TTS must still record unpriced usage onto the exceeded SessionMeter"
    );

    // 2. Under-budget SessionMeter -> HTTP POST == 2 and meter records unpriced TTS usage.
    let meter = crate::models::SessionMeter::new(Some(10_000_000));
    let svc_ok = UserMessageDeliveryService::new(
        DeliveryStore::open_in_memory().unwrap(),
        RuntimeEventHub::default(),
        Some(Arc::new(MockAudio::new())),
        AudioDuplexGate::new(),
        Some(Arc::new(crate::models::tts::OpenAiCompatibleTts::new(None).unwrap())),
        Some(ManualDeliveryClock::new(0)),
        cfg,
        tts_req,
    );
    svc_ok.bind_session_meter(Some(meter.clone()));
    svc_ok
        .submit(msg_req("s-budget-ok", "k2", "预算内合成", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(15)).await;
        svc_ok.tick().await;
        if meter.has_unknown() {
            break;
        }
    }
    assert_eq!(http_hits.load(Ordering::SeqCst), 2);
    assert!(
        meter.has_unknown(),
        "successful OpenAI-compatible TTS must record unpriced usage back onto SessionMeter"
    );

    srv_task.abort();
}

#[tokio::test]
async fn r2_l2_queued_utterance_freezes_synthesizer_target_across_config_reload() {
    use std::time::Duration;

    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let gate = Arc::new(tokio::sync::Notify::new());

    let synth_old = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_000i16; 960]]));
    synth_old.insert_for_text(
        "第一句占位",
        MockSynthBehavior::Gated {
            gate: Arc::clone(&gate),
            chunks: vec![vec![1_000i16; 960]],
        },
    );
    let synth_new = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![2_000i16; 960]]));

    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    cfg.tts.synthesis_parallelism = 1;

    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio),
        AudioDuplexGate::new(),
        Some(synth_old.clone()),
        Some(clock),
        cfg.clone(),
        TtsSynthesisRequest::default(),
    );

    // Submit utterance #1 (holds the single synth permit) and utterance #2 (queued behind #1).
    svc.submit(msg_req("s-freeze", "k1", "第一句占位", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    tokio::task::yield_now().await;
    svc.submit(msg_req("s-freeze", "k2", "第二句已受理", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    tokio::task::yield_now().await;

    // Hot-reload global synthesizer to `synth_new` while #2 is still waiting for its permit.
    svc.update_config(cfg, TtsSynthesisRequest::default(), Some(synth_new.clone()));

    // Release #1 so #2 can now run synthesis.
    gate.notify_one();
    for _ in 0..15 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        svc.tick().await;
    }

    assert_eq!(
        synth_old.opened_texts(),
        vec!["第一句占位".to_owned(), "第二句已受理".to_owned()],
        "utterance #2 admitted before config reload must stick to its frozen original synthesizer"
    );
    assert!(
        synth_new.opened_texts().is_empty(),
        "new synthesizer must NOT receive text admitted before reload"
    );
}

#[tokio::test]
async fn r2_l3_small_first_chunk_plus_large_second_chunk_never_deadlocks() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());

    // Exact R2 counterexample: prebuffer=40ms (960 samples), buffered_ms_per_job=80ms (1920 samples),
    // chunks = 20ms (480 samples) followed by 70ms (1680 samples).
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![
        vec![1_200i16; 480],
        vec![1_400i16; 1_680],
    ]));
    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::Queue);
    cfg.tts.prebuffer_ms = 40;
    cfg.tts.buffered_ms_per_job = 80;
    cfg.tts.start_deadline_ms = 60_000;

    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio.clone()),
        AudioDuplexGate::new(),
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    svc.submit(msg_req("s-l3", "k1", "合法切块不死锁", false, DeliverySeverity::Normal))
        .await
        .unwrap();

    // Even at t=100ms (well before 60s deadline), incremental slicing reaches prebuffer=960,
    // starts playback, drains backpressure, and plays all 2,160 samples to Completed!
    for step in 0..16 {
        clock.set_ms(step * 10);
        tokio::task::yield_now().await;
        svc.tick().await;
        while audio.render_next_packet((step * 10 + 5) * 1_000_000).is_some() {}
    }
    clock.set_ms(200);
    svc.tick().await;
    yield_tasks().await;

    let total_played: usize = audio.rendered_log().iter().map(|(_, p)| p.len()).sum();
    assert_eq!(total_played, 480 + 1_680);
    let snap = svc.tracked_snapshots();
    assert_eq!(
        snap[0].audio_stage,
        AudioStage::Terminal(AudioTerminalReason::Completed)
    );
}

#[tokio::test]
async fn r2_l5_superseded_pending_ack_does_not_let_final_speak_before_ack() {
    use std::time::Duration;

    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let duplex = AudioDuplexGate::new();
    duplex.set_speaker_half_duplex_gate(true);
    let (_uplink_id, mut cmd_rx) = duplex.register_uplink(); // intentionally never ACKs

    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![2_000i16; 960]]));
    let cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::SupersedeProgress);
    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio.clone()),
        duplex.clone(),
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );
    svc.set_duplex_timings(180, 150);

    // 1. Progress enters Starting and sends close cmd, but uplink holds ACK.
    svc.submit(msg_req("s-l5", "k1", "旧进度", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..6 {
        tokio::task::yield_now().await;
        svc.tick().await;
    }
    let _cmd1 = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
        .await
        .unwrap()
        .expect("progress sent gate close cmd");
    assert!(audio.playback().is_empty());

    // 2. 25 ms later, Final supersedes progress while uplink STILL has not ACKed!
    clock.set_ms(25);
    svc.submit(msg_req("s-l5", "k2", "替代最终句", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    for _ in 0..6 {
        tokio::task::yield_now().await;
        svc.tick().await;
    }
    // Final MUST send its own gate close command and MUST NOT speak before ACK!
    let _cmd2 = tokio::time::timeout(Duration::from_secs(1), cmd_rx.recv())
        .await
        .unwrap()
        .expect("superseding Final must wait for real uplink close ACK");
    assert!(
        audio.playback().is_empty(),
        "Final must emit 0 samples while uplink close ACK is unconfirmed"
    );

    // 3. After gate_timeout_ms elapses with no ACK, Final degrades cleanly to visible text (0 audio).
    tokio::time::sleep(Duration::from_millis(240)).await;
    for _ in 0..6 {
        tokio::task::yield_now().await;
        svc.tick().await;
    }
    assert!(audio.playback().is_empty());
    let win = svc.visible_window("s-l5");
    assert_eq!(win.items.len(), 1);
    assert_eq!(win.items[0].id(), "2");
}

#[tokio::test]
async fn r2_l6_full_queue_supersedes_unstarted_progress_before_reject() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let synth = MockSynthesizer::new(MockSynthBehavior::PendingForever);
    let mut cfg = base_config(DeliveryMode::SyncWithAudio, BacklogPolicy::SupersedeProgress);
    cfg.pending_limit = 2;
    cfg.protected_reserve = 1; // non-protected cap = 1

    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio),
        AudioDuplexGate::new(),
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // Fill the single non-protected slot with an unstarted progress.
    let p1 = svc
        .submit(msg_req("s-l6", "k1", "进度一", true, DeliverySeverity::Normal))
        .await
        .unwrap();
    assert_eq!(p1.id, "1");

    // 1000 ms later, a newer distinct progress in the same segment MUST supersede
    // the unstarted progress instead of failing with QueueFull!
    clock.set_ms(1_000);
    let p2 = svc
        .submit(msg_req("s-l6", "k2", "进度二", true, DeliverySeverity::Normal))
        .await
        .expect("new progress should supersede unstarted progress when non-protected cap is full");
    assert_eq!(p2.id, "2");

    // Protected reserve slot still accepts Final cleanly.
    let f = svc
        .submit(msg_req("s-l6", "k3", "最终结论", false, DeliverySeverity::Normal))
        .await
        .expect("protected reserve remains available for Final");
    assert_eq!(f.id, "3");
}

#[tokio::test]
async fn r2_l7_completed_audio_only_stays_history_only_after_mute() {
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let synth = MockSynthesizer::new(MockSynthBehavior::Immediate(vec![vec![1_600i16; 960]]));
    let cfg = base_config(DeliveryMode::AudioOnly, BacklogPolicy::Queue);

    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio.clone()),
        AudioDuplexGate::new(),
        Some(synth),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    svc.submit(msg_req("s-l7", "k1", "健康播完纯音频", false, DeliverySeverity::Normal))
        .await
        .unwrap();
    yield_tasks().await;
    svc.tick().await;
    yield_tasks().await;
    while audio.render_next_packet(10_000_000).is_some() {}
    clock.set_ms(50);
    svc.tick().await;
    yield_tasks().await;

    let snaps = svc.tracked_snapshots();
    assert_eq!(
        snaps[0].audio_stage,
        AudioStage::Terminal(AudioTerminalReason::Completed)
    );
    assert_eq!(snaps[0].play_count, 1);
    assert!(svc.visible_window("s-l7").items.is_empty());

    // Now mute speech: cleanly completed audio_only MUST stay hidden (HistoryOnly)!
    svc.set_speech_muted(true);
    assert!(
        svc.visible_window("s-l7").items.is_empty(),
        "completed audio_only must remain hidden after later speech mute"
    );
    let hist = svc.list_history("s-l7".into(), 10).await.unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].visibility, PersistedVisibility::HistoryOnly);
}

#[tokio::test]
async fn zero_throttle_dedupe_ttl_delivers_all_messages_and_allows_non_root_sessions() {
    use cua_brain::tool_catalog::{DeliveryPort, InvocationScope, ToolCapability, ToolChannel};
    use kiki_dive_contract::ArtifactKind;
    use std::collections::BTreeSet;
    use tokio_util::sync::CancellationToken;

    let clock = ManualDeliveryClock::new(1_000);
    let store = DeliveryStore::open_in_memory().unwrap();
    let audio = Arc::new(MockAudio::new());
    let duplex = AudioDuplexGate::new();
    let mut cfg = base_config(DeliveryMode::TextOnly, BacklogPolicy::Queue);
    cfg.progress_min_interval_ms = 0;
    cfg.progress_dedupe_ms = 0;
    cfg.progress_ttl_ms = 0;

    let svc = UserMessageDeliveryService::new(
        store,
        RuntimeEventHub::default(),
        Some(audio),
        duplex,
        None,
        Some(clock.clone()),
        cfg.clone(),
        TtsSynthesisRequest::default(),
    );
    // Verify 0 echo tail is preserved (no forced `.max(1)` clamp).
    svc.set_duplex_timings(0, 0);

    // 1. Rapid identical & distinct progress messages at the same millisecond all deliver without swallowing.
    for (idx, text) in ["步骤A", "步骤A", "步骤B", "步骤C"].into_iter().enumerate() {
        let res = svc
            .submit(msg_req(
                "s-zero",
                &format!("k-{idx}"),
                text,
                true,
                DeliverySeverity::Normal,
            ))
            .await
            .unwrap();
        assert_eq!(res.id, (idx + 1).to_string());
    }
    // Advance clock well past any legacy TTL (e.g. 60s): nothing expires when progress_ttl_ms == 0.
    clock.advance_ms(60_000);
    svc.tick().await;
    let hist = svc.list_history("s-zero".into(), 20).await.unwrap();
    assert_eq!(hist.len(), 4, "all 4 progress messages must persist without swallowing");
    assert_eq!(svc.visible_window("s-zero").items.len(), 4);

    // 2. Non-root child session (`is_root_session: false`) delivers messages and artifacts cleanly via ArcDeliveryPort.
    let port = ArcDeliveryPort(Arc::clone(&svc));
    let child_scope_msg = InvocationScope::new(
        "s-child",
        "task-sub",
        "seg-sub",
        "child-msg-1",
        ToolChannel::Zenpi,
        svc.authority_epoch(),
        false,
        BTreeSet::from([ToolCapability::HostDelivery]),
        cfg.clone(),
        CancellationToken::new(),
        None,
    );
    let child_msg = port
        .submit_user_message(
            &child_scope_msg,
            SendUserMessageArgs {
                text: "子会话进度播报".into(),
                continue_work: true,
                severity: DeliverySeverity::Normal,
            },
        )
        .await
        .expect("non-root session must be allowed to send messages");
    assert_eq!(child_msg.id, "1");

    let child_scope_art = InvocationScope::new(
        "s-child",
        "task-sub",
        "seg-sub",
        "child-art-1",
        ToolChannel::Zenpi,
        svc.authority_epoch(),
        false,
        BTreeSet::from([ToolCapability::HostDelivery]),
        cfg,
        CancellationToken::new(),
        None,
    );
    let child_art = port
        .submit_artifact(
            &child_scope_art,
            SendArtifactArgs {
                title: "子会话产物".into(),
                kind: ArtifactKind::Markdown,
                language: None,
                content: "# Report\nok".into(),
            },
        )
        .await
        .expect("non-root session must be allowed to send artifacts");
    assert_eq!(child_art.id, "2");
    assert_eq!(svc.visible_window("s-child").items.len(), 2);
}

#[tokio::test]
async fn r2_barge_in_all_does_not_latch_stopped_and_emits_delivery_audio_terminal() {
    use kiki_dive_contract::{RuntimeEventPayload, RuntimeEventTopic};
    use std::time::Duration;

    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let mut rx = hub.subscribe();
    let audio = Arc::new(MockAudio::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let synth = MockSynthesizer::new(MockSynthBehavior::Gated {
        gate: Arc::clone(&gate),
        chunks: vec![vec![1_200i16; 960]],
    });
    let cfg = base_config(DeliveryMode::AudioOnly, BacklogPolicy::Queue);
    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        AudioDuplexGate::new(),
        Some(synth.clone()),
        Some(clock.clone()),
        cfg,
        TtsSynthesisRequest::default(),
    );

    // 1. Submit an active utterance and interrupt all via `barge_in_all()` (not `emergency_stop`).
    let first = svc
        .submit(msg_req("s-preview-1", "k1", "试听一", false, DeliverySeverity::Normal))
        .await
        .expect("first submit must succeed");
    let first_id: u64 = first.id.parse().expect("numeric entry id");
    tokio::task::yield_now().await;
    svc.barge_in_all().await;

    let mut saw_interrupted = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.topic() == RuntimeEventTopic::DeliveryAudio
            && ev.session_id == "s-preview-1"
            && matches!(
                ev.payload,
                RuntimeEventPayload::DeliveryAudio { entry_id, ref reason }
                    if entry_id == first_id && reason == "interrupted"
            )
        {
            saw_interrupted = true;
        }
    }
    assert!(
        saw_interrupted,
        "barge_in_all() must broadcast DeliveryAudio(interrupted) immediately"
    );

    // 2. Service must NOT be latched `stopped`: a subsequent session submit must succeed and
    // emit DeliveryAudio(completed) promptly upon playback finish.
    synth.insert_for_text(
        "后续正常回复",
        MockSynthBehavior::Immediate(vec![vec![1_200i16; 960]]),
    );
    let second = svc
        .submit(msg_req("s-after", "k2", "后续正常回复", false, DeliverySeverity::Normal))
        .await
        .expect("barge_in_all must NOT latch stopped/closed for later deliveries");
    let second_id: u64 = second.id.parse().expect("numeric entry id");

    let mut saw_completed = false;
    for step in 0..30u64 {
        clock.set_ms((step + 1) * 10);
        svc.tick().await;
        while audio.render_next_packet((step * 10 + 5) * 1_000_000).is_some() {}
        while let Ok(ev) = rx.try_recv() {
            if ev.topic() == RuntimeEventTopic::DeliveryAudio
                && ev.session_id == "s-after"
                && matches!(
                    ev.payload,
                    RuntimeEventPayload::DeliveryAudio { entry_id, ref reason }
                        if entry_id == second_id && reason == "completed"
                )
            {
                saw_completed = true;
            }
        }
        if saw_completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        saw_completed,
        "completed playback must broadcast DeliveryAudio(completed) immediately to wake listeners"
    );
}

#[tokio::test]
async fn b5_2_voice_hub_default_timeouts_allow_first_pcm_past_15s_while_explicit_timeout_cancels() {
    use kiki_dive_contract::{DeliveryPatch, RuntimeEventPayload, RuntimeEventTopic, TtsBackendKind, TtsPatch};
    use std::time::Duration;

    // 1. Default VoiceHub resolution must set first_pcm/stream_idle/start_deadline to 0 (unlimited).
    let mut cfg_file = crate::config::AppConfig::default();
    cfg_file.delivery.mode = Some(DeliveryMode::AudioOnly);
    cfg_file.delivery.tts = Some(TtsPatch {
        backend: Some(TtsBackendKind::VoiceHub),
        ..Default::default()
    });
    let resolved_default = cfg_file
        .resolve_delivery(None, None, false)
        .expect("resolve VoiceHub default delivery");
    assert_eq!(resolved_default.effective.tts.backend, TtsBackendKind::VoiceHub);
    assert_eq!(resolved_default.effective.tts.first_pcm_timeout_ms, 0);
    assert_eq!(resolved_default.effective.tts.stream_idle_timeout_ms, 0);
    assert_eq!(resolved_default.effective.tts.start_deadline_ms, 0);

    // Drive REAL UserMessageDeliveryService past 25s before releasing the first PCM chunk.
    let clock = ManualDeliveryClock::new(0);
    let store = DeliveryStore::open_in_memory().unwrap();
    let hub = RuntimeEventHub::default();
    let mut rx = hub.subscribe();
    let audio = Arc::new(MockAudio::new());
    let gate = Arc::new(tokio::sync::Notify::new());
    let synth = MockSynthesizer::new(MockSynthBehavior::Gated {
        gate: Arc::clone(&gate),
        chunks: vec![vec![1_400i16; 960]],
    });
    let svc = UserMessageDeliveryService::new(
        store,
        hub,
        Some(audio.clone()),
        AudioDuplexGate::new(),
        Some(synth.clone()),
        Some(clock.clone()),
        resolved_default.effective.clone(),
        TtsSynthesisRequest::default(),
    );

    let first = svc
        .submit(msg_req("s-vh-1", "k-vh-1", "慢速自定义合成测试", false, DeliverySeverity::Normal))
        .await
        .expect("submit VoiceHub delivery");
    let first_id: u64 = first.id.parse().expect("numeric entry id");

    // Advance virtual clock past 15s (to 25s) while first PCM has not arrived yet.
    for t_ms in [5_000u64, 15_500, 25_000] {
        clock.set_ms(t_ms);
        svc.tick().await;
        tokio::task::yield_now().await;
    }
    while let Ok(ev) = rx.try_recv() {
        if ev.topic() == RuntimeEventTopic::DeliveryAudio
            && matches!(
                ev.payload,
                RuntimeEventPayload::DeliveryAudio { entry_id, .. } if entry_id == first_id
            )
        {
            panic!("VoiceHub with default 0 timeouts must NOT cancel before first PCM: {ev:?}");
        }
    }

    // Release first PCM chunk after 25s and confirm real audio completes cleanly.
    gate.notify_waiters();
    let mut saw_completed = false;
    for step in 0..40u64 {
        clock.set_ms(25_000 + (step + 1) * 10);
        svc.tick().await;
        while audio
            .render_next_packet((25_000 + step * 10 + 5) * 1_000_000)
            .is_some()
        {}
        while let Ok(ev) = rx.try_recv() {
            if ev.topic() == RuntimeEventTopic::DeliveryAudio
                && matches!(
                    ev.payload,
                    RuntimeEventPayload::DeliveryAudio { entry_id, ref reason }
                        if entry_id == first_id && reason == "completed"
                )
            {
                saw_completed = true;
            }
        }
        if saw_completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        saw_completed,
        "VoiceHub delivery must complete even when first PCM arrives after 25s"
    );

    // 2. Symmetric negative control: explicit positive first_pcm_timeout_ms IS enforced!
    let explicit_patch = DeliveryPatch {
        tts: Some(TtsPatch {
            first_pcm_timeout_ms: Some(5_000),
            ..Default::default()
        }),
        ..Default::default()
    };
    let resolved_explicit = cfg_file
        .resolve_delivery(None, Some(&explicit_patch), false)
        .expect("resolve VoiceHub with explicit positive timeout");
    assert_eq!(resolved_explicit.effective.tts.first_pcm_timeout_ms, 5_000);
    assert_eq!(resolved_explicit.effective.tts.stream_idle_timeout_ms, 0);

    let clock2 = ManualDeliveryClock::new(0);
    let store2 = DeliveryStore::open_in_memory().unwrap();
    let hub2 = RuntimeEventHub::default();
    let mut rx2 = hub2.subscribe();
    let audio2 = Arc::new(MockAudio::new());
    let gate2 = Arc::new(tokio::sync::Notify::new());
    let synth2 = MockSynthesizer::new(MockSynthBehavior::Gated {
        gate: Arc::clone(&gate2),
        chunks: vec![vec![1_400i16; 960]],
    });
    let svc2 = UserMessageDeliveryService::new(
        store2,
        hub2,
        Some(audio2),
        AudioDuplexGate::new(),
        Some(synth2),
        Some(clock2.clone()),
        resolved_explicit.effective,
        TtsSynthesisRequest::default(),
    );

    let second = svc2
        .submit(msg_req("s-vh-2", "k-vh-2", "显式超时对照", false, DeliverySeverity::Normal))
        .await
        .expect("submit explicit-timeout VoiceHub delivery");
    let second_id: u64 = second.id.parse().expect("numeric entry id");
    tokio::task::yield_now().await;

    let mut saw_first_pcm_timeout = false;
    for t_ms in [1_000u64, 5_500, 6_000] {
        clock2.set_ms(t_ms);
        svc2.tick().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        while let Ok(ev) = rx2.try_recv() {
            if ev.topic() == RuntimeEventTopic::DeliveryAudio
                && matches!(
                    ev.payload,
                    RuntimeEventPayload::DeliveryAudio { entry_id, ref reason }
                        if entry_id == second_id && reason == "first_pcm_timeout"
                )
            {
                saw_first_pcm_timeout = true;
            }
        }
        if saw_first_pcm_timeout {
            break;
        }
    }
    assert!(
        saw_first_pcm_timeout,
        "Explicit positive first_pcm_timeout_ms must still trigger first_pcm_timeout on VoiceHub"
    );
}
