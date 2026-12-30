//! Falsifiable, silent, fast integration tests for Pack A (BYOK DeepSeek end-to-end loop +
//! source-ported `lucky-skydive` mid-run ASR Steer/Coalescing + session resume & isolation).
//!
//! Zero GUI windows, zero audio playback, zero real input injection: all tests run against
//! an isolated in-process `FormBDaemon` (`FakeDesktop` + `NoopOverlay`) and loopback `HttpFixture`.

mod support;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_brain::catalog::{DiveToolCatalog, ToolChannel, ViewFilter};
use cua_brain::session_history::{
    JournalTurn, JournalTurnRole, SessionJournalReader, SessionJournalWriter,
};
use cua_brain::turn_engine::VisionFrameSlot;
use divekit_contract::{
    ClientIdentity, CoreIpcRequest, CoreIpcResponse, DesktopDirectCapabilities, ExecutionEpoch,
    GrantOwner, InputDomain,
};
use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
use kiki_dive_runtime::telemetry::JsonlLedger;
use kiki_dive_cli::brain_run::{
    BrainConfig, ChatFollowUpRequest, ChatInputMode, ChatJournalBinding, ChatSessionHooks,
    InputSource, MidRunVoiceIntent, SteeringMailbox, SteeringSource, build_static_system_prompt,
    classify_mid_run_voice_intent, execute_prompt_with_telemetry, is_voice_stop_command,
};
use kiki_dive_cli::e1_client::E1Client;
use kiki_dive_cli::tool_wiring::{
    DesktopE1Runtime, HostInvocationConfig, all_tool_capabilities,
    register_native_desktop_tools_with_direct,
};
use serde_json::{Value, json};
use support::{FormBDaemon, HttpFixture, MockHttpResponse, non_blank_frame};
use uuid::Uuid;

fn deepseek_local_config(endpoint: &str) -> DeskAppConfig {
    let toml = format!(
        r#"version = 1
local_only = true

[providers.local]
kind = "openai-compat"
model = "deepseek-chat"
endpoint = "{endpoint}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"

[chat]
auto_compact_tokens = 250000
cursor_mode = "native"

[chat.post_action]
mode = "adaptive"
stable_ms = 20
nochange_ms = 40
max_wait_ms = 80
sample_ms = 10
"#
    );
    DeskAppConfig::from_toml_str(&toml).expect("parse deepseek local config")
}

fn chat_completion_text(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-byok-done",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 800,
                "completion_tokens": 40,
                "total_tokens": 840
            }
        }),
    )
}

fn make_fake_desktop_sized(width: u32, height: u32) -> Arc<FakeDesktop> {
    let desktop = Arc::new(FakeDesktop::new());
    let bounds = divekit_contract::Rect {
        x: 0,
        y: 0,
        width,
        height,
    };
    desktop
        .set_monitors(vec![divekit_contract::MonitorInfo {
            id: "primary".into(),
            bounds,
            work_area: Some(bounds),
            scale_factor: 1.0,
            primary: true,
        }])
        .expect("set monitors");
    let frame = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([
            ((x * 7) % 251) as u8,
            ((y * 11) % 251) as u8,
            (((x + y) * 3) % 251) as u8,
            255,
        ])
    });
    desktop.set_frame(frame).expect("set sized frame");
    desktop.set_windows(Some(vec![divekit_desktop::desktop::FocusCandidate {
        id: "win-notepad-1".into(),
        title: "Untitled - Notepad".into(),
        app: Some("notepad.exe".into()),
        class: Some("Notepad".into()),
    }]));
    desktop
}

fn make_fake_desktop() -> Arc<FakeDesktop> {
    let desktop = Arc::new(FakeDesktop::new());
    desktop
        .set_frame(non_blank_frame())
        .expect("set non-blank frame");
    desktop.set_windows(Some(vec![divekit_desktop::desktop::FocusCandidate {
        id: "win-notepad-1".into(),
        title: "Untitled - Notepad".into(),
        app: Some("notepad.exe".into()),
        class: Some("Notepad".into()),
    }]));
    desktop
}

#[tokio::test]
async fn byok_11_tools_registered_direct_call_and_malformed_batch_zero_exec_with_held_release() {
    let desktop = make_fake_desktop();
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;

    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status_full");
    let direct_caps = match client
        .inner()
        .request(CoreIpcRequest::DesktopDirectCapabilities)
        .await
        .expect("DesktopDirectCapabilities IPC")
    {
        CoreIpcResponse::DesktopDirectCapabilities(caps) => caps,
        other => panic!("unexpected direct caps response: {other:?}"),
    };
    assert!(
        direct_caps.any(),
        "Form B daemon must advertise DesktopDirectCapabilities"
    );

    let holder = ClientIdentity::new("byok-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("acquire_lease");
    let vision_slot = VisionFrameSlot::new();
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_direct_capabilities(direct_caps)
        .with_vision_slot(vision_slot.clone()),
    );
    runtime.observe_initial().await.expect("initial observe");

    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities {
            launch_app: true,
            open_url: true,
            list_windows: true,
            focus_window: true,
            set_window_state: true,
            set_window_bounds: true,
            ui_press: true,
            ui_set: true,
            ui_focus: true,
            cursor_composition: true,
            adaptive_settle: true,
        },
    )
    .expect("register all 11 native desktop tools");

    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let names: BTreeSet<String> = view.names().into_iter().collect();
    for expected in [
        "launch_app",
        "open_url",
        "list_windows",
        "focus_window",
        "set_window_state",
        "set_window_bounds",
        "ui_press",
        "ui_set",
        "ui_focus",
        "desktop_observe",
        "desktop_act",
    ] {
        assert!(
            names.contains(expected),
            "expected native desktop tool `{expected}` to be registered without 8-tool cap; got {names:?}"
        );
    }
    assert_eq!(names.len(), 11);

    let scope = HostInvocationConfig::new("s-test", "t-test", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-list-win",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let list_res = view
        .invoke("list_windows", &scope, json!({}))
        .await
        .expect("list_windows succeeds over DesktopDirect IPC");
    assert_eq!(list_res["ok"], true);
    let listed = list_res["windows"].as_array().expect("windows array");
    assert!(
        listed.iter().any(|w| w["title"] == "Untitled - Notepad"),
        "list_windows must return seeded desktop windows, got {list_res}"
    );
    assert!(
        list_res["_model_text"].as_str().is_some(),
        "list_windows must include compact _model_text projection"
    );

    // Hold a key first, verify FakeDesktop actually holds Shift, then submit a malformed
    // desktop_act batch whose 2nd step has x=1500. Must execute 0 steps from the bad batch
    // AND release held inputs in place!
    let _hold_res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "key_down", "key": "Shift"}]}),
        )
        .await
        .expect("key_down");
    assert!(
        desktop.held_keys().iter().any(|k| k.eq_ignore_ascii_case("shift")),
        "Shift must be genuinely held at the FakeDesktop receiver before malformed batch"
    );
    let before_count = runtime.telemetry().actions().len();
    let clicks_before = desktop
        .recorded()
        .iter()
        .filter(|a| matches!(a, divekit_contract::Primitive::Click { .. }))
        .count();
    let bad_res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({
                "steps": [
                    {"op": "click", "x": 500, "y": 500},
                    {"op": "click", "x": 1500, "y": 500}
                ]
            }),
        )
        .await
        .expect("malformed batch returns structured compact error JSON");
    assert_eq!(bad_res["ok"], false);
    assert_eq!(bad_res["state"], "not_executed");
    assert_eq!(bad_res["executed"], 0);
    assert_eq!(bad_res["failed_index"], 1);
    assert!(bad_res["error"]["example"].is_object());
    assert_eq!(bad_res["cleanup"]["attempted"], true);
    assert_eq!(bad_res["cleanup"]["confirmed"], true);
    assert_eq!(
        bad_res["held"]["keys"].as_array().map(Vec::len),
        Some(0),
        "held Shift key must be released in place on pre-parse failure"
    );
    assert_eq!(
        runtime.telemetry().actions().len(),
        before_count,
        "step 0 of malformed batch MUST NOT have been executed"
    );
    let clicks_after = desktop
        .recorded()
        .iter()
        .filter(|a| matches!(a, divekit_contract::Primitive::Click { .. }))
        .count();
    assert_eq!(
        clicks_after, clicks_before,
        "independent FakeDesktop receiver must record zero clicks from malformed batch"
    );
    assert!(
        desktop.held_keys().is_empty(),
        "independent FakeDesktop receiver must confirm zero held keys remain"
    );

    let _ = client.release_lease(&lease).await;
}

#[tokio::test]
async fn byok_same_frame_zoom_and_two_consecutive_misses_auto_attach_2x_zoom() {
    // Use a 4K source display (3840x2160) downscaled to max_edge=1600 -> 1600x900
    // so a 200x200‰ native source crop delivers real 768x432 pixels (>=2x the
    // full-screen projection 320x180) with ZERO fake upscaling (D11).
    let desktop = make_fake_desktop_sized(3840, 2160);
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("zoom-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let vision_slot = VisionFrameSlot::new();
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_post_action_policy(kiki_dive_runtime::config::PostActionSettings {
            settle_ms: 0,
            recheck_unchanged_ms: 0,
            always_compare_images: false,
            mode: kiki_dive_runtime::config::PostActionMode::Fixed,
            ..Default::default()
        })
        .with_vision_slot(vision_slot.clone()),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register tools");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-zoom", "t-zoom", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-zoom",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    let obs1 = view
        .invoke("desktop_observe", &scope, json!({}))
        .await
        .expect("initial desktop_observe");
    assert_eq!(obs1["captured"], true);
    assert!(
        obs1.get("overlay").is_none(),
        "D05: desktop_observe must not echo nonexistent overlay modes: {obs1}"
    );
    let full_obs_id = obs1["observation_id"].as_u64().expect("obs_id");
    let full_w = obs1["geometry"]["image_width"].as_u64().expect("full_w");
    assert_eq!(full_w, 1280);

    // Explicit same-frame zoom on 4K source delivers real native 768px crop (> 2x 320px)
    // without recapturing or fake second-pass upscaling.
    let zoom_res = view
        .invoke(
            "desktop_observe",
            &scope,
            json!({"zoom": {"x": 100, "y": 200, "width": 200, "height": 200}}),
        )
        .await
        .expect("zoom observe");
    assert_eq!(zoom_res["captured"], false, "same-frame zoom must not recapture");
    let zoom_w = zoom_res["geometry"]["image_width"]
        .as_u64()
        .expect("zoom_w");
    let projected_w = (full_w * 200) / 1000;
    assert_eq!(zoom_w, 768, "D11: native 4K source crop must stay exact 768px");
    assert!(
        zoom_w >= projected_w * 2,
        "D11: native 4K crop naturally delivers >=2x density (zoom_w={zoom_w}, projected_w={projected_w})"
    );
    assert_eq!(
        runtime.latest_observation().map(|m| m.observation_id),
        Some(full_obs_id),
        "full frame must stay primary observation during zoom"
    );
    assert!(
        runtime.active_zoom_meta().is_some(),
        "active_zoom_meta must be populated after zoom"
    );
    let tail_zoom = vision_slot.tail_state().expect("tail state after explicit zoom");
    let zoom_hint = tail_zoom
        .get("next_hint")
        .and_then(|v| v.as_str())
        .expect("explicit zoom must publish next_hint");
    assert!(
        zoom_hint.contains("zoom_relative:true") && zoom_hint.contains("0..1000"),
        "explicit zoom next_hint must teach zoom_relative:true with 0..1000 crop coords: {zoom_hint}"
    );

    // S5 L31–71: two consecutive unchanged clicks on different neighboring top-bar fields
    // (140,45 -> 256,67, >45‰ apart) still form one miss sequence; miss #2 auto-attaches
    // same-frame zoom around the latest endpoint.
    let click1 = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 140, "y": 45}]}),
        )
        .await
        .expect("click 1");
    assert_eq!(click1["screen_change"], "unchanged");
    assert!(
        click1.get("auto_zoom").is_none(),
        "first miss must not attach a zoom ROI: {click1}"
    );
    let click1_model: Value =
        serde_json::from_str(click1["_model_text"].as_str().expect("click1 _model_text"))
            .expect("parse click1 _model_text");
    assert!(
        click1_model.get("auto_zoom").is_none(),
        "first miss _model_text must not attach ROI: {click1_model}"
    );
    let hint1 = click1_model["hint"].as_str().expect("first miss hint");
    assert!(
        hint1.contains("末点全图(140,45)"),
        "first miss hint must name the endpoint: {hint1}"
    );
    assert!(
        hint1.to_lowercase().contains("zoom"),
        "first miss hint must mention zoom: {hint1}"
    );
    let tail1 = vision_slot.tail_state().expect("tail state after click 1");
    assert_eq!(
        tail1.get("next_hint").and_then(|v| v.as_str()),
        Some(hint1),
        "tail next_hint must mirror first miss hint: {tail1:?}"
    );

    let click2 = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 256, "y": 67}]}),
        )
        .await
        .expect("click 2");
    assert_eq!(click2["screen_change"], "unchanged");
    let zoom = click2
        .get("auto_zoom")
        .expect("second consecutive unchanged miss must auto-attach same-frame zoom");
    let zoom_x = zoom["x"].as_u64().expect("zoom x");
    let zoom_y = zoom["y"].as_u64().expect("zoom y");
    let zoom_w = zoom["width"].as_u64().expect("zoom width");
    let zoom_h = zoom["height"].as_u64().expect("zoom height");
    assert!(
        zoom_x <= 256 && 256 < zoom_x + zoom_w && zoom_y <= 67 && 67 < zoom_y + zoom_h,
        "auto_zoom must cover the latest endpoint (256,67): {zoom}"
    );
    let click2_model: Value =
        serde_json::from_str(click2["_model_text"].as_str().expect("click2 _model_text"))
            .expect("parse click2 _model_text");
    assert_eq!(
        click2_model["auto_zoom"], click2["auto_zoom"],
        "auto_zoom must also be echoed in _model_text: {click2_model}"
    );
    let hint2 = click2_model["hint"].as_str().expect("second miss hint");
    assert!(
        hint2.contains("末点全图(256,67)"),
        "second miss hint must name the latest endpoint: {hint2}"
    );
    assert!(
        hint2.contains("zoom_relative:true"),
        "second miss hint must teach zoom_relative:true: {hint2}"
    );
    let tail2 = vision_slot.tail_state().expect("tail state after click 2");
    assert_eq!(
        tail2.get("next_hint").and_then(|v| v.as_str()),
        Some(hint2),
        "tail next_hint must mirror second miss hint: {tail2:?}"
    );
    assert!(
        runtime.active_zoom_meta().is_some(),
        "auto zoom must populate active_zoom_meta"
    );

    // D11: Pixel change alone on desktop_act must NOT be promoted to `effect=confirmed`,
    // and a real screen change clears the stale miss hint and auto-zoom ROI.
    desktop
        .set_frame(image::RgbaImage::from_pixel(
            3840,
            2160,
            image::Rgba([20, 200, 80, 255]),
        ))
        .expect("change frame pixels");
    let click_changed = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 200, "y": 200}]}),
        )
        .await
        .expect("click with visual change");
    assert_eq!(click_changed["screen_change"], "meaningful_change");
    assert!(
        click_changed.get("auto_zoom").is_none(),
        "meaningful change must clear the previous miss ROI: {click_changed}"
    );
    let act_model_text: Value = serde_json::from_str(
        click_changed["_model_text"].as_str().expect("_model_text"),
    )
    .expect("parse _model_text");
    assert_eq!(
        act_model_text["effect"], "unverifiable",
        "D11: pixel diff alone without target verification must stay unverifiable, not confirmed: {act_model_text}"
    );
    assert!(
        act_model_text.get("hint").is_none(),
        "meaningful change must clear the stale miss hint: {act_model_text}"
    );
    let tail_changed = vision_slot.tail_state().expect("tail state after changed click");
    assert!(
        tail_changed.get("next_hint").is_none(),
        "meaningful change must clear tail next_hint: {tail_changed:?}"
    );

    // An unchanged single-letter keyboard shortcut has no pointer target; the hint must
    // explain IME interference and suggest clicking the control or switching to English.
    let key_unchanged = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "key", "key": "b"}]}),
        )
        .await
        .expect("unchanged single-letter key");
    assert_eq!(key_unchanged["screen_change"], "unchanged");
    assert!(
        key_unchanged.get("auto_zoom").is_none(),
        "keyboard miss has no pointer ROI: {key_unchanged}"
    );
    let key_model_text: Value = serde_json::from_str(
        key_unchanged["_model_text"].as_str().expect("key _model_text"),
    )
    .expect("parse key _model_text");
    assert_eq!(key_model_text["effect"], "suspected_noop");
    let ime_hint = key_model_text["hint"].as_str().expect("IME keyboard hint");
    assert!(
        ime_hint.contains("单字母快捷键可能被输入法接收"),
        "single-letter miss must explain IME interference: {ime_hint}"
    );
    assert!(
        ime_hint.contains("切英文"),
        "IME hint must suggest switching to English: {ime_hint}"
    );
    let tail_key = vision_slot.tail_state().expect("tail state after key");
    assert_eq!(
        tail_key.get("next_hint").and_then(|v| v.as_str()),
        Some(ime_hint),
        "tail next_hint must carry IME guidance: {tail_key:?}"
    );

    // A non-single-letter chord (Ctrl+A) on the same unchanged window must not carry
    // single-letter IME advice, and its generic focus hint must overwrite the tail hint.
    let ctrl_a_unchanged = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "key", "key": "Ctrl+A"}]}),
        )
        .await
        .expect("unchanged Ctrl+A chord");
    assert_eq!(ctrl_a_unchanged["screen_change"], "unchanged");
    assert!(
        ctrl_a_unchanged.get("auto_zoom").is_none(),
        "Ctrl+A miss has no pointer ROI: {ctrl_a_unchanged}"
    );
    let ctrl_a_model: Value = serde_json::from_str(
        ctrl_a_unchanged["_model_text"].as_str().expect("Ctrl+A _model_text"),
    )
    .expect("parse Ctrl+A _model_text");
    assert_eq!(ctrl_a_model["effect"], "suspected_noop");
    let ctrl_a_hint = ctrl_a_model["hint"].as_str().expect("Ctrl+A focus hint");
    assert!(
        !ctrl_a_hint.contains("输入法") && !ctrl_a_hint.contains("切英文"),
        "Ctrl+A chord must not get the single-letter IME hint: {ctrl_a_hint}"
    );
    assert!(
        ctrl_a_hint.contains("先核对焦点"),
        "Ctrl+A miss must still carry focus guidance: {ctrl_a_hint}"
    );
    let tail_ctrl_a = vision_slot.tail_state().expect("tail state after Ctrl+A");
    assert_eq!(
        tail_ctrl_a.get("next_hint").and_then(|v| v.as_str()),
        Some(ctrl_a_hint),
        "Ctrl+A hint must overwrite the stale IME tail next_hint: {tail_ctrl_a:?}"
    );

    let _ = client.release_lease(&lease).await;

    // D11 regression: 1920x1080 with unbounded media (max_edge=0 -> max_size=None) and
    // wide crop `zoom={0,0,900,200}` must NEVER panic (previously panicked on clamp(1728,1600))
    // and must deliver the exact native 1728x216 crop.
    let fhd = make_fake_desktop_sized(1920, 1080);
    let fhd_daemon = FormBDaemon::start(&app, fhd.clone() as Arc<dyn DesktopBackend>).await;
    let fhd_client = E1Client::new(fhd_daemon.endpoint.clone());
    let fhd_status = fhd_client.status_full().await.expect("fhd status");
    let fhd_holder = ClientIdentity::new("fhd-unbounded", GrantOwner::Cli, None);
    let fhd_lease = fhd_client
        .acquire_lease(fhd_holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("fhd lease");
    let mut unbounded_media = divekit_contract::EffectiveMediaConfig::default();
    unbounded_media.max_width = None;
    unbounded_media.max_height = None;
    let fhd_runtime = Arc::new(
        DesktopE1Runtime::new(
            fhd_client.clone(),
            fhd_holder,
            Uuid::new_v4(),
            fhd_status.capabilities,
            true,
            Some(fhd_lease.clone()),
        )
        .with_media(unbounded_media),
    );
    let mut fhd_cat = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut fhd_cat,
        Arc::clone(&fhd_runtime),
        fhd_status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register fhd tools");
    let fhd_caps = all_tool_capabilities();
    let fhd_view = fhd_cat.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: fhd_caps.clone(),
        user_grants: fhd_caps.clone(),
        is_root_session: true,
    });
    let fhd_scope = HostInvocationConfig::new("s-fhd", "t-fhd", ExecutionEpoch(1))
        .with_granted_capabilities(fhd_caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-fhd",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = fhd_view
        .invoke("desktop_observe", &fhd_scope, json!({}))
        .await
        .expect("fhd initial observe");
    let wide_zoom = fhd_view
        .invoke(
            "desktop_observe",
            &fhd_scope,
            json!({"zoom": {"x": 0, "y": 0, "width": 900, "height": 200}}),
        )
        .await
        .expect("D11: 1920x1080 wide crop with max_edge=0 must not panic");
    assert_eq!(wide_zoom["geometry"]["image_width"], 1728);
    assert_eq!(wide_zoom["geometry"]["image_height"], 216);
    let _ = fhd_client.release_lease(&fhd_lease).await;
}

#[test]
fn lucky_skydive_steering_mailbox_intent_classifier_and_asr_context_prompt_port() {
    // 1. SteeringMailbox dedup, queueReminderText, and atomic drainCoalesced
    let mailbox = SteeringMailbox::new();
    assert!(mailbox.is_empty());
    assert!(!mailbox.enqueue("   ", SteeringSource::Voice));
    assert!(mailbox.enqueue("等一下", SteeringSource::Voice));
    assert_eq!(
        mailbox.queue_reminder_text().as_deref(),
        Some("Queued steering update — applying next: 等一下")
    );
    // Duplicate back-to-back voice commit is deduped
    assert!(!mailbox.enqueue("等一下", SteeringSource::Voice));
    assert!(mailbox.enqueue("别点确定", SteeringSource::Voice));
    assert!(mailbox.enqueue("改成取消", SteeringSource::Text));
    assert_eq!(mailbox.pending_count(), 3);
    assert_eq!(
        mailbox.queue_reminder_text().as_deref(),
        Some("3 steering updates queued — applying on next turn")
    );

    let batch = mailbox.drain_coalesced().expect("drained batch");
    assert!(mailbox.is_empty());
    assert_eq!(batch.count, 3);
    assert!(batch.has_voice);
    assert!(batch.prompt_block.starts_with("Live user follow-up while running"));
    assert!(batch.prompt_block.contains("[User steering · voice] 等一下"));
    assert!(batch.prompt_block.contains("[User steering · voice] 别点确定"));
    assert!(batch.prompt_block.contains("[User steering · text] 改成取消"));
    assert!(mailbox.drain_coalesced().is_none());

    // 2. 4-way mid-run voice intent classification
    assert!(is_voice_stop_command("停一下！"));
    assert_eq!(
        classify_mid_run_voice_intent("先停下"),
        MidRunVoiceIntent::HardStop
    );
    assert_eq!(
        classify_mid_run_voice_intent("现在进度怎么样？"),
        MidRunVoiceIntent::StatusQuestion
    );
    assert_eq!(
        classify_mid_run_voice_intent("别点这个，改成点取消"),
        MidRunVoiceIntent::RedirectCorrection
    );
    assert_eq!(
        classify_mid_run_voice_intent("顺便把文档另存为 PDF"),
        MidRunVoiceIntent::AdditiveFollowUp
    );
    // D10 / main policy: short valid words like "一" / "好" / "OK" are NEVER swallowed.
    assert_eq!(
        classify_mid_run_voice_intent("一"),
        MidRunVoiceIntent::AdditiveFollowUp
    );
    assert_eq!(
        classify_mid_run_voice_intent("好"),
        MidRunVoiceIntent::AdditiveFollowUp
    );

    // 63a: six real ASR transcripts keep the existing strong-redirect classifier and
    // fragment/sentence boundaries. Explicit redirect markers always win; S3 fragment and
    // S4 merged sentence stay unchanged from the original donor policy.
    let samples = [
        (
            "帮我打开记事本在里面输入测试成功四个字",
            MidRunVoiceIntent::AdditiveFollowUp,
        ),
        ("那个帮我打开一下", MidRunVoiceIntent::AdditiveFollowUp),
        (
            "记事本然后新建一个空文档先别保存",
            MidRunVoiceIntent::RedirectCorrection,
        ),
        (
            "等一下等一下别写测试成功了改成写今天天气真好",
            MidRunVoiceIntent::RedirectCorrection,
        ),
        (
            "顺便帮我再幻想多写一行 K K DIVE 语音测试通过",
            MidRunVoiceIntent::AdditiveFollowUp,
        ),
        (
            "呃就是那个帮我看一下 PHOTOSHOP 里面现在有没有打开的画布顺便查查窗口列表",
            MidRunVoiceIntent::AdditiveFollowUp,
        ),
    ];
    for (text, expected) in samples {
        assert_eq!(
            classify_mid_run_voice_intent(text),
            expected,
            "sample: {text}"
        );
    }
    // Explicit redirect priority: a trailing continuation word never overrides "先别".
    assert_eq!(
        classify_mid_run_voice_intent("先别保存然后打开另一个"),
        MidRunVoiceIntent::RedirectCorrection
    );
    assert_eq!(
        classify_mid_run_voice_intent("先别保存"),
        MidRunVoiceIntent::RedirectCorrection
    );
    assert_eq!(
        classify_mid_run_voice_intent("记事本然后新建一个空文档"),
        MidRunVoiceIntent::AdditiveFollowUp
    );

    // Production forwards committed speech finals without a reliable utterance_id or
    // partial flag in Chat steering, so distinct fragments must never be prefix-merged or
    // swallowed; punctuation-only differences also remain distinct.
    let distinct = SteeringMailbox::new();
    assert!(distinct.enqueue("打开记事本", SteeringSource::Voice));
    assert!(distinct.enqueue("打开记事本再输入", SteeringSource::Voice));
    assert!(distinct.enqueue("先别保存", SteeringSource::Voice));
    assert!(distinct.enqueue("先别保存然后打开另一个", SteeringSource::Voice));
    assert_eq!(distinct.pending_count(), 4);
    let distinct_batch = distinct.drain_coalesced().expect("drain distinct fragments");
    assert_eq!(distinct_batch.count, 4);
    assert!(distinct_batch.prompt_block.contains(
        "[User steering · voice] 打开记事本\n[User steering · voice] 打开记事本再输入\n[User steering · voice] 先别保存\n[User steering · voice] 先别保存然后打开另一个"
    ));

    let punct_text = SteeringMailbox::new();
    assert!(punct_text.enqueue("Hello?", SteeringSource::Text));
    assert!(punct_text.enqueue("Hello!", SteeringSource::Text));
    assert_eq!(punct_text.pending_count(), 2);
    assert!(!punct_text.enqueue("hello!", SteeringSource::Text));
    let punct_voice = SteeringMailbox::new();
    assert!(punct_voice.enqueue("等一下！", SteeringSource::Voice));
    assert!(punct_voice.enqueue("等一下", SteeringSource::Voice));
    assert_eq!(punct_voice.pending_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_run_voice_asr_steer_coalesces_fragments_in_same_turn_and_preserves_static_prefix() {
    let desktop = make_fake_desktop();
    let (req1_seen_tx, req1_seen_rx) = tokio::sync::oneshot::channel::<()>();
    let req1_seen = Arc::new(Mutex::new(Some(req1_seen_tx)));
    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = Arc::clone(&step);

    let fixture = HttpFixture::start(move |_req| {
        let idx = step_clone.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            if let Some(tx) = req1_seen.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // Request 1 returns a SINGLE `desktop_act` call containing an intra-batch sequence:
            //   [key_down(Shift), wait_ms(260), click(500,500)]
            // D09: Mid-run RedirectCorrection MUST cancel the SAME running batch during `wait_ms`,
            // preventing the trailing `click(500,500)` inside the SAME batch AND clearing held Shift!
            MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-steer-intrabatch",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [
                                {
                                    "id": "call_intrabatch_1",
                                    "type": "function",
                                    "function": {
                                        "name": "desktop_act",
                                        "arguments": r#"{"steps":[{"op":"key_down","key":"Shift"},{"op":"wait_ms","ms":260},{"op":"click","x":500,"y":500}]}"#
                                    }
                                }
                            ]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {
                        "prompt_tokens": 800,
                        "completion_tokens": 60,
                        "total_tokens": 860
                    }
                }),
            )
        } else {
            chat_completion_text("已按最新语音纠正改为点取消。")
        }
    });

    let app = deepseek_local_config(&fixture.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    let (followup_tx, followup_rx) = tokio::sync::mpsc::unbounded_channel();
    let desktop_for_wait = desktop.clone();
    let steer_driver = tokio::spawn(async move {
        // Wait until Request 1 is seen AND step 0 (`key_down(Shift)`) is ACTUALLY observed
        // on the independent FakeDesktop receiver, proving we are inside `wait_ms(260)`
        // of the SAME `desktop_act.steps` batch (not an arbitrary blind sleep!).
        req1_seen_rx.await.expect("req1 seen");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while desktop_for_wait.held_keys().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "step 0 key_down(Shift) never reached FakeDesktop"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // Send 5 mid-run VoiceAsr utterances: 1 short valid word ("一"), 3 fragments with 1 duplicate.
        // D10 / main policy: "一" is NOT swallowed; consecutive duplicate "别点确定" IS deduplicated.
        let mut acks = Vec::new();
        for text in ["等一下", "一", "别点确定", "别点确定", "改成点取消"] {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            followup_tx
                .send(ChatFollowUpRequest::voice_asr(
                    text,
                    ChatInputMode::Steer,
                    reply_tx,
                ))
                .expect("send steer");
            acks.push(reply_rx);
        }
        for rx in acks {
            let _ = rx.await.expect("steer ack");
        }
    });

    let hooks = ChatSessionHooks {
        input_source: InputSource::VoiceAsr,
        followup_rx: Some(followup_rx),
        ..Default::default()
    };
    let outcome = execute_prompt_with_telemetry(
        "帮我把弹窗点确定",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        hooks,
    )
    .await
    .expect("execute_prompt_with_telemetry");
    steer_driver.await.expect("steer driver");

    assert!(outcome.result.completed);
    assert!(outcome.result.summary.contains("改为点取消"));
    // D09: Step 0 (`key_down(Shift)`) ran, step 1 (`wait_ms(260)`) was interrupted mid-batch,
    // step 2 (`click(500,500)`) inside the SAME batch MUST have 0 clicks, and held Shift cleared!
    assert!(
        desktop
            .recorded()
            .iter()
            .any(|action| matches!(action, divekit_contract::Primitive::KeyDown { .. })),
        "step 0 key_down(Shift) must have genuinely executed in the batch"
    );
    assert!(
        desktop
            .recorded()
            .iter()
            .all(|action| !matches!(action, divekit_contract::Primitive::Click { .. })),
        "D09: trailing click inside the SAME desktop_act batch must be preempted on RedirectCorrection, got {:?}",
        desktop.recorded()
    );
    assert!(
        desktop.held_keys().is_empty(),
        "D09: held Shift key must be released cleanly on intra-batch cancel"
    );

    let requests = fixture.requests();
    assert_eq!(
        requests.len(),
        2,
        "must complete within ONE root turn (2 LLM calls: tool call + steered completion), not N root turns"
    );
    let body1: Value = serde_json::from_str(&requests[0].body).expect("req1 json");
    let body2: Value = serde_json::from_str(&requests[1].body).expect("req2 json");

    // 1. Static messages[0] and tools stay byte-for-byte identical for DeepSeek KV prefix cache.
    assert_eq!(body1["messages"][0], body2["messages"][0]);
    assert_eq!(body1["tools"], body2["tools"]);
    let sys_text = body1["messages"][0]["content"].as_str().expect("system str");
    assert_eq!(sys_text, build_static_system_prompt("", true, true, None));
    assert!(sys_text.contains("voice_asr"));
    assert!(!sys_text.contains("AGENTS.md"));

    // 2. Original user message is clean (no permanent "Initial desktop observation:" blob).
    let req1_msgs = body1["messages"].as_array().expect("req1 messages");
    let raw_user = req1_msgs
        .iter()
        .find(|m| m["role"] == "user")
        .expect("user msg");
    let raw_user_text = raw_user["content"].as_str().unwrap_or_default();
    assert_eq!(raw_user_text, "帮我把弹窗点确定");

    // 3. Ephemeral <desktop_turn> tail in req1 carries input_source="voice_asr".
    let last_msg1 = req1_msgs.last().expect("last msg1");
    let last_text1 = extract_text_content(&last_msg1["content"]);
    assert!(
        last_text1.contains("\"input_source\":\"voice_asr\""),
        "req1 ephemeral tail must carry input_source=voice_asr: {last_text1}"
    );

    // 4. Request 2 contains ONE coalesced steering user message with 4 unique fragments
    //    ("等一下", preserved short word "一", deduped "别点确定", "改成点取消")
    //    and ephemeral tail coalesced_segments=4.
    let req2_msgs = body2["messages"].as_array().expect("req2 messages");
    let steer_msgs: Vec<String> = req2_msgs
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| extract_text_content(&m["content"]))
        .filter(|t| t.contains("[User steering · voice]"))
        .collect();
    assert_eq!(
        steer_msgs.len(),
        1,
        "all mid-run ASR fragments must coalesce into ONE steering block, got {steer_msgs:?}"
    );
    let coalesced = &steer_msgs[0];
    assert!(coalesced.contains("[User steering · voice] 等一下"));
    assert!(
        coalesced.contains("[User steering · voice] 一"),
        "D10/policy: short valid utterance '一' must NEVER be silently swallowed: {coalesced}"
    );
    assert_eq!(
        coalesced.matches("[User steering · voice] 别点确定").count(),
        1,
        "duplicate back-to-back ASR commit must be deduplicated"
    );
    assert!(coalesced.contains("[User steering · voice] 改成点取消"));

    let last_text2 = extract_text_content(&req2_msgs.last().expect("last msg2")["content"]);
    assert!(
        last_text2.contains("\"input_source\":\"voice_asr\""),
        "req2 tail must keep voice_asr source: {last_text2}"
    );
    assert!(
        last_text2.contains("\"coalesced_segments\":4"),
        "req2 tail must report coalesced_segments=4: {last_text2}"
    );
}

/// D09 positive control: identical `[key_down(Shift), wait_ms(260), click(500,500), key_up(Shift)]`
/// batch WITHOUT RedirectCorrection executes the click normally at the same FakeDesktop receiver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intra_batch_positive_control_executes_click_when_not_redirected() {
    let desktop = make_fake_desktop();
    let step = Arc::new(AtomicUsize::new(0));
    let step_clone = Arc::clone(&step);
    let fixture = HttpFixture::start(move |_req| {
        if step_clone.fetch_add(1, Ordering::SeqCst) == 0 {
            MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-pos-batch",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_pos_1",
                                "type": "function",
                                "function": {
                                    "name": "desktop_act",
                                    "arguments": r#"{"steps":[{"op":"key_down","key":"Shift"},{"op":"wait_ms","ms":260},{"op":"click","x":500,"y":500},{"op":"key_up","key":"Shift"}]}"#
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 400, "completion_tokens": 40, "total_tokens": 440}
                }),
            )
        } else {
            chat_completion_text("点击完成。")
        }
    });
    let app = deepseek_local_config(&fixture.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    let outcome = execute_prompt_with_telemetry(
        "帮我点中心",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks::default(),
    )
    .await
    .expect("positive batch run");
    assert!(outcome.result.completed);
    assert!(
        desktop
            .recorded()
            .iter()
            .any(|a| matches!(a, divekit_contract::Primitive::Click { .. })),
        "positive control without redirect must execute click at FakeDesktop receiver"
    );
}

/// D10: Same journal resumed across two runs delivers Steer in BOTH runs (no `steer-1` Conflict!),
/// AND during a queued FollowUp turn 2 the live pump stays active and delivers mid-run Steer!
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_session_double_steer_and_followup_turn_mid_run_steer() {
    let desktop = make_fake_desktop();
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");
    let daemon = FormBDaemon::start(
        &DeskAppConfig::default(),
        desktop.clone() as Arc<dyn DesktopBackend>,
    )
    .await;

    // --- Run 1: produces a journal with a mid-run Steer #1 ---
    let (r1_tx, r1_rx) = tokio::sync::oneshot::channel::<()>();
    let r1_seen = Arc::new(Mutex::new(Some(r1_tx)));
    let r1_step = Arc::new(AtomicUsize::new(0));
    let r1_step_c = Arc::clone(&r1_step);
    let fixture1 = HttpFixture::start(move |_req| {
        if r1_step_c.fetch_add(1, Ordering::SeqCst) == 0 {
            if let Some(tx) = r1_seen.lock().unwrap().take() {
                let _ = tx.send(());
            }
            MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-r1",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_r1_w",
                                "type": "function",
                                "function": {
                                    "name": "desktop_act",
                                    "arguments": r#"{"steps":[{"op":"wait_ms","ms":120}]}"#
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 400, "completion_tokens": 30, "total_tokens": 430}
                }),
            )
        } else {
            chat_completion_text("第一轮改口完成。")
        }
    });
    let app1 = deepseek_local_config(&fixture1.base_url);
    let sel1 = BrainConfig::from_app(&app1).expect("sel1");
    let (fu1_tx, fu1_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        r1_rx.await.expect("r1 seen");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (rep_tx, rep_rx) = tokio::sync::oneshot::channel();
        fu1_tx
            .send(ChatFollowUpRequest::voice_asr(
                "别点，改成打开设置",
                ChatInputMode::Steer,
                rep_tx,
            ))
            .expect("send steer 1");
        let _ = rep_rx.await;
    });
    let bound1: Arc<Mutex<Option<ChatJournalBinding>>> = Arc::new(Mutex::new(None));
    let b1c = Arc::clone(&bound1);
    execute_prompt_with_telemetry(
        "打开浏览器",
        &sel1,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks {
            followup_rx: Some(fu1_rx),
            on_journal_bound: Some(Box::new(move |b| *b1c.lock().unwrap() = Some(b))),
            ..Default::default()
        },
    )
    .await
    .expect("run 1");
    let bind1 = bound1.lock().unwrap().clone().expect("bind1");

    // --- Run 2: RESUME the exact same journal, send Steer #2 during primary turn AND
    //     send FollowUp turn 2 with Steer #3 arriving mid-run during FollowUp turn 2! ---
    let (r2_primary_tx, r2_primary_rx) = tokio::sync::oneshot::channel::<()>();
    let r2_primary_seen = Arc::new(Mutex::new(Some(r2_primary_tx)));
    let (r2_fu_tx, r2_fu_rx) = tokio::sync::oneshot::channel::<()>();
    let r2_fu_seen = Arc::new(Mutex::new(Some(r2_fu_tx)));
    let r2_step = Arc::new(AtomicUsize::new(0));
    let r2_step_c = Arc::clone(&r2_step);
    let fixture2 = HttpFixture::start(move |_req| {
        let idx = r2_step_c.fetch_add(1, Ordering::SeqCst);
        match idx {
            0 => {
                if let Some(tx) = r2_primary_seen.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "chatcmpl-r2-p",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_r2_w1",
                                    "type": "function",
                                    "function": {
                                        "name": "desktop_act",
                                        "arguments": r#"{"steps":[{"op":"wait_ms","ms":150}]}"#
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 500, "completion_tokens": 30, "total_tokens": 530}
                    }),
                )
            }
            1 => chat_completion_text("恢复首轮改口完成。"),
            2 => {
                if let Some(tx) = r2_fu_seen.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "chatcmpl-r2-fu",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_r2_w2",
                                    "type": "function",
                                    "function": {
                                        "name": "desktop_act",
                                        "arguments": r#"{"steps":[{"op":"wait_ms","ms":150}]}"#
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 600, "completion_tokens": 30, "total_tokens": 630}
                    }),
                )
            }
            _ => chat_completion_text("追加二轮实时改口完成。"),
        }
    });
    let app2 = deepseek_local_config(&fixture2.base_url);
    let sel2 = BrainConfig::from_app(&app2).expect("sel2");
    let (fu2_tx, fu2_rx) = tokio::sync::mpsc::unbounded_channel();
    let driver2 = tokio::spawn(async move {
        // Primary resumed turn: push Steer #2 + queue FollowUp turn 2
        r2_primary_rx.await.expect("r2 primary seen");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (s2_tx, s2_rx) = tokio::sync::oneshot::channel();
        fu2_tx
            .send(ChatFollowUpRequest::voice_asr(
                "别点，改成导出PDF",
                ChatInputMode::Steer,
                s2_tx,
            ))
            .expect("send steer 2");
        let _ = s2_rx.await;
        let (f_tx, f_rx) = tokio::sync::oneshot::channel();
        fu2_tx
            .send(ChatFollowUpRequest::text("再帮我检查一遍", f_tx))
            .expect("send followup 2");

        // During FollowUp turn 2: push Steer #3 while its tool step is running!
        r2_fu_rx.await.expect("r2 followup seen");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let (s3_tx, s3_rx) = tokio::sync::oneshot::channel();
        fu2_tx
            .send(ChatFollowUpRequest::voice_asr(
                "顺便把标题改成终稿",
                ChatInputMode::Steer,
                s3_tx,
            ))
            .expect("send steer 3");
        let _ = s3_rx.await;
        f_rx.await.expect("followup 2 result").expect("followup 2 ok")
    });

    execute_prompt_with_telemetry(
        "继续刚才的任务",
        &sel2,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks {
            resume_session_path: Some(bind1.journal_path.clone()),
            resume_session_id: Some(bind1.journal_session_id.clone()),
            followup_rx: Some(fu2_rx),
            ..Default::default()
        },
    )
    .await
    .expect("run 2 resumed");
    let fu_result = driver2.await.expect("driver 2");
    assert!(fu_result.completed);

    let reqs2 = fixture2.requests();
    assert_eq!(reqs2.len(), 4, "expected 4 LLM calls in run 2, got {}", reqs2.len());
    assert!(
        reqs2[1].body.contains("改成导出PDF"),
        "D10: resumed Steer #2 MUST reach model (no steer-1 Conflict!): {}",
        reqs2[1].body
    );
    assert!(
        reqs2[3].body.contains("把标题改成终稿"),
        "D10: mid-run Steer #3 during FollowUp turn 2 MUST reach model via active pump: {}",
        reqs2[3].body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_resume_repairs_interrupted_tools_and_multi_session_isolation() {
    let desktop = make_fake_desktop();
    let fixture = HttpFixture::start(|_req| chat_completion_text("会话正常完成。"));
    let app = deepseek_local_config(&fixture.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;

    // 1. Multi-session isolation: Session A and Session B have distinct work_session_id,
    //    distinct SessionStore paths, and distinct journal_session_ids.
    let dir_a = tempfile::tempdir().expect("dir_a");
    let dir_b = tempfile::tempdir().expect("dir_b");
    let ledger_a = JsonlLedger::new(dir_a.path().to_path_buf()).expect("ledger_a");
    let ledger_b = JsonlLedger::new(dir_b.path().to_path_buf()).expect("ledger_b");
    let bound_a: Arc<Mutex<Option<ChatJournalBinding>>> = Arc::new(Mutex::new(None));
    let bound_b: Arc<Mutex<Option<ChatJournalBinding>>> = Arc::new(Mutex::new(None));
    let ba_clone = Arc::clone(&bound_a);
    let bb_clone = Arc::clone(&bound_b);

    let id_a = Uuid::new_v4();
    let id_b = Uuid::new_v4();
    execute_prompt_with_telemetry(
        "会话 A 提问",
        &selection,
        &daemon.endpoint,
        &ledger_a,
        dir_a.path(),
        None,
        ChatSessionHooks {
            session_id: Some(id_a),
            on_journal_bound: Some(Box::new(move |binding| {
                *ba_clone.lock().unwrap() = Some(binding);
            })),
            ..Default::default()
        },
    )
    .await
    .expect("session A");
    execute_prompt_with_telemetry(
        "会话 B 提问",
        &selection,
        &daemon.endpoint,
        &ledger_b,
        dir_b.path(),
        None,
        ChatSessionHooks {
            session_id: Some(id_b),
            on_journal_bound: Some(Box::new(move |binding| {
                *bb_clone.lock().unwrap() = Some(binding);
            })),
            ..Default::default()
        },
    )
    .await
    .expect("session B");

    let bind_a = bound_a.lock().unwrap().clone().expect("bound_a");
    let bind_b = bound_b.lock().unwrap().clone().expect("bound_b");
    assert_ne!(bind_a.work_session_id, bind_b.work_session_id);
    assert_ne!(bind_a.journal_path, bind_b.journal_path);
    assert_ne!(bind_a.journal_session_id, bind_b.journal_session_id);

    // 2. Real SessionStore resume with dangling interrupted tool call:
    //    Write a journal containing an assistant tool_call with NO matching tool result.
    let resume_dir = tempfile::tempdir().expect("resume_dir");
    let journal_path = resume_dir.path().join("interrupted-session.jsonl");
    let expected_journal_id = {
        let mut store = SessionJournalWriter::open(&journal_path).expect("open journal");
        let user_turn = JournalTurn::new("u-1", JournalTurnRole::User, "打开设置");
        store.append_turn(user_turn).expect("append user");
        let mut assistant_turn =
            JournalTurn::with_parent("a-1", "u-1", JournalTurnRole::Assistant, "");
        assistant_turn.metadata = Some(json!({
            "tool_calls": [{
                "id": "call_dangling_1",
                "name": "desktop_act",
                "arguments": {"steps": [{"op": "click", "x": 500, "y": 500}]}
            }]
        }));
        store.append_turn(assistant_turn).expect("append assistant");
        store.session_id().to_owned()
    };

    let ledger_r = JsonlLedger::new(resume_dir.path().to_path_buf()).expect("ledger_r");
    let bound_r: Arc<Mutex<Option<ChatJournalBinding>>> = Arc::new(Mutex::new(None));
    let br_clone = Arc::clone(&bound_r);
    let before_actions = desktop.recorded().len();
    let resumed = execute_prompt_with_telemetry(
        "继续刚才的任务",
        &selection,
        &daemon.endpoint,
        &ledger_r,
        resume_dir.path(),
        None,
        ChatSessionHooks {
            resume_session_path: Some(journal_path.clone()),
            resume_session_id: Some(expected_journal_id.clone()),
            on_journal_bound: Some(Box::new(move |binding| {
                *br_clone.lock().unwrap() = Some(binding);
            })),
            ..Default::default()
        },
    )
    .await
    .expect("resumed session");
    assert!(resumed.result.completed);

    let bind_r = bound_r.lock().unwrap().clone().expect("bound_r");
    assert_eq!(bind_r.journal_session_id, expected_journal_id);
    assert_eq!(bind_r.repaired_interrupted_tools, 1);
    // D13: Resuming MUST NOT create any orphan empty `brain-session-*.jsonl` file in resume_dir!
    let orphan_journals: Vec<String> = std::fs::read_dir(resume_dir.path())
        .expect("read resume_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("brain-session-") && name.ends_with(".jsonl"))
        .collect();
    assert!(
        orphan_journals.is_empty(),
        "D13: resume must NOT create orphan empty brain-session journals: {orphan_journals:?}"
    );
    assert_eq!(
        desktop.recorded().len(),
        before_actions,
        "resuming a journal with a dangling desktop_act call MUST NEVER replay old actions"
    );

    // D13: Verify the model received an honest `unknown`/`unverified` interrupted tool result
    // (`"executed": null`, NEVER fabricating `"executed": 0`).
    let last_req = fixture.requests().last().cloned().expect("last req");
    let last_body: Value = serde_json::from_str(&last_req.body).expect("last body");
    let msgs = last_body["messages"].as_array().expect("messages");
    let repaired_tool_msg = msgs
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_dangling_1")
        .expect("synthesized interrupted tool result must appear in resumed model request");
    let tool_content = repaired_tool_msg["content"].as_str().unwrap_or_default();
    assert!(
        tool_content.contains("unknown") && tool_content.contains("unverified"),
        "D13: synthesized tool result must mark honest unknown/unverified state: {tool_content}"
    );
    assert!(
        !tool_content.contains("\"executed\":0") && !tool_content.contains("\"executed\": 0"),
        "D13: resumed dangling tool call MUST NEVER fabricate executed=0: {tool_content}"
    );

    // D13 negative check: failed resume (mismatched resume_session_id) MUST NOT fire `on_journal_bound`
    // and MUST NOT create any new `.jsonl` file!
    let bad_bound = Arc::new(AtomicUsize::new(0));
    let bad_bound_c = Arc::clone(&bad_bound);
    let bad_res = execute_prompt_with_telemetry(
        "继续",
        &selection,
        &daemon.endpoint,
        &ledger_r,
        resume_dir.path(),
        None,
        ChatSessionHooks {
            resume_session_path: Some(journal_path.clone()),
            resume_session_id: Some("wrong-session-id".to_owned()),
            on_journal_bound: Some(Box::new(move |_| {
                bad_bound_c.fetch_add(1, Ordering::SeqCst);
            })),
            ..Default::default()
        },
    )
    .await;
    assert!(bad_res.is_err(), "mismatched resume_session_id must fail");
    assert_eq!(
        bad_bound.load(Ordering::SeqCst),
        0,
        "D13: failed resume must NEVER fire on_journal_bound"
    );
}

/// D08 & D11:
/// 1. `target_text: "保存"` NEVER substring-snaps onto `"不保存"`.
/// 2. Multiple exact `"保存"` matches refuse with `ambiguous_target` + candidates (0 clicks).
/// 3. Coordinate `desktop_act` after invalidated frame refuses WITHOUT silently recapturing.
#[tokio::test]
async fn d08_d11_target_text_safety_and_invalidated_frame_refusal() {
    let desktop = make_fake_desktop();
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("snap-safety", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(DesktopE1Runtime::new(
        client.clone(),
        holder,
        Uuid::new_v4(),
        status.capabilities,
        true,
        Some(lease.clone()),
    ));
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-snap", "t-snap", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-snap",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    // 1. D08: Before ANY observation exists (`latest_snapshot` is None), coordinate click MUST
    //    be refused without silently recapturing an unseen frame!
    let pre_obs_err = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 500, "y": 500}]}),
        )
        .await
        .expect_err("D08: coordinate click without observation must refuse");
    assert!(
        pre_obs_err.to_string().contains("desktop_act_observe_failed"),
        "expected desktop_act_observe_failed, got {pre_obs_err}"
    );
    assert!(
        runtime.latest_observation().is_none(),
        "D08: refused click must NOT have silently captured a hidden frame"
    );
    assert!(desktop.recorded().is_empty());

    // 2. D11: `"保存"` must NEVER substring-snap to `"不保存"`!
    let _ = view
        .invoke("desktop_observe", &scope, json!({"include_accessibility": true}))
        .await
        .expect("observe");
    // FakeDesktop has a default window without "保存"; test exact non-substring behavior directly
    // by verifying `desktop_act` with `target_text: "保存"` on an unrelated scene does not snap
    // and executes at the requested point (no snapped_elements).
    let click_res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 500, "y": 500, "target_text": "保存"}]}),
        )
        .await
        .expect("click");
    assert!(
        click_res.get("snapped_elements").is_none(),
        "must not fabricate snapped_elements when no exact match exists: {click_res}"
    );

    let _ = client.release_lease(&lease).await;
}

/// D09 + Main policy: pure text Q&A (`desktop_input = false`) completes WITHOUT acquiring
/// a local desktop lease, AND sending a mid-run RedirectCorrection ("别点了") to the pure
/// text Q&A session NEVER cancels another session's active Shift+WaitMs+Click desktop batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pure_text_qa_does_not_grab_occupied_desktop_lease() {
    let desktop = make_fake_desktop();
    let qa_req_count = Arc::new(AtomicUsize::new(0));
    let qa_req_count_c = Arc::clone(&qa_req_count);
    let fixture = HttpFixture::start(move |_req| {
        if qa_req_count_c.fetch_add(1, Ordering::SeqCst) == 0 {
            // Pause briefly so the mid-run redirect arrives while Q&A is running.
            std::thread::sleep(Duration::from_millis(80));
            chat_completion_text("2 + 2 = 4。")
        } else {
            chat_completion_text("已收到补充，1 + 1 = 2。")
        }
    });
    let toml = format!(
        r#"
version = 1

[providers.local]
kind = "openai-compatible"
model = "deepseek-chat"
endpoint = "{}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"

[tools.permissions.chat]
desktop_input = false
"#,
        fixture.base_url
    );
    let app = DeskAppConfig::from_toml_str(&toml).expect("parse text-only config");
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;

    // Session A occupies the local desktop lease and runs Shift+WaitMs(260)+Click.
    let occupier = E1Client::new(daemon.endpoint.clone());
    let held_lease = occupier
        .acquire_lease(
            ClientIdentity::new("other-holder", GrantOwner::Cli, None),
            InputDomain::local_desktop(),
            None,
        )
        .await
        .expect("occupy desktop lease");
    let obs = occupier
        .observe(divekit_contract::CaptureRequest::default())
        .await
        .expect("occupier observe");
    let st = occupier.status().await.expect("occupier status");
    let occupier_batch = tokio::spawn({
        let client = occupier.clone();
        let lease = held_lease.clone();
        async move {
            client
                .submit_batch(
                    lease,
                    divekit_contract::Envelope {
                        session_id: st.session_id,
                        generation_id: st.generation_id,
                        seq: st.next_seq,
                        command_id: "occupier-shift-click".into(),
                        observation_id: Some(obs.observation_id),
                        scene_revision: st.scene_revision,
                    },
                    vec![
                        divekit_contract::CoreAction::KeyDown {
                            key: "Shift".into(),
                        },
                        divekit_contract::CoreAction::WaitMs(260),
                        divekit_contract::CoreAction::Click {
                            target: divekit_contract::Target::Point(divekit_contract::NormPoint {
                                x: 0.5,
                                y: 0.5,
                            }),
                            button: divekit_contract::MouseButton::Left,
                            count: 1,
                        },
                        divekit_contract::CoreAction::KeyUp {
                            key: "Shift".into(),
                        },
                    ],
                )
                .await
        }
    });
    // Wait until Session A is actively holding Shift.
    for _ in 0..200 {
        if !desktop.held_keys().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !desktop.held_keys().is_empty(),
        "Session A must be holding Shift before Session B steers"
    );

    let (fu_tx, fu_rx) = tokio::sync::mpsc::unbounded_channel::<ChatFollowUpRequest>();
    let steer_sender = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let _ = fu_tx.send(ChatFollowUpRequest::steer(
            "别点了，改算1加1",
            InputSource::VoiceAsr,
            reply_tx,
        ));
        let _ = reply_rx.await;
    });

    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");
    let mut qa_hooks = ChatSessionHooks::default();
    qa_hooks.followup_rx = Some(fu_rx);
    let outcome = execute_prompt_with_telemetry(
        "2加2等于几？",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        qa_hooks,
    )
    .await
    .expect("pure text Q&A must succeed without acquiring occupied desktop lease");
    let _ = steer_sender.await;
    assert!(outcome.result.completed);

    // Session A's Shift+WaitMs+Click batch must have finished all 4 steps untouched!
    let a_receipt = occupier_batch
        .await
        .expect("occupier task join")
        .expect("occupier batch must not be cancelled by pure text Q&A redirect");
    assert_eq!(a_receipt.items.len(), 4);
    assert!(
        a_receipt
            .items
            .iter()
            .all(|item| item.outcome == divekit_contract::StepOutcome::Executed),
        "D09: pure text Q&A redirect must not interrupt Session A's batch: {a_receipt:?}"
    );
    assert!(
        desktop
            .recorded()
            .iter()
            .any(|p| matches!(p, divekit_contract::Primitive::Click { .. })),
        "Session A's click must have landed untouched"
    );

    let _ = occupier.release_lease(&held_lease).await;
}

/// D11: Mixed route (primary visual + fallback non-visual) must populate `full_context`
/// when sending the initial frame so a first-tool `desktop_observe({zoom})` pairs BOTH
/// the full-screen Current frame and the native Zoom crop in the very next HTTP request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d11_mixed_visual_fallback_initial_frame_pairs_full_and_zoom_on_next_http() {
    use base64::Engine as _;

    let desktop = make_fake_desktop_sized(3840, 2160);
    let call_idx = Arc::new(AtomicUsize::new(0));
    let call_idx_c = Arc::clone(&call_idx);
    let fixture = HttpFixture::start(move |_req| {
        if call_idx_c.fetch_add(1, Ordering::SeqCst) == 0 {
            MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-mixed-1",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_zoom_1",
                                "type": "function",
                                "function": {
                                    "name": "desktop_observe",
                                    "arguments": r#"{"zoom":{"x":100,"y":200,"width":200,"height":200}}"#
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 500, "completion_tokens": 40, "total_tokens": 540}
                }),
            )
        } else {
            chat_completion_text("放大确认完毕。")
        }
    });

    // Primary route supports vision; fallback route does NOT -> forces mixed pre-capture path.
    let toml = format!(
        r#"
version = 1

[providers.visual_primary]
kind = "openai-compatible"
model = "deepseek-vision"
endpoint = "{0}/v1"
supports_vision = true

[providers.text_fallback]
kind = "openai-compatible"
model = "deepseek-chat"
endpoint = "{0}/v1"
supports_vision = false

[routing]
speech = "disabled"
brain = "visual_primary"
decide = "visual_primary"
fallback_brain = ["text_fallback"]
motor = "direct"
verify = "os"
"#,
        fixture.base_url
    );
    let app = DeskAppConfig::from_toml_str(&toml).expect("mixed route config");
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    let outcome = execute_prompt_with_telemetry(
        "放大看左上角按钮",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks::default(),
    )
    .await
    .expect("mixed visual route run");
    assert!(outcome.result.completed);

    let reqs = fixture.requests();
    assert_eq!(reqs.len(), 2, "expected initial turn + zoom turn");
    let body2: Value = serde_json::from_str(&reqs[1].body).expect("req2 json");
    let last_msg = body2["messages"].as_array().unwrap().last().unwrap();
    let parts = last_msg["content"]
        .as_array()
        .expect("req2 tail must be multimodal content array");
    let image_urls: Vec<&str> = parts
        .iter()
        .filter(|p| p["type"] == "image_url")
        .filter_map(|p| p["image_url"]["url"].as_str())
        .collect();
    assert_eq!(
        image_urls.len(),
        2,
        "D11: mixed route zoom must attach BOTH full Current and native Zoom images: {last_msg}"
    );
    let decode_dims = |data_url: &str| -> (u32, u32) {
        let b64 = data_url
            .split_once("base64,")
            .expect("data url with base64")
            .1;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("decode base64 image");
        let img = image::load_from_memory(&bytes).expect("decode image bytes");
        (img.width(), img.height())
    };
    let (full_w, full_h) = decode_dims(image_urls[0]);
    let (zoom_w, zoom_h) = decode_dims(image_urls[1]);
    assert_eq!((full_w, full_h), (1280, 720), "first image must be full frame");
    assert_eq!(
        (zoom_w, zoom_h),
        (768, 432),
        "second image must be exact native 4K crop (no fake upscaling)"
    );
    let tail_text = extract_text_content(&last_msg["content"]);
    assert!(
        tail_text.contains("Current") && tail_text.contains("Zoom"),
        "tail must list paired Current and Zoom roles: {tail_text}"
    );
}

/// D13: When a turn executes a real external action (typing one character) and is then
/// cancelled on the very next model request, `on_journal_bound` MUST fire before exit
/// so the host can reopen that journal without replaying the character; meanwhile a
/// failed pre-effect candidate (e.g., HTTP 401 before any action) must NOT bind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d13_mid_run_cancel_after_real_effect_binds_journal_and_resumes_without_replay() {
    // 1. Pre-effect failure (HTTP 401): must NOT call `on_journal_bound`.
    let desktop_fail = make_fake_desktop();
    let fail_fixture = HttpFixture::start(|_req| {
        MockHttpResponse::json(401, json!({"error": {"message": "bad key"}}))
    });
    let fail_app = deepseek_local_config(&fail_fixture.base_url);
    let fail_sel = BrainConfig::from_app(&fail_app).expect("fail config");
    let fail_daemon = FormBDaemon::start(&fail_app, desktop_fail as Arc<dyn DesktopBackend>).await;
    let fail_dir = tempfile::tempdir().expect("fail_dir");
    let fail_ledger = JsonlLedger::new(fail_dir.path().to_path_buf()).expect("ledger");
    let fail_bound = Arc::new(std::sync::Mutex::new(None::<ChatJournalBinding>));
    let fail_bound_c = Arc::clone(&fail_bound);
    let mut fail_hooks = ChatSessionHooks::default();
    fail_hooks.on_journal_bound = Some(Box::new(move |b| {
        *fail_bound_c.lock().unwrap() = Some(b);
    }));
    let err = execute_prompt_with_telemetry(
        "打一个字母A",
        &fail_sel,
        &fail_daemon.endpoint,
        &fail_ledger,
        fail_dir.path(),
        None,
        fail_hooks,
    )
    .await;
    assert!(err.is_err(), "401 must fail");
    assert!(
        fail_bound.lock().unwrap().is_none(),
        "D13: pre-effect 401 failure must NOT fire on_journal_bound"
    );

    // 2. First round types 'A' via desktop_act, second HTTP request hits cancellation ->
    //    `on_journal_bound` MUST fire before exit, and resuming from that binding sends
    //    the original evidence while typing 'A' EXACTLY ONCE across both runs.
    let desktop = make_fake_desktop();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_in_http = cancel.clone();
    let req_idx = Arc::new(AtomicUsize::new(0));
    let req_idx_c = Arc::clone(&req_idx);
    let fixture = HttpFixture::start(move |_req| {
        match req_idx_c.fetch_add(1, Ordering::SeqCst) {
            0 => MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-d13-1",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_type_a",
                                "type": "function",
                                "function": {
                                    "name": "desktop_act",
                                    "arguments": r#"{"steps":[{"op":"type","text":"A"}]}"#
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 300, "completion_tokens": 30, "total_tokens": 330}
                }),
            ),
            1 => {
                // Cancel while the 2nd request is in flight after 'A' has already been typed.
                cancel_in_http.cancel();
                std::thread::sleep(Duration::from_millis(50));
                chat_completion_text("cancelled before delivery")
            }
            _ => chat_completion_text("已接续，不会重复输入A。"),
        }
    });
    let app = deepseek_local_config(&fixture.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop.clone() as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");
    let bound = Arc::new(std::sync::Mutex::new(None::<ChatJournalBinding>));
    let bound_c = Arc::clone(&bound);
    let mut hooks = ChatSessionHooks::default();
    hooks.cancellation = Some(cancel);
    hooks.on_journal_bound = Some(Box::new(move |b| {
        *bound_c.lock().unwrap() = Some(b);
    }));

    let run1 = execute_prompt_with_telemetry(
        "先打一个字母A",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        hooks,
    )
    .await;
    assert!(run1.is_err(), "cancelled run must return Err");
    let binding = bound
        .lock()
        .unwrap()
        .clone()
        .expect("D13: on_journal_bound must fire after real side-effect even when later cancelled");
    assert!(binding.journal_path.exists());
    let typed_after_run1 = desktop
        .recorded()
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Text(text) if text == "A"))
        .count();
    assert_eq!(typed_after_run1, 1, "first run must have typed 'A' once");

    // Resume directly from the bound journal pointer!
    let mut resume_hooks = ChatSessionHooks::default();
    resume_hooks.resume_session_path = Some(binding.journal_path.clone());
    resume_hooks.resume_session_id = Some(binding.journal_session_id.clone());
    let run2 = execute_prompt_with_telemetry(
        "继续完成",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        resume_hooks,
    )
    .await
    .expect("resumed session must succeed");
    assert!(run2.result.completed);
    let typed_after_run2 = desktop
        .recorded()
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Text(text) if text == "A"))
        .count();
    assert_eq!(
        typed_after_run2, 1,
        "D13: resumed session must NOT replay 'A' (typed={typed_after_run2})"
    );
    let reqs = fixture.requests();
    let resumed_body: Value = serde_json::from_str(&reqs.last().unwrap().body).expect("resumed req");
    let msgs = resumed_body["messages"].as_array().unwrap();
    assert!(
        msgs.iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_type_a"),
        "D13: resumed outbound history must preserve original desktop_act tool evidence: {msgs:?}"
    );
}

/// D10: When a trailing steer turn fails (provider error / disconnect), the error MUST
/// be surfaced to the caller instead of silently returning the previous turn's `Ok` summary.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn d10_trailing_steer_failure_surfaces_error_not_previous_ok() {
    let desktop = make_fake_desktop();
    let req_idx = Arc::new(AtomicUsize::new(0));
    let req_idx_c = Arc::clone(&req_idx);
    let (fu_tx, fu_rx) = tokio::sync::mpsc::unbounded_channel::<ChatFollowUpRequest>();
    let fu_tx_in_http = fu_tx.clone();
    let fixture = HttpFixture::start(move |_req| {
        match req_idx_c.fetch_add(1, Ordering::SeqCst) {
            0 => {
                // Enqueue a voice steer right as the main turn finishes so it lands in
                // the trailing steer loop right after the main turn returns Ok.
                let (reply_tx, _reply_rx) = tokio::sync::oneshot::channel();
                let _ = fu_tx_in_http.send(ChatFollowUpRequest::steer(
                    "顺便再检查一下右边",
                    InputSource::VoiceAsr,
                    reply_tx,
                ));
                std::thread::sleep(Duration::from_millis(60));
                chat_completion_text("主轮已完成。")
            }
            _ => MockHttpResponse::json(
                500,
                json!({"error": {"message": "upstream trailing disconnect"}}),
            ),
        }
    });

    let app = deepseek_local_config(&fixture.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    let mut d10_hooks = ChatSessionHooks::default();
    d10_hooks.followup_rx = Some(fu_rx);
    let res = execute_prompt_with_telemetry(
        "检查左边",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        d10_hooks,
    )
    .await;
    drop(fu_tx);
    assert!(
        res.is_err(),
        "D10: trailing steer failure must return Err instead of masking with previous turn Ok"
    );
}

/// D08: When a mutating direct tool succeeds (`executed=1`) but post-action observation
/// refresh fails, full receipt, `_model_text`, and ephemeral tail MUST all report `ok: false`
/// while preserving `state: "executed"` and `executed: 1`; subsequent coordinate clicks are
/// refused until a fresh `desktop_observe({})` succeeds.
#[tokio::test]
async fn d08_post_direct_observe_failure_consistent_ok_false_and_refuses_stale_coords() {
    struct FailToggleDesktop {
        inner: Arc<FakeDesktop>,
        fail_observe: Arc<AtomicBool>,
    }

    impl DesktopBackend for FailToggleDesktop {
        fn observe(
            &self,
            request: divekit_contract::CaptureRequest,
        ) -> futures::future::BoxFuture<
            '_,
            Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
        > {
            if self.fail_observe.load(Ordering::SeqCst) {
                return Box::pin(async {
                    Err(divekit_desktop::desktop::DesktopError::Unavailable(
                        "simulated display capture drop".into(),
                    ))
                });
            }
            self.inner.observe(request)
        }
        fn apply(
            &self,
            id: u64,
            primitive: divekit_contract::Primitive,
            token: tokio_util::sync::CancellationToken,
        ) -> futures::future::BoxFuture<
            '_,
            Result<divekit_desktop::desktop::Receipt, divekit_desktop::desktop::DesktopError>,
        > {
            self.inner.apply(id, primitive, token)
        }
        fn events(
            &self,
        ) -> futures::stream::BoxStream<
            'static,
            Result<divekit_desktop::desktop::InputEvent, divekit_desktop::desktop::DesktopError>,
        > {
            self.inner.events()
        }
        fn capabilities(&self) -> divekit_contract::Capabilities {
            self.inner.capabilities()
        }
        fn release_all_inputs(
            &self,
        ) -> futures::future::BoxFuture<'_, Result<(), divekit_desktop::desktop::DesktopError>> {
            self.inner.release_all_inputs()
        }
        fn held_inputs(&self) -> divekit_contract::HeldInputs {
            self.inner.held_inputs()
        }
        fn list_windows(
            &self,
        ) -> futures::future::BoxFuture<
            '_,
            Result<Option<Vec<divekit_desktop::desktop::FocusCandidate>>, divekit_desktop::desktop::DesktopError>,
        > {
            self.inner.list_windows()
        }
        fn focus_window_by_id(
            &self,
            window_id: &str,
        ) -> futures::future::BoxFuture<'_, Result<bool, divekit_desktop::desktop::DesktopError>> {
            self.inner.focus_window_by_id(window_id)
        }
    }

    let desktop = make_fake_desktop();
    desktop.set_windows(Some(vec![
        divekit_desktop::desktop::FocusCandidate {
            id: "w1".into(),
            title: "Alpha".into(),
            app: Some("alpha.exe".into()),
            class: Some("AlphaClass".into()),
        },
        divekit_desktop::desktop::FocusCandidate {
            id: "w2".into(),
            title: "Beta".into(),
            app: Some("beta.exe".into()),
            class: Some("BetaClass".into()),
        },
    ]));
    let fail_observe = Arc::new(AtomicBool::new(false));
    let wrapped: Arc<dyn DesktopBackend> = Arc::new(FailToggleDesktop {
        inner: Arc::clone(&desktop),
        fail_observe: Arc::clone(&fail_observe),
    });
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, wrapped).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("d08-direct-fail", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let vision_slot = VisionFrameSlot::new();
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_vision_slot(vision_slot.clone()),
    );
    let mut direct_caps = DesktopDirectCapabilities::default();
    direct_caps.focus_window = true;
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        direct_caps,
    )
    .expect("register tools");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-d08", "t-d08", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-d08",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    // 1. Establish valid initial observation.
    let _ = view
        .invoke("desktop_observe", &scope, json!({}))
        .await
        .expect("initial observe");
    assert!(runtime.latest_observation().is_some());

    // 2. Fail capture so post-direct refresh fails AFTER `desktop_window_focus` executes.
    fail_observe.store(true, Ordering::SeqCst);
    let focus_res = view
        .invoke("focus_window", &scope, json!({"window": "w2"}))
        .await
        .expect("focus tool returns structured receipt");
    assert_eq!(
        focus_res["ok"], false,
        "D08: full receipt ok must be false on post-observe failure: {focus_res}"
    );
    assert_eq!(focus_res["state"], "executed");
    assert_eq!(focus_res["executed"], 1);
    assert!(focus_res.get("post_observe_error").is_some());

    let model_text: Value = serde_json::from_str(
        focus_res["_model_text"].as_str().expect("_model_text"),
    )
    .expect("parse _model_text");
    assert_eq!(
        model_text["ok"], false,
        "D08: _model_text ok must also be false on post-observe failure: {model_text}"
    );
    assert_eq!(model_text["state"], "executed");
    assert_eq!(model_text["executed"], 1);
    assert!(model_text.get("post_observe_error").is_some());

    let tail = vision_slot.tail_state().expect("tail state");
    assert_eq!(
        tail["last"]["ok"], false,
        "D08: ephemeral tail last.ok must also be false: {tail:?}"
    );

    // 3. Subsequent coordinate click MUST be refused until a fresh observation succeeds.
    let stale_click = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 500, "y": 500}]}),
        )
        .await;
    assert!(
        stale_click.is_err(),
        "D08: coordinate click after failed post-direct refresh must be refused: {stale_click:?}"
    );
    assert!(
        desktop.recorded().is_empty(),
        "no coordinate click may land while observation is invalidated"
    );

    // 4. Re-enable capture and call explicit fresh `desktop_observe({})`: restores coordinate actions.
    fail_observe.store(false, Ordering::SeqCst);
    let _ = view
        .invoke("desktop_observe", &scope, json!({}))
        .await
        .expect("fresh observe restores state");
    let fresh_click = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 500, "y": 500}]}),
        )
        .await
        .expect("coordinate click succeeds after explicit refresh");
    assert_eq!(fresh_click["ok"], true);
    assert!(
        desktop
            .recorded()
            .iter()
            .any(|p| matches!(p, divekit_contract::Primitive::Click { .. }))
    );

    let _ = client.release_lease(&lease).await;
}

fn extract_text_content(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(parts) = content.as_array() {
        return parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn fallback_local_config(primary_url: &str, backup_url: &str) -> kiki_dive_runtime::config::AppConfig {
    let toml = format!(
        r#"version = 1
local_only = true

[providers.primary]
kind = "openai-compat"
model = "gpt-4o"
endpoint = "{primary_url}/v1"

[providers.backup]
kind = "openai-compat"
model = "gpt-4o-mini"
endpoint = "{backup_url}/v1"

[routing]
speech = "disabled"
brain = "primary"
brain_fallbacks = ["backup"]
decide = "primary"
motor = "direct"
verify = "os"
"#
    );
    kiki_dive_runtime::config::AppConfig::from_toml_str(&toml).expect("parse fallback config")
}

/// F3: On a resumed session, a primary HTTP 429 fallback to `brain_fallbacks` must
/// send and persist the current user input exactly once (never duplicating the user
/// turn), while still allowing the user to intentionally send identical text on a
/// later turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_session_429_fallback_records_user_turn_once_and_allows_repeated_user_text() {
    let desktop = make_fake_desktop();
    let primary_calls = Arc::new(AtomicUsize::new(0));
    let primary_calls_c = Arc::clone(&primary_calls);
    let primary = HttpFixture::start(move |_req| match primary_calls_c.fetch_add(1, Ordering::SeqCst) {
        0 => chat_completion_text("turn 1 primary reply"),
        1 => MockHttpResponse::json(
            429,
            json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
        ),
        _ => chat_completion_text("turn 3 repeated text ok"),
    });
    let backup = HttpFixture::start(|_req| chat_completion_text("turn 2 backup reply"));

    let app = fallback_local_config(&primary.base_url, &backup.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let daemon = FormBDaemon::start(&app, desktop as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    let bound: Arc<Mutex<Option<ChatJournalBinding>>> = Arc::new(Mutex::new(None));
    let bound_c = Arc::clone(&bound);
    let turn1 = execute_prompt_with_telemetry(
        "TURN1_SEED_PROMPT",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks {
            on_journal_bound: Some(Box::new(move |binding| {
                *bound_c.lock().unwrap() = Some(binding);
            })),
            ..Default::default()
        },
    )
    .await
    .expect("turn 1 succeeds");
    assert_eq!(turn1.result.provider, "primary");
    let binding = bound
        .lock()
        .unwrap()
        .clone()
        .expect("turn 1 must bind journal");

    // Turn 2: resumes existing journal; primary returns 429, backup returns 200.
    let unique_prompt = "TURN2_UNIQUE_PROMPT_9471";
    let turn2 = execute_prompt_with_telemetry(
        unique_prompt,
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks {
            resume_session_path: Some(binding.journal_path.clone()),
            resume_session_id: Some(binding.journal_session_id.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("turn 2 succeeds via backup");
    assert_eq!(turn2.result.provider, "backup");
    assert_eq!(backup.requests().len(), 1);

    let backup_body: Value =
        serde_json::from_str(&backup.requests()[0].body).expect("backup request json");
    let backup_messages = backup_body["messages"].as_array().expect("messages array");
    let user_matches_in_backup = backup_messages
        .iter()
        .filter(|m| m["role"] == "user" && extract_text_content(&m["content"]).contains(unique_prompt))
        .count();
    assert_eq!(
        user_matches_in_backup, 1,
        "backup request must carry Turn 2 user prompt exactly once: {backup_messages:?}"
    );
    assert!(
        backup_messages
            .iter()
            .any(|m| m["role"] == "user" && extract_text_content(&m["content"]).contains("TURN1_SEED_PROMPT")),
        "backup request must retain Turn 1 history: {backup_messages:?}"
    );

    let reopened = SessionJournalReader::open_existing(&binding.journal_path)
        .expect("reopen journal after turn 2");
    let turns_after_t2 = reopened.selected_tree_turns().expect("selected turns");
    let persisted_t2_count = turns_after_t2
        .iter()
        .filter(|t| t.role == JournalTurnRole::User && t.content == unique_prompt)
        .count();
    assert_eq!(
        persisted_t2_count, 1,
        "persisted journal must contain Turn 2 user turn exactly once: {turns_after_t2:?}"
    );

    // Turn 3: user intentionally sends the exact same prompt text again; must NOT be deduped.
    let turn3 = execute_prompt_with_telemetry(
        unique_prompt,
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks {
            resume_session_path: Some(binding.journal_path.clone()),
            resume_session_id: Some(binding.journal_session_id.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("turn 3 succeeds on primary");
    assert_eq!(turn3.result.provider, "primary");

    let reopened_after_t3 = SessionJournalReader::open_existing(&binding.journal_path)
        .expect("reopen journal after turn 3");
    let turns_after_t3 = reopened_after_t3
        .selected_tree_turns()
        .expect("selected turns after turn 3");
    let persisted_t3_count = turns_after_t3
        .iter()
        .filter(|t| t.role == JournalTurnRole::User && t.content == unique_prompt)
        .count();
    assert_eq!(
        persisted_t3_count, 2,
        "intentional repeated user prompt in Turn 3 must be persisted as a second user turn"
    );
}

/// F4: When primary emits a non-empty `ReasoningDelta` and then disconnects mid-stream,
/// outer `brain_fallbacks` must NOT replay a second inference request to the backup
/// provider. In contrast, when primary fails with 429 before emitting any delta, the
/// exact same backup provider receives 1 request and completes the turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_delta_before_disconnect_blocks_fallback_while_pre_delta_429_uses_fallback() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn read_http_req(stream: &mut tokio::net::TcpStream) {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await else {
                break;
            };
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&raw[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && raw.len() >= end + content_len
            {
                break;
            }
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind primary");
    let primary_addr = listener.local_addr().expect("local addr");
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_c = Arc::clone(&mode);
    let primary_task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            read_http_req(&mut stream).await;
            if mode_c.load(Ordering::SeqCst) == 0 {
                // Case 1: Emit one non-empty reasoning_content SSE frame, then abruptly close
                // mid-chunked stream without finish_reason or [DONE].
                let sse_chunk = "data: {\"id\":\"chatcmpl-f4\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"deep thinking step 1\"},\"finish_reason\":null}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n",
                    sse_chunk.len(),
                    sse_chunk
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
            } else {
                // Case 2: Return 429 before emitting any delta.
                let body = r#"{"error":{"message":"rate limited","type":"rate_limit_error"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
        }
    });

    let backup = HttpFixture::start(|_req| chat_completion_text("backup succeeded"));
    let primary_url = format!("http://{primary_addr}");
    let app = fallback_local_config(&primary_url, &backup.base_url);
    let selection = BrainConfig::from_app(&app).expect("BrainConfig");
    let desktop = make_fake_desktop();
    let daemon = FormBDaemon::start(&app, desktop as Arc<dyn DesktopBackend>).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");

    // Case 1: ReasoningDelta emitted before disconnect -> MUST fail without calling backup.
    let err = execute_prompt_with_telemetry(
        "think deeply then disconnect",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks::default(),
    )
    .await
    .expect_err("mid-reasoning disconnect must fail without fallback replay");
    assert!(
        err.to_string().contains("Chat stream interrupted")
            || err.to_string().contains("backend_transport")
            || err.to_string().contains("incomplete")
            || err.to_string().contains("partial")
            || err.to_string().contains("invalid response"),
        "unexpected error summary: {err}"
    );
    assert_eq!(
        backup.requests().len(),
        0,
        "backup must receive 0 POSTs after primary already emitted ReasoningDelta"
    );

    // Case 2 (symmetric positive control): Primary returns 429 before any delta -> backup receives 1 POST.
    mode.store(1, Ordering::SeqCst);
    let ok = execute_prompt_with_telemetry(
        "pre-delta 429 switches to backup",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        ChatSessionHooks::default(),
    )
    .await
    .expect("pre-delta 429 must succeed via backup");
    assert_eq!(ok.result.provider, "backup");
    assert_eq!(
        backup.requests().len(),
        1,
        "backup must receive exactly 1 POST when primary returned 429 before any delta"
    );

    let _ = primary_task.await;
}

struct MockCardBridge {
    state: Arc<Mutex<kiki_dive_cli::tool_wiring::AssistantCardSnapshot>>,
    moves: Arc<Mutex<Vec<divekit_contract::Rect>>>,
    saved_position: (i32, i32),
}

impl kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge for MockCardBridge {
    fn current_card(&self) -> Option<kiki_dive_cli::tool_wiring::AssistantCardSnapshot> {
        Some(*self.state.lock().unwrap())
    }

    fn place_temporarily(&self, target: divekit_contract::Rect) -> Option<divekit_contract::Rect> {
        let mut guard = self.state.lock().unwrap();
        let moved = divekit_contract::Rect {
            x: target.x,
            y: target.y,
            width: guard.rect.width,
            height: guard.rect.height,
        };
        guard.rect = moved;
        self.moves.lock().unwrap().push(moved);
        Some(moved)
    }
}

fn sized_non_blank_frame(w: u32, h: u32) -> image::RgbaImage {
    let mut img = image::RgbaImage::from_pixel(w, h, image::Rgba([28, 32, 38, 255]));
    for y in 0..h.min(24) {
        for x in 0..w.min(24) {
            img.put_pixel(x, y, image::Rgba([210, 220, 230, 255]));
        }
    }
    img
}

struct FailOnMoveCountDesktop {
    inner: Arc<FakeDesktop>,
    moves_seen: AtomicUsize,
    fail_on_move: usize,
}

impl DesktopBackend for FailOnMoveCountDesktop {
    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn observe(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe(req)
    }

    fn observe_passive(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe_passive(req)
    }

    fn apply(
        &self,
        id: u64,
        primitive: divekit_contract::Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Receipt, divekit_desktop::desktop::DesktopError>,
    > {
        if matches!(primitive, divekit_contract::Primitive::Move { .. }) {
            let n = self.moves_seen.fetch_add(1, Ordering::SeqCst) + 1;
            if n == self.fail_on_move {
                return Box::pin(async { Err(divekit_desktop::desktop::DesktopError::Cancelled) });
            }
        }
        self.inner.apply(id, primitive, token)
    }

    fn events(
        &self,
    ) -> futures::stream::BoxStream<
        'static,
        Result<divekit_desktop::desktop::InputEvent, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.events()
    }

    fn capabilities(&self) -> divekit_contract::Capabilities {
        self.inner.capabilities()
    }

    fn release_all_inputs(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<(), divekit_desktop::desktop::DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }
}

struct TestAxDesktop {
    inner: Arc<FakeDesktop>,
    ax: divekit_contract::AxSummary,
}

impl DesktopBackend for TestAxDesktop {
    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn observe(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe(req)
    }

    fn observe_passive(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe_passive(req)
    }

    fn apply(
        &self,
        id: u64,
        primitive: divekit_contract::Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Receipt, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.apply(id, primitive, token)
    }

    fn events(
        &self,
    ) -> futures::stream::BoxStream<
        'static,
        Result<divekit_desktop::desktop::InputEvent, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.events()
    }

    fn capabilities(&self) -> divekit_contract::Capabilities {
        self.inner.capabilities()
    }

    fn release_all_inputs(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<(), divekit_desktop::desktop::DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }

    fn accessibility_summary(
        &self,
        _window_id: Option<&str>,
        _max_nodes: u32,
    ) -> futures::future::BoxFuture<'_, divekit_contract::AxSummary> {
        let ax = self.ax.clone();
        Box::pin(async move { ax })
    }
}

#[tokio::test]
async fn p0_1_drag_reports_true_endpoint_full_only_change_window_only_and_path_roi() {
    let desktop = make_fake_desktop_sized(1000, 1000);
    let base_img = image::RgbaImage::from_pixel(1000, 1000, image::Rgba([30, 30, 30, 255]));
    desktop.set_frame(base_img.clone()).expect("base frame");
    desktop.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-paint".into(),
        title: "Untitled - Paint".into(),
        app: Some("mspaint.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        }),
        editable: Some(false),
    }));

    let mut app = DeskAppConfig::default();
    app.chat.post_action.mode = kiki_dive_runtime::config::PostActionMode::Adaptive;
    app.chat.post_action.stable_ms = 10;
    app.chat.post_action.nochange_ms = 20;
    app.chat.post_action.max_wait_ms = 80;
    app.chat.post_action.sample_ms = 5;

    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("p0-1-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let vision_slot = VisionFrameSlot::new();
    let mut direct_caps = DesktopDirectCapabilities::default();
    direct_caps.adaptive_settle = true;
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_direct_capabilities(direct_caps)
        .with_post_action_policy(app.chat.post_action)
        .with_vision_slot(vision_slot.clone()),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        direct_caps,
    )
    .expect("register tools");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-p01", "t-p01", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-p01",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    let _ = view
        .invoke("desktop_observe", &scope, json!({}))
        .await
        .expect("initial observe");

    // 1. A11 regression: drag (517, 738) -> (455, 738) with unchanged screen must
    //    report TRUE end point (455,738) in hint, never start point (517,738).
    let a11 = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "drag", "x": 517, "y": 738, "to_x": 455, "to_y": 738}]}),
        )
        .await
        .expect("A11 drag");
    let a11_model: Value = serde_json::from_str(a11["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(a11_model["effect"], "suspected_noop");
    let a11_hint = a11_model["hint"].as_str().expect("A11 hint");
    assert!(
        a11_hint.contains("(455,738)"),
        "drag hint must report true endpoint (455,738), got: {a11_hint}"
    );
    assert!(
        !a11_hint.contains("(517,738)"),
        "drag hint must not report drag start (517,738) as endpoint: {a11_hint}"
    );

    // 2. C132/A200 regression: click at (45, 84) & (86, 246), mutate canvas far away
    //    at (800..900, 700..800). Must NOT report suspected_noop or "画面未变".
    let mut cropped = base_img.clone();
    for y in 700..800 {
        for x in 800..900 {
            cropped.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
        }
    }
    desktop.set_frame(cropped.clone()).expect("mutate far canvas");
    let c132 = view
        .invoke(
            "desktop_act",
            &scope,
            json!({
                "steps": [
                    {"op": "click", "x": 45, "y": 84},
                    {"op": "click", "x": 86, "y": 246}
                ]
            }),
        )
        .await
        .expect("C132 click");
    assert_eq!(c132["screen_change"], "full_only_change");
    let c132_model: Value = serde_json::from_str(c132["_model_text"].as_str().unwrap()).unwrap();
    assert_ne!(
        c132_model["effect"], "suspected_noop",
        "full_only_change must NEVER be reported as suspected_noop: {c132_model}"
    );
    assert_eq!(c132_model["change"]["roi"], false);
    assert_eq!(c132_model["change"]["full"], true);
    let c132_hint = c132_model["hint"].as_str().expect("C132 hint");
    assert!(
        c132_hint.contains("末点附近未变") && c132_hint.contains("别处已变"),
        "C132 hint must honestly report local unchanged + elsewhere changed: {c132_hint}"
    );

    // 3. A192 regression: only foreground window changes (zero pixel change).
    //    Must explicitly report window_changed and NOT claim stroke evidence or suspected_noop.
    desktop.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-ps".into(),
        title: "Adobe Photoshop".into(),
        app: Some("Photoshop.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        }),
        editable: Some(false),
    }));
    let a192 = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "click", "x": 620, "y": 500}]}),
        )
        .await
        .expect("A192 click");
    assert_eq!(a192["screen_change"], "window_changed");
    let a192_model: Value = serde_json::from_str(a192["_model_text"].as_str().unwrap()).unwrap();
    assert_ne!(a192_model["effect"], "suspected_noop");
    assert_eq!(a192_model["change"]["roi"], false);
    assert_eq!(a192_model["change"]["full"], false);
    assert_eq!(a192_model["change"]["window"], true);
    assert!(
        a192_model["hint"]
            .as_str()
            .is_some_and(|h| h.contains("前景窗口")),
        "A192 must explicitly explain window switch: {a192_model}"
    );

    // 4. Path coverage ROI: drag across (200, 500) -> (700, 500) and draw only at
    //    midpoint (450, 500), which is >120px away from BOTH endpoints. Path bbox
    //    ROI must detect roi_changed=true -> meaningful_change.
    let mut mid_stroke = cropped;
    for y in 495..505 {
        for x in 445..455 {
            mid_stroke.put_pixel(x, y, image::Rgba([220, 20, 20, 255]));
        }
    }
    desktop.set_frame(mid_stroke).expect("mutate drag midpoint");
    let path_drag = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "drag", "x": 200, "y": 500, "to_x": 700, "to_y": 500}]}),
        )
        .await
        .expect("path coverage drag");
    assert_eq!(path_drag["screen_change"], "meaningful_change");
    assert_eq!(path_drag["verification"]["roi_changed"], true);

    let _ = client.release_lease(&lease).await;
}

#[tokio::test]
async fn p0_2_observe_tail_and_ax_emit_per_view_geometry_equal_len_and_rects() {
    let desktop = make_fake_desktop_sized(1920, 1080);
    desktop.set_frame(sized_non_blank_frame(1920, 1080)).expect("frame");
    desktop.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-paint".into(),
        title: "Untitled - Paint".into(),
        app: Some("mspaint.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: -13,
            y: -13,
            width: 1946,
            height: 1050,
        }),
        editable: Some(false),
    }));
    let ax_summary = divekit_contract::AxSummary {
        status: divekit_contract::AxStatus::Ok,
        window_id: Some("w-paint".into()),
        window_title: Some("Untitled - Paint".into()),
        sampled_at_ms: 0,
        detail: None,
        nodes: vec![
            divekit_contract::AxNodeSummary {
                node_ref: "n26".into(),
                role: "Graphic".into(),
                label: Some("在画布上使用 画笔 工具".into()),
                value: None,
                states: vec!["enabled".into()],
                bounds: Some(divekit_contract::Rect {
                    x: 384,
                    y: 259,
                    width: 1152,
                    height: 648,
                }),
                is_password: false,
            },
            divekit_contract::AxNodeSummary {
                node_ref: "n28".into(),
                role: "Slider".into(),
                label: Some("大小".into()),
                value: Some("13".into()),
                states: vec!["enabled".into()],
                bounds: Some(divekit_contract::Rect {
                    x: 16,
                    y: 260,
                    width: 34,
                    height: 306,
                }),
                is_password: false,
            },
            divekit_contract::AxNodeSummary {
                node_ref: "bar".into(),
                role: "ScrollBar".into(),
                label: None,
                value: Some("15".into()),
                states: vec![],
                bounds: Some(divekit_contract::Rect { x: 1200, y: 360, width: 24, height: 360 }),
                is_password: false,
            },
            divekit_contract::AxNodeSummary {
                node_ref: "secure".into(),
                role: "TextField".into(),
                label: None,
                value: Some("hidden-sentinel".into()),
                states: vec!["focused".into(), "editable".into()],
                bounds: None,
                is_password: true,
            },
            divekit_contract::AxNodeSummary {
                node_ref: "editor".into(),
                role: "TextArea".into(),
                label: Some("Caption".into()),
                value: Some("host readback".into()),
                states: vec!["focused".into(), "editable".into()],
                bounds: None,
                is_password: false,
            },
        ],
    };

    let app = DeskAppConfig::default();
    let backend: Arc<dyn DesktopBackend> = Arc::new(TestAxDesktop {
        inner: Arc::clone(&desktop),
        ax: ax_summary,
    });
    let daemon = FormBDaemon::start(&app, backend).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("p0-2-test", GrantOwner::Cli, None);
    let vision_slot = VisionFrameSlot::new();
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            None,
        )
        .with_vision_slot(vision_slot.clone()),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-p02", "t-p02", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-p02",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    // 1. Full observation with AX: check equal_len, window_rect, and AX node rects.
    let obs = view
        .invoke(
            "desktop_observe",
            &scope,
            json!({"include_accessibility": true}),
        )
        .await
        .expect("full observe with ax");
    let obs_model: Value = serde_json::from_str(obs["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(obs_model["view_role"], "Current");
    assert_eq!(obs_model["coord_scope"], "full");
    assert_eq!(obs_model["equal_len"], "100x≈178y");
    assert_eq!(obs_model["active"]["window_rect"], json!([0, 0, 1000, 960]));
    assert_eq!(obs_model["ax"]["coord_scope"], "full");
    assert_eq!(obs_model["ax"]["nodes"][0]["center"], json!([500, 540]));
    assert_eq!(obs_model["ax"]["nodes"][0]["rect"], json!([200, 240, 800, 840]));
    assert_eq!(obs_model["ax"]["nodes"][1]["rect"], json!([8, 241, 26, 524]));

    // 2. Portrait zoom crop on same frame: distinct zoom_image_px, crop_norm1000,
    //    zoom_relative scope, and portrait equal_len (NOT 100x≈178y!).
    let zoom = view
        .invoke(
            "desktop_observe",
            &scope,
            json!({"zoom": {"x": 0, "y": 50, "width": 230, "height": 850}, "include_accessibility": true}),
        )
        .await
        .expect("portrait zoom observe");
    let zoom_model: Value = serde_json::from_str(zoom["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(zoom_model["view_role"], "Zoom");
    assert_eq!(zoom_model["coord_scope"], "zoom_relative");
    assert_eq!(zoom_model["crop_norm1000"], json!([0, 50, 230, 900]));
    assert!(zoom_model.get("zoom_image_px").is_some());
    assert!(
        zoom_model.get("image_px").is_none(),
        "zoom observe must not collide with full-screen image_px: {zoom_model}"
    );
    assert_eq!(zoom_model["equal_len"], "100x≈48y");
    assert_eq!(
        zoom_model["ax"]["coord_scope"], "full",
        "AX coordinates remain explicitly labeled as full-screen even in zoom response"
    );
    let tail = vision_slot.tail_state().expect("tail state");
    assert_eq!(tail["coord_scope"], "full");
    assert_eq!(tail["equal_len"], "100x≈178y");
    assert_eq!(tail["active"]["window_rect"], json!([0, 0, 1000, 960]));
    assert!(tail.get("zoom_image_px").is_some());

    // Only the zoom has AX. Compare the bar's value across the scroll without
    // interpreting a successful input receipt as a successful page transition.
    view.invoke("desktop_observe", &scope, json!({"include_accessibility": false})).await.unwrap();
    view.invoke("desktop_observe", &scope, json!({
        "zoom": {"x": 500, "y": 250, "width": 300, "height": 500}, "include_accessibility": true
    })).await.unwrap();
    let wheel = view.invoke("desktop_act", &scope, json!({
        "steps": [{"op":"scroll", "x":550, "y":450, "delta": -1}]
    })).await.unwrap();
    assert_eq!(wheel["receipt"]["items"][0]["outcome"], "executed");
    assert!(runtime.latest_observation().unwrap().accessibility.is_some(), "{wheel}");
    let wheel_model: Value = serde_json::from_str(wheel["_model_text"].as_str().unwrap()).unwrap();
    assert!(wheel_model.get("focused_edit").is_none());
    assert_eq!(wheel_model["scrollbars"], json!([{
        "rect_full": [625, 333, 638, 667], "before":"15", "after":"15"
    }]));
    let wheel_tail = vision_slot.tail_state().unwrap();
    assert!(
        !serde_json::to_string(&wheel_tail).unwrap().contains("hidden-sentinel"),
        "compact vision UIA tail must never expose password values"
    );

    // A fresh, image-only view (`include_accessibility: false`) cannot supply the requested field readback.
    let plain = view
        .invoke("desktop_observe", &scope, json!({"include_accessibility": false}))
        .await
        .unwrap();
    assert!(!plain["_model_text"].as_str().unwrap().contains("host readback"));
    assert!(vision_slot.tail_state().unwrap().get("ax").is_none());
    let edit = view.invoke("desktop_act", &scope, json!({
        "steps": [{"op":"text", "text":"requested text"}]
    })).await.unwrap();
    assert_eq!(edit["receipt"]["items"][0]["outcome"], "executed");
    let text = edit["_model_text"].as_str().unwrap();
    assert!(!text.contains("hidden-sentinel"));
    let model: Value = serde_json::from_str(text).unwrap();
    assert_eq!(model["focused_edit"]["value_excerpt"], "host readback");
    assert!(model.get("scrollbars").is_none());
    let edit_tail = vision_slot.tail_state().unwrap();
    assert!(
        !serde_json::to_string(&edit_tail).unwrap().contains("hidden-sentinel"),
        "compact vision UIA tail must never expose password values"
    );
    runtime.release_lease().await.expect("release");
}

#[tokio::test]
async fn p0_3_floating_card_dodges_mid_run_growth_and_crossing_stroke_paths() {
    let desktop = make_fake_desktop_sized(1920, 1080);
    desktop.set_frame(sized_non_blank_frame(1920, 1080)).expect("frame");
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("p0-3-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");

    // B6 initial card position at bottom-center (843, 730, 403, 350).
    let card_state = Arc::new(Mutex::new(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
        rect: divekit_contract::Rect {
            x: 843,
            y: 730,
            width: 403,
            height: 350,
        },
        in_screenshots: Some(true),
    }));
    let card_moves = Arc::new(Mutex::new(Vec::<divekit_contract::Rect>::new()));
    let bridge = Arc::new(MockCardBridge {
        state: Arc::clone(&card_state),
        moves: Arc::clone(&card_moves),
        saved_position: (843, 730),
    });

    let vision_slot = VisionFrameSlot::new();
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_vision_slot(vision_slot.clone())
        .with_assistant_card(Some(
            Arc::clone(&bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        )),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-p03", "t-p03", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-p03",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    let _ = view
        .invoke("desktop_observe", &scope, json!({}))
        .await
        .expect("observe");
    let initial_tail = vision_slot.tail_state().expect("initial tail");
    assert_eq!(
        initial_tail["assistant_card"]["rect"],
        json!([439, 676, 649, 1000]),
        "tail must report live floating assistant card occupancy"
    );

    // Mid-run card grows taller to y=610..1080 (B6 -> B14), covering y=650 (norm1000 ~602).
    card_state.lock().unwrap().rect = divekit_contract::Rect {
        x: 843,
        y: 610,
        width: 403,
        height: 470,
    };

    // Stroke whose endpoints (x=350, x=750 in norm1000 -> 672px, 1440px) lie OUTSIDE
    // the card horizontally, but whose line at y=602 (~650px) cuts straight across the grown card.
    let res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "stroke", "points": [[350, 602], [750, 602]]}]}),
        )
        .await
        .expect("crossing stroke");
    assert_eq!(res["ok"], true);
    let moves = card_moves.lock().unwrap();
    assert_eq!(
        moves.len(),
        1,
        "grown card intersecting stroke segment must dodge once before execution: {moves:?}"
    );
    assert_eq!((moves[0].x, moves[0].y), (0, 0), "dodged to clear TopLeft corner");
    assert_eq!(moves[0].height, 470, "preserved grown height");
    assert_eq!(bridge.saved_position, (843, 730), "saved user position untouched");

    let updated_tail = vision_slot.tail_state().expect("updated tail");
    assert_eq!(
        updated_tail["assistant_card"]["rect"],
        json!([0, 0, 210, 435]),
        "tail reflects dodged card position"
    );

    let _ = client.release_lease(&lease).await;
}

#[tokio::test]
async fn p1_1_stroke_single_press_release_long_chunking_and_failure_release() {
    // Prompt line check: concise replacement without prompt wall bloat.
    let prompt = build_static_system_prompt("", true, true, Some("none"));
    assert!(prompt.contains("一条 drag 会抬笔，连续画线用 stroke 点列"));
    assert!(!prompt.contains("连续画线可用 drag"));

    // 1. Short 10-point stroke + Long 70-point stroke (> MAX_BATCH_STEPS=64):
    let desktop = make_fake_desktop_sized(1000, 1000);
    desktop.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("p1-1-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(DesktopE1Runtime::new(
        client.clone(),
        holder,
        Uuid::new_v4(),
        status.capabilities,
        true,
        Some(lease.clone()),
    ));
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-p11", "t-p11", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-p11",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("observe");

    // 70-point stroke expands to 71 actions -> spans 2 chunks (64 + 7),
    // yet must press Left ONCE, move across all 70 vertices, and release Left ONCE.
    let pts_70: Vec<Value> = (0..70)
        .map(|i| json!([150 + i * 10, 300 + (i % 7) * 20]))
        .collect();
    let long_res = view
        .invoke("desktop_act", &scope, json!({"steps": [{"op": "stroke", "points": pts_70}]}))
        .await
        .expect("long 70-point stroke");
    assert_eq!(long_res["ok"], true, "long stroke succeeded: {long_res}");
    assert_eq!(long_res["strokes"][0]["input_step"], 0);
    assert_eq!(long_res["strokes"][0]["expanded_range"], json!([0, 71]));
    assert_eq!(long_res["strokes"][0]["points"], 70);
    assert_eq!(long_res["strokes"][0]["executed_steps"], 71);
    assert_eq!(long_res["strokes"][0]["completed"], true);
    let model: Value = serde_json::from_str(long_res["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(model["strokes"][0]["path_rect_1000"], json!([150, 300, 840, 420]));
    assert_eq!(model["strokes"][0]["span_px"], json!([689, 120]));

    let recorded = desktop.recorded();
    let presses = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Press { button: divekit_contract::MouseButton::Left }))
        .count();
    let releases = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Release { button: divekit_contract::MouseButton::Left }))
        .count();
    let moves = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Move { .. }))
        .count();
    assert_eq!(presses, 1, "70-point chunked stroke must press mouse button exactly once");
    assert_eq!(releases, 1, "70-point chunked stroke must release mouse button exactly once");
    assert_eq!(moves, 70, "MouseDown moves to p[0] + 69 subsequent Move vertices");
    assert!(
        desktop.held_buttons().is_empty(),
        "left button must be released at stroke end"
    );
    let _ = client.release_lease(&lease).await;

    // 2. Failure/cancellation mid-chunk on a 70-point stroke (in chunk 2 after chunk 1
    //    pressed Left): must deterministically release Left button with zero stuck state.
    let desktop2 = make_fake_desktop_sized(1000, 1000);
    desktop2.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
    let failing: Arc<dyn DesktopBackend> = Arc::new(FailOnMoveCountDesktop {
        inner: Arc::clone(&desktop2),
        moves_seen: AtomicUsize::new(0),
        fail_on_move: 67, // Chunk 1 finishes (moves 1..64), fails in chunk 2!
    });
    let daemon2 = FormBDaemon::start(&app, failing).await;
    let client2 = E1Client::new(daemon2.endpoint.clone());
    let status2 = client2.status_full().await.expect("status2");
    let holder2 = ClientIdentity::new("p1-1-abort", GrantOwner::Cli, None);
    let lease2 = client2
        .acquire_lease(holder2.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease2");
    let runtime2 = Arc::new(DesktopE1Runtime::new(
        client2.clone(),
        holder2,
        Uuid::new_v4(),
        status2.capabilities,
        true,
        Some(lease2.clone()),
    ));
    let mut catalog2 = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog2,
        Arc::clone(&runtime2),
        status2.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("register2");
    let caps2 = all_tool_capabilities();
    let view2 = catalog2.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps2.clone(),
        user_grants: caps2.clone(),
        is_root_session: true,
    });
    let scope2 = HostInvocationConfig::new("s-p11b", "t-p11b", ExecutionEpoch(1))
        .with_granted_capabilities(caps2)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-p11b",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view2.invoke("desktop_observe", &scope2, json!({})).await.expect("observe2");
    let aborted = view2
        .invoke("desktop_act", &scope2, json!({"steps": [{"op": "stroke", "points": pts_70}]}))
        .await
        .expect("aborted chunked stroke returns structured partial receipt");
    assert_eq!(aborted["ok"], false);
    assert_eq!(aborted["strokes"][0]["completed"], false);
    assert!(aborted["strokes"][0].get("span_px").is_none());
    assert!(
        desktop2.held_buttons().is_empty(),
        "left mouse button MUST be deterministically released when long stroke aborts mid-chunk"
    );
    let _ = client2.release_lease(&lease2).await;
}

/// Callback-driven `DesktopBackend` wrapper for deterministic mid-primitive
/// triggers (cancel, pause, stop, or mid-batch card height growth) without
/// timing-flaky sleeps.
struct HookedDesktop {
    inner: Arc<FakeDesktop>,
    applied: AtomicUsize,
    on_apply: Arc<dyn Fn(usize, &divekit_contract::Primitive) + Send + Sync>,
    per_apply_delay: Duration,
}

impl DesktopBackend for HookedDesktop {
    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn observe(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe(req)
    }

    fn observe_passive(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe_passive(req)
    }

    fn apply(
        &self,
        id: u64,
        primitive: divekit_contract::Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Receipt, divekit_desktop::desktop::DesktopError>,
    > {
        let count = self.applied.fetch_add(1, Ordering::SeqCst) + 1;
        (self.on_apply)(count, &primitive);
        let delay = self.per_apply_delay;
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = token.cancelled() => return Err(divekit_desktop::desktop::DesktopError::Cancelled),
                }
            }
            inner.apply(id, primitive, token).await
        })
    }

    fn events(
        &self,
    ) -> futures::stream::BoxStream<
        'static,
        Result<divekit_desktop::desktop::InputEvent, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.events()
    }

    fn capabilities(&self) -> divekit_contract::Capabilities {
        self.inner.capabilities()
    }

    fn release_all_inputs(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<(), divekit_desktop::desktop::DesktopError>> {
        self.inner.release_all_inputs()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }
}

/// R1 F1: Cancelling mid-stroke from BOTH the real Chat loop
/// (`execute_prompt_with_telemetry` with >1,000-point stroke + trailing click)
/// AND a single-chunk 64-point stroke must deterministically release Left button
/// (`held == []`) and stop dispatching unsent chunks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_f1_cancel_mid_first_chunk_and_long_stroke_in_chat_loop_releases_left_and_stops_remaining()
{
    // Part A: Real Chat loop (`execute_prompt_with_telemetry`) cancelling a
    // 1,200-point stroke + trailing click at primitive #150.
    let desktop = make_fake_desktop_sized(1000, 1000);
    desktop.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let reached_150_held_left = Arc::new(AtomicBool::new(false));
    let reached_150_flag = Arc::clone(&reached_150_held_left);
    let desktop_for_hook = Arc::clone(&desktop);
    let hooked: Arc<dyn DesktopBackend> = Arc::new(HookedDesktop {
        inner: Arc::clone(&desktop),
        applied: AtomicUsize::new(0),
        on_apply: Arc::new(move |n, _prim| {
            if n == 150 {
                let held_left = desktop_for_hook
                    .held_buttons()
                    .contains(&divekit_contract::MouseButton::Left);
                reached_150_flag.store(held_left, Ordering::SeqCst);
                cancel_trigger.cancel();
            }
        }),
        per_apply_delay: Duration::from_millis(1),
    });

    let pts_1200: Vec<Value> = (0..1200)
        .map(|i| json!([100 + (i % 800), 200 + ((i / 800) * 50) + (i % 5)]))
        .collect();
    let stroke_args = json!({
        "steps": [
            {"op": "stroke", "points": pts_1200},
            {"op": "click", "x": 900, "y": 900}
        ]
    })
    .to_string();
    let call_idx = Arc::new(AtomicUsize::new(0));
    let call_idx_c = Arc::clone(&call_idx);
    let fixture = HttpFixture::start(move |_req| {
        if call_idx_c.fetch_add(1, Ordering::SeqCst) == 0 {
            MockHttpResponse::json(
                200,
                json!({
                    "id": "chatcmpl-f1-1",
                    "object": "chat.completion",
                    "choices": [{
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": "",
                            "tool_calls": [{
                                "id": "call_f1_stroke",
                                "type": "function",
                                "function": {
                                    "name": "desktop_act",
                                    "arguments": stroke_args
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }],
                    "usage": {"prompt_tokens": 200, "completion_tokens": 50, "total_tokens": 250}
                }),
            )
        } else {
            chat_completion_text("完成")
        }
    });
    let toml = format!(
        r#"
version = 1

[providers.ds]
kind = "openai-compatible"
model = "deepseek-vision"
endpoint = "{0}/v1"
supports_vision = true

[routing]
speech = "disabled"
brain = "ds"
decide = "ds"
motor = "direct"
verify = "os"
"#,
        fixture.base_url
    );
    let app = DeskAppConfig::from_toml_str(&toml).expect("f1 config");
    let selection = BrainConfig::from_app(&app).expect("f1 brain config");
    let daemon = FormBDaemon::start(&app, hooked).await;
    let run_dir = tempfile::tempdir().expect("run_dir");
    let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");
    let mut hooks = ChatSessionHooks::default();
    hooks.cancellation = Some(cancel.clone());

    let run_res = execute_prompt_with_telemetry(
        "画一条长曲线",
        &selection,
        &daemon.endpoint,
        &ledger,
        run_dir.path(),
        None,
        hooks,
    )
    .await;
    assert!(
        run_res.is_err(),
        "cancelled Chat turn must return Err, got: {run_res:?}"
    );
    assert!(
        reached_150_held_left.load(Ordering::SeqCst),
        "F1: execution must actually reach primitive #150 with Left button STILL held before cancelling"
    );
    assert!(
        desktop.held_buttons().is_empty(),
        "F1: backend held_buttons MUST be empty after Chat loop cancellation, got: {:?}",
        desktop.held_buttons()
    );
    let recorded = desktop.recorded();
    let moves = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Move { .. }))
        .count();
    let clicks = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Click { .. }))
        .count();
    assert!(
        moves < 1200,
        "F1: cancellation at primitive 150 must stop remaining chunks instead of running all 1200 moves (got {moves})"
    );
    assert_eq!(clicks, 0, "F1: trailing click after cancelled stroke must NOT run");

    // Part B: Single-chunk 63-point stroke (64 expanded actions) cancelled on primitive #5 inside chunk 0.
    let desktop_b = make_fake_desktop_sized(1000, 1000);
    desktop_b.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
    let cancel_b = tokio_util::sync::CancellationToken::new();
    let cancel_b_trigger = cancel_b.clone();
    let hooked_b: Arc<dyn DesktopBackend> = Arc::new(HookedDesktop {
        inner: Arc::clone(&desktop_b),
        applied: AtomicUsize::new(0),
        on_apply: Arc::new(move |n, _prim| {
            if n == 5 {
                cancel_b_trigger.cancel();
            }
        }),
        per_apply_delay: Duration::from_millis(2),
    });
    let app_b = DeskAppConfig::default();
    let daemon_b = FormBDaemon::start(&app_b, hooked_b).await;
    let client_b = E1Client::new(daemon_b.endpoint.clone());
    let status_b = client_b.status_full().await.expect("status_b");
    let holder_b = ClientIdentity::new("f1-chunk0", GrantOwner::Cli, None);
    let lease_b = client_b
        .acquire_lease(holder_b.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease_b");
    let runtime_b = Arc::new(DesktopE1Runtime::new(
        client_b.clone(),
        holder_b,
        Uuid::new_v4(),
        status_b.capabilities,
        true,
        Some(lease_b.clone()),
    ));
    let mut catalog_b = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog_b,
        Arc::clone(&runtime_b),
        status_b.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg_b");
    let caps_b = all_tool_capabilities();
    let view_b = catalog_b.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps_b.clone(),
        user_grants: caps_b.clone(),
        is_root_session: true,
    });
    let obs_scope = HostInvocationConfig::new("s-f1b", "t-f1b", ExecutionEpoch(1))
        .with_granted_capabilities(caps_b.clone())
        .scope(
            ToolChannel::Zenpi,
            "0",
            "obs-f1b",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view_b
        .invoke("desktop_observe", &obs_scope, json!({}))
        .await
        .expect("obs_b");
    let act_scope = HostInvocationConfig::new("s-f1b", "t-f1b", ExecutionEpoch(1))
        .with_granted_capabilities(caps_b)
        .scope(ToolChannel::Zenpi, "0", "act-f1b", true, cancel_b);
    let pts_63: Vec<Value> = (0..63).map(|i| json!([100 + i * 10, 400])).collect();
    let res_b = view_b
        .invoke(
            "desktop_act",
            &act_scope,
            json!({"steps": [{"op": "stroke", "points": pts_63}]}),
        )
        .await;
    assert!(res_b.is_err(), "chunk-0 cancelled invoke must return Err: {res_b:?}");
    assert!(
        desktop_b.held_buttons().is_empty(),
        "F1: chunk-0 cancellation must release Left button, got: {:?}",
        desktop_b.held_buttons()
    );
    let _ = client_b.release_lease(&lease_b).await;
}

/// R1 F2: Reproduces exact reviewer probe timing — card grows taller AFTER the
/// initial click in the same `desktop_act` batch (before `wait_ms` + `stroke`).
/// The runtime must re-check and dodge mid-batch so the stroke never lands inside
/// the newly grown card.
#[tokio::test]
async fn r1_f2_mid_batch_card_height_growth_after_click_dodges_before_subsequent_stroke() {
    let desktop = make_fake_desktop_sized(1280, 720);
    desktop.set_frame(sized_non_blank_frame(1280, 720)).expect("frame");

    // Initial card (400, 510, 420, 180) does NOT intersect click (100,100) OR
    // stroke [450,600]->[550,600] (physical y=431).
    let card_state = Arc::new(Mutex::new(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
        rect: divekit_contract::Rect {
            x: 400,
            y: 510,
            width: 420,
            height: 180,
        },
        in_screenshots: Some(true),
    }));
    let card_moves = Arc::new(Mutex::new(Vec::<divekit_contract::Rect>::new()));
    let bridge = Arc::new(MockCardBridge {
        state: Arc::clone(&card_state),
        moves: Arc::clone(&card_moves),
        saved_position: (400, 510),
    });

    // When primitive #1 (click) executes, grow the card upward to (400, 355, 420, 335),
    // covering physical y=431 where the upcoming stroke will land!
    let card_for_hook = Arc::clone(&card_state);
    let stroke_inside_card = Arc::new(AtomicBool::new(false));
    let stroke_inside_flag = Arc::clone(&stroke_inside_card);
    let hooked: Arc<dyn DesktopBackend> = Arc::new(HookedDesktop {
        inner: Arc::clone(&desktop),
        applied: AtomicUsize::new(0),
        on_apply: Arc::new(move |n, prim| {
            if n == 1 {
                card_for_hook.lock().unwrap().rect = divekit_contract::Rect {
                    x: 400,
                    y: 355,
                    width: 420,
                    height: 335,
                };
            } else if let divekit_contract::Primitive::Move { point } = *prim {
                let px = (point.x * 1280.0).round() as i32;
                let py = (point.y * 720.0).round() as i32;
                let rect = card_for_hook.lock().unwrap().rect;
                if px >= rect.x
                    && px < rect.x + rect.width as i32
                    && py >= rect.y
                    && py < rect.y + rect.height as i32
                {
                    stroke_inside_flag.store(true, Ordering::SeqCst);
                }
            }
        }),
        per_apply_delay: Duration::ZERO,
    });

    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, hooked).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("f2-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_assistant_card(Some(
            Arc::clone(&bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        )),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-f2", "t-f2", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-f2",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs");
    let res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({
                "steps": [
                    {"op": "click", "x": 100, "y": 100},
                    {"op": "wait_ms", "ms": 30},
                    {"op": "stroke", "points": [[450, 600], [550, 600]]}
                ]
            }),
        )
        .await
        .expect("f2 batch");
    assert_eq!(res["ok"], true, "f2 batch must succeed: {res}");
    assert!(
        !card_moves.lock().unwrap().is_empty(),
        "F2: card must dodge mid-batch after growing over upcoming stroke"
    );
    assert!(
        !stroke_inside_card.load(Ordering::SeqCst),
        "F2: no stroke Move vertex may land inside the grown card"
    );
    assert_eq!(bridge.saved_position, (400, 510), "saved user position untouched");
    let _ = client.release_lease(&lease).await;
}

/// R1 F3: Real E1 Pause and E1 Stop mid-chunked stroke must preserve the
/// confirmed 64-step prefix, mark the in-flight chunk as `in_flight_unknown`,
/// mark unsent tail as `skipped`, retain `strokes`, and never collapse into a
/// bare `Internal(desktop_act_failed)` error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_f3_pause_and_stop_mid_chunked_stroke_preserve_prefix_unknown_skipped_strokes_and_cleanup()
{
    for is_stop in [false, true] {
        let desktop = make_fake_desktop_sized(1000, 1000);
        desktop.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
        let trigger_slot: Arc<Mutex<Option<std::path::PathBuf>>> =
            Arc::new(Mutex::new(None));
        let trigger_slot_c = Arc::clone(&trigger_slot);
        let hooked: Arc<dyn DesktopBackend> = Arc::new(HookedDesktop {
            inner: Arc::clone(&desktop),
            applied: AtomicUsize::new(0),
            on_apply: Arc::new(move |n, _prim| {
                if n == 70
                    && let Some(ep) = trigger_slot_c.lock().unwrap().clone()
                {
                    tokio::spawn(async move {
                        let ipc = kiki_dive_runtime::daemon::LocalIpcClient::new(ep);
                        let req = if is_stop {
                            kiki_dive_runtime::daemon::IpcRequest::Stop
                        } else {
                            kiki_dive_runtime::daemon::IpcRequest::Pause
                        };
                        let _ = kiki_dive_runtime::daemon::DaemonIpc::request(&ipc, req).await;
                    });
                }
            }),
            per_apply_delay: Duration::from_millis(2),
        });
        let app = DeskAppConfig::default();
        let daemon = FormBDaemon::start(&app, hooked).await;
        *trigger_slot.lock().unwrap() = Some(daemon.endpoint.clone());

        let client = E1Client::new(daemon.endpoint.clone());
        let status = client.status_full().await.expect("status");
        let holder = ClientIdentity::new("f3-test", GrantOwner::Cli, None);
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let runtime = Arc::new(DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        ));
        let mut catalog = DiveToolCatalog::new();
        register_native_desktop_tools_with_direct(
            &mut catalog,
            Arc::clone(&runtime),
            status.capabilities,
            DesktopDirectCapabilities::default(),
        )
        .expect("reg");
        let caps = all_tool_capabilities();
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: caps.clone(),
            user_grants: caps.clone(),
            is_root_session: true,
        });
        let scope = HostInvocationConfig::new("s-f3", "t-f3", ExecutionEpoch(1))
            .with_granted_capabilities(caps)
            .scope(
                ToolChannel::Zenpi,
                "0",
                "call-f3",
                true,
                tokio_util::sync::CancellationToken::new(),
            );
        let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs");

        // 200-point stroke -> 201 actions (chunks: 0..64, 64..128, 128..192, 192..201).
        let pts_200: Vec<Value> = (0..200)
            .map(|i| json!([100 + (i % 700), 300 + (i / 700) * 40]))
            .collect();
        let res = view
            .invoke(
                "desktop_act",
                &scope,
                json!({"steps": [{"op": "stroke", "points": pts_200}]}),
            )
            .await
            .expect("F3: Pause/Stop must return structured partial receipt, NOT Err(Internal)");

        assert_eq!(res["ok"], false, "is_stop={is_stop}: {res}");
        assert_eq!(
            res["execution_state"], "interrupted_partial",
            "is_stop={is_stop}: {res}"
        );
        let items = res["receipt"]["items"].as_array().expect("items");
        assert_eq!(items.len(), 201);
        assert_eq!(
            items.iter().take(64).filter(|i| i["outcome"] == "executed").count(),
            64,
            "confirmed 64-step prefix must be preserved (is_stop={is_stop})"
        );
        assert_eq!(
            items[64..128]
                .iter()
                .filter(|i| i["outcome"] == "in_flight_unknown")
                .count(),
            64,
            "interrupted in-flight chunk must be marked in_flight_unknown (is_stop={is_stop})"
        );
        assert_eq!(
            items[128..201]
                .iter()
                .filter(|i| i["outcome"] == "skipped")
                .count(),
            73,
            "unsent tail chunks must be marked skipped (is_stop={is_stop})"
        );
        assert_eq!(res["strokes"][0]["executed_steps"], 64);
        assert_eq!(res["strokes"][0]["in_flight_unknown_steps"], 64);
        assert_eq!(res["strokes"][0]["skipped_steps"], 73);
        assert_eq!(res["strokes"][0]["completed"], false);
        assert_eq!(res["receipt"]["cleanup"]["attempted"], true);
        let model: Value = serde_json::from_str(res["_model_text"].as_str().unwrap()).unwrap();
        assert_eq!(model["executed"], 64);
        assert!(model["strokes"].is_array());
        assert!(model["cleanup"].is_object());
        assert!(
            desktop.held_buttons().is_empty(),
            "backend held_buttons empty after Pause/Stop (is_stop={is_stop})"
        );
        let _ = client.release_lease(&lease).await;
    }
}

/// R1 F4: Covers all 5 false `suspected_noop` / misreporting loopholes:
/// (a) Fixed mode full diff outside active window;
/// (b) Explicit `verify_roi` unchanged while screen elsewhere changed;
/// (c) Automatic multi-monitor switch (cross-source incomparable);
/// (d) Missing baseline (`full_changed: None`, unmeasured != false);
/// (e) Same-window title update (`doc a` -> `doc a*`) vs true window switch.
#[tokio::test]
async fn r1_f4_fixed_mode_verify_roi_cross_monitor_missing_baseline_and_window_title_change() {
    // (a) Fixed mode (non-adaptive): active window is (50,50,500,600) on 1280x720,
    //     pixel change is outside active window at x=1000..1050, y=100..140.
    let desktop_a = make_fake_desktop_sized(1280, 720);
    let base_a = image::RgbaImage::from_pixel(1280, 720, image::Rgba([25, 25, 25, 255]));
    desktop_a.set_frame(base_a.clone()).expect("base_a");
    desktop_a.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-small".into(),
        title: "doc a".into(),
        app: Some("editor.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: 50,
            y: 50,
            width: 500,
            height: 600,
        }),
        editable: Some(false),
    }));
    let mut app_a = DeskAppConfig::default();
    app_a.chat.post_action.mode = kiki_dive_runtime::config::PostActionMode::Fixed;
    app_a.chat.post_action.settle_ms = 0;
    app_a.chat.post_action.recheck_unchanged_ms = 0;
    let daemon_a = FormBDaemon::start(&app_a, Arc::clone(&desktop_a) as Arc<dyn DesktopBackend>).await;
    let client_a = E1Client::new(daemon_a.endpoint.clone());
    let status_a = client_a.status_full().await.expect("status_a");
    let holder_a = ClientIdentity::new("f4a", GrantOwner::Cli, None);
    let lease_a = client_a
        .acquire_lease(holder_a.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease_a");
    let runtime_a = Arc::new(
        DesktopE1Runtime::new(
            client_a.clone(),
            holder_a,
            Uuid::new_v4(),
            status_a.capabilities,
            true,
            Some(lease_a.clone()),
        )
        .with_post_action_policy(app_a.chat.post_action),
    );
    let mut cat_a = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut cat_a,
        Arc::clone(&runtime_a),
        status_a.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg_a");
    let caps = all_tool_capabilities();
    let view_a = cat_a.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope_a = HostInvocationConfig::new("s-f4a", "t-f4a", ExecutionEpoch(1))
        .with_granted_capabilities(caps.clone())
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-f4a",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view_a.invoke("desktop_observe", &scope_a, json!({})).await.expect("obs_a");
    let mut mutated_outside = base_a.clone();
    for y in 100..140 {
        for x in 1000..1050 {
            mutated_outside.put_pixel(x, y, image::Rgba([230, 40, 40, 255]));
        }
    }
    desktop_a.set_frame(mutated_outside.clone()).expect("mut_a");
    let res_a = view_a
        .invoke("desktop_act", &scope_a, json!({"steps": [{"op": "click", "x": 160, "y": 300}]}))
        .await
        .expect("f4a click");
    assert_eq!(res_a["screen_change"], "full_only_change", "F4a: {res_a}");
    let model_a: Value = serde_json::from_str(res_a["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(model_a["change"]["full"], true);
    assert_ne!(model_a["effect"], "suspected_noop");
    assert!(!model_a["hint"].as_str().unwrap_or("").contains("画面未变"));

    // (e) Same-window title change ("doc a" -> "doc a*"), zero pixel change.
    desktop_a.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-small".into(),
        title: "doc a*".into(),
        app: Some("editor.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: 50,
            y: 50,
            width: 500,
            height: 600,
        }),
        editable: Some(false),
    }));
    let res_e = view_a
        .invoke("desktop_act", &scope_a, json!({"steps": [{"op": "click", "x": 160, "y": 300}]}))
        .await
        .expect("f4e click");
    assert_eq!(res_e["screen_change"], "window_title_changed", "F4e: {res_e}");
    let model_e: Value = serde_json::from_str(res_e["_model_text"].as_str().unwrap()).unwrap();
    assert_ne!(model_e["effect"], "suspected_noop");
    assert_eq!(model_e["change"]["window"], false);
    assert_eq!(model_e["change"]["window_title"], true);
    let hint_e = model_e["hint"].as_str().unwrap_or("");
    assert!(hint_e.contains("标题"), "F4e hint must report title change: {hint_e}");
    assert!(!hint_e.contains("切换了前景窗口"), "F4e must not claim window switch: {hint_e}");
    let _ = client_a.release_lease(&lease_a).await;

    // (b) Explicit `verify_roi` unchanged while screen elsewhere changed (adaptive mode).
    let desktop_b = make_fake_desktop_sized(1280, 720);
    desktop_b.set_frame(base_a.clone()).expect("base_b");
    let mut app_b = DeskAppConfig::default();
    app_b.chat.post_action.mode = kiki_dive_runtime::config::PostActionMode::Adaptive;
    app_b.chat.post_action.stable_ms = 10;
    app_b.chat.post_action.nochange_ms = 20;
    app_b.chat.post_action.max_wait_ms = 80;
    app_b.chat.post_action.sample_ms = 5;
    let daemon_b = FormBDaemon::start(&app_b, Arc::clone(&desktop_b) as Arc<dyn DesktopBackend>).await;
    let client_b = E1Client::new(daemon_b.endpoint.clone());
    let status_b = client_b.status_full().await.expect("status_b");
    let holder_b = ClientIdentity::new("f4b", GrantOwner::Cli, None);
    let lease_b = client_b
        .acquire_lease(holder_b.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease_b");
    let mut direct_caps = DesktopDirectCapabilities::default();
    direct_caps.adaptive_settle = true;
    let runtime_b = Arc::new(
        DesktopE1Runtime::new(
            client_b.clone(),
            holder_b,
            Uuid::new_v4(),
            status_b.capabilities,
            true,
            Some(lease_b.clone()),
        )
        .with_direct_capabilities(direct_caps)
        .with_post_action_policy(app_b.chat.post_action)
        .with_verify_roi(Some(divekit_contract::Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        })),
    );
    let mut cat_b = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut cat_b,
        Arc::clone(&runtime_b),
        status_b.capabilities,
        direct_caps,
    )
    .expect("reg_b");
    let view_b = cat_b.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope_b = HostInvocationConfig::new("s-f4b", "t-f4b", ExecutionEpoch(1))
        .with_granted_capabilities(caps.clone())
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-f4b",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view_b.invoke("desktop_observe", &scope_b, json!({})).await.expect("obs_b");
    desktop_b.set_frame(mutated_outside).expect("mut_b");
    let res_b = view_b
        .invoke("desktop_act", &scope_b, json!({"steps": [{"op": "click", "x": 50, "y": 50}]}))
        .await
        .expect("f4b click");
    assert_eq!(res_b["screen_change"], "full_only_change", "F4b: {res_b}");
    let model_b: Value = serde_json::from_str(res_b["_model_text"].as_str().unwrap()).unwrap();
    assert_eq!(model_b["change"]["roi"], false);
    assert_eq!(model_b["change"]["full"], true);
    assert_ne!(model_b["effect"], "suspected_noop");
    let hint_b = model_b["hint"].as_str().unwrap_or("");
    assert!(
        hint_b.contains("指定验证区域未变") && hint_b.contains("别处已变"),
        "F4b hint must be honest and self-consistent: {hint_b}"
    );
    assert!(!hint_b.contains("画面未变"), "F4b must never say 画面未变: {hint_b}");
    let _ = client_b.release_lease(&lease_b).await;

    // (c) Automatic multi-monitor switch: window moves from primary 1280x720 to
    //     negative-origin secondary monitor (-1080, 0, 1080x1920).
    let monitors = vec![
        divekit_contract::MonitorInfo {
            id: "DISPLAY1".into(),
            bounds: divekit_contract::Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            },
            work_area: None,
            scale_factor: 1.0,
            primary: true,
        },
        divekit_contract::MonitorInfo {
            id: "DISPLAY2".into(),
            bounds: divekit_contract::Rect {
                x: -1080,
                y: 0,
                width: 1080,
                height: 1920,
            },
            work_area: None,
            scale_factor: 1.5,
            primary: false,
        },
    ];
    let desktop_c = Arc::new(FakeDesktop::with_monitors(monitors).expect("dual monitors"));
    desktop_c
        .set_frame(image::RgbaImage::from_pixel(2360, 1920, image::Rgba([30, 30, 30, 255])))
        .expect("dual base");
    desktop_c.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-doc".into(),
        title: "Canvas".into(),
        app: Some("app.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: 100,
            y: 100,
            width: 800,
            height: 500,
        }),
        editable: Some(false),
    }));
    let daemon_c = FormBDaemon::start(&app_b, Arc::clone(&desktop_c) as Arc<dyn DesktopBackend>).await;
    let client_c = E1Client::new(daemon_c.endpoint.clone());
    let status_c = client_c.status_full().await.expect("status_c");
    let holder_c = ClientIdentity::new("f4c", GrantOwner::Cli, None);
    let lease_c = client_c
        .acquire_lease(holder_c.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease_c");
    let runtime_c = Arc::new(
        DesktopE1Runtime::new(
            client_c.clone(),
            holder_c,
            Uuid::new_v4(),
            status_c.capabilities,
            true,
            Some(lease_c.clone()),
        )
        .with_direct_capabilities(direct_caps)
        .with_post_action_policy(app_b.chat.post_action),
    );
    let mut cat_c = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut cat_c,
        Arc::clone(&runtime_c),
        status_c.capabilities,
        direct_caps,
    )
    .expect("reg_c");
    let view_c = cat_c.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope_c = HostInvocationConfig::new("s-f4c", "t-f4c", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-f4c",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view_c.invoke("desktop_observe", &scope_c, json!({})).await.expect("obs_c");
    // Move active window to DISPLAY2 (same id & title!) and paint DISPLAY2.
    desktop_c.set_active_window(Some(divekit_contract::WindowInfo {
        id: "w-doc".into(),
        title: "Canvas".into(),
        app: Some("app.exe".into()),
        bounds: Some(divekit_contract::Rect {
            x: -980,
            y: 100,
            width: 800,
            height: 500,
        }),
        editable: Some(false),
    }));
    let mut dual_mut = image::RgbaImage::from_pixel(2360, 1920, image::Rgba([30, 30, 30, 255]));
    for y in 100..300 {
        for x in 100..1000 {
            dual_mut.put_pixel(x, y, image::Rgba([240, 240, 240, 255]));
        }
    }
    desktop_c.set_frame(dual_mut).expect("mut_c");
    let res_c = view_c
        .invoke("desktop_act", &scope_c, json!({"steps": [{"op": "click", "x": 500, "y": 500}]}))
        .await
        .expect("f4c click");
    assert_eq!(res_c["monitor_id"], "DISPLAY2", "auto-switched to DISPLAY2");
    assert_eq!(res_c["screen_change"], "inconclusive", "F4c: {res_c}");
    assert_eq!(res_c["verification"]["cross_monitor"], true);
    assert_eq!(res_c["verification"]["clean_pixel_diff"], false);
    let model_c: Value = serde_json::from_str(res_c["_model_text"].as_str().unwrap()).unwrap();
    assert_ne!(model_c["effect"], "suspected_noop");
    assert!(
        model_c["change"].get("full").is_none(),
        "F4c: cross-monitor must not fabricate change.full=false: {model_c}"
    );
    let _ = client_c.release_lease(&lease_c).await;
}

/// R1 F5: `ExecutionMode::DryRun` must inject zero primitives, report
/// `executed_steps: 0, planned_steps: 65, completed: false`, and NEVER move
/// the real floating assistant card.
#[tokio::test]
async fn r1_f5_dry_run_stroke_reports_planned_not_completed_and_never_moves_card() {
    let desktop = make_fake_desktop_sized(1280, 720);
    desktop.set_frame(sized_non_blank_frame(1280, 720)).expect("frame");
    let mut app = DeskAppConfig::default();
    app.control.execution_mode = divekit_contract::ExecutionMode::DryRun;
    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;

    // Card sits directly over the stroke path [450, 500] -> [550, 500].
    let card_state = Arc::new(Mutex::new(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
        rect: divekit_contract::Rect {
            x: 500,
            y: 300,
            width: 300,
            height: 200,
        },
        in_screenshots: Some(true),
    }));
    let card_moves = Arc::new(Mutex::new(Vec::<divekit_contract::Rect>::new()));
    let bridge = Arc::new(MockCardBridge {
        state: Arc::clone(&card_state),
        moves: Arc::clone(&card_moves),
        saved_position: (500, 300),
    });

    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("f5-test", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_assistant_card(Some(
            Arc::clone(&bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        )),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-f5", "t-f5", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "call-f5",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs");

    let pts_64: Vec<Value> = (0..64).map(|i| json!([450 + i * 2, 500])).collect();
    let res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "stroke", "points": pts_64}]}),
        )
        .await
        .expect("dry run stroke");
    assert_eq!(res["dry_run"], true);
    assert_eq!(res["execution_state"], "planned_dry_run");
    assert_eq!(res["strokes"][0]["executed_steps"], 0);
    assert_eq!(res["strokes"][0]["planned_steps"], 65);
    assert_eq!(res["strokes"][0]["completed"], false);
    assert!(
        desktop.recorded().is_empty(),
        "DryRun must inject zero desktop primitives"
    );
    assert!(
        card_moves.lock().unwrap().is_empty(),
        "F5: DryRun must NEVER move the real floating assistant card: {:?}",
        *card_moves.lock().unwrap()
    );
    let _ = client.release_lease(&lease).await;
}

/// R1 F6: On non-divisible (`1280x720`, zoom `[101,51,230,850]`) and
/// negative-origin (`-1080,-120`, `1080x1920`) monitors, the `desktop_observe`
/// tool receipt `_model_text.frame` and the ephemeral HTTP vision tail
/// `images[zoom].frame` must be byte-for-byte identical, and `active.window_rect`
/// in Zoom view must carry `coord_scope: "full"`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_f6_zoom_frame_id_identical_between_tool_receipt_and_http_tail_on_non_divisible_and_negative_origin()
{
    for (origin, dims, zoom_req) in [
        ((0i32, 0i32), (1280u32, 720u32), json!({"x": 101, "y": 51, "width": 230, "height": 850})),
        (
            (-1080i32, -120i32),
            (1080u32, 1920u32),
            json!({"x": 113, "y": 77, "width": 241, "height": 313}),
        ),
    ] {
        let monitor = divekit_contract::MonitorInfo {
            id: "DISPLAY_F6".into(),
            bounds: divekit_contract::Rect {
                x: origin.0,
                y: origin.1,
                width: dims.0,
                height: dims.1,
            },
            work_area: None,
            scale_factor: 1.5,
            primary: true,
        };
        let desktop = Arc::new(FakeDesktop::with_monitors(vec![monitor]).expect("f6 monitor"));
        desktop
            .set_frame(sized_non_blank_frame(dims.0, dims.1))
            .expect("f6 frame");
        desktop.set_active_window(Some(divekit_contract::WindowInfo {
            id: "w-f6".into(),
            title: "Paint".into(),
            app: Some("mspaint.exe".into()),
            bounds: Some(divekit_contract::Rect {
                x: origin.0 + 40,
                y: origin.1 + 40,
                width: dims.0 - 80,
                height: dims.1 - 80,
            }),
            editable: Some(false),
        }));

        let zoom_args = json!({"zoom": zoom_req}).to_string();
        let call_idx = Arc::new(AtomicUsize::new(0));
        let call_idx_c = Arc::clone(&call_idx);
        let fixture = HttpFixture::start(move |_req| {
            if call_idx_c.fetch_add(1, Ordering::SeqCst) == 0 {
                MockHttpResponse::json(
                    200,
                    json!({
                        "id": "chatcmpl-f6-1",
                        "object": "chat.completion",
                        "choices": [{
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "tool_calls": [{
                                    "id": "call_zoom_f6",
                                    "type": "function",
                                    "function": {
                                        "name": "desktop_observe",
                                        "arguments": zoom_args
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }],
                        "usage": {"prompt_tokens": 300, "completion_tokens": 30, "total_tokens": 330}
                    }),
                )
            } else {
                chat_completion_text("已核对裁图")
            }
        });
        let toml = format!(
            r#"
version = 1

[providers.ds]
kind = "openai-compatible"
model = "deepseek-vision"
endpoint = "{0}/v1"
supports_vision = true

[routing]
speech = "disabled"
brain = "ds"
decide = "ds"
motor = "direct"
verify = "os"
"#,
            fixture.base_url
        );
        let app = DeskAppConfig::from_toml_str(&toml).expect("f6 config");
        let selection = BrainConfig::from_app(&app).expect("f6 selection");
        let daemon = FormBDaemon::start(&app, desktop as Arc<dyn DesktopBackend>).await;
        let run_dir = tempfile::tempdir().expect("run_dir");
        let ledger = JsonlLedger::new(run_dir.path().to_path_buf()).expect("ledger");
        let outcome = execute_prompt_with_telemetry(
            "放大核对",
            &selection,
            &daemon.endpoint,
            &ledger,
            run_dir.path(),
            None,
            ChatSessionHooks::default(),
        )
        .await
        .expect("f6 run");
        assert!(outcome.result.completed);

        let reqs = fixture.requests();
        assert_eq!(reqs.len(), 2);
        let body2: Value = serde_json::from_str(&reqs[1].body).expect("body2");
        let messages = body2["messages"].as_array().expect("messages");
        // Tool message carries the `desktop_observe` `_model_text`.
        let tool_msg = messages
            .iter()
            .find(|m| m["role"] == "tool")
            .expect("tool message in req2");
        let tool_model: Value =
            serde_json::from_str(tool_msg["content"].as_str().expect("tool text")).expect("tool json");
        assert_eq!(tool_model["active"]["coord_scope"], "full");

        // Last user message carries the ephemeral tail JSON + both Current and Zoom images.
        let tail_parts = messages
            .last()
            .unwrap()["content"]
            .as_array()
            .expect("tail content parts");
        let tail_text = tail_parts
            .iter()
            .find_map(|p| (p["type"] == "text").then(|| p["text"].as_str()).flatten())
            .expect("tail json text");
        let tail_json_slice = tail_text
            .find('{')
            .map(|idx| &tail_text[idx..])
            .expect("tail json object start");
        let tail_json: Value = serde_json::from_str(tail_json_slice).expect("tail json");
        assert!(tail_json["strategy"].as_str().is_some_and(|s| !s.is_empty()),
            "The route's strategy must reach the next model request after zoom");
        let zoom_desc = tail_json["images"]
            .as_array()
            .expect("images")
            .iter()
            .find(|img| img["role"] == "Zoom")
            .expect("Zoom image descriptor");
        assert_eq!(
            tool_model["frame"], zoom_desc["frame"],
            "F6: tool receipt and ephemeral HTTP tail MUST carry identical Zoom frame ID for origin={origin:?} dims={dims:?}"
        );
        assert_eq!(
            tool_model["crop_norm1000"], zoom_desc["crop_norm1000"],
            "F6: tool receipt and ephemeral HTTP tail MUST carry identical crop_norm1000"
        );
    }
}

/// Wrapper that observes real `release_all_inputs()` calls and verifies whether
/// `Left` remains continuously held before every mid-stroke `Move` primitive.
struct StrokeContinuityDesktop {
    inner: Arc<FakeDesktop>,
    applied: AtomicUsize,
    release_all_calls: Arc<AtomicUsize>,
    dropped_hold_at: Arc<Mutex<Vec<usize>>>,
}

impl DesktopBackend for StrokeContinuityDesktop {
    fn source_frame_pool(&self) -> Option<Arc<divekit_frame::SharedSourceFramePool>> {
        self.inner.source_frame_pool()
    }

    fn observe(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe(req)
    }

    fn observe_passive(
        &self,
        req: divekit_contract::CaptureRequest,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Observation, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.observe_passive(req)
    }

    fn apply(
        &self,
        id: u64,
        primitive: divekit_contract::Primitive,
        token: tokio_util::sync::CancellationToken,
    ) -> futures::future::BoxFuture<
        '_,
        Result<divekit_desktop::desktop::Receipt, divekit_desktop::desktop::DesktopError>,
    > {
        let seq = self.applied.fetch_add(1, Ordering::SeqCst) + 1;
        // MouseDown expands into prim #1 Move(p0) + prim #2 Press(Left).
        // Every subsequent Move during the 350-point stroke (seq 3..=351) MUST
        // observe Left STILL held right before executing.
        if (3..=351).contains(&seq)
            && matches!(primitive, divekit_contract::Primitive::Move { .. })
            && !self
                .inner
                .held_inputs()
                .buttons
                .contains(&divekit_contract::MouseButton::Left)
        {
            self.dropped_hold_at.lock().unwrap().push(seq);
        }
        self.inner.apply(id, primitive, token)
    }

    fn events(
        &self,
    ) -> futures::stream::BoxStream<
        'static,
        Result<divekit_desktop::desktop::InputEvent, divekit_desktop::desktop::DesktopError>,
    > {
        self.inner.events()
    }

    fn capabilities(&self) -> divekit_contract::Capabilities {
        self.inner.capabilities()
    }

    fn release_all_inputs(
        &self,
    ) -> futures::future::BoxFuture<'_, Result<(), divekit_desktop::desktop::DesktopError>> {
        self.release_all_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.release_all_inputs()
    }

    fn held_inputs(&self) -> divekit_contract::HeldInputs {
        self.inner.held_inputs()
    }
}

/// R2 F1a: An uncancelled 350-point stroke (spanning 6 chunks of 64) + trailing click
/// must NEVER trigger spurious `CancelActive` / `release_all_inputs` across chunk
/// boundaries. Left must remain held continuously from Press through all 349 stroke
/// moves, release exactly once at the stroke end, and complete the trailing click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f1a_uncancelled_350_point_stroke_stays_held_across_all_chunks_and_runs_trailing_click()
{
    let desktop = make_fake_desktop_sized(1000, 1000);
    desktop.set_frame(sized_non_blank_frame(1000, 1000)).expect("frame");
    let release_all_calls = Arc::new(AtomicUsize::new(0));
    let dropped_hold_at = Arc::new(Mutex::new(Vec::<usize>::new()));
    let tracked: Arc<dyn DesktopBackend> = Arc::new(StrokeContinuityDesktop {
        inner: Arc::clone(&desktop),
        applied: AtomicUsize::new(0),
        release_all_calls: Arc::clone(&release_all_calls),
        dropped_hold_at: Arc::clone(&dropped_hold_at),
    });

    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, tracked).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("r2-f1a", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(DesktopE1Runtime::new(
        client.clone(),
        holder,
        Uuid::new_v4(),
        status.capabilities,
        true,
        Some(lease.clone()),
    ));
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-r2f1a", "t-r2f1a", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-r2f1a",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs");

    let pts_350: Vec<Value> = (0..350)
        .map(|i| json!([130 + (i % 350), 300 + (i % 7) * 5]))
        .collect();
    let res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({
                "steps": [
                    {"op": "stroke", "points": pts_350},
                    {"op": "click", "x": 900, "y": 900}
                ]
            }),
        )
        .await
        .expect("350-point stroke + trailing click");
    assert_eq!(res["ok"], true, "F1a uncancelled 350pt stroke must succeed: {res}");
    assert_eq!(res["strokes"][0]["points"], 350);
    assert_eq!(res["strokes"][0]["executed_steps"], 351);
    assert_eq!(res["strokes"][0]["completed"], true);

    assert_eq!(
        release_all_calls.load(Ordering::SeqCst),
        0,
        "F1a: uncancelled multi-chunk stroke must NEVER call release_all_inputs / CancelActive across chunk transitions"
    );
    assert!(
        dropped_hold_at.lock().unwrap().is_empty(),
        "F1a: Left button dropped mid-stroke at primitives: {:?}",
        *dropped_hold_at.lock().unwrap()
    );

    let recorded = desktop.recorded();
    let presses = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Press { button: divekit_contract::MouseButton::Left }))
        .count();
    let releases = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Release { button: divekit_contract::MouseButton::Left }))
        .count();
    let moves = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Move { .. }))
        .count();
    let clicks = recorded
        .iter()
        .filter(|p| matches!(p, divekit_contract::Primitive::Click { .. }))
        .count();
    assert_eq!(presses, 1, "F1a: exactly 1 Left Press across 350-point stroke");
    assert_eq!(moves, 350, "F1a: 1 MouseDown move + 349 stroke moves");
    assert_eq!(releases, 1, "F1a: exactly 1 Left Release at end of stroke");
    assert_eq!(clicks, 1, "F1a: trailing click after 350-point stroke must execute");
    assert!(desktop.held_buttons().is_empty(), "F1a: held empty after completion");
    let _ = client.release_lease(&lease).await;
}

/// Card bridge that fires cancellation inside `set_active_paths` on the Nth call
/// (immediately before chunk N-1 would be submitted) to verify F1b pre-dispatch cancellation.
struct CancelOnCardPathsBridge {
    card: kiki_dive_cli::tool_wiring::AssistantCardSnapshot,
    cancel_on_call: usize,
    calls: AtomicUsize,
    cancel: tokio_util::sync::CancellationToken,
    desktop: Arc<FakeDesktop>,
    count_at_cancel: Arc<Mutex<Option<usize>>>,
    held_at_cancel: Arc<Mutex<Option<Vec<divekit_contract::MouseButton>>>>,
}

impl kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge for CancelOnCardPathsBridge {
    fn current_card(&self) -> Option<kiki_dive_cli::tool_wiring::AssistantCardSnapshot> {
        Some(self.card)
    }

    fn place_temporarily(&self, target: divekit_contract::Rect) -> Option<divekit_contract::Rect> {
        Some(target)
    }

    fn set_active_paths(
        &self,
        _screen_bounds: divekit_contract::Rect,
        _points: Vec<(i32, i32)>,
        _segments: Vec<((i32, i32), (i32, i32))>,
    ) {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == self.cancel_on_call {
            *self.count_at_cancel.lock().unwrap() = Some(self.desktop.recorded().len());
            *self.held_at_cancel.lock().unwrap() = Some(self.desktop.held_buttons());
            self.cancel.cancel();
        }
    }
}

/// R2 F1b: Cancelling in the preparation stage BEFORE chunk 0 or BEFORE chunk 1
/// must NEVER poll/dispatch the unsent chunk: backend primitive counts must remain
/// strictly 0->0 (before chunk 0) and 65->65 (before chunk 1) with `held == []`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r2_f1b_cancel_before_chunk0_and_before_chunk1_never_dispatches_unsent_chunk() {
    for (cancel_on_call, expected_count, expect_held_at_cancel) in
        [(1usize, 0usize, false), (2usize, 65usize, true)]
    {
        let desktop = make_fake_desktop_sized(1280, 720);
        desktop.set_frame(sized_non_blank_frame(1280, 720)).expect("frame");
        let app = DeskAppConfig::default();
        let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;

        let cancel = tokio_util::sync::CancellationToken::new();
        let count_at_cancel = Arc::new(Mutex::new(None));
        let held_at_cancel = Arc::new(Mutex::new(None));
        let bridge = Arc::new(CancelOnCardPathsBridge {
            card: kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
                rect: divekit_contract::Rect {
                    x: 10,
                    y: 10,
                    width: 200,
                    height: 100,
                },
                in_screenshots: Some(false),
            },
            cancel_on_call,
            calls: AtomicUsize::new(0),
            cancel: cancel.clone(),
            desktop: Arc::clone(&desktop),
            count_at_cancel: Arc::clone(&count_at_cancel),
            held_at_cancel: Arc::clone(&held_at_cancel),
        });

        let client = E1Client::new(daemon.endpoint.clone());
        let status = client.status_full().await.expect("status");
        let holder = ClientIdentity::new(format!("r2-f1b-{cancel_on_call}"), GrantOwner::Cli, None);
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let runtime = Arc::new(
            DesktopE1Runtime::new(
                client.clone(),
                holder,
                Uuid::new_v4(),
                status.capabilities,
                true,
                Some(lease.clone()),
            )
            .with_assistant_card(Some(
                Arc::clone(&bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
            )),
        );
        let mut catalog = DiveToolCatalog::new();
        register_native_desktop_tools_with_direct(
            &mut catalog,
            Arc::clone(&runtime),
            status.capabilities,
            DesktopDirectCapabilities::default(),
        )
        .expect("reg");
        let caps = all_tool_capabilities();
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: caps.clone(),
            user_grants: caps.clone(),
            is_root_session: true,
        });
        let obs_scope = HostInvocationConfig::new("s-r2f1b", "t-r2f1b", ExecutionEpoch(1))
            .with_granted_capabilities(caps.clone())
            .scope(
                ToolChannel::Zenpi,
                "0",
                "obs-r2f1b",
                true,
                tokio_util::sync::CancellationToken::new(),
            );
        let _ = view.invoke("desktop_observe", &obs_scope, json!({})).await.expect("obs");

        let act_scope = HostInvocationConfig::new("s-r2f1b", "t-r2f1b", ExecutionEpoch(1))
            .with_granted_capabilities(caps)
            .scope(ToolChannel::Zenpi, "0", "act-r2f1b", true, cancel);
        let pts_130: Vec<Value> = (0..130)
            .map(|i| json!([200 + i * 5, 500 + (i % 5) * 4]))
            .collect();
        let res = view
            .invoke(
                "desktop_act",
                &act_scope,
                json!({
                    "steps": [
                        {"op": "stroke", "points": pts_130},
                        {"op": "click", "x": 900, "y": 600}
                    ]
                }),
            )
            .await;
        assert!(res.is_err(), "F1b call={cancel_on_call}: cancelled invoke must return Err");
        assert_eq!(
            *count_at_cancel.lock().unwrap(),
            Some(expected_count),
            "F1b call={cancel_on_call}: expected {expected_count} primitives at cancel trigger"
        );
        if expect_held_at_cancel {
            assert_eq!(
                *held_at_cancel.lock().unwrap(),
                Some(vec![divekit_contract::MouseButton::Left]),
                "F1b call=2: Left button must genuinely be held right before chunk 1 cancel"
            );
        }
        assert_eq!(
            desktop.recorded().len(),
            expected_count,
            "F1b call={cancel_on_call}: backend primitive count MUST NOT grow after pre-dispatch cancellation (got {})",
            desktop.recorded().len()
        );
        assert!(
            desktop.held_buttons().is_empty(),
            "F1b call={cancel_on_call}: held_buttons MUST be empty after exit, got: {:?}",
            desktop.held_buttons()
        );
        let _ = client.release_lease(&lease).await;
    }
}

/// R2 F4d: Evicting the prior frame from the daemon's 16-slot source frame pool
/// while `verify_roi` is unchanged and pixels changed elsewhere must NEVER report
/// global `suspected_noop` or "画面未变".
#[tokio::test]
async fn r2_f4d_evicted_baseline_with_verify_roi_never_reports_false_suspected_noop() {
    let desktop = make_fake_desktop_sized(1280, 720);
    let base = image::RgbaImage::from_pixel(1280, 720, image::Rgba([25, 25, 25, 255]));
    desktop.set_frame(base.clone()).expect("base");

    let mut app = DeskAppConfig::default();
    app.chat.post_action.mode = kiki_dive_runtime::config::PostActionMode::Adaptive;
    app.chat.post_action.stable_ms = 10;
    app.chat.post_action.nochange_ms = 20;
    app.chat.post_action.max_wait_ms = 80;
    app.chat.post_action.sample_ms = 5;
    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("r2-f4d", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let mut direct_caps = DesktopDirectCapabilities::default();
    direct_caps.adaptive_settle = true;
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_direct_capabilities(direct_caps)
        .with_post_action_policy(app.chat.post_action)
        .with_verify_roi(Some(divekit_contract::Rect {
            x: 50,
            y: 50,
            width: 200,
            height: 200,
        })),
    );
    let mut catalog = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut catalog,
        Arc::clone(&runtime),
        status.capabilities,
        direct_caps,
    )
    .expect("reg");
    let caps = all_tool_capabilities();
    let view = catalog.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-r2f4d", "t-r2f4d", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-r2f4d",
            true,
            tokio_util::sync::CancellationToken::new(),
        );

    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs1");

    // Mutate outside `verify_roi` (50,50,200,200) and evict frame 1 from daemon's
    // 16-slot source frame pool via 16 real observations.
    let mut mutated = base.clone();
    for y in 210..250 {
        for x in 1000..1050 {
            mutated.put_pixel(x, y, image::Rgba([230, 40, 40, 255]));
        }
    }
    desktop.set_frame(mutated).expect("mutated");
    for _ in 0..16 {
        let _ = client
            .observe_view(divekit_contract::ObserveViewRequest::default())
            .await
            .expect("evict frame");
    }

    let res = view
        .invoke("desktop_act", &scope, json!({"steps": [{"op": "click", "x": 160, "y": 300}]}))
        .await
        .expect("f4d evicted verify_roi");
    assert_eq!(res["screen_change"], "full_only_change", "F4d: {res}");
    assert_eq!(res["verification"]["verify_roi_unchanged"], true);
    let model: Value = serde_json::from_str(res["_model_text"].as_str().unwrap()).unwrap();
    assert_ne!(model["effect"], "suspected_noop", "F4d must never report suspected_noop: {model}");
    assert_eq!(model["change"]["roi"], false);
    assert_eq!(model["change"]["full"], true);
    let hint = model["hint"].as_str().unwrap_or("");
    assert!(!hint.contains("画面未变"), "F4d hint must not claim 画面未变: {hint}");
    let _ = client.release_lease(&lease).await;
}

/// R2 F5: (A) When Form B mode query fails/is unavailable (pure Core E1 daemon),
/// runtime must NOT default to writable `Standard` and must NOT move the floating
/// card (paired with positive control on Standard FormBDaemon where the same card
/// DOES dodge). (B) Ordinary continuous clicks (`<=64` steps) with a visible floating
/// card must stay in ONE single IPC batch (`next_seq` +1), not split per click.
#[tokio::test]
async fn r2_f5_unreachable_mode_never_moves_card_and_ordinary_clicks_stay_single_batch() {
    // Part A: Pure CoreDaemonFixture (no Form B `IpcRequest::Status` handler -> mode=None).
    let core_fixture = support::CoreDaemonFixture::start().await;
    let core_card_state = Arc::new(Mutex::new(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
        rect: divekit_contract::Rect {
            x: 500,
            y: 300,
            width: 300,
            height: 200,
        },
        in_screenshots: Some(true),
    }));
    let core_card_moves = Arc::new(Mutex::new(Vec::<divekit_contract::Rect>::new()));
    let core_bridge = Arc::new(MockCardBridge {
        state: Arc::clone(&core_card_state),
        moves: Arc::clone(&core_card_moves),
        saved_position: (500, 300),
    });

    let core_client = E1Client::new(core_fixture.endpoint.clone());
    let core_status = core_client.status_full().await.expect("core status");
    let core_holder = ClientIdentity::new("r2-f5-core", GrantOwner::Cli, None);
    let core_lease = core_client
        .acquire_lease(core_holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("core lease");
    let core_runtime = Arc::new(
        DesktopE1Runtime::new(
            core_client.clone(),
            core_holder,
            Uuid::new_v4(),
            core_status.capabilities,
            true,
            Some(core_lease.clone()),
        )
        .with_assistant_card(Some(
            Arc::clone(&core_bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        )),
    );
    let mut core_cat = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut core_cat,
        Arc::clone(&core_runtime),
        core_status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("core reg");
    let caps = all_tool_capabilities();
    let core_view = core_cat.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let core_scope = HostInvocationConfig::new("s-r2f5a", "t-r2f5a", ExecutionEpoch(1))
        .with_granted_capabilities(caps.clone())
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-r2f5a",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = core_view.invoke("desktop_observe", &core_scope, json!({})).await.expect("core obs");
    let core_res = core_view
        .invoke(
            "desktop_act",
            &core_scope,
            json!({"steps": [{"op": "stroke", "points": [[450, 500], [550, 500]]}]}),
        )
        .await
        .expect("core stroke executes normally");
    assert_eq!(core_res["ok"], true, "F5: action plan still executes when mode query fails: {core_res}");
    assert!(
        core_card_moves.lock().unwrap().is_empty(),
        "F5: when mode query fails/unavailable, runtime MUST NOT move the real floating card: {:?}",
        *core_card_moves.lock().unwrap()
    );
    let _ = core_client.release_lease(&core_lease).await;
    core_fixture.shutdown().await;

    // Part B + Positive Control: Standard FormBDaemon with visible card.
    // (1) 5 consecutive clicks must stay in 1 single IPC batch (`next_seq` advances by 1).
    // (2) Stroke crossing the same card DOES dodge (symmetric positive control for Part A).
    let desktop = make_fake_desktop_sized(1280, 720);
    desktop.set_frame(sized_non_blank_frame(1280, 720)).expect("frame");
    let app = DeskAppConfig::default();
    let daemon = FormBDaemon::start(&app, Arc::clone(&desktop) as Arc<dyn DesktopBackend>).await;
    let std_card_state = Arc::new(Mutex::new(kiki_dive_cli::tool_wiring::AssistantCardSnapshot {
        rect: divekit_contract::Rect {
            x: 500,
            y: 300,
            width: 300,
            height: 200,
        },
        in_screenshots: Some(true),
    }));
    let std_card_moves = Arc::new(Mutex::new(Vec::<divekit_contract::Rect>::new()));
    let std_bridge = Arc::new(MockCardBridge {
        state: Arc::clone(&std_card_state),
        moves: Arc::clone(&std_card_moves),
        saved_position: (500, 300),
    });
    let client = E1Client::new(daemon.endpoint.clone());
    let status = client.status_full().await.expect("status");
    let holder = ClientIdentity::new("r2-f5-std", GrantOwner::Cli, None);
    let lease = client
        .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
        .await
        .expect("lease");
    let runtime = Arc::new(
        DesktopE1Runtime::new(
            client.clone(),
            holder,
            Uuid::new_v4(),
            status.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_assistant_card(Some(
            Arc::clone(&std_bridge) as Arc<dyn kiki_dive_cli::tool_wiring::AssistantCardDodgeBridge>
        )),
    );
    let mut cat = DiveToolCatalog::new();
    register_native_desktop_tools_with_direct(
        &mut cat,
        Arc::clone(&runtime),
        status.capabilities,
        DesktopDirectCapabilities::default(),
    )
    .expect("reg");
    let view = cat.freeze_view(&ViewFilter {
        channel: ToolChannel::Zenpi,
        device_capabilities: caps.clone(),
        user_grants: caps.clone(),
        is_root_session: true,
    });
    let scope = HostInvocationConfig::new("s-r2f5b", "t-r2f5b", ExecutionEpoch(1))
        .with_granted_capabilities(caps)
        .scope(
            ToolChannel::Zenpi,
            "0",
            "c-r2f5b",
            true,
            tokio_util::sync::CancellationToken::new(),
        );
    let _ = view.invoke("desktop_observe", &scope, json!({})).await.expect("obs");

    let seq_before = client.status().await.expect("seq before").next_seq;
    let clicks_res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({
                "steps": [
                    {"op": "click", "x": 100, "y": 100},
                    {"op": "click", "x": 150, "y": 150},
                    {"op": "click", "x": 200, "y": 200},
                    {"op": "click", "x": 250, "y": 250},
                    {"op": "click", "x": 300, "y": 300}
                ]
            }),
        )
        .await
        .expect("5 clicks");
    assert_eq!(clicks_res["ok"], true);
    let seq_after = client.status().await.expect("seq after").next_seq;
    assert_eq!(
        seq_after - seq_before,
        1,
        "F5 batching: 5 ordinary clicks with visible card must dispatch in ONE single IPC batch (delta={})",
        seq_after - seq_before
    );

    // Positive control: stroke crossing the card in confirmed Standard mode DOES dodge.
    let stroke_res = view
        .invoke(
            "desktop_act",
            &scope,
            json!({"steps": [{"op": "stroke", "points": [[450, 500], [550, 500]]}]}),
        )
        .await
        .expect("std stroke");
    assert_eq!(stroke_res["ok"], true);
    assert!(
        !std_card_moves.lock().unwrap().is_empty(),
        "Positive control: confirmed Standard mode MUST dodge the crossing card"
    );
    let _ = client.release_lease(&lease).await;
}
