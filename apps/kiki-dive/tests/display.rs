//! The display page, as a user works it. Its screens are a stand-in service's;
//! none of the machine's own are touched.

mod support;

use std::{sync::Arc, time::Duration};

use divekit_contract::{
    ExecutionMode, MonitorInfo, Rect,
    settings::{JpegSubsampling, MediaPatch, PngCompression},
};
use divekit_desktop::{CoreDaemonServer, spawn_core_ipc_server};
use kiki_dive_runtime::{
    config::{SkydiveDisplayScope, SkydiveDisplayStrategy, SkydiveVideoQualityPolicy},
    control::core_runtime::{CoreControlConfig, CoreControlHandle},
    desktop::FakeDesktop,
};
use kiki_dive::nav::Page;
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(10);

fn screen(id: &str, x: i32, width: u32, height: u32, primary: bool) -> MonitorInfo {
    MonitorInfo {
        id: id.into(),
        bounds: Rect {
            x,
            y: 0,
            width,
            height,
        },
        scale_factor: if primary { 1.5 } else { 1.0 },
        primary,
        work_area: None,
    }
}

/// The display page over a service with two screens, `left` the primary one.
fn on_two_screens(config: &str) -> Result<Running, String> {
    let mut on = settings_at(Page::Appearance, config);
    let endpoint = on.app.ipc_endpoint.clone();
    let (done, wait) = std::sync::mpsc::channel();
    on.app.spawn(async move {
        let desktop = FakeDesktop::with_monitors(vec![
            screen("left", 0, 2560, 1440, true),
            screen("right", 2560, 1920, 1080, false),
        ])
        .unwrap();
        let control = CoreControlHandle::start(
            CoreControlConfig {
                execution_mode: ExecutionMode::DryRun,
                ..CoreControlConfig::default()
            },
            Arc::new(desktop),
        )
        .await
        .unwrap();
        let serving = spawn_core_ipc_server(endpoint, CoreDaemonServer::new(control, None)).unwrap();
        done.send(()).unwrap();
        serving.await.ok();
    });
    wait.recv_timeout(SOON).unwrap();
    on.ui.press("role:button[屏幕与画质]")?;
    on.ui.wait_for("role:header[屏幕与画质]")?;
    on.ui.wait_for("2560 × 1440 px · 缩放 150%")?;
    Ok(on)
}

#[test]
fn a_screen_is_shared_until_it_is_not() -> Result<(), String> {
    let mut on = on_two_screens("")?;
    on.ui.wait_for("主屏")?;
    on.ui.wait_for("主视图")?;
    on.ui.wait_for("跟随主显示器")?;
    on.ui.press("label:允许共享 显示器 2")?;
    on.wait_saved("the left one only", |c| {
        c.skydive.display.allowed_monitor_ids == Some(vec!["left".to_owned()])
    });
    on.ui.press("label:设为主视图：显示器 2")?;
    on.ui
        .wait_for("请先勾选该显示器的「允许共享」，再设为主视图。")?;
    assert_eq!(on.app.load_config().control.monitor_id, None);

    on.ui.press("label:允许共享 显示器 1")?;
    on.wait_saved("none", |c| {
        c.skydive.display.allowed_monitor_ids == Some(vec![])
    });
    on.ui
        .wait_for("当前未勾选任何屏幕；请选择允许共享的屏幕或恢复全部共享。")?;
    on.ui.press("共享全部屏幕")?;
    on.wait_saved("all, those to come too", |c| {
        c.skydive.display.allowed_monitor_ids.is_none()
    });
    Ok(())
}

#[test]
fn the_main_view_is_never_one_not_shared() -> Result<(), String> {
    let mut on = on_two_screens("")?;
    on.ui.press("label:排布图：显示器 2")?;
    on.wait_saved("the right one", |c| {
        c.control.monitor_id.as_deref() == Some("right")
    });
    on.ui.press("label:允许共享 显示器 2")?;
    on.wait_saved("back to the primary one", |c| {
        c.control.monitor_id.is_none()
            && c.skydive.display.allowed_monitor_ids == Some(vec!["left".to_owned()])
    });
    Ok(())
}

#[test]
fn the_main_view_can_follow_the_primary_screen_again() -> Result<(), String> {
    let mut on = on_two_screens("[control]\nmonitor_id = \"right\"\n")?;
    on.ui.press("role:button[跟随主显示器]")?;
    on.wait_saved("none chosen", |c| c.control.monitor_id.is_none());
    on.ui.wait_for_gone("role:button[跟随主显示器]", SOON)?;
    assert!(on.ui.shows("跟随主显示器"));
    Ok(())
}

#[test]
fn a_main_view_unplugged_is_told() -> Result<(), String> {
    let mut on = on_two_screens("[control]\nmonitor_id = \"projector\"\n")?;
    on.ui.wait_for("设为主视图的显示器当前未连接。")?;
    on.ui.press("跟随主显示器")?;
    on.wait_saved("the primary one", |c| c.control.monitor_id.is_none());
    on.ui
        .wait_for_gone("设为主视图的显示器当前未连接。", SOON)?;
    Ok(())
}

#[test]
fn a_narrower_view_waits_for_its_target() -> Result<(), String> {
    let mut on = on_two_screens("")?;
    on.ui.press("跟随鼠标")?;
    on.wait_saved("the pointer's screen", |c| {
        c.skydive.display.strategy == SkydiveDisplayStrategy::FollowPointer
    });
    on.ui.press("绑定单个窗口")?;
    on.ui.wait_for("选择窗口后生效")?;
    on.ui.wait_for("绑定目标窗口")?;
    assert_eq!(
        on.app.load_config().skydive.display.scope,
        SkydiveDisplayScope::Desktop
    );
    on.ui.press("整个桌面")?;
    on.ui.wait_for_gone("绑定目标窗口", SOON)?;
    Ok(())
}

#[test]
fn a_view_saved_without_its_target_is_told() -> Result<(), String> {
    const WHY: &str = "还没有选定应用，SkyDive 任务无法开始。请选定，或改为整个桌面。";
    let mut on = on_two_screens("[skydive.display]\nscope = \"app\"\n")?;
    on.ui.wait_for(WHY)?;
    on.ui.wait_for("选择专注应用")?;
    on.ui.press("整个桌面")?;
    on.wait_saved("the whole desktop", |c| {
        c.skydive.display.scope == SkydiveDisplayScope::Desktop
    });
    on.ui.wait_for_gone(WHY, SOON)?;
    Ok(())
}

#[test]
fn a_window_that_is_closed_can_be_let_go() -> Result<(), String> {
    let mut on = on_two_screens(
        "[skydive.display]\nscope = \"window\"\nbound_window_id = \"closed-window\"\n",
    )?;
    on.ui.wait_for("绑定目标窗口")?;
    on.ui.press("清除绑定")?;
    on.wait_saved("the whole desktop", |c| {
        c.skydive.display.scope == SkydiveDisplayScope::Desktop
            && c.skydive.display.bound_window_id.is_none()
    });
    Ok(())
}

#[test]
fn the_video_is_set() -> Result<(), String> {
    let mut on = on_two_screens("")?;
    on.ui.wait_for("1280 × 720 · 15 帧/秒 · 3 Mbps")?;
    on.ui.press("SkyDive 实时视频")?;
    on.ui.clear("label:视频宽度")?;
    on.ui.type_text("label:视频宽度", "1921")?;
    on.ui.submit("label:视频宽度")?;
    on.wait_saved("an even width", |c| c.skydive.video.width == 1920);
    on.ui.press("role:checkbox[自动] >> nth=0")?;
    on.wait_saved("its own size", |c| {
        c.skydive.video.width == 0 && c.skydive.video.height == 0
    });

    on.ui.press("role:checkbox[自动] >> nth=1")?;
    on.wait_saved("its own rate", |c| c.skydive.video.fps == 0);
    on.ui.press("role:checkbox[自动] >> nth=1")?;
    on.wait_saved("15 frames", |c| c.skydive.video.fps == 15);
    on.ui.clear("label:帧率")?;
    on.ui.type_text("label:帧率", "30")?;
    on.ui.submit("label:帧率")?;
    on.wait_saved("30 frames", |c| c.skydive.video.fps == 30);
    // Folded, it says what is sent, 自动 worked out.
    on.ui.press("SkyDive 实时视频")?;
    on.ui.wait_for("1280 × 720 · 30 帧/秒 · 3 Mbps")?;
    on.ui.press("SkyDive 实时视频")?;
    on.ui.press("role:checkbox[自动] >> nth=2")?;
    on.wait_saved("no fixed key frames", |c| c.skydive.video.intra_frame_period == 0);
    on.ui.press("role:checkbox[自动] >> nth=2")?;
    on.wait_saved("one every two seconds", |c| {
        c.skydive.video.intra_frame_period == 60
    });

    assert!(on.ui.screen().enabled("label:目标码率")?);
    on.ui.press("自适应")?;
    on.wait_saved("an adaptive rate", |c| {
        c.skydive.video.quality_policy == SkydiveVideoQualityPolicy::Adaptive
    });
    on.ui
        .wait_for("自适应时按画面大小和帧率自动计算码率。")?;
    assert!(!on.ui.screen().enabled("label:目标码率")?);
    Ok(())
}

#[test]
fn a_video_sent_otherwise_than_saved_says_how() -> Result<(), String> {
    let mut on = settings_at(
        Page::Display,
        "[skydive.video]\nwidth = 1920\nheight = 1080\nfps = 240\nquality_policy = \"adaptive\"\n",
    );
    on.ui
        .wait_for("text:/^1[0-9]{3} × [0-9]{3} · 60 帧/秒 · 自适应码率$/")?;
    on.ui.press("SkyDive 实时视频")?;
    on.ui.wait_for("已调整")?;
    on.ui
        .wait_for("text:/^实际发送 1[0-9]{3} × [0-9]{3}。超出画面预算 920。$/")?;
    on.ui.wait_for("实际发送 60 帧/秒。最高 60 帧。")?;
    on.ui.wait_for("不适用")?;

    // With room enough the frame is sent whole.
    on.ui.press("自定义")?;
    on.wait_saved("a full HD frame", |c| {
        c.skydive.video.max_patches == Some(2_040)
    });
    on.ui.wait_for_gone("text:/超出画面预算/", SOON)?;
    on.ui.clear("label:画面预算块数")?;
    on.ui.type_text("label:画面预算块数", "500")?;
    on.ui.submit("label:画面预算块数")?;
    on.wait_saved("less", |c| c.skydive.video.max_patches == Some(500));
    on.ui.wait_for("text:/超出画面预算 500。/")?;
    on.ui.press("不限")?;
    on.wait_saved("no limit", |c| c.skydive.video.max_patches == Some(0));
    on.ui.wait_for_gone("text:/超出画面预算/", SOON)?;
    on.ui.press("默认")?;
    on.wait_saved("nothing", |c| c.skydive.video.max_patches.is_none());
    on.ui.wait_for("text:/超出画面预算 920。/")?;
    Ok(())
}

#[test]
fn pictures_are_set_for_all_or_for_one() -> Result<(), String> {
    const NOT_FOR_SKYDIVE: &str = "SkyDive 发送实时视频，不发截图。画面大小和帧率在视频设置里调。";
    let mut on = on_two_screens("")?;
    on.ui.press("发送截图")?;
    on.ui.wait_for("SkyDive 不适用")?;
    on.ui.wait_for(NOT_FOR_SKYDIVE)?;
    on.ui.press("4:2:0")?;
    on.wait_saved("for all", |c| {
        c.media.jpeg_subsampling == Some(JpegSubsampling::S420)
    });

    on.ui.press("仅通用对话")?;
    on.ui.wait_for("沿用通用设置")?;
    assert!(!on.ui.shows("SkyDive 不适用") && !on.ui.shows(NOT_FOR_SKYDIVE));
    on.ui.press("PNG")?;
    on.ui.press("高压缩")?;
    on.wait_saved("for one", |c| {
        c.channels.get("byok").is_some_and(|own| {
            own.device.media.png_compression == Some(PngCompression::Best)
        }) && c.media.format.is_none()
    });
    on.ui.wait_for("已单独设置")?;
    on.ui.press("role:button[沿用通用设置]")?;
    on.wait_saved("nothing of its own", |c| !c.channels.contains_key("byok"));
    on.ui.wait_for("JPEG 质量")?;

    on.ui.press("所有任务")?;
    on.ui.press("恢复默认")?;
    on.wait_saved("the defaults", |c| c.media == MediaPatch::default());
    Ok(())
}

#[test]
fn the_defaults_are_for_every_task() -> Result<(), String> {
    let mut on = settings_at(
        Page::Display,
        "[skydive.capture]\nbackend = \"gdi\"\n\n\
         [ui.media_transform]\nthumbnail_max_edge_px = 640\n\n\
         [media]\njpeg_quality = 77\n\n\
         [channels.byok.media]\njpeg_quality = 51\n",
    );
    on.ui.press("发送截图")?;
    on.ui.press("仅通用对话")?;
    on.ui.wait_for("已单独设置")?;
    on.ui.press("所有任务")?;
    on.ui.press("恢复默认")?;
    on.wait_saved("the defaults", |c| {
        c.media == MediaPatch::default()
            && c.channels
                .get("byok")
                .is_none_or(|own| own.device.media == MediaPatch::default())
    });
    on.ui.press("仅通用对话")?;
    on.ui.wait_for("沿用通用设置")?;
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(!saved.contains("640"), "{saved}");
    // What this version does not know is not about pictures.
    assert!(saved.contains("backend = \"gdi\""), "{saved}");
    Ok(())
}

#[test]
fn what_a_conversation_really_sends_is_told() -> Result<(), String> {
    // As an earlier version saved it: every field, chosen or not.
    let mut on = settings_at(
        Page::Display,
        "[media]\nmax_edge = 0\nresize_filter = \"lanczos3\"\nformat = \"jpeg\"\n\
         jpeg_quality = 85\njpeg_subsampling = \"s444\"\npng_compression = \"default\"\n\
         png_filter = \"adaptive\"\n",
    );
    on.ui.press("发送截图")?;
    on.ui.wait_for("通用对话实际按最长边 1600 px 发送。")?;
    on.ui.wait_for("通用对话实际按质量 82 发送。")?;

    on.ui.press("role:checkbox[不设上限]")?;
    on.wait_saved("a limit", |c| c.media.max_edge == Some(1_920));
    on.ui
        .wait_for_gone("text:/通用对话实际按最长边/", SOON)?;
    Ok(())
}

#[test]
fn what_a_window_tells_has_its_bounds() -> Result<(), String> {
    let mut on = on_two_screens("")?;
    on.ui.wait_for("text:/^画面含光标 · 结构最多 .* 个节点$/")?;
    on.ui.press("系统光标与界面结构读取")?;
    on.ui.wait_for("SkyDive 不适用")?;
    on.ui.wait_for("SkyDive 只看画面，不读取控件结构。")?;
    on.ui.press("label:采集画面包含系统光标")?;
    on.wait_saved("no pointer", |c| !c.skydive.capture.include_cursor);
    on.ui.clear("label:读取层数")?;
    on.ui.type_text("label:读取层数", "400")?;
    on.ui.submit("label:读取层数")?;
    on.wait_saved("the most there is", |c| c.a11y.max_depth == Some(32));
    Ok(())
}

#[test]
fn the_search_reaches_what_is_folded() -> Result<(), String> {
    let mut on = settings_at(Page::Appearance, "");
    on.ui
        .type_text("label:搜索设置", "发送截图格式、画质与最长边")?;
    on.ui.submit("label:搜索设置")?;
    on.ui.wait_for("role:header[屏幕与画质]")?;
    on.ui.wait_for("图片格式")?;
    Ok(())
}
