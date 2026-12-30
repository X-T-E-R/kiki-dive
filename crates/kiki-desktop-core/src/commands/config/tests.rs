use divekit_contract::RefreshMode;
use kiki_dive_runtime::config::{SkydiveAccessMethod, SkydiveMediaMode, UiTheme};

use super::*;
use crate::commands::{reveal_secret_impl, save_secret_impl, toggle_plugin};
use crate::skydive_oauth;
use crate::test_support::{offline_pipe, save_app_config_core, test_app};

#[test]
fn config_save_and_reload_persists_feedback_and_media_overrides() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let mut cfg = AppConfig::default();
    cfg.ui.feedback.refresh_mode = RefreshMode::Fixed { hz: 120 };
    cfg.ui.feedback.hold_ms = 3200;
    cfg.ui.media_transform.max_edge_px = 1600;
    state.save_config(&cfg).expect("save config");

    let reloaded = state.load_config();
    assert_eq!(reloaded.ui.feedback.refresh_mode, RefreshMode::Fixed { hz: 120 });
    assert_eq!(reloaded.ui.feedback.hold_ms, 3200);
    assert_eq!(reloaded.ui.media_transform.max_edge_px, 1600);
}

#[test]
fn config_toml_unified_and_legacy_deskdive_toml_lossless_migration_roundtrip() {
    // Scenario 1: Legacy deskdive.toml only (with unknown custom fields & comments) ->
    // cold read + runtime re-read + first save migrates into config.toml losslessly
    // without modifying or deleting deskdive.toml.
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let legacy_path = tmp.path().join("deskdive.toml");
    let legacy_raw = concat!(
        "# user legacy header comment\n",
        "version = 1\n",
        "legacy_unknown_top = \"preserve-top\"\n",
        "\n",
        "[routing]\n",
        "\n",
        "[delivery]\n",
        "mode = \"text_only\"\n",
        "\n",
        "[ui.skydive_gateway]\n",
        "# keep gateway comment\n",
        "media_mode = \"direct\"\n",
        "\n",
        "[custom_extension]\n",
        "flag = true\n",
        "note = \"must-survive\"\n",
    );
    let legacy_bytes = legacy_raw.as_bytes().to_vec();
    fs::write(&legacy_path, &legacy_bytes).expect("write legacy deskdive.toml");

    // Cold read reports legacy_fallback=true and actual source path.
    let (loaded, legacy_fallback, load_err) = state.load_config_checked();
    assert!(legacy_fallback, "legacy deskdive.toml must be used read-only as fallback");
    assert!(load_err.is_none());
    assert_eq!(loaded.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);
    assert_eq!(
        state.config_source_path(),
        Some((legacy_path.clone(), true)),
        "config source must point to legacy deskdive.toml before first write"
    );

    // Runtime re-read while config.toml still does not exist keeps using legacy fallback
    // (never falls back to defaults just because config.toml is absent).
    let snap_before = build_config_snapshot(&state).expect("snapshot before first save");
    assert!(snap_before.legacy_config_fallback);
    assert_eq!(
        snap_before.config_source_path.as_deref(),
        Some(legacy_path.display().to_string()).as_deref()
    );
    assert_eq!(snap_before.config.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);
    let (reread, reread_source, reread_legacy) =
        kiki_dive_runtime::config::load_readable_config_from_path(&state.config_path())
            .expect("runtime path reread")
            .expect("must resolve legacy fallback");
    assert!(reread_legacy);
    assert_eq!(reread_source, legacy_path);
    assert_eq!(reread.config.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);

    // First save writes config.toml using legacy deskdive.toml verbatim as base.
    state
        .update_config(|cfg| {
            cfg.control.coexistence.deadband_px = 12;
            Ok(())
        })
        .expect("first save migrates into config.toml");
    assert!(state.config_path().exists(), "config.toml must be created");
    assert_eq!(
        state.config_path().file_name().and_then(|n| n.to_str()),
        Some("config.toml")
    );
    assert_eq!(
        fs::read(&legacy_path).expect("read legacy deskdive.toml"),
        legacy_bytes,
        "legacy deskdive.toml must remain intact as backup and never be deleted or modified"
    );

    let migrated_raw = fs::read_to_string(state.config_path()).expect("read migrated config.toml");
    assert!(
        migrated_raw.contains("# user legacy header comment"),
        "top comment lost during migration: {migrated_raw}"
    );
    assert!(
        migrated_raw.contains("legacy_unknown_top = \"preserve-top\""),
        "unknown top-level key lost during migration: {migrated_raw}"
    );
    assert!(
        migrated_raw.contains("# keep gateway comment"),
        "nested comment lost during migration: {migrated_raw}"
    );
    assert!(
        migrated_raw.contains("[custom_extension]") && migrated_raw.contains("note = \"must-survive\""),
        "unknown custom table lost during migration: {migrated_raw}"
    );

    // Scenario 4: Restart / fresh DesktopAppState reloads from config.toml consistently.
    let restarted = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let (reloaded, legacy_fallback, load_err) = restarted.load_config_checked();
    assert!(!legacy_fallback);
    assert!(load_err.is_none());
    assert_eq!(reloaded.control.coexistence.deadband_px, 12);
    assert_eq!(reloaded.ui.skydive_gateway.media_mode, SkydiveMediaMode::Direct);
    assert_eq!(
        restarted.config_source_path(),
        Some((restarted.config_path(), false))
    );

    // Scenario 2: Both config.toml and deskdive.toml exist -> config.toml takes priority.
    let both_dir = tempfile::tempdir().expect("both_dir");
    fs::write(
        both_dir.path().join("deskdive.toml"),
        "version = 1\n[control.coexistence]\ndeadband_px = 99\n",
    )
    .expect("seed legacy deskdive.toml");
    fs::write(
        both_dir.path().join("config.toml"),
        "version = 1\n[control.coexistence]\ndeadband_px = 24\n",
    )
    .expect("seed primary config.toml");
    let both_state = DesktopAppState::with_config_dir(both_dir.path().to_path_buf());
    let (both_cfg, both_legacy, both_err) = both_state.load_config_checked();
    assert!(!both_legacy, "config.toml must take precedence over deskdive.toml");
    assert!(both_err.is_none());
    assert_eq!(both_cfg.control.coexistence.deadband_px, 24);

    // Full unified config (63A fields) round-trips through config.toml.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let state2 = DesktopAppState::with_config_dir(dir2.path().to_path_buf());
    let source = r#"
version = 1

[providers.primary]
kind = "openai-responses"
display_name = "Primary OpenAI"
model = "gpt-5"

[providers.backup]
kind = "anthropic"
display_name = "Backup Claude"
model = "claude-sonnet-4"

[routing]
brain = "primary"
brain_fallbacks = ["backup"]

[control]
default_engine = "skydive"

[control.coexistence]
operation_mode = "background_strict"
auto_yield = true
deadband_px = 12

[ui.skydive_gateway]
media_mode = "direct"

[delivery]
mode = "sync_with_audio"
sync_hold_timeout_ms = 0

[delivery.tts]
first_pcm_timeout_ms = 15000
stream_idle_timeout_ms = 10000
start_deadline_ms = 60000

[audio_input.duplex]
gate_timeout_ms = 0

[skydive]
access_method = "relay"
model = "sd-fast"
reasoning_effort = "high"
history_retention_days = 14
cursor_speed = "careful"
cursor_points_per_sec = 2600
stroke_settle_ms = 16

[skydive.video]
width = 1280
height = 720
fps = 15
bitrate_bps = 3000000
intra_frame_period = 30
quality_policy = "adaptive"
"#;
    fs::write(state2.config_path(), source).expect("write 63A config.toml");
    let (cfg, legacy_fallback, load_err) = state2.load_config_checked();
    assert!(!legacy_fallback);
    assert!(
        load_err.is_none(),
        "63A config.toml must parse: {:?}",
        load_err
    );
    assert_eq!(format!("{:?}", cfg.control.default_engine), "Some(Skydive)");
    assert_eq!(cfg.routing.brain_fallbacks.len(), 1);
    assert_eq!(cfg.routing.brain_fallbacks[0].provider(), "backup");
    assert_eq!(cfg.control.coexistence.deadband_px, 12);
    assert_eq!(cfg.delivery.sync_hold_timeout_ms, Some(0));
    assert_eq!(cfg.skydive.access_method, SkydiveAccessMethod::Relay);
    assert_eq!(cfg.skydive.history_retention_days, 14);
    assert!(!dir2.path().join("deskdive.toml").exists());

    state2.save_config(&cfg).expect("roundtrip save");
    let (roundtripped, legacy_fallback, load_err) = state2.load_config_checked();
    assert!(!legacy_fallback);
    assert!(load_err.is_none());
    assert_eq!(roundtripped, cfg);

    // User-visible toast and redacted diagnostics report `config.toml`.
    let compact_receipt =
        save_chat_auto_compact_tokens_core(&state2, 320_000).expect("save auto_compact_tokens");
    assert!(
        compact_receipt
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("已写入 config.toml")),
        "toast must reference config.toml: {:?}",
        compact_receipt.detail
    );
    let compact_off =
        save_chat_auto_compact_tokens_core(&state2, 0).expect("disable auto_compact_tokens");
    assert!(
        compact_off
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("已写入 config.toml")),
        "disable toast must reference config.toml: {:?}",
        compact_off.detail
    );
    let diag_json =
        crate::commands::export_redacted_diagnostics_inner(&state2).expect("export diagnostics");
    let diag: serde_json::Value = serde_json::from_str(&diag_json).expect("parse diagnostics");
    assert_eq!(diag["configFile"], "config.toml");
    assert_eq!(diag["legacyConfigFallback"], false);
}

#[test]
fn save_config_preserves_explicit_zeroes_and_model_roundtrip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let source = "version = 1\n\n[providers.primary]\nkind = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:11434/v1\"\nmodel = \"alternate\"\n\n[routing]\nbrain = \"primary\"\n\n[delivery]\nprogress_ttl_ms = 0\n\n[skydive.video]\nwidth = 1280\nheight = 720\nfps = 15\nbitrate_bps = 3000000\nintra_frame_period = 0\n";
    fs::write(state.config_path(), source).expect("seed config");
    let (mut cfg, _legacy, load_err) = state.load_config_checked();
    assert!(load_err.is_none(), "{load_err:?}");
    assert_eq!(cfg.delivery.progress_ttl_ms, Some(0));
    assert_eq!(cfg.skydive.video.intra_frame_period, 0);
    cfg.ui.feedback.hold_ms = 2800;
    state.save_config(&cfg).expect("save config");
    let raw = fs::read_to_string(state.config_path()).expect("read config");
    assert!(raw.contains("progress_ttl_ms = 0"), "explicit zero lost: {raw}");
    assert!(raw.contains("intra_frame_period = 0"), "explicit zero lost: {raw}");
    let (reloaded, _legacy, load_err) = state.load_config_checked();
    assert!(load_err.is_none(), "{load_err:?}");
    assert_eq!(reloaded.delivery.progress_ttl_ms, Some(0));
    assert_eq!(reloaded.skydive.video.intra_frame_period, 0);
    assert_eq!(reloaded.ui.feedback.hold_ms, 2800);
    assert_eq!(reloaded.routing.brain.provider(), "primary");
    assert_eq!(
        reloaded
            .providers
            .get("primary")
            .and_then(|provider| provider.model.as_deref()),
        Some("alternate")
    );
}

#[tokio::test]
async fn normal_saves_and_mutations_refuse_corrupt_toml_until_explicit_backup_reset() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (state, _windows) = test_app(tmp.path());
    let malformed = b"this is [not toml";

    fs::write(state.config_path(), malformed).expect("seed malformed config");
    assert!(
        save_app_config_core(&state, &AppConfig::default()).is_err(),
        "normal save must refuse to overwrite malformed TOML"
    );
    assert!(
        reset_feedback_defaults(&state).await.is_err(),
        "reset feedback must refuse to overwrite malformed TOML"
    );
    assert!(
        toggle_plugin(&state, "community.sample-test", false).await.is_err(),
        "toggle plugin must refuse to overwrite malformed TOML"
    );
    assert_eq!(
        fs::read(state.config_path()).expect("read untouched malformed"),
        malformed,
        "malformed bytes must remain intact until explicit recovery"
    );

    let (recovered, backup) =
        reset_corrupt_config_with_backup_core(&state).expect("explicit backup & reset");
    assert!(recovered.can_overwrite_config);
    assert!(recovered.config_read_error.is_none());
    assert_eq!(
        fs::read(backup.expect("backup created")).expect("read backup"),
        malformed
    );
    save_app_config_core(&state, &AppConfig::default()).expect("save works after recovery");
    reset_feedback_defaults(&state).await.expect("reset feedback works after recovery");
    toggle_plugin(&state, "community.sample-test", false)
        .await
        .expect("toggle plugin works after recovery");
}

#[tokio::test]
async fn the_hints_go_back_to_their_look_but_not_to_moving() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (state, _windows) = test_app(tmp.path());
    let mut config = AppConfig::default();
    config.ui.feedback.hold_ms = 3_200;
    config.ui.feedback.reduced_motion = true;
    save_app_config_core(&state, &config).expect("save");

    let reset = reset_feedback_defaults(&state).await.expect("reset");

    let still = InputFeedbackConfig {
        reduced_motion: true,
        ..InputFeedbackConfig::default()
    };
    assert_eq!(reset.snapshot.config.ui.feedback, still);
    assert_eq!(state.load_config().ui.feedback, still);
}

#[test]
fn save_config_preserves_comments_unknown_fields_and_backs_up_corrupt_toml() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    let original = "# personal desktop comment\nversion = 1\ncustom_unknown_flag = \"keep-me\"\n\n[ui]\ncapsule_visible = true\n";
    fs::write(state.config_path(), original).expect("seed commented config");

    let (mut cfg, _, load_err) = state.load_config_checked();
    assert!(load_err.is_none());
    cfg.ui.feedback.hold_ms = 2600;
    state.save_config(&cfg).expect("preserving save");
    let saved = fs::read_to_string(state.config_path()).expect("read saved config");
    assert!(saved.contains("# personal desktop comment"), "comment lost: {saved}");
    assert!(saved.contains("custom_unknown_flag = \"keep-me\""), "unknown key lost: {saved}");

    // Malformed file must refuse normal overwrite (preserving exact bytes on disk),
    // and only explicit `reset_corrupt_config_with_backup_core` backs up and resets it.
    let corrupt_payload = "broken = [unterminated";
    fs::write(state.config_path(), corrupt_payload).expect("seed corrupt config");
    let denied = state.save_config(&AppConfig::default());
    assert!(denied.is_err(), "normal save must refuse to overwrite corrupt TOML");
    assert_eq!(
        fs::read_to_string(state.config_path()).expect("read untouched corrupt config"),
        corrupt_payload
    );
    let snap_corrupt = build_config_snapshot(&state).expect("snapshot corrupt");
    assert!(snap_corrupt.config_read_error.is_some());
    assert!(!snap_corrupt.can_overwrite_config);

    let (recovered, _backup) =
        reset_corrupt_config_with_backup_core(&state).expect("explicit backup & reset");
    assert!(recovered.config_read_error.is_none());
    assert!(recovered.can_overwrite_config);
    let backups: Vec<_> = fs::read_dir(tmp.path())
        .expect("list dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("config.toml.corrupt-") && n.ends_with(".bak"))
        })
        .collect();
    assert_eq!(backups.len(), 1, "expected 1 corrupt backup file, found {backups:?}");
    assert_eq!(fs::read_to_string(&backups[0]).expect("read backup"), corrupt_payload);
}

#[test]
fn r2_config_snapshot_oauth_signed_in_requires_valid_unexpired_jwt_while_reveal_secret_works() {
    use base64::Engine as _;

    let tmp = tempfile::tempdir().expect("tempdir");
    let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());

    let make_jwt = |exp: u64| {
        let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
            r#"{{"sub":"u-1","exp":{exp},"https://api.openai.com/auth":{{"chatgpt_account_id":"acct-r2"}}}}"#
        ));
        format!("{hdr}.{payload}.sig")
    };

    // 1. Placeholder non-JWT text: oauth_signed_in must be false, reveal_secret still returns raw value.
    save_secret_impl(
        &state,
        skydive_oauth::OAUTH_TOKEN_REF,
        "placeholder-not-a-jwt",
    )
    .expect("save placeholder");
    let snap_placeholder = build_config_snapshot(&state).expect("snapshot");
    assert!(
        !snap_placeholder.skydive_status.oauth_signed_in,
        "placeholder token must NOT mark oauth_signed_in=true"
    );
    let revealed =
        reveal_secret_impl(&state, skydive_oauth::OAUTH_TOKEN_REF).expect("reveal placeholder");
    assert!(revealed.ok);
    assert_eq!(revealed.value.as_deref(), Some("placeholder-not-a-jwt"));

    // 2. Expired JWT: oauth_signed_in must be false, reveal_secret still works.
    let expired_jwt = make_jwt(1);
    save_secret_impl(&state, skydive_oauth::OAUTH_TOKEN_REF, &expired_jwt)
        .expect("save expired jwt");
    let snap_expired = build_config_snapshot(&state).expect("snapshot");
    assert!(
        !snap_expired.skydive_status.oauth_signed_in,
        "expired JWT must NOT mark oauth_signed_in=true"
    );
    let revealed_exp =
        reveal_secret_impl(&state, skydive_oauth::OAUTH_TOKEN_REF).expect("reveal expired");
    assert_eq!(revealed_exp.value.as_deref(), Some(expired_jwt.as_str()));

    // 3. Valid unexpired JWT: oauth_signed_in becomes true locally without network calls.
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let valid_jwt = make_jwt(future_exp);
    save_secret_impl(&state, skydive_oauth::OAUTH_TOKEN_REF, &valid_jwt)
        .expect("save valid jwt");
    let snap_valid = build_config_snapshot(&state).expect("snapshot");
    assert!(
        snap_valid.skydive_status.oauth_signed_in,
        "valid unexpired JWT must mark oauth_signed_in=true"
    );
}

#[tokio::test]
async fn r2_notify_live_runtime_controls_surfaces_online_daemon_rejection() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
    state.simulated_service = true.into();
    state.ipc_endpoint = offline_pipe("r2-gap01-reject");

    // Offline daemon -> allowed (graceful offline save).
    assert!(
        notify_live_runtime_controls(state.ipc_endpoint.clone(), false)
            .await
            .is_empty(),
        "an offline daemon should not block config save"
    );

    // Online daemon + corrupt disk config -> ControlApplyConfig returns IpcResponse::Error,
    // which notify_live_runtime_controls MUST surface instead of silently swallowing.
    state
        .ensure_embedded_daemon(None)
        .await
        .expect("start embedded daemon");
    fs::write(state.config_path(), "broken = [unterminated").expect("corrupt config");
    let failures = notify_live_runtime_controls(state.ipc_endpoint.clone(), false).await;
    assert!(
        failures.iter().any(|failure| failure.field == "control"),
        "online daemon ControlApplyConfig rejection must be surfaced: {failures:?}"
    );

    state.shutdown_embedded_daemon_async().await;
}

#[tokio::test]
async fn resetting_the_screenshot_settings_also_resets_what_outranks_them() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (app, _) = test_app(dir.path());
    change_config(&app, |cfg| {
        cfg.media.jpeg_quality = Some(40);
        cfg.ui.media_transform.jpeg_quality = 40;
        let mut channel = kiki_dive_contract::ChannelDeliveryOverride::default();
        channel.device.media.jpeg_quality = Some(30);
        cfg.channels.insert("byok".to_owned(), channel);
        Ok(())
    })
    .await
    .expect("set");

    let reset = reset_media_transform_defaults(&app).await.expect("reset").snapshot.config;

    let fresh = AppConfig::default();
    assert_eq!(reset.media, fresh.media);
    assert_eq!(reset.channels["byok"].device.media, fresh.media);
    assert_eq!(reset.ui.media_transform, fresh.ui.media_transform);
}

#[cfg(unix)]
#[tokio::test]
async fn a_change_that_could_not_be_written_can_be_saved_later() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("tempdir");
    let (app, _) = test_app(dir.path());
    change_config(&app, |cfg| {
        cfg.ui.theme = UiTheme::Dark;
        Ok(())
    })
    .await
    .expect("first save");
    let writable = |yes: bool| {
        let mode = if yes { 0o700 } else { 0o500 };
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).expect("chmod");
    };

    writable(false);
    let refused = change_config(&app, |cfg| {
        cfg.ui.theme = UiTheme::Light;
        Ok(())
    })
    .await;
    let kept = build_config_snapshot(&app).expect("snapshot");
    let again = retry_unsaved_changes(&app).await;
    writable(true);

    refused.unwrap_err();
    again.unwrap_err();
    assert_eq!(kept.unsaved, ["ui.theme"]);
    assert_eq!(kept.config.ui.theme, UiTheme::Dark, "what is on disk");
    let saved = retry_unsaved_changes(&app).await.expect("saved").snapshot;
    assert_eq!(saved.config.ui.theme, UiTheme::Light);
    assert!(saved.unsaved.is_empty());
    assert_eq!(app.load_config().ui.theme, UiTheme::Light);
}

#[tokio::test]
async fn a_running_skydive_session_draws_as_the_new_settings_say() {
    use kiki_dive_runtime::{
        config::HudAnchor,
        overlay::{BoxFuture, BoxStream, NoopOverlay, Overlay, OverlayError, OverlayEvent, PresentationSlot, Scene},
    };

    use crate::{assistant_power::AssistantEngineKind, commands::ActiveEngineSession};

    #[derive(Default)]
    struct Drawing {
        nothing: NoopOverlay,
        told: std::sync::Mutex<(Option<InputFeedbackConfig>, HudAnchor)>,
    }
    impl Overlay for Drawing {
        fn presentation_slot(&self) -> &PresentationSlot {
            self.nothing.presentation_slot()
        }
        fn present(&self, scene: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.nothing.present(scene)
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            self.nothing.events()
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.nothing.hide_for_capture()
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            self.nothing.restore_after_capture()
        }
        fn set_feedback_config(&self, config: InputFeedbackConfig) {
            self.told.lock().unwrap().0 = Some(config);
        }
        fn set_hud_anchor(&self, anchor: HudAnchor) {
            self.told.lock().unwrap().1 = anchor;
        }
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let (app, _) = test_app(tmp.path());
    let drawing = Arc::new(Drawing::default());
    let (epoch, cancel, _) = app.assistant_power.begin_start(AssistantEngineKind::Skydive);
    *app.active_engine_session.lock().expect("slot") = Some(ActiveEngineSession {
        session_id: "live".to_owned(),
        engine: "skydive".to_owned(),
        session_epoch: epoch,
        cancel,
        channel: ActiveEngineChannel::Skydive {
            text_tx: tokio::sync::mpsc::unbounded_channel().0,
            overlay: Some(drawing.clone()),
            audio_gate: None,
            audio_uplink: None,
        },
    });

    change_config_impl(&app, Some(&app), |config| {
        config.ui.feedback.annotations = false;
        config.ui.hud_anchor = HudAnchor::BottomLeft;
        Ok(())
    })
    .await
    .expect("saved");

    let (look, anchor) = drawing.told.lock().unwrap().clone();
    assert!(!look.expect("told").annotations);
    assert_eq!(anchor, HudAnchor::BottomLeft);
}

#[cfg(unix)]
#[tokio::test]
async fn a_service_that_drops_one_request_still_loads_the_new_settings() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::test_support::TestDaemon;

    let daemon = TestDaemon::start(true).await;
    let front = offline_pipe("drops-one");
    fs::create_dir_all(front.parent().expect("a folder")).expect("mkdir");
    let listener = tokio::net::UnixListener::bind(&front).expect("bind");
    let taken = Arc::new(AtomicUsize::new(0));
    let relay = tokio::spawn({
        let (taken, behind) = (Arc::clone(&taken), daemon.endpoint.clone());
        async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if taken.fetch_add(1, Ordering::SeqCst) == 0 {
                    continue;
                }
                let mut service = tokio::net::UnixStream::connect(&behind).await.expect("connect");
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut service).await;
                });
            }
        }
    });

    let missing = notify_live_runtime_controls(front, false).await;
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(taken.load(Ordering::SeqCst), 4, "three parts and one repeat");
    relay.abort();
    daemon.shutdown().await;
}

fn seeded(config: &str) -> (tempfile::TempDir, DesktopApp) {
    let dir = tempfile::tempdir().expect("tempdir");
    let (app, _) = test_app(dir.path());
    fs::write(app.config_path(), config).expect("seed");
    (dir, app)
}

fn paths(fields: &[InvalidField]) -> Vec<&str> {
    fields.iter().map(|field| field.path.as_str()).collect()
}

#[tokio::test]
async fn one_bad_setting_does_not_lock_the_others() {
    let (_dir, app) = seeded("version = 1\n\n[routing]\nbrain = \"gone\"\n");
    let shown = build_config_snapshot(&app).expect("snapshot");
    assert!(shown.can_overwrite_config && shown.config_read_error.is_none());
    assert_eq!(paths(&shown.invalid_fields), ["routing.brain"]);

    let receipt = change_config(&app, |cfg| {
        cfg.ui.theme = UiTheme::Light;
        Ok(())
    })
    .await
    .expect("saved");

    assert!(receipt.rejected.is_empty());
    assert_eq!(paths(&receipt.snapshot.invalid_fields), ["routing.brain"]);
    let on_disk = fs::read_to_string(app.config_path()).expect("read");
    assert!(on_disk.contains("brain = \"gone\""), "{on_disk}");
    assert_eq!(app.load_config().ui.theme, UiTheme::Light);
}

#[tokio::test]
async fn a_value_that_is_not_valid_is_named_and_the_rest_is_saved() {
    let (_dir, app) = seeded("version = 1\n");

    let receipt = change_config(&app, |cfg| {
        cfg.ui.theme = UiTheme::Light;
        cfg.routing.brain = "nobody".into();
        Ok(())
    })
    .await
    .expect("partly saved");

    assert_eq!(paths(&receipt.rejected), ["routing.brain"]);
    assert_eq!(app.load_config().ui.theme, UiTheme::Light);
    let alone = change_config(&app, |cfg| {
        cfg.routing.brain = "nobody".into();
        Ok(())
    })
    .await
    .unwrap_err();
    assert!(alone.contains("routing.brain"), "{alone}");
}

#[tokio::test]
async fn choosing_the_default_replaces_a_bad_entry() {
    let (_dir, app) = seeded("version = 1\n\n[routing]\nbrain = \"gone\"\n");

    let receipt = change_config_fields(&app, &["routing.brain"], |cfg| {
        cfg.routing.brain = AppConfig::default().routing.brain;
        Ok(())
    })
    .await
    .expect("saved");

    assert!(receipt.snapshot.invalid_fields.is_empty());
    assert!(!fs::read_to_string(app.config_path()).expect("read").contains("gone"));
}

#[tokio::test]
async fn a_bad_setting_in_a_file_without_a_version_does_not_lock_the_others() {
    let (_dir, app) = seeded("[routing]\nbrain = \"gone\"\n");

    let receipt = change_config(&app, |cfg| {
        cfg.ui.theme = UiTheme::Dark;
        Ok(())
    })
    .await
    .expect("saved");

    assert_eq!(app.load_config().ui.theme, UiTheme::Dark);
    let named = paths(&receipt.snapshot.invalid_fields);
    assert!(matches!(named[..], [path] if path.starts_with("routing")), "{named:?}");
    let on_disk = fs::read_to_string(app.config_path()).expect("read");
    assert!(on_disk.contains("brain = \"gone\""), "{on_disk}");
}

#[test]
fn a_change_is_only_told_what_is_missing_of_itself() {
    let changed = |key: &str| [key.to_owned()];
    assert!(!concerns("routing.brain", &changed("ui.theme")));
    assert!(concerns("routing.brain", &changed("providers.own")));
    assert!(concerns("routing.brain", &changed("routing.brain")));
    assert!(concerns("ui.feedback", &changed("ui.feedback.hold_ms")));
    assert!(concerns("audio_input.mic_device", &changed("audio_input")));
    assert!(concerns("control", &changed("ui.theme")));
    assert!(concerns("watch", &changed("")));
}

#[tokio::test]
async fn concurrent_first_writes_from_legacy_deskdive_toml_preserve_both_edits() {
    use std::sync::Barrier;

    let dir = tempfile::tempdir().expect("tempdir");
    let legacy_path = dir.path().join(kiki_dive_runtime::config::LEGACY_CONFIG_FILE_NAME);
    let legacy_raw = concat!(
        "# legacy concurrent seed\n",
        "version = 1\n",
        "custom_note = \"keep\"\n",
        "\n",
        "[control.coexistence]\n",
        "deadband_px = 18\n",
    );
    fs::write(&legacy_path, legacy_raw).expect("seed deskdive.toml");

    let (app_a, _) = test_app(dir.path());
    let (app_b, _) = test_app(dir.path());
    assert!(
        !app_a.config_path().exists(),
        "config.toml must not exist before concurrent first writes"
    );

    // Both apps finish `load_config_checked()` from `deskdive.toml` before either
    // acquires the file lock, deterministically forcing the first-write race.
    let barrier = Barrier::new(2);
    let (res_a, res_b) = std::thread::scope(|s| {
        let a = s.spawn(|| {
            app_a.try_update_config(|cfg| {
                barrier.wait();
                cfg.control.coexistence.deadband_px = 77;
                Ok(Vec::new())
            })
        });
        let b = s.spawn(|| {
            app_b.try_update_config(|cfg| {
                barrier.wait();
                cfg.local_only = true;
                Ok(Vec::new())
            })
        });
        (a.join().expect("thread a"), b.join().expect("thread b"))
    });
    res_a.map_err(|e| e.message).expect("writer a succeeds");
    res_b.map_err(|e| e.message).expect("writer b succeeds");

    let config_path = app_a.config_path();
    assert!(config_path.exists());
    assert_eq!(
        fs::read_to_string(&legacy_path).expect("legacy untouched"),
        legacy_raw
    );
    let raw = fs::read_to_string(&config_path).expect("read config.toml");
    assert!(raw.contains("# legacy concurrent seed"), "{raw}");
    assert!(raw.contains("custom_note = \"keep\""), "{raw}");

    let reloaded = kiki_dive_runtime::config::load_app_config_lenient(&config_path).expect("reload");
    assert!(reloaded.invalid_fields.is_empty(), "{:?}", reloaded.invalid_fields);
    assert_eq!(
        reloaded.config.control.coexistence.deadband_px, 77,
        "writer a edit must survive concurrent first write: {raw}"
    );
    assert!(
        reloaded.config.local_only,
        "writer b edit must survive concurrent first write: {raw}"
    );
}

#[tokio::test]
async fn deleting_imported_phone_with_address_removes_it_cleanly_without_leaving_stale_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
    fs::write(
        &config_path,
        concat!(
            "version = 1\n",
            "\n",
            "[targets.devices.phone_r1]\n",
            "kind = \"android\"\n",
            "label = \"Phone R1\"\n",
            "serial = \"PHONE_R1\"\n",
            "resource_id = \"phone:PHONE_R1\"\n",
            "address = \"adb:PHONE_R1\"\n",
        ),
    )
    .expect("seed imported phone");

    let (app, _) = test_app(dir.path());
    let before = build_config_snapshot(&app).expect("before snapshot");
    assert_eq!(before.config.targets.devices.len(), 1);
    assert!(before.invalid_fields.is_empty(), "{:?}", before.invalid_fields);

    let receipt = change_config(&app, |cfg| {
        cfg.targets.devices.remove("phone_r1");
        Ok(())
    })
    .await
    .expect("delete imported phone");
    assert!(receipt.rejected.is_empty(), "{:?}", receipt.rejected);
    assert!(receipt.snapshot.invalid_fields.is_empty(), "{:?}", receipt.snapshot.invalid_fields);
    assert!(receipt.snapshot.config.targets.devices.is_empty());

    // Independent readback via fresh DesktopApp snapshot AND raw TOML inspection.
    let (fresh_app, _) = test_app(dir.path());
    let after = build_config_snapshot(&fresh_app).expect("after snapshot");
    assert!(after.config.targets.devices.is_empty());
    assert!(after.invalid_fields.is_empty(), "{:?}", after.invalid_fields);
    let raw = fs::read_to_string(&config_path).expect("read config.toml");
    assert!(!raw.contains("phone_r1"), "deleted device header must not linger: {raw}");
    assert!(!raw.contains("adb:PHONE_R1"), "deleted device address must not linger: {raw}");
}

#[tokio::test]
async fn explicit_reset_of_corrupt_utf8_gbk_and_utf16_legacy_deskdive_toml_creates_single_backup_and_recovers() {
    let cases: [(&str, Vec<u8>); 3] = [
        (
            "corrupt_utf8",
            b"version = 1\n[control\nbroken = true\n".to_vec(),
        ),
        (
            "corrupt_gbk",
            // GBK-encoded Chinese comment `# 中文注释` + broken TOML (invalid UTF-8 bytes)
            vec![0x23, 0x20, 0xD6, 0xD0, 0xCE, 0xC4, 0xD7, 0xA2, 0xCA, 0xCD, 0x0A, 0x5B, 0x62, 0x61, 0x64],
        ),
        (
            "corrupt_utf16le",
            // UTF-16LE BOM + `version = 1\n` (invalid UTF-8 bytes)
            [0xFFu8, 0xFE]
                .into_iter()
                .chain("version = 1\n".encode_utf16().flat_map(u16::to_le_bytes))
                .collect(),
        ),
    ];

    for (label, raw_bytes) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let legacy_path = dir.path().join(kiki_dive_runtime::config::LEGACY_CONFIG_FILE_NAME);
        let config_path = dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
        fs::write(&legacy_path, &raw_bytes).expect("seed corrupt legacy");

        let (app, _) = test_app(dir.path());
        let before = build_config_snapshot(&app).expect("snapshot before reset");
        assert!(before.config_read_error.is_some(), "{label}: must report read error");
        assert!(!before.can_overwrite_config, "{label}: must block normal overwrite");

        let (after, backup_path) =
            reset_corrupt_config_with_backup_core(&app).expect("explicit reset succeeds");
        let backup = backup_path.expect("backup path returned");
        assert!(backup.exists(), "{label}: backup file must exist");
        assert_eq!(
            fs::read(&backup).expect("read backup bytes"),
            raw_bytes,
            "{label}: backup must preserve exact raw bytes"
        );
        assert_eq!(
            fs::read(&legacy_path).expect("read legacy bytes"),
            raw_bytes,
            "{label}: legacy file must stay untouched"
        );

        let bak_count = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".bak"))
            .count();
        assert_eq!(bak_count, 1, "{label}: explicit reset must produce exactly 1 backup");
        assert!(config_path.exists(), "{label}: clean config.toml must be written");
        assert!(after.config_read_error.is_none(), "{label}: read error cleared");
        assert!(after.can_overwrite_config, "{label}: overwrite unlocked");

        // Fresh cold-start reload must read clean config.toml and accept normal saves.
        let (restarted, _) = test_app(dir.path());
        let cold = build_config_snapshot(&restarted).expect("cold snapshot");
        assert!(cold.config_read_error.is_none(), "{label}: cold start clean");
        assert!(cold.can_overwrite_config, "{label}: cold start writable");
        let saved = change_config(&restarted, |cfg| {
            cfg.local_only = true;
            Ok(())
        })
        .await
        .expect("save after reset");
        assert!(saved.snapshot.config.local_only, "{label}: subsequent edit persisted");
    }
}

#[tokio::test]
async fn change_config_deleting_last_valid_mcp_server_preserves_broken_sibling_and_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
    fs::write(
        &config_path,
        concat!(
            "version = 1\n",
            "\n",
            "[tools.mcp.servers.docs]\n",
            "name = \"Docs\"\n",
            "transport = \"stdio\"\n",
            "command = \"docs-mcp\"\n",
            "enabled = true\n",
            "\n",
            "[tools.mcp.servers.spare]\n",
            "name = \"Spare\"\n",
            "transport = \"stdio\"\n",
            "command = 3\n",
            "args = [\"preserve-me\"]\n",
            "enabled = true\n",
        ),
    )
    .expect("seed mcp");

    let (app, _) = test_app(dir.path());
    let receipt = change_config(&app, |cfg| {
        cfg.tools.mcp.servers.remove("docs");
        Ok(())
    })
    .await
    .expect("delete docs via change_config");
    assert!(receipt.rejected.is_empty(), "{:?}", receipt.rejected);
    assert!(
        receipt
            .snapshot
            .invalid_fields
            .iter()
            .any(|f| f.path.starts_with("tools.mcp.servers.spare")),
        "{:?}",
        receipt.snapshot.invalid_fields
    );

    let raw = fs::read_to_string(&config_path).expect("read config.toml");
    assert!(!raw.contains("tools.mcp.servers.docs"), "{raw}");
    assert!(raw.contains("[tools.mcp.servers.spare]"), "{raw}");
    assert!(raw.contains("command = 3"), "{raw}");
    assert!(raw.contains("args = [\"preserve-me\"]"), "{raw}");
}

#[tokio::test]
async fn uncompiled_tts_backend_and_unrelated_broken_fields_do_not_block_saving_skydive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join(kiki_dive_runtime::config::PRIMARY_CONFIG_FILE_NAME);
    // Page B has an uncompiled TTS backend + an unrelated broken field (`routing.brain = "ghost"`).
    fs::write(
        &config_path,
        concat!(
            "version = 1\n",
            "\n",
            "[routing]\n",
            "brain = \"ghost\"\n",
            "\n",
            "[delivery]\n",
            "mode = \"sync_with_audio\"\n",
            "[delivery.tts]\n",
            "backend = \"voice_hub\"\n",
            "\n",
            "[skydive]\n",
            "model = \"sd-initial\"\n",
        ),
    )
    .expect("seed config");

    let (app, _) = test_app(dir.path());
    // Saving SkyDive (Page A) via `update_config` must succeed cleanly and preserve untouched Page B on disk.
    let updated = app
        .update_config(|cfg| {
            cfg.skydive.model = "sd-updated".into();
            cfg.skydive.instructions =
                "Use sk-learn-classifier-2025 with order_98765432101234567890".into();
            Ok(())
        })
        .expect("saving valid SkyDive fields must not cascade-fail on Page B");
    assert_eq!(updated.skydive.model, "sd-updated");

    // Even `save_config` with a full AppConfig carrying the unchanged broken `routing.brain = "ghost"`
    // alongside a valid edit to SkyDive must persist the valid edit without rejecting it.
    let mut full = updated.clone();
    full.routing.brain = "ghost".into();
    full.skydive.model = "sd-saved-full".into();
    app.save_config(&full)
        .expect("unchanged pre-existing broken field must not cascade-reject valid save");

    let raw = fs::read_to_string(&config_path).expect("read config.toml");
    assert!(raw.contains("model = \"sd-saved-full\""), "{raw}");
    assert!(raw.contains("backend = \"voice_hub\""), "{raw}");
    assert!(raw.contains("brain = \"ghost\""), "{raw}");
}
