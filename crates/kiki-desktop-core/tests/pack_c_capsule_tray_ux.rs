//! Pack C (`remediation_capsule_tray_ux`) non-GUI Rust regression suite.
//! 100% zero GUI popups, zero audible playback, isolated temp dirs & loopback pipes.

mod common;

use std::fs;

use common::{launch_daemon, save_app_config_and_notify, save_app_config_core};
use kiki_dive_runtime::{
    config::{AppConfig, SessionRetentionPolicy},
    daemon::ipc::spawn_ipc_server,
};
use kiki_desktop_core::{
    assistant_power::{
        ActiveConversationPointer, AssistantControlState, AssistantEngineKind, AssistantPowerState,
    },
    commands::{
        CapsuleTaskOutcome, DEFAULT_CHAT_AUTO_COMPACT_TOKENS, DaemonLifecycleState, DesktopAppState,
        new_assistant_session_impl, read_chat_auto_compact_tokens_from_dir, save_chat_auto_compact_tokens_core,
        start_assistant_session_impl, stop_assistant_session_impl, submit_capsule_task_with_app,
        write_chat_auto_compact_tokens_in_dir,
    },
    session_trace::{
        delete_agent_session_in_dir, load_active_conversation_pointer, run_session_cleanup_in_dir,
        save_active_conversation_pointer,
    },
    tray::build_tray_menu_spec,
};

#[test]
fn auto_compact_tokens_defaults_to_250k_roundtrips_zero_and_custom_preserving_comments_and_other_tabs()
{
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path();

    // 1. Fresh dir defaults to 250_000.
    assert_eq!(
        read_chat_auto_compact_tokens_from_dir(cfg_dir),
        DEFAULT_CHAT_AUTO_COMPACT_TOKENS
    );
    assert_eq!(DEFAULT_CHAT_AUTO_COMPACT_TOKENS, 250_000);

    // 2. Seed a config.toml with user comments & unrelated settings.
    let initial_toml = r#"# User top-level comment kept verbatim
local_only = false

[chat]
# Chat prompt comment
system_prompt = "keep concise"
"#;
    fs::write(cfg_dir.join("config.toml"), initial_toml).expect("seed config.toml");

    // 3. Write 0 (disabled) and verify lossless preservation of comments & system_prompt.
    let saved_zero = write_chat_auto_compact_tokens_in_dir(cfg_dir, 0).expect("write 0");
    assert_eq!(saved_zero, 0);
    assert_eq!(read_chat_auto_compact_tokens_from_dir(cfg_dir), 0);
    let raw_after_zero = fs::read_to_string(cfg_dir.join("config.toml")).expect("read toml");
    assert!(raw_after_zero.contains("# User top-level comment kept verbatim"));
    assert!(raw_after_zero.contains("# Chat prompt comment"));
    assert!(raw_after_zero.contains("system_prompt = \"keep concise\""));
    assert!(raw_after_zero.contains("auto_compact_tokens = 0"));

    // 4. Write custom arbitrary non-negative integer (e.g. 512_000) via core command.
    let state = DesktopAppState::with_config_dir(cfg_dir.to_path_buf());
    let receipt = save_chat_auto_compact_tokens_core(&state, 512_000).expect("save 512k");
    assert!(receipt.ok && receipt.persisted);
    assert_eq!(receipt.auto_compact_tokens, 512_000);
    assert_eq!(read_chat_auto_compact_tokens_from_dir(cfg_dir), 512_000);

    // 5. Subsequent full AppConfig save preserves unknown `[chat].auto_compact_tokens`.
    let mut cfg = state.load_config();
    cfg.local_only = true;
    let snap = save_app_config_core(&state, &cfg).expect("full save");
    assert_eq!(snap.chat_auto_compact_tokens, 512_000);
    assert_eq!(read_chat_auto_compact_tokens_from_dir(cfg_dir), 512_000);

    // 6. Corrupt config.toml MUST refuse overwrite instead of clobbering user config.
    let corrupt_dir = tempfile::tempdir().expect("corrupt dir");
    fs::write(corrupt_dir.path().join("config.toml"), "[[[broken toml").expect("seed corrupt");
    let err = write_chat_auto_compact_tokens_in_dir(corrupt_dir.path(), 128_000)
        .expect_err("corrupt config must refuse overwrite");
    assert!(err.contains("未覆盖") || err.contains("损坏"));
    assert_eq!(
        fs::read_to_string(corrupt_dir.path().join("config.toml")).unwrap(),
        "[[[broken toml"
    );
}

#[test]
fn session_trace_cleanup_protects_stopped_resumable_conversation_by_header_id_and_media() {
    use cua_brain::session_history::{
        JournalTurn as Turn, JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");

    // Create three genuine `brain-session-*.jsonl` journals via real SessionStore:
    // 1. `protected` (oldest, would be evicted first by `max_sessions = 1` if unprotected)
    // 2. `old` (middle, unprotected -> MUST be pruned by `max_sessions = 1`)
    // 3. `newest` (kept by `max_sessions = 1`)
    let protected_log = run_dir.join("brain-session-resumable-keep.jsonl");
    let mut store_keep = SessionStore::open(&protected_log).expect("open keep store");
    let protected_hdr = store_keep.session_id().to_owned();
    store_keep
        .append_turn(Turn::new("u-keep", TurnRole::User, "remember me"))
        .expect("append keep");
    drop(store_keep);

    std::thread::sleep(std::time::Duration::from_millis(20));

    let old_log = run_dir.join("brain-session-old-purge.jsonl");
    let mut store_old = SessionStore::open(&old_log).expect("open old store");
    let old_hdr = store_old.session_id().to_owned();
    store_old
        .append_turn(Turn::new("u-old", TurnRole::User, "old session"))
        .expect("append old");
    drop(store_old);

    std::thread::sleep(std::time::Duration::from_millis(20));

    let newest_log = run_dir.join("brain-session-newest-slot.jsonl");
    let mut store_newest = SessionStore::open(&newest_log).expect("open newest store");
    store_newest
        .append_turn(Turn::new("u-new", TurnRole::User, "newest session"))
        .expect("append newest");
    drop(store_newest);

    let keep_media = run_dir.join("media").join(&protected_hdr);
    let old_media = run_dir.join("media").join(&old_hdr);
    fs::create_dir_all(&keep_media).expect("mkdir keep media");
    fs::create_dir_all(&old_media).expect("mkdir old media");
    fs::write(keep_media.join("frame.png"), b"png-bytes").expect("write keep media");
    fs::write(old_media.join("frame.png"), b"png-bytes").expect("write old media");

    // Persist active conversation pointer pointing to real `protected_hdr` (even when assistant is Off).
    let pointer = ActiveConversationPointer {
        work_session_id: uuid::Uuid::new_v4().to_string(),
        engine: AssistantEngineKind::Chat,
        log_rel_path: Some("brain-session-resumable-keep.jsonl".to_owned()),
        header_session_id: Some(protected_hdr.clone()),
        other: None,
    };
    save_active_conversation_pointer(&run_dir, Some(&pointer)).expect("save pointer");
    assert_eq!(load_active_conversation_pointer(&run_dir), Some(pointer));

    // Run retention cleanup (`max_sessions = 1`) with `active_session_id = None` (stopped/Off).
    // `protected` is oldest (idx 2 >= max_sessions=1) yet MUST survive along with its media dir,
    // while unprotected `old` (idx 1 >= max_sessions=1) MUST be pruned!
    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 1,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let report = run_session_cleanup_in_dir(&run_dir, &policy, None, false).expect("cleanup");
    assert!(
        protected_log.exists(),
        "stopped-resumable session log must be hard-protected from cleanup"
    );
    assert!(
        keep_media.join("frame.png").exists(),
        "stopped-resumable session media must be hard-protected from cleanup"
    );
    assert!(
        !old_log.exists(),
        "unprotected expired session log should be pruned"
    );
    assert!(
        !old_media.exists(),
        "unprotected session media dir should be pruned together with its log"
    );
    assert_eq!(report.deleted_sessions, 1);
    assert_eq!(report.skipped_running, 1);

    // Explicit manual delete removes the log and clears the persisted pointer cleanly.
    let del = delete_agent_session_in_dir(&run_dir, &protected_hdr).expect("manual delete");
    assert!(del.deleted);
    assert!(!protected_log.exists());
    assert_eq!(load_active_conversation_pointer(&run_dir), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_restart_resumes_work_session_id_and_new_session_rotates_without_deleting_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path().to_path_buf();
    let cfg_path = cfg_dir.join("config.toml");
    let mut cfg = AppConfig::default();
    cfg.routing.speech = kiki_dive_runtime::config::RoleRoute::Named("disabled".to_owned());
    fs::write(&cfg_path, toml::to_string_pretty(&cfg).unwrap()).expect("write cfg");

    let state = DesktopAppState::with_config_dir(cfg_dir.clone());
    // H02 invariant: isolated config-dir state defaults headless=true (zero Win32 HUD windows).
    assert!(state.embedded_daemon_headless);

    // Launch a real headless embedded daemon on this state's isolated IPC pipe.
    let daemon = launch_daemon(&cfg, &cfg_dir, true, None).await;
    let ipc_handle = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");

    // 1. Start Chat -> obtains work_session_id A.
    let started1 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start 1");
    assert_eq!(started1.power, AssistantPowerState::On);
    let work_id_1 = started1
        .work_session_id
        .clone()
        .expect("work_session_id set on start");

    // 2. Normal Stop -> preserves work_session_id A, control stays Normal (NOT EstopLatched).
    let stopped1 = stop_assistant_session_impl(&state, None)
        .await
        .expect("stop 1");
    assert_eq!(stopped1.power, AssistantPowerState::Off);
    assert!(stopped1.confirmed);
    assert_eq!(stopped1.control, AssistantControlState::Normal);
    assert_eq!(
        stopped1.work_session_id.as_deref(),
        Some(work_id_1.as_str()),
        "normal stop MUST preserve work_session_id for seamless resume"
    );

    // 3. Restart -> resumes the EXACT same work_session_id A!
    let started2 = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("start 2");
    assert_eq!(started2.power, AssistantPowerState::On);
    assert_eq!(
        started2.work_session_id.as_deref(),
        Some(work_id_1.as_str()),
        "restarting after normal stop MUST resume original work_session_id"
    );

    // Seed a dummy old session file on disk to prove `+ 新会话` NEVER deletes old files.
    let run_dir = cfg_dir.join("run");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    let sentinel_file = run_dir.join("old-conversation-sentinel.jsonl");
    fs::write(&sentinel_file, "{\"type\":\"session\",\"id\":\"keep-me\"}\n").expect("write");

    // 4. `+ 新会话` while On -> normal stop + rotate to fresh ID B + restart On!
    let rotated = new_assistant_session_impl(&state, None)
        .await
        .expect("new session while on");
    assert!(rotated.ok);
    assert!(rotated.restarted);
    assert_eq!(rotated.previous_work_session_id.as_deref(), Some(work_id_1.as_str()));
    assert_ne!(rotated.work_session_id, work_id_1);
    assert_eq!(rotated.snapshot.power, AssistantPowerState::On);
    assert_eq!(
        rotated.snapshot.work_session_id.as_deref(),
        Some(rotated.work_session_id.as_str())
    );
    assert!(
        sentinel_file.exists(),
        "`+ 新会话` MUST NEVER delete existing session logs on disk"
    );

    // 5. Cold restart hydration recovers the persisted active pointer from run/sessions-meta.json.
    let rehydrated = DesktopAppState::with_config_dir(cfg_dir.clone());
    assert_eq!(
        rehydrated.assistant_power.snapshot().work_session_id.as_deref(),
        Some(rotated.work_session_id.as_str())
    );

    // 6. `+ 新会话` while Off stays Off and still rotates to fresh ID C.
    let _ = stop_assistant_session_impl(&state, None).await.expect("stop");
    let rotated_off = new_assistant_session_impl(&state, None)
        .await
        .expect("new session while off");
    assert!(rotated_off.ok);
    assert!(!rotated_off.restarted);
    assert_eq!(rotated_off.snapshot.power, AssistantPowerState::Off);
    assert_ne!(rotated_off.work_session_id, rotated.work_session_id);

    // 7. Physical E-stop latch MUST NOT be cleared by `+ 新会话`.
    let _ = state
        .assistant_power
        .apply_estop(true, Some("已按物理急停快捷键".to_owned()));
    let rotated_estop = new_assistant_session_impl(&state, None)
        .await
        .expect("new session during estop");
    assert!(rotated_estop.ok);
    assert!(!rotated_estop.restarted);
    assert_eq!(
        rotated_estop.snapshot.control,
        AssistantControlState::EstopLatched,
        "physical E-stop latch MUST persist across `+ 新会话`"
    );

    // 8. Structured receipt when Off returns Failed with explicit code + submission_id + work_session_id.
    let receipt = submit_capsule_task_with_app(
        &state,
        None,
        "test prompt".to_owned(),
        Some("chat".to_owned()),
        None,
        Some("sub-pack-c-1".to_owned()),
        None,
    )
    .await;
    assert!(!receipt.ok);
    assert_eq!(receipt.outcome, CapsuleTaskOutcome::Failed);
    assert_eq!(receipt.code.as_deref(), Some("assistant_off"));
    assert_eq!(receipt.submission_id.as_deref(), Some("sub-pack-c-1"));
    assert_eq!(
        receipt.work_session_id.as_deref(),
        Some(rotated_estop.work_session_id.as_str())
    );

    // 9. Tray 7-item spec stays exact and reflects E-stop ("恢复助手").
    let menu = build_tray_menu_spec(&rotated_estop.snapshot, false);
    assert_eq!(menu.len(), 7);
    assert_eq!(menu[0].label, "显示悬浮块");
    assert_eq!(menu[1].label, "恢复助手");

    // 10. C02: Cold restart after Off / EstopLatched `+ 新会话` recovers the new rotated ID
    //     from disk while staying Off and NOT auto-starting!
    let rehydrated_estop = DesktopAppState::with_config_dir(cfg_dir.clone());
    assert_eq!(
        rehydrated_estop.assistant_power.snapshot().work_session_id.as_deref(),
        Some(rotated_estop.work_session_id.as_str()),
        "cold restart after EstopLatched `+ 新会话` MUST load the rotated work_session_id from disk"
    );
    assert_eq!(
        rehydrated_estop.assistant_power.snapshot().power,
        AssistantPowerState::Off
    );
    let disk_ptr = load_active_conversation_pointer(&run_dir).expect("disk pointer");
    assert_eq!(disk_ptr.work_session_id, rotated_estop.work_session_id);
    assert_eq!(disk_ptr.header_session_id, None);
    assert_eq!(disk_ptr.log_rel_path, None);

    ipc_handle.abort();
    drop(daemon);
}

#[test]
fn c01_toml_edit_preserves_inline_comments_valid_table_syntax_and_isolates_invalid_field() {
    use kiki_desktop_core::commands::{
        build_config_snapshot, read_chat_auto_compact_tokens_state_from_dir,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path();
    let cfg_path = cfg_dir.join("config.toml");

    // 1. Inline comment & `[ chat ]` whitespace header preserved verbatim by `toml_edit::DocumentMut`.
    let raw_commented = r#"version = 1

[ chat ]
auto_compact_tokens = 0 # 保留用户注释
"#;
    fs::write(&cfg_path, raw_commented).expect("write commented");
    assert_eq!(write_chat_auto_compact_tokens_in_dir(cfg_dir, 180_000).unwrap(), 180_000);
    let after = fs::read_to_string(&cfg_path).expect("read after");
    assert!(
        after.contains("# 保留用户注释"),
        "toml_edit MUST preserve inline comment on edited key:\n{after}"
    );
    assert_eq!(
        after.matches("auto_compact_tokens").count(),
        1,
        "must not duplicate auto_compact_tokens key:\n{after}"
    );

    // 2. Inline table `chat = { auto_compact_tokens = 0 }` edits in place without duplicate `[chat]`.
    let raw_inline = "version = 1\nchat = { auto_compact_tokens = 0 }\n";
    fs::write(&cfg_path, raw_inline).expect("write inline");
    assert_eq!(write_chat_auto_compact_tokens_in_dir(cfg_dir, 320_000).unwrap(), 320_000);
    let after_inline = fs::read_to_string(&cfg_path).expect("read after inline");
    assert!(
        !after_inline.contains("[chat]"),
        "inline table must be edited in place without appending duplicate [chat]:\n{after_inline}"
    );
    assert_eq!(read_chat_auto_compact_tokens_from_dir(cfg_dir), 320_000);

    // 3. Unrelated full-config save (`save_app_config_core`) NEVER clobbers `[chat].auto_compact_tokens`.
    let state = DesktopAppState::with_config_dir(cfg_dir.to_path_buf());
    let mut cfg = state.load_config();
    cfg.ui.capsule_visible = false;
    save_app_config_core(&state, &cfg).expect("unrelated save");
    assert_eq!(
        read_chat_auto_compact_tokens_from_dir(cfg_dir),
        320_000,
        "unrelated save_app_config MUST preserve [chat].auto_compact_tokens"
    );

    // 4. Invalid field value `-1` reports localized `chat_auto_compact_tokens_error`
    //    WITHOUT blocking unrelated tab saves or clobbering disk with default!
    fs::write(&cfg_path, "version = 1\n[chat]\nauto_compact_tokens = -1\n").expect("write neg");
    let (_, field_err) = read_chat_auto_compact_tokens_state_from_dir(cfg_dir);
    assert!(
        field_err.is_some(),
        "negative auto_compact_tokens must surface localized field error"
    );
    let snap = build_config_snapshot(&state).expect("snapshot succeeds");
    assert!(snap.chat_auto_compact_tokens_error.is_some());
    assert!(snap.can_overwrite_config, "unrelated tabs remain savable");
    let mut unrelated = state.load_config();
    unrelated.ui.capsule_visible = true;
    save_app_config_core(&state, &unrelated).expect("unrelated save succeeds despite invalid field");
    let after_unrelated = fs::read_to_string(&cfg_path).expect("read disk");
    assert!(
        after_unrelated.contains("auto_compact_tokens = -1"),
        "unrelated save MUST NOT silently overwrite invalid [chat].auto_compact_tokens:\n{after_unrelated}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn c02_c04_disk_error_unconfirmed_off_estop_during_teardown_and_tray_delta() {
    use kiki_desktop_core::{commands::verify_assistant_state_impl, tray::derive_tray};

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path().to_path_buf();
    let mut cfg = AppConfig::default();
    cfg.routing.speech = kiki_dive_runtime::config::RoleRoute::Named("disabled".to_owned());
    fs::write(cfg_dir.join("config.toml"), toml::to_string_pretty(&cfg).unwrap()).unwrap();

    // 1. C02: Disk write failure (blocking `<config_dir>/run` with a regular file) MUST return
    //    `ok == false` with explicit error and NOT rotate memory ID.
    let blocked_dir = tmp.path().join("blocked");
    fs::create_dir_all(&blocked_dir).unwrap();
    fs::write(blocked_dir.join("config.toml"), toml::to_string_pretty(&cfg).unwrap()).unwrap();
    fs::write(blocked_dir.join("run"), b"not-a-directory").unwrap();
    let blocked_state = DesktopAppState::with_config_dir(blocked_dir);
    let failed_rotate = new_assistant_session_impl(&blocked_state, None)
        .await
        .expect("receipt");
    assert!(
        !failed_rotate.ok,
        "new_assistant_session MUST return ok=false when pointer persistence fails"
    );
    assert!(failed_rotate.error.is_some());

    // 2. C04: Unconfirmed Off (`confirmed == false`) + `+ 新会话` MUST preserve `!confirmed` & error.
    let state = DesktopAppState::with_config_dir(cfg_dir.clone());
    let (stop_ep, _, _) = state.assistant_power.begin_stop();
    let unconfirmed = state
        .assistant_power
        .finish_stop(stop_ep, false, Some("守护服务未确认关闭".to_owned()))
        .expect("unconfirmed off");
    assert!(!unconfirmed.confirmed);
    let rotated_unconfirmed = new_assistant_session_impl(&state, None).await.expect("rotate");
    assert!(rotated_unconfirmed.ok);
    assert!(
        !rotated_unconfirmed.snapshot.confirmed,
        "rotating session from unconfirmed Off MUST NOT silently flip confirmed=true"
    );
    assert!(rotated_unconfirmed.snapshot.error.is_some());

    // 3. C04: Real `verify_assistant_state_impl` reconciles unconfirmed Off against daemon (no daemon -> confirmed Off).
    let verified = verify_assistant_state_impl(&state, None).await.expect("verify");
    assert_eq!(verified.power, AssistantPowerState::Off);
    assert!(verified.confirmed, "verify_assistant_state should confirm Off when no daemon is active");
    assert!(verified.error.is_none());

    // 4. The microphone's level alone changes nothing the tray shows.
    let mut snap_a = state.assistant_power.snapshot();
    snap_a.power = AssistantPowerState::On;
    snap_a.confirmed = true;
    snap_a.audio_level = 0.12;
    let mut snap_b = snap_a.clone();
    snap_b.audio_level = 0.87;
    assert_eq!(
        derive_tray(&snap_a, DaemonLifecycleState::Ready, true, false),
        derive_tray(&snap_b, DaemonLifecycleState::Ready, true, false)
    );

    // 5. C04: Physical E-stop landing during an in-flight `new_assistant_session` teardown
    //    MUST override auto-restart and keep `EstopLatched` (never auto-restarting!).
    let daemon = launch_daemon(&cfg, &cfg_dir, true, None).await;
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");
    let state_arc = std::sync::Arc::new(state);
    let started = start_assistant_session_impl(&state_arc, None, Some("chat".to_owned()), None)
        .await
        .expect("start");
    assert_eq!(started.power, AssistantPowerState::On);

    // Hold a BYOK task guard for 250ms so `new_assistant_session_impl` genuinely waits in teardown,
    // then fire physical E-stop (`apply_estop`) mid-teardown!
    let byok_hold = state_arc.byok_tracker.enter();
    let st_for_new = std::sync::Arc::clone(&state_arc);
    let new_task = tokio::spawn(async move { new_assistant_session_impl(&st_for_new, None).await });
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let _ = state_arc.assistant_power.apply_estop(true, None);
    drop(byok_hold);

    let receipt = new_task.await.expect("join new session").expect("receipt");
    assert!(
        !receipt.restarted,
        "physical E-stop during new_assistant_session teardown MUST override auto-restart"
    );
    assert_eq!(
        receipt.snapshot.control,
        AssistantControlState::EstopLatched,
        "E-stop latch MUST remain intact after new_assistant_session"
    );
    assert_eq!(receipt.snapshot.power, AssistantPowerState::Off);

    // 6. C04: Concurrent `stop_assistant_session_impl` calls coalesce onto the single real teardown.
    let started2 = start_assistant_session_impl(&state_arc, None, Some("chat".to_owned()), None)
        .await
        .expect("restart");
    assert_eq!(started2.power, AssistantPowerState::On);
    let byok_hold2 = state_arc.byok_tracker.enter();
    let st_s1 = std::sync::Arc::clone(&state_arc);
    let st_s2 = std::sync::Arc::clone(&state_arc);
    let t0 = std::time::Instant::now();
    let stop1 = tokio::spawn(async move { stop_assistant_session_impl(&st_s1, None).await });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let stop2 = tokio::spawn(async move { stop_assistant_session_impl(&st_s2, None).await });
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    drop(byok_hold2);
    let (r1, r2) = tokio::join!(stop1, stop2);
    let elapsed = t0.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_millis(130),
        "second concurrent stop must wait for real teardown instead of returning early"
    );
    let s1 = r1.unwrap().unwrap();
    let s2 = r2.unwrap().unwrap();
    assert_eq!(s1.power, AssistantPowerState::Off);
    assert_eq!(s2.power, AssistantPowerState::Off);
    assert!(s1.confirmed && s2.confirmed);
    assert_eq!(s1.session_epoch, s2.session_epoch);

    ipc.abort();
    drop(daemon);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_c04_estop_verify_requires_real_e1_queued_start_aborts_and_c03_memory_protection() {
    use cua_brain::session_history::{
        JournalTurn as Turn, JournalTurnRole as TurnRole, SessionJournalWriter as SessionStore,
    };
    use kiki_desktop_core::{
        commands::verify_assistant_state_impl,
        session_trace::remember_in_memory_active_pointer,
    };

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path().to_path_buf();
    let mut cfg = AppConfig::default();
    cfg.routing.speech = kiki_dive_runtime::config::RoleRoute::Named("disabled".to_owned());
    let cfg_path = cfg_dir.join("config.toml");
    fs::write(&cfg_path, toml::to_string_pretty(&cfg).unwrap()).unwrap();

    // 1. C04 NEGATIVE: Unconfirmed E-stop with daemon OFFLINE MUST NOT falsely confirm keyboard/mouse release!
    let state = std::sync::Arc::new(DesktopAppState::with_config_dir(cfg_dir.clone()));
    let estop_unconfirmed = state
        .assistant_power
        .apply_estop(false, Some("初始急停清理失败".to_owned()));
    assert_eq!(estop_unconfirmed.control, AssistantControlState::EstopLatched);
    assert!(!estop_unconfirmed.confirmed);

    let verified_offline = verify_assistant_state_impl(&state, None)
        .await
        .expect("verify offline estop");
    assert_eq!(verified_offline.control, AssistantControlState::EstopLatched);
    assert!(
        !verified_offline.confirmed,
        "offline daemon MUST NEVER falsely flip unconfirmed EstopLatched to confirmed=true"
    );
    assert!(verified_offline.error.is_some());

    // 2. C04 POSITIVE: Once a real local daemon answers E1 stop + power revocation, verify confirms!
    let daemon = launch_daemon(&cfg, &cfg_dir, true, None).await;
    let ipc = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("ipc");

    let verified_online = verify_assistant_state_impl(&state, None)
        .await
        .expect("verify online estop");
    assert_eq!(verified_online.control, AssistantControlState::EstopLatched);
    assert!(
        verified_online.confirmed,
        "online daemon confirming real E1 stop + power revoke must confirm EstopLatched"
    );
    assert!(verified_online.error.is_none());

    // 3. C04: Queued `start_assistant_session_impl` waiting behind an in-flight stop MUST abort
    //    and preserve `EstopLatched` if physical E-stop lands before the stop completes!
    let on_snap = start_assistant_session_impl(&state, None, Some("chat".to_owned()), None)
        .await
        .expect("explicit restart");
    assert_eq!(on_snap.power, AssistantPowerState::On);

    let byok_hold = state.byok_tracker.enter();
    let st_stop = std::sync::Arc::clone(&state);
    let st_queued_start = std::sync::Arc::clone(&state);
    let stop_task = tokio::spawn(async move { stop_assistant_session_impl(&st_stop, None).await });
    tokio::time::sleep(std::time::Duration::from_millis(35)).await;
    // Start a queued restart while stop is still awaiting teardown.
    let start_task = tokio::spawn(async move {
        start_assistant_session_impl(&st_queued_start, None, Some("chat".to_owned()), None).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(35)).await;
    // Physical E-stop lands mid-teardown!
    let _ = state.assistant_power.apply_estop(true, None);
    drop(byok_hold);

    let _ = stop_task.await.expect("join stop");
    let queued_result = start_task
        .await
        .expect("join queued start")
        .expect("queued start receipt");
    assert_eq!(
        queued_result.control,
        AssistantControlState::EstopLatched,
        "queued start MUST NOT clear EstopLatched that landed during awaited stop"
    );
    assert_eq!(
        queued_result.power,
        AssistantPowerState::Off,
        "queued start MUST abort instead of turning assistant back On"
    );

    // 4. C03: Even when disk `sessions-meta.json` still points to stale Gen1 (simulating a
    //    transient write lock failure on Gen3), in-memory active pointer protects Gen3 during
    //    ordinary-stopped retention cleanup and releases Gen3 once `+ 新会话` rotates away.
    let run_dir = cfg_dir.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let gen1_log = run_dir.join("brain-session-gen1.jsonl");
    let mut s1 = SessionStore::open(&gen1_log).unwrap();
    let gen1_hdr = s1.session_id().to_owned();
    s1.append_turn(Turn::new("u1", TurnRole::User, "gen1")).unwrap();
    drop(s1);
    std::thread::sleep(std::time::Duration::from_millis(20));

    let gen3_log = run_dir.join("brain-session-gen3.jsonl");
    let mut s3 = SessionStore::open(&gen3_log).unwrap();
    let gen3_hdr = s3.session_id().to_owned();
    s3.append_turn(Turn::new("u3", TurnRole::User, "gen3")).unwrap();
    drop(s3);
    std::thread::sleep(std::time::Duration::from_millis(20));

    let newest_log = run_dir.join("brain-session-newest.jsonl");
    let mut sn = SessionStore::open(&newest_log).unwrap();
    sn.append_turn(Turn::new("un", TurnRole::User, "newest")).unwrap();
    drop(sn);

    let work_id = uuid::Uuid::new_v4().to_string();
    // Disk still holds stale Gen1 pointer:
    let stale_disk_ptr = ActiveConversationPointer {
        work_session_id: work_id.clone(),
        engine: AssistantEngineKind::Chat,
        log_rel_path: Some("brain-session-gen1.jsonl".to_owned()),
        header_session_id: Some(gen1_hdr),
        other: None,
    };
    save_active_conversation_pointer(&run_dir, Some(&stale_disk_ptr)).unwrap();
    // In-memory pointer updated to Gen3 after transient disk write failure:
    let live_gen3_ptr = ActiveConversationPointer {
        work_session_id: work_id,
        engine: AssistantEngineKind::Chat,
        log_rel_path: Some("brain-session-gen3.jsonl".to_owned()),
        header_session_id: Some(gen3_hdr),
        other: None,
    };
    remember_in_memory_active_pointer(&run_dir, Some(&live_gen3_ptr));

    let policy = SessionRetentionPolicy {
        enabled: true,
        max_age_days: 0,
        max_sessions: 1,
        max_disk_mb: 0,
        protect_pinned: true,
    };
    let _ = run_session_cleanup_in_dir(&run_dir, &policy, None, false).unwrap();
    assert!(
        gen3_log.exists(),
        "Gen3 MUST survive cleanup via in-memory active pointer even when disk sidecar held stale Gen1"
    );
    assert!(
        !gen1_log.exists(),
        "stale superseded Gen1 log should be pruned once Gen3 is the active log"
    );

    // Rotating via `+ 新会话` clears protection on Gen3 so normal retention reaps it.
    let rotated = new_assistant_session_impl(&state, None).await.unwrap();
    assert!(rotated.ok);
    let _ = run_session_cleanup_in_dir(&run_dir, &policy, None, false).unwrap();
    assert!(
        !gen3_log.exists(),
        "after + 新会话 rotates away, Gen3 returns to normal retention and is pruned"
    );

    ipc.abort();
    drop(daemon);
}

#[test]
fn wire_four_packs_live_auto_compact_hot_update_and_persist_single_source_isolation() {
    use kiki_dive_runtime::config::{
        DEFAULT_AUTO_COMPACT_TOKENS,
        persist::{read_chat_auto_compact_tokens_state, save_chat_auto_compact_tokens},
    };
    use kiki_desktop_core::commands::build_config_snapshot;
    use std::sync::{Arc, atomic::Ordering};

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path();
    let cfg_path = cfg_dir.join("config.toml");

    // Seed valid config with top-level & inline comments.
    fs::write(
        &cfg_path,
        "# Top-level user comment\nversion = 1\n[chat]\nauto_compact_tokens = 250000 # 保留单源注释\n",
    )
    .expect("seed config.toml");

    let state = DesktopAppState::with_config_dir(cfg_dir.to_path_buf());
    // Shared observer simulating an in-flight `ChatSessionHooks::auto_compact_threshold_live`.
    let live_observer = Arc::clone(&state.chat_auto_compact_threshold_live);
    assert_eq!(
        live_observer.load(Ordering::Acquire),
        DEFAULT_AUTO_COMPACT_TOKENS
    );
    assert_eq!(DEFAULT_CHAT_AUTO_COMPACT_TOKENS, DEFAULT_AUTO_COMPACT_TOKENS);

    // 1. Hot-update 250k -> 120k through desktop command: live atomic updates immediately AND
    //    single-source `persist.rs` writes losslessly while keeping comments.
    let receipt_120k = save_chat_auto_compact_tokens_core(&state, 120_000).expect("hot save 120k");
    assert!(receipt_120k.ok && receipt_120k.persisted);
    assert_eq!(receipt_120k.auto_compact_tokens, 120_000);
    assert_eq!(
        live_observer.load(Ordering::Acquire),
        120_000,
        "in-flight live AtomicU64 observer must see updated 120k immediately"
    );
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (120_000, None));
    let raw_120k = fs::read_to_string(&cfg_path).expect("read toml after 120k");
    assert!(raw_120k.contains("# Top-level user comment"));
    assert!(raw_120k.contains("# 保留单源注释"));

    // 2. Hot-update 120k -> 0 (disabled): live atomic updates to 0 immediately.
    let receipt_zero = save_chat_auto_compact_tokens_core(&state, 0).expect("hot save 0");
    assert_eq!(receipt_zero.auto_compact_tokens, 0);
    assert_eq!(live_observer.load(Ordering::Acquire), 0);
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (0, None));

    // 3. Direct single-source `persist::save_chat_auto_compact_tokens` edits inline table in place.
    fs::write(&cfg_path, "version = 1\nchat = { auto_compact_tokens = 250000 }\n")
        .expect("seed inline");
    assert_eq!(
        save_chat_auto_compact_tokens(&cfg_path, 400_000, None).expect("inline persist"),
        400_000
    );
    let raw_inline = fs::read_to_string(&cfg_path).expect("read inline");
    assert!(!raw_inline.contains("[chat]"), "must preserve inline table:\n{raw_inline}");
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (400_000, None));

    // 4. W04: Disk `-1` with BOTH leading full-line comment (`Key.leaf_decor`) and inline comment
    //    triggers localized error, keeps unrelated tab saves unblocked, and preserves EVERY comment
    //    verbatim in-place across standard tables, inline tables, and explicit repairs.
    fs::write(
        &cfg_path,
        "version = 1\n[chat]\n# 这行是用户记下的阈值缘由\nauto_compact_tokens = -1 # keep bad user entry\n",
    )
    .expect("seed -1 with leading & inline comment");
    let (_, persist_err) = read_chat_auto_compact_tokens_state(&cfg_path);
    assert!(persist_err.is_some());
    let snap = build_config_snapshot(&state).expect("snapshot");
    assert!(snap.can_overwrite_config);
    assert!(snap.chat_auto_compact_tokens_error.is_some());

    let mut unrelated = state.load_config();
    unrelated.ui.capsule_visible = false;
    save_app_config_core(&state, &unrelated).expect("unrelated tab save must succeed");
    let raw_after_unrelated = fs::read_to_string(&cfg_path).expect("read after unrelated");
    assert!(
        raw_after_unrelated.contains("# 这行是用户记下的阈值缘由"),
        "W04: unrelated save MUST preserve leading full-line comment above auto_compact_tokens:\n{raw_after_unrelated}"
    );
    assert!(
        raw_after_unrelated.contains("auto_compact_tokens = -1"),
        "unrelated save MUST NOT overwrite invalid -1:\n{raw_after_unrelated}"
    );
    assert!(
        raw_after_unrelated.contains("# keep bad user entry"),
        "W04: unrelated save MUST preserve inline comment:\n{raw_after_unrelated}"
    );

    // 5. Explicit user repair via `save_chat_auto_compact_tokens_core` fixes `-1` -> 300k,
    //    updates live atomic, and still preserves BOTH leading & inline comments!
    let repaired = save_chat_auto_compact_tokens_core(&state, 300_000).expect("repair to 300k");
    assert_eq!(repaired.auto_compact_tokens, 300_000);
    assert_eq!(live_observer.load(Ordering::Acquire), 300_000);
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (300_000, None));
    let raw_repaired = fs::read_to_string(&cfg_path).expect("read after repair");
    assert!(
        raw_repaired.contains("# 这行是用户记下的阈值缘由")
            && raw_repaired.contains("# keep bad user entry"),
        "W04: explicit repair must preserve both leading and inline comments:\n{raw_repaired}"
    );

    // 6. Inline table with `-1` + sibling key survives unrelated save & explicit repair intact.
    fs::write(
        &cfg_path,
        "# inline table header\nversion = 1\nchat = { auto_compact_tokens = -1, system_prompt = \"keep me\" }\n",
    )
    .expect("seed inline -1");
    let mut unrelated2 = state.load_config();
    unrelated2.ui.capsule_visible = true;
    save_app_config_core(&state, &unrelated2).expect("unrelated save with inline -1");
    let raw_inline_after = fs::read_to_string(&cfg_path).expect("read inline after unrelated");
    assert!(
        raw_inline_after.contains("auto_compact_tokens = -1")
            && raw_inline_after.contains("system_prompt = \"keep me\"")
            && raw_inline_after.contains("# inline table header"),
        "W04: inline table -1 and sibling fields must survive unrelated save:\n{raw_inline_after}"
    );
    let repaired_inline = save_chat_auto_compact_tokens_core(&state, 420_000).expect("repair inline");
    assert_eq!(repaired_inline.auto_compact_tokens, 420_000);
    let raw_inline_repaired = fs::read_to_string(&cfg_path).expect("read inline repaired");
    assert!(
        !raw_inline_repaired.contains("[chat]")
            && raw_inline_repaired.contains("system_prompt = \"keep me\""),
        "W04: inline table repair must keep inline form & sibling field:\n{raw_inline_repaired}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w01_live_daemon_reload_isolates_invalid_chat_auto_compact_and_preserves_comments() {
    use kiki_dive_contract::{DeliveryMode, TtsBackendKind};
    use kiki_dive_runtime::{
        config::persist::read_chat_auto_compact_tokens_state,
        daemon::{
            DaemonIpc,
            ipc::{IpcRequest, IpcResponse, LocalIpcClient},
        },
    };
    use std::sync::atomic::Ordering;

    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg_dir = tmp.path().to_path_buf();
    let cfg_path = cfg_dir.join("config.toml");

    // Seed a valid config except for an isolated invalid `[chat].auto_compact_tokens = -1`
    // carrying both leading and inline user comments.
    let seeded_toml = r#"version = 1
[routing]
speech = "disabled"

[delivery]
mode = "text_only"
[delivery.tts]
backend = "disabled"

[chat]
# 这行是用户记下的阈值缘由
auto_compact_tokens = -1 # 行尾注释不动
"#;
    fs::write(&cfg_path, seeded_toml).expect("seed config.toml");

    let state = std::sync::Arc::new(DesktopAppState::with_config_dir(cfg_dir.clone()));
    let initial_cfg = state.load_config();
    let daemon = launch_daemon(&initial_cfg, &cfg_dir, true, None).await;
    let ipc_handle = spawn_ipc_server(state.ipc_endpoint.clone(), daemon.clone()).expect("spawn ipc server");

    // 1. Save an unrelated tab change (`delivery.mode = "async_text_first"`, `ui.hotkeys.summon`)
    //    through the real production notification path (`change_config_impl`), which
    //    sends `ControlApplyConfig`, `DeliveryApplyConfig`, and `AudioApplyConfig` to the live daemon.
    let mut updated = state.load_config();
    updated.ui.hotkeys.summon = "Ctrl+Alt+K".to_owned();
    updated.delivery.mode = Some(DeliveryMode::AsyncTextFirst);
    updated.delivery.tts = Some(kiki_dive_contract::delivery::TtsPatch {
        backend: Some(TtsBackendKind::Disabled),
        ..Default::default()
    });
    let snap = save_app_config_and_notify(&state, &updated)
        .await
        .expect("W01: live daemon must accept unrelated config reload despite [chat].auto_compact_tokens = -1");
    assert!(snap.can_overwrite_config);
    assert!(snap.chat_auto_compact_tokens_error.is_some());

    // 2. Independently query the live daemon via IPC to verify hot-reload actually applied AND
    //    that all three reload endpoints succeed without rejecting `-1`.
    let client = LocalIpcClient::new(state.ipc_endpoint.clone())
        .with_timeout(std::time::Duration::from_secs(3));
    let ctrl_resp = client
        .request(IpcRequest::ControlApplyConfig)
        .await
        .expect("ControlApplyConfig ipc");
    assert!(
        matches!(ctrl_resp, IpcResponse::Accepted),
        "W01: ControlApplyConfig must succeed with -1 on disk, got {ctrl_resp:?}"
    );
    let delivery_resp = client
        .request(IpcRequest::DeliveryApplyConfig {
            channel: None,
            patch: None,
            force_local_only: false,
        })
        .await
        .expect("DeliveryApplyConfig ipc");
    match delivery_resp {
        IpcResponse::DeliveryConfig(effective) => {
            assert_eq!(
                effective.configured_mode,
                DeliveryMode::AsyncTextFirst,
                "W01: live daemon delivery config must reflect reloaded DeliveryMode::AsyncTextFirst"
            );
            assert_eq!(effective.tts.backend, TtsBackendKind::Disabled);
        }
        other => panic!("W01: expected DeliveryConfig, got {other:?}"),
    }
    let audio_resp = client
        .request(IpcRequest::AudioApplyConfig {
            channel: None,
            patch: None,
            force_local_only: false,
        })
        .await
        .expect("AudioApplyConfig ipc");
    assert!(
        matches!(audio_resp, IpcResponse::Accepted),
        "W01: AudioApplyConfig must succeed with -1 on disk, got {audio_resp:?}"
    );

    // 3. Disk still preserves `-1` AND both leading/inline comments verbatim!
    let disk_after = fs::read_to_string(&cfg_path).expect("read disk after live reload");
    assert!(
        disk_after.contains("# 这行是用户记下的阈值缘由")
            && disk_after.contains("auto_compact_tokens = -1")
            && disk_after.contains("# 行尾注释不动"),
        "W01/W04: live reload must preserve -1 and all comments verbatim:\n{disk_after}"
    );

    // 4. Explicit repair to 0 and then 280_000 updates disk, live AtomicU64, and clears field error.
    let zero_rcpt = save_chat_auto_compact_tokens_core(&state, 0).expect("repair to 0");
    assert_eq!(zero_rcpt.auto_compact_tokens, 0);
    assert_eq!(state.chat_auto_compact_threshold_live.load(Ordering::Acquire), 0);
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (0, None));

    let custom_rcpt = save_chat_auto_compact_tokens_core(&state, 280_000).expect("save 280k");
    assert_eq!(custom_rcpt.auto_compact_tokens, 280_000);
    assert_eq!(
        state.chat_auto_compact_threshold_live.load(Ordering::Acquire),
        280_000
    );
    assert_eq!(read_chat_auto_compact_tokens_state(&cfg_path), (280_000, None));

    ipc_handle.abort();
    drop(daemon);
}
