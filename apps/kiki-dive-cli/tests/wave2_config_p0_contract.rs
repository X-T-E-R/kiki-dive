//! Wave 2-A configuration and runtime contract tests.
//!
//! Covers: `SessionRetentionPolicy` defaults/TOML round-trip, UI-legal
//! cross-page values validating together (no cascade bombs), bearer word vs
//! real credential literal detection, a11y zero/excessive clamping, stale
//! built-in route overrides and disabled `verify_roi`, production Skydive
//! runtime video/state_db/local_only resolution, and the session recorder OS
//! writer lock + verbatim local trace lifecycle.

use std::sync::Mutex;

use cua_brain::catalog::{
    BrainPlan, CPR_SKYDIVE_KEY_ENV, DecisionPlan, MotorPlan, SpeechPlan, VerificationPlan,
    WireProtocol,
};
use cua_brain::skydive::{SessionMeta, SessionRecorder};
use divekit_contract::{A11Y_MAX_DEPTH_CAP, A11Y_MAX_NODES_CAP, DEFAULT_A11Y_MAX_DEPTH, DEFAULT_A11Y_MAX_NODES, DEFAULT_A11Y_TEXT_CAP_CHARS, InputFeedbackConfig, MediaTransformConfig, RefreshMode};
use kiki_dive_contract::DeliveryMode;
use kiki_dive_runtime::config::credentials::EnvFileStore;
use kiki_dive_runtime::config::persist::save_app_config_preserving;
use kiki_dive_runtime::config::{AppConfig, SessionRetentionPolicy};
use kiki_dive_cli::brain_run::BrainConfig;
use kiki_dive_cli::skydive_cli::{
    SkydiveConnectCliOverrides, build_production_runtime_with_gate, run_connect_with_runtime,
};
use serde_json::{Value, json};
use tempfile::tempdir;

/// Serializes tests that mutate process environment variables.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedEnvVar {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl ScopedEnvVar {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: Integration test binary runs under `ENV_LOCK`; every mutation
        // of this variable in the file is paired with restore on drop.
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }
}

impl Drop for ScopedEnvVar {
    fn drop(&mut self) {
        // SAFETY: Restoring the previous value while still under `ENV_LOCK`.
        unsafe {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

#[test]
fn session_retention_defaults_and_toml_roundtrip() {
    let defaults = SessionRetentionPolicy::default();
    assert!(!defaults.enabled, "nothing deletes conversations unasked");
    assert_eq!(defaults.max_age_days, 30);
    assert_eq!(defaults.max_sessions, 200);
    assert_eq!(defaults.max_disk_mb, 1024);
    assert!(defaults.protect_pinned);
    assert_eq!(AppConfig::default().session_retention, defaults);

    // A config file without the new section keeps the defaults.
    let absent = AppConfig::from_toml_str("version = 1\n").expect("default config parses");
    assert_eq!(absent.session_retention, defaults);

    // Files saved while deleting was the default say `enabled = true`, chosen or not.
    let old = AppConfig::from_toml_str("version = 1\n[session_retention]\nenabled = true\n")
        .expect("older config parses");
    assert!(!old.session_retention.enabled);

    // Explicit values including `0` (per-limit disabled) and `false` persist.
    let custom_toml = r#"
version = 1

[session_retention]
auto_delete = false
max_age_days = 0
max_sessions = 0
max_disk_mb = 0
protect_pinned = false
"#;
    let custom = AppConfig::from_toml_str(custom_toml).expect("custom retention parses");
    assert_eq!(
        custom.session_retention,
        SessionRetentionPolicy {
            enabled: false,
            max_age_days: 0,
            max_sessions: 0,
            max_disk_mb: 0,
            protect_pinned: false,
        }
    );

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("deskdive.toml");
    save_app_config_preserving(&path, &defaults_config()).expect("save default config");
    let saved_default = std::fs::read_to_string(&path).expect("read saved default config");
    assert!(
        saved_default.contains("[session_retention]"),
        "serialized config must persist the retention policy:\n{saved_default}"
    );
    assert_eq!(
        AppConfig::from_file(&path).expect("reload default").session_retention,
        defaults
    );

    let custom_path = dir.path().join("custom.toml");
    save_app_config_preserving(&custom_path, &custom).expect("save custom config");
    let saved_custom = std::fs::read_to_string(&custom_path).expect("read saved custom config");
    assert!(saved_custom.contains("[session_retention]"));
    assert!(
        saved_custom.contains("max_age_days = 0")
            && saved_custom.contains("max_sessions = 0")
            && saved_custom.contains("max_disk_mb = 0")
            && saved_custom.contains("protect_pinned = false"),
        "zero/false retention values must survive serialization:\n{saved_custom}"
    );
    assert_eq!(
        AppConfig::from_file(&custom_path)
            .expect("reload custom")
            .session_retention,
        custom.session_retention
    );
}

fn defaults_config() -> AppConfig {
    AppConfig::default()
}

#[test]
fn ui_legal_cross_page_values_validate_together() {
    let toml = r#"
version = 1
local_only = false

[providers.resp]
kind = "openai-responses"
model = "gpt-4o-mini"

[routing]
speech = "resp"
brain = { provider = "disabled", model = "stale-brain-model" }
decide = { provider = "local", model = "stale-decide-model" }
motor = { provider = "direct", model = "stale-motor-model" }
verify = { provider = "os", model = "stale-verify-model" }

[control]
wake_enabled = true
wake_words = []
early_asr_ms = 250
min_silence_ms = 100
min_speech_ms = 0
verify_roi = { x = 0, y = 0, width = 10, height = 10 }

[control.speech_eot]
enabled = false
timeout_ms = 0

[watch]
enabled = false
interval_ms = 0

[skydive]
history_retention_days = 7

[skydive.video]
width = 0
height = 0
fps = 0
bitrate_bps = 0

[delivery]
mode = "text_only"

[delivery.tts]
backend = "openai_compatible"

[ui.feedback]
hold_ms = 0
fade_ms = 0
cursor_size_px = 8
trail_lifetime_ms = 0
max_visible_pills = 32
edge_glow_px = 120

[ui.feedback.refresh_mode]
mode = "fixed"
hz = 1000

[ui.media_transform]
max_edge_px = 32768

[a11y]
max_depth = 33
max_nodes = 257
timeout_ms = 0
text_cap_chars = 0
"#;
    let cfg = AppConfig::from_toml_str(toml).expect("UI-legal cross-page config must parse");
    assert_eq!(cfg.skydive.history_retention_days, 7);
    assert_eq!(cfg.skydive.video.width, 0);
    assert_eq!(cfg.skydive.video.fps, 0);
    assert!(cfg.control.wake_enabled);
    assert!(cfg.control.wake_words.is_empty());
    assert_eq!(cfg.control.early_asr_ms, 250);
    assert_eq!(cfg.control.min_silence_ms, 100);
    assert_eq!(cfg.control.min_speech_ms, 0);
    assert_eq!(
        cfg.control
            .speech_eot
            .as_ref()
            .and_then(|eot| eot.timeout_ms),
        Some(0)
    );
    assert_eq!(cfg.watch.interval_ms, 0);
    assert_eq!(cfg.ui.feedback.hold_ms, 0);
    assert_eq!(cfg.ui.feedback.fade_ms, 0);
    assert_eq!(cfg.ui.feedback.cursor_size_px, 8);
    assert_eq!(cfg.ui.feedback.trail_lifetime_ms, 0);
    assert_eq!(cfg.ui.feedback.max_visible_pills, 32);
    assert_eq!(cfg.ui.feedback.edge_glow_px, 120);
    assert_eq!(cfg.ui.feedback.refresh_mode, RefreshMode::Fixed { hz: 1000 });
    assert_eq!(cfg.ui.media_transform.max_edge_px, 32768);

    // Effective media / a11y resolution must accept the same UI-legal values.
    let media = cfg
        .resolve_media(Some("byok"), None, None)
        .expect("media resolves for UI-legal limits");
    assert_eq!(media.max_edge, Some(32768));
    let a11y = cfg
        .config_resolver()
        .resolve_a11y(Some("byok"), None)
        .expect("a11y resolves");
    assert_eq!(a11y.max_depth, A11Y_MAX_DEPTH_CAP);
    assert_eq!(a11y.max_nodes, A11Y_MAX_NODES_CAP);
    assert_eq!(a11y.text_cap_chars, DEFAULT_A11Y_TEXT_CAP_CHARS);
    assert_eq!(a11y.timeout_ms, 1_500);

    // Delivery resolves as TextOnly while an unconfigured OpenAI-compatible TTS
    // backend remains saved (its profile binding is not required in TextOnly).
    let delivery = cfg
        .resolve_delivery(None, None, false)
        .expect("delivery resolves");
    assert_eq!(delivery.effective.mode, DeliveryMode::TextOnly);
    assert!(delivery.effective.tts.profile.is_none());

    // Stale model overrides on built-in routes are ignored, not rejected.
    let store_dir = tempdir().expect("store tempdir");
    let store = EnvFileStore::new(store_dir.path().join("env"));
    assert!(
        cfg.resolve_role("brain", &store)
            .expect("stale brain override ignored")
            .is_none()
    );
    assert_eq!(cfg.routing.speech.provider(), "resp");

    // Explicit zero wake timing values are also UI-legal (auto/default).
    let zero_timings = AppConfig::from_toml_str(
        r#"
version = 1

[control]
wake_enabled = true
wake_words = []
early_asr_ms = 0
min_silence_ms = 0
min_speech_ms = 0
"#,
    )
    .expect("zero wake timing values must validate");
    assert_eq!(zero_timings.control.early_asr_ms, 0);
    assert_eq!(zero_timings.control.min_silence_ms, 0);
    assert_eq!(zero_timings.control.min_speech_ms, 0);

    // BrainConfig::from_app resolves the full route plan including the OpenAI
    // Responses speech binding without blocking Chat/Brain resolution.
    let brain = BrainConfig::from_app(&cfg).expect("BrainConfig accepts OpenAI Responses speech");
    match &brain.plan.speech {
        SpeechPlan::Remote(route) => {
            assert_eq!(route.provider_name, "resp");
            assert_eq!(route.protocol, WireProtocol::OpenAiResponses);
            assert_eq!(route.model.as_deref(), Some("gpt-4o-mini"));
        }
        other => panic!("expected remote speech plan, got {other:?}"),
    }
}

#[test]
fn zero_and_excessive_a11y_values_clamp_to_safe_bounds() {
    let zero = AppConfig::from_toml_str(
        r#"
version = 1
[a11y]
max_depth = 0
max_nodes = 0
timeout_ms = 0
text_cap_chars = 0
"#,
    )
    .expect("zero a11y parses");
    let resolved_zero = zero
        .config_resolver()
        .resolve_a11y(Some("byok"), None)
        .expect("zero a11y resolves");
    assert_eq!(resolved_zero.max_depth, DEFAULT_A11Y_MAX_DEPTH);
    assert_eq!(resolved_zero.max_nodes, DEFAULT_A11Y_MAX_NODES);
    assert_eq!(resolved_zero.timeout_ms, 1_500);
    assert_eq!(resolved_zero.text_cap_chars, DEFAULT_A11Y_TEXT_CAP_CHARS);

    let excessive = AppConfig::from_toml_str(
        r#"
version = 1
[a11y]
max_depth = 33
max_nodes = 257
timeout_ms = 99999
text_cap_chars = 128
"#,
    )
    .expect("excessive a11y parses");
    let resolved_excessive = excessive
        .config_resolver()
        .resolve_a11y(Some("byok"), None)
        .expect("excessive a11y clamps");
    assert_eq!(resolved_excessive.max_depth, 32);
    assert_eq!(resolved_excessive.max_nodes, 256);
    assert_eq!(resolved_excessive.timeout_ms, 15_000);
    assert_eq!(resolved_excessive.text_cap_chars, 128);

    // BrainConfig::from_app must accept the same zero/excessive a11y patches.
    let mut app = zero.clone();
    app.a11y.max_depth = Some(33);
    app.a11y.max_nodes = Some(257);
    app.a11y.timeout_ms = Some(99_999);
    let brain = BrainConfig::from_app(&app).expect("BrainConfig accepts clamped a11y");
    assert_eq!(brain.a11y.max_depth, 32);
    assert_eq!(brain.a11y.max_nodes, 256);
    assert_eq!(brain.a11y.timeout_ms, 15_000);
}

#[test]
fn bearer_word_in_prompt_is_allowed_but_real_token_is_rejected() {
    let allowed = AppConfig::from_toml_str(
        r#"
version = 1

[chat]
system_prompt = "Use the Bearer Authorization header only when the server requests it."

[chat.tools]
workspace_root = "C:/Users/me/Bearer docs"

[skydive]
instructions = "Use Bearer authentication header, never print the token."
"#,
    )
    .expect("plain Bearer prose must not be treated as a secret");
    assert!(allowed.chat.system_prompt.contains("Bearer Authorization"));

    let prompt_err = AppConfig::from_toml_str(
        r#"
version = 1

[chat]
system_prompt = "Authorization: Bearer abcdef1234567890"
"#,
    )
    .expect_err("a real Bearer token must be rejected");
    assert!(
        prompt_err.to_string().contains("chat.system_prompt"),
        "error must carry field path: {prompt_err}"
    );

    let prefix_err = AppConfig::from_toml_str(
        r#"
version = 1

[skydive]
instructions = "use key sk-live-abcdef1234567890"
"#,
    )
    .expect_err("sk- literal must be rejected");
    assert!(
        prefix_err.to_string().contains("skydive.instructions"),
        "error must carry field path: {prefix_err}"
    );

    let workspace_err = AppConfig::from_toml_str(
        r#"
version = 1

[chat.tools]
workspace_root = "C:/Users/me/Bearer abcdef1234567890"
"#,
    )
    .expect_err("secret-bearing workspace path must be rejected");
    assert!(
        workspace_err.to_string().contains("chat.tools.workspace_root"),
        "error must carry field path: {workspace_err}"
    );
}

#[test]
fn brain_config_normalizes_stale_builtin_overrides_and_disabled_verify_roi() {
    // Stale WithModel overrides on every built-in route plus verify=os with a
    // leftover verify_roi must resolve through BrainConfig::from_app.
    let stale_os = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
speech = { provider = "disabled", model = "stale-speech" }
brain = { provider = "disabled", model = "stale-brain" }
decide = { provider = "local", model = "stale-decide" }
motor = { provider = "direct", model = "stale-motor" }
verify = { provider = "os", model = "stale-verify" }

[control]
verify_roi = { x = 0, y = 0, width = 10, height = 10 }
"#,
    )
    .expect("stale overrides with verify=os and verify_roi must parse");
    let brain = BrainConfig::from_app(&stale_os).expect("BrainConfig ignores stale overrides");
    assert!(matches!(brain.plan.speech, SpeechPlan::Disabled));
    assert!(matches!(brain.plan.brain, BrainPlan::Disabled));
    assert!(matches!(brain.plan.decide, DecisionPlan::Local));
    assert!(matches!(brain.plan.motor, MotorPlan::Direct));
    assert!(matches!(brain.plan.verify, VerificationPlan::OsOnly));
    assert!(brain.plan.brain_route().is_none());

    // verify resolving to disabled ignores a leftover verify_roi instead of
    // failing the whole config save.
    let disabled_verify = AppConfig::from_toml_str(
        r#"
version = 1

[routing]
verify = { provider = "disabled", model = "stale-verify" }

[control]
verify_roi = { x = 0, y = 0, width = 10, height = 10 }
"#,
    )
    .expect("disabled verify with leftover verify_roi must parse");
    let brain = BrainConfig::from_app(&disabled_verify)
        .expect("BrainConfig ignores verify_roi when verify is disabled");
    assert!(matches!(brain.plan.verify, VerificationPlan::Disabled));

    // The Kiki Dive route plan agrees on both cases.
    let plan = kiki_dive_runtime::models::RoutePlan::resolve(
        &disabled_verify,
        &kiki_dive_runtime::models::Catalog::builtin(),
    )
    .expect("Kiki Dive RoutePlan resolves disabled verify with leftover ROI");
    assert!(matches!(
        plan.verify,
        kiki_dive_runtime::models::VerificationPlan::Disabled
    ));
    let store_dir = tempdir().expect("store tempdir");
    let store = EnvFileStore::new(store_dir.path().join("env"));
    assert!(
        disabled_verify
            .resolve_role("verify", &store)
            .expect("resolve_role accepts stale builtin override")
            .is_none()
    );
}

#[test]
fn delivery_prebuffer_zero_is_auto_but_zero_buffer_and_overflow_are_rejected() {
    let auto_prebuffer = AppConfig::from_toml_str(
        r#"
version = 1

[delivery]
mode = "text_only"

[delivery.tts]
prebuffer_ms = 0
buffered_ms_per_job = 240
"#,
    )
    .expect("prebuffer_ms = 0 (auto) must be accepted");
    let effective = auto_prebuffer
        .resolve_delivery(None, None, false)
        .expect("delivery resolves")
        .effective;
    assert_eq!(effective.tts.prebuffer_ms, 0);
    assert_eq!(effective.tts.buffered_ms_per_job, 240);

    let zero_buffer = AppConfig::from_toml_str(
        r#"
version = 1

[delivery.tts]
prebuffer_ms = 0
buffered_ms_per_job = 0
"#,
    )
    .expect_err("buffered_ms_per_job = 0 must stay rejected");
    assert!(
        zero_buffer.to_string().contains("buffered_ms_per_job"),
        "error must name the field: {zero_buffer}"
    );

    let overflow = AppConfig::from_toml_str(
        r#"
version = 1

[delivery.tts]
prebuffer_ms = 300
buffered_ms_per_job = 240
"#,
    )
    .expect_err("prebuffer above per-job buffer must stay rejected");
    assert!(
        overflow.to_string().contains("prebuffer_ms"),
        "error must name the field: {overflow}"
    );
}

#[test]
fn feedback_and_media_transform_contract_bounds_match_ui() {
    let mut feedback = InputFeedbackConfig::default();
    feedback.validate().expect("default feedback is valid");
    feedback.hold_ms = 100;
    feedback.fade_ms = 50;
    feedback.cursor_size_px = 8;
    feedback.trail_lifetime_ms = 50;
    feedback.max_visible_pills = 32;
    feedback.edge_glow_px = 120;
    feedback.refresh_mode = RefreshMode::Fixed { hz: 1000 };
    feedback.validate().expect("UI-legal minimum/maximum values validate");

    feedback.hold_ms = 50;
    let err = feedback.validate().expect_err("hold_ms 50 is below minimum");
    assert!(err.contains("hold_ms"), "error must name hold_ms: {err}");

    let mut low_hz = InputFeedbackConfig::default();
    low_hz.refresh_mode = RefreshMode::Fixed { hz: 1 };
    low_hz.validate().expect("1 Hz fixed refresh is valid");
    low_hz.refresh_mode = RefreshMode::Fixed { hz: 0 };
    low_hz.validate().expect("0 Hz fixed refresh is auto");
    low_hz.refresh_mode = RefreshMode::Fixed { hz: 1001 };
    let err = low_hz.validate().expect_err("1001 Hz exceeds max");
    assert!(err.contains("Hz") || err.contains("refresh"), "unexpected error: {err}");

    let mut media = MediaTransformConfig::default();
    media.max_width = Some(0);
    media.max_height = Some(0);
    media.max_edge_px = 0;
    media.validate().expect("zero (unlimited) media limits validate");
    media.max_edge_px = 32_768;
    media.validate().expect("32768 max_edge_px validates");
    media.max_edge_px = 32_769;
    let err = media.validate().expect_err("32769 max_edge_px exceeds cap");
    assert!(err.contains("max_edge_px"), "error must name max_edge_px: {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn build_production_runtime_resolves_state_db_video_fit_and_local_only() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let home = tempdir().expect("temp home");
    let _home_guard = ScopedEnvVar::set("KIKIDIVE_HOME", &home.path().to_string_lossy());
    let _key_guard = ScopedEnvVar::set(
        CPR_SKYDIVE_KEY_ENV,
        "sk_test_placeholder_runtime_build_check",
    );

    let app = AppConfig::from_toml_str(
        r#"
version = 1
local_only = true

[skydive]
access_method = "relay"
state_db = "nested/state.sqlite"
history_retention_days = 7
max_tool_result_bytes = 16384

[skydive.video]
width = 1920
height = 1080
fps = 120

[ui]
hud_scale = 1.5
hud_anchor = "bottom-left"

[ui.feedback]
annotations = false

[ui.skydive_gateway]
base_url = "http://127.0.0.1:9"

[tools.permissions.skydive]
ego_browser = false
android_device = false
mcp_external_tools = false
desktop_input = false
window_list = false
send_user_message = false
send_artifact = false
"#,
    )
    .expect("runtime test config parses");

    let runtime = build_production_runtime_with_gate(
        &app,
        home.path().join("e1-ipc"),
        SkydiveConnectCliOverrides::default(),
        None,
    )
    .await
    .expect("production runtime builds without probing external tools");

    assert!(runtime.local_only, "local_only must come from AppConfig");
    assert_eq!(runtime.connect.endpoint, "http://127.0.0.1:9");
    assert_eq!(
        runtime.connect.state_db,
        Some(home.path().join("nested").join("state.sqlite")),
        "relative state_db resolves against the config directory"
    );
    assert_eq!(runtime.hud.scale, Some(1.5));
    assert_eq!(runtime.hud.anchor, app.ui.hud_anchor);
    assert_eq!(runtime.hud.initial_feedback.as_ref(), Some(&app.ui.feedback));
    assert_eq!(runtime.max_patch_budget, Some(920));
    assert_eq!(runtime.max_tool_result_bytes, 16_384);
    assert_eq!(runtime.connect.video.fps, 60, "120 fps clamps to 60");
    assert!(
        runtime.connect.video.patch_count() <= 920,
        "1920x1080 must fit inside the default 920 patch budget"
    );
    assert_eq!(
        (runtime.connect.video.width, runtime.connect.video.height),
        (1280, 724),
        "proportional fit of 1920x1080 into 920 patches"
    );
    assert_eq!(runtime.connect.video.width % 2, 0);
    assert_eq!(runtime.connect.video.height % 2, 0);
    assert!(runtime.cancel_token.is_none());
    assert!(!runtime.desktop_input_enabled);
    assert!(runtime.tool_catalog.is_some());

    // P0-18: local_only must block a remote SkyDive endpoint before any credential
    // resolution, E1 probe, or network dial.
    let mut remote_app = app.clone();
    remote_app.skydive.max_tool_result_bytes = Some(0);
    remote_app.ui.skydive_gateway.base_url = "https://api.openai.com/v1".to_owned();
    let remote_runtime = build_production_runtime_with_gate(
        &remote_app,
        home.path().join("e1-ipc"),
        SkydiveConnectCliOverrides::default(),
        None,
    )
    .await
    .expect("remote endpoint still builds a runtime");
    assert!(remote_runtime.local_only);
    assert_eq!(remote_runtime.max_tool_result_bytes, 0);
    assert_eq!(remote_runtime.connect.endpoint, "https://api.openai.com/v1");
    let err = run_connect_with_runtime(remote_runtime)
        .await
        .expect_err("local_only must reject remote SkyDive tasks");
    assert!(
        err.to_string()
            .contains("cloud egress blocked for host 'api.openai.com'"),
        "local-only rejection must happen before dialing, got: {err}"
    );
}

#[test]
fn recorder_writer_lock_lifecycle_and_verbatim_trace() {
    let dir = tempdir().expect("tempdir");
    let trace_path = dir.path().join("traces").join("events.jsonl");
    let lock_path = SessionRecorder::writer_lock_path(&trace_path);
    assert_eq!(lock_path, dir.path().join("traces").join("events.jsonl.lock"));
    assert!(
        !SessionRecorder::is_active_skydive_writer(&trace_path),
        "missing trace has no active writer"
    );

    let marker = "sk-live-trace-marker-123456";
    let recorder = SessionRecorder::start_trace_file(
        &trace_path,
        SessionMeta {
            endpoint: "http://127.0.0.1:9".to_owned(),
            model: "sd-fast".to_owned(),
            ..SessionMeta::default()
        },
        vec![marker.to_owned()],
    )
    .expect("recorder starts");
    assert!(
        SessionRecorder::is_active_skydive_writer(&trace_path),
        "live recorder must hold the OS writer lock"
    );
    assert!(lock_path.exists(), "sidecar lock file must be created");

    recorder.record_inbound(&json!({
        "type": "input.text",
        "text": format!("hello user, header Authorization: Bearer {marker}")
    }));
    recorder.record_inbound(&json!({
        "type": "tool.call",
        "event_id": "evt-1",
        "call_id": "call-1",
        "name": "desktop_click",
        "arguments": { "x": 120, "y": 240, "note": marker }
    }));
    recorder.record_outbound(&json!({
        "type": "output.text",
        "text": "hello assistant"
    }));
    recorder.record_event("label.updated", json!({ "text": "step one" }));

    recorder
        .finalize(json!({ "status": "ok", "token": marker }))
        .expect("recorder finalizes");
    assert!(
        !SessionRecorder::is_active_skydive_writer(&trace_path),
        "finalize must release the OS writer lock"
    );

    let trace_text = std::fs::read_to_string(&trace_path).expect("read trace");
    assert!(
        !trace_text.contains("[REDACTED]"),
        "local trace must not mechanically redact:\n{trace_text}"
    );
    let lines: Vec<Value> = trace_text
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid JSONL line"))
        .collect();
    assert!(!lines.is_empty());

    let inbound_text = lines
        .iter()
        .find(|line| {
            line["kind"] == "dc.recv"
                && line["dir"] == "in"
                && line["data"]["type"] == "input.text"
        })
        .expect("inbound input.text line recorded");
    assert_eq!(
        inbound_text["data"]["text"],
        format!("hello user, header Authorization: Bearer {marker}")
    );

    let tool_call = lines
        .iter()
        .find(|line| {
            line["kind"] == "dc.recv"
                && line["dir"] == "in"
                && line["data"]["type"] == "tool.call"
        })
        .expect("inbound tool.call line recorded");
    assert_eq!(tool_call["data"]["call_id"], "call-1");
    assert_eq!(tool_call["data"]["name"], "desktop_click");
    assert_eq!(
        tool_call["data"]["arguments"],
        json!({ "x": 120, "y": 240, "note": marker })
    );

    let outbound = lines
        .iter()
        .find(|line| {
            line["kind"] == "dc.send"
                && line["dir"] == "out"
                && line["data"]["type"] == "output.text"
        })
        .expect("outbound output.text line recorded");
    assert_eq!(outbound["data"]["text"], "hello assistant");

    let label_line = lines
        .iter()
        .find(|line| line["kind"] == "label.updated")
        .expect("label.updated event recorded");
    assert_eq!(label_line["data"]["text"], "step one");

    let manifest_path = recorder.manifest_path().to_path_buf();
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    assert!(manifest.contains("ended_unix_ms"));
    assert!(manifest.contains("\"status\""));
    assert!(manifest.contains(marker), "manifest preserves summary verbatim: {manifest}");
    assert!(!manifest.contains("[REDACTED]"), "manifest must not redact: {manifest}");

    // A fresh recorder on the same trace acquires the lock again.
    let second = SessionRecorder::start_trace_file(&trace_path, SessionMeta::default(), Vec::new())
        .expect("second recorder starts");
    assert!(SessionRecorder::is_active_skydive_writer(&trace_path));
    second.finalize(json!({ "status": "ok" })).expect("second finalizes");
    assert!(!SessionRecorder::is_active_skydive_writer(&trace_path));
}
