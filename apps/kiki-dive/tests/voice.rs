//! 语音与辅助, as a user works it. Nothing here is heard, records or reaches
//! the network: what fails to connect does so on a dead port of this computer.

mod support;

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};

use kiki_dive_contract::{
    DeliveryMode, DuplexMode, MicMode, TtsBackendKind,
    voice_hub::{VoiceBinding, VoiceScope, VoiceSlot},
};
use kiki_dive_runtime::config::{AppConfig, RoleRoute};
use kiki_desktop_core::commands;
use kiki_dive::nav::Page;
use nsh_core::{platform::Os, prelude::*};
use support::{Running, settings_at};

const SOON: Duration = Duration::from_secs(20);
/// Nothing listens there.
const DEAD: &str = "http://127.0.0.1:9/v1";

fn voice(config: &str) -> Running {
    settings_at(Page::Voice, config)
}

/// Picks `option` of the select `label`.
fn choose(on: &mut Running, label: &str, option: &str) -> Result<(), String> {
    on.ui.press(&format!("label:{label}"))?;
    on.ui.press(&format!("role:option[{option}]"))
}

fn fill(on: &mut Running, label: &str, text: &str) -> Result<(), String> {
    on.ui.clear(&format!("label:{label}"))?;
    on.ui.type_text(&format!("label:{label}"), text)
}

fn tab(on: &mut Running, name: &str) -> Result<(), String> {
    on.ui.press(&format!("role:tab[{name}]"))
}

fn bound(config: &AppConfig, slot: VoiceSlot) -> VoiceBinding {
    config.voice.desired_binding(VoiceScope::All, slot)
}

fn backend(config: &AppConfig) -> Option<TtsBackendKind> {
    config.delivery.tts.as_ref().and_then(|t| t.backend)
}

#[test]
fn the_tabs_show_their_settings() -> Result<(), String> {
    let mut on = voice("");
    on.ui.wait_for("text:如何收到回复")?;
    tab(&mut on, "输入与唤醒")?;
    on.ui.wait_for("text:麦克风输入方式")?;
    tab(&mut on, "模型下载")?;
    on.ui.wait_for("label:搜索模型")?;
    tab(&mut on, "视觉识别")?;
    on.ui.wait_for("text:辅助看图")?;
    tab(&mut on, "播报")?;
    on.ui.wait_for("text:播报来源")?;
    // Another page, and back to the tab left.
    tab(&mut on, "输入与唤醒")?;
    on.ui.press("外观与提示")?;
    on.ui.wait_for_gone("text:麦克风输入方式", SOON)?;
    on.ui.press("语音与辅助")?;
    on.ui.wait_for("text:麦克风输入方式")?;
    Ok(())
}

#[test]
fn a_reply_without_a_voice_says_it_is_text_only() -> Result<(), String> {
    let mut on = voice("[delivery]\nmode = \"audio_only\"\n");
    on.ui.wait_for("text:当前仅显示文字")?;
    tab(&mut on, "只看文字")?;
    on.wait_saved("text only", |c| c.delivery.mode == Some(DeliveryMode::TextOnly));
    on.ui.wait_for_gone("text:当前仅显示文字", SOON)?;
    Ok(())
}

#[test]
fn a_service_that_speaks_is_added_used_and_deleted() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "OpenAI 兼容接口")?;
    on.ui.wait_for("text:添加一个服务后生效。")?;
    // Nothing is saved before it is complete.
    fill(&mut on, "服务地址", DEAD)?;
    on.ui.press("保存并使用")?;
    on.ui.wait_for("text:请填写名称。")?;
    fill(&mut on, "名称", "女声")?;
    fill(&mut on, "服务密钥（可选）", "sk-test-voice")?;
    on.ui.press("保存并使用")?;
    let in_use = |c: &AppConfig| {
        let used = c.delivery.tts.as_ref().and_then(|t| t.profile.as_deref());
        let profile = c.tts_profiles.get("女声");
        backend(c) == Some(TtsBackendKind::OpenAiCompatible)
            && used == Some("女声")
            && profile.is_some_and(|p| {
                p.endpoint.as_deref() == Some(DEAD) && p.model.as_deref() == Some("tts-1") && p.key_ref.is_some()
            })
    };
    on.wait_saved("the service in use", in_use);
    let saved = std::fs::read_to_string(on.config_path()).unwrap();
    assert!(!saved.contains("sk-test-voice"), "a key in the settings file");
    on.ui.wait_for("text:未验证流式 · 实际使用 WAV")?;
    on.ui.wait_for_gone("label:服务地址", SOON)?;

    // Its source uses it again.
    choose(&mut on, "播报来源", "关闭朗读")?;
    on.wait_saved("nothing speaking", |c| backend(c) == Some(TtsBackendKind::Disabled));
    on.ui.wait_for_gone("text:正在切换…", SOON)?;
    choose(&mut on, "播报来源", "OpenAI 兼容接口")?;
    on.wait_saved("the service again", in_use);
    on.ui.wait_for_gone("text:正在切换…", SOON)?;

    on.ui.press("label:删除这个兼容语音")?;
    on.wait_saved("the service gone", |c| {
        c.tts_profiles.is_empty() && backend(c) == Some(TtsBackendKind::Disabled)
    });
    on.ui.wait_for("text:已删除「女声」。")?;
    on.ui.press("撤销")?;
    on.wait_saved("the service back in use", in_use);
    on.ui.wait_for_gone("text:已删除「女声」。", SOON)?;
    let key = commands::reveal_secret_impl(&on.app, "tts:女声")?;
    assert_eq!(key.value.as_deref(), Some("sk-test-voice"));
    Ok(())
}

#[test]
fn a_service_that_was_not_added_is_told_after_the_page_was_left() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "OpenAI 兼容接口")?;
    fill(&mut on, "服务地址", DEAD)?;
    fill(&mut on, "名称", "女声")?;
    fill(&mut on, "服务密钥（可选）", "sk-test-voice")?;
    let held = on.hold("env");
    on.ui.press("保存并使用")?;
    on.leave()?;
    on.keys_work(false);
    drop(held);
    on.ui.wait_for("text:/^服务没有添加：保存密钥失败/")?;
    assert!(on.app.load_config().tts_profiles.is_empty());
    Ok(())
}

#[test]
fn reading_aloud_is_switched_off() -> Result<(), String> {
    let mut on = voice(&format!(
        "[delivery]\nmode = \"async_text_first\"\n[delivery.tts]\nbackend = \
         \"openai_compatible\"\nprofile = \"voice-a\"\n[tts_profiles.voice-a]\nbackend = \
         \"openai_compatible\"\nendpoint = \"{DEAD}\"\nmodel = \"m\"\nvoice = \"v\"\n"
    ));
    on.ui.wait_for("text:voice-a >> nth=0")?;
    choose(&mut on, "播报来源", "关闭朗读")?;
    on.wait_saved("no voice", |c| {
        backend(c) == Some(TtsBackendKind::Disabled) && c.tts_profiles.contains_key("voice-a")
    });
    on.ui.wait_for("text:当前仅显示文字")?;
    // Asking to be read to finds a voice: the system's, or the one that is saved.
    tab(&mut on, "只朗读")?;
    on.wait_saved("a voice again", |c| {
        c.delivery.mode == Some(DeliveryMode::AudioOnly)
            && matches!(
                backend(c),
                Some(TtsBackendKind::Winrt | TtsBackendKind::OpenAiCompatible)
            )
    });
    on.ui.wait_for_gone("text:当前仅显示文字", SOON)?;
    Ok(())
}

#[test]
fn a_voice_is_found_though_the_page_was_left() -> Result<(), String> {
    let mut on = voice(&format!(
        "[delivery]\nmode = \"text_only\"\n[delivery.tts]\nbackend = \
         \"openai_compatible\"\nprofile = \"voice-a\"\n[tts_profiles.voice-a]\nbackend = \
         \"openai_compatible\"\nendpoint = \"{DEAD}\"\nmodel = \"m\"\nvoice = \"v\"\n"
    ));
    on.ui.wait_for("text:voice-a >> nth=0")?;
    // Whether a voice is wanted shows once the one before is off.
    let lock = on.app.voice_mutation_lock.clone();
    let turn = lock.blocking_lock();
    choose(&mut on, "播报来源", "关闭朗读")?;
    tab(&mut on, "只朗读")?;
    on.leave()?;
    on.wait_saved("reading aloud", |c| c.delivery.mode == Some(DeliveryMode::AudioOnly));
    let before = on.app.load_config().voice.selection_revision;
    drop(turn);
    on.wait_saved("a voice after none", |c| {
        c.voice.selection_revision >= before + 2
            && matches!(
                backend(c),
                Some(TtsBackendKind::Winrt | TtsBackendKind::OpenAiCompatible)
            )
    });
    Ok(())
}

#[test]
fn a_waiting_time_is_set_for_everything_or_one_kind_of_task() -> Result<(), String> {
    let mut on = voice("");
    on.ui.press("label:等待时间")?;
    fill(&mut on, "等待首段可播声音", "8000")?;
    on.ui.submit("label:等待首段可播声音")?;
    on.wait_saved("8 s for all", |c| {
        c.delivery.tts.as_ref().and_then(|t| t.first_pcm_timeout_ms) == Some(8_000)
    });
    tab(&mut on, "仅 SkyDive")?;
    fill(&mut on, "等待下一段声音", "3000")?;
    on.ui.submit("label:等待下一段声音")?;
    let own = |c: &AppConfig| {
        c.channels
            .get("skydive")
            .and_then(|c| c.delivery.as_ref())
            .and_then(|d| d.tts.as_ref())
            .and_then(|t| t.stream_idle_timeout_ms)
    };
    on.wait_saved("3 s for SkyDive", move |c| {
        own(c) == Some(3_000) && c.delivery.tts.as_ref().and_then(|t| t.stream_idle_timeout_ms).is_none()
    });
    on.ui.press("沿用通用设置")?;
    on.wait_saved("nothing of SkyDive's own", move |c| own(c).is_none());
    on.ui.wait_for_gone("text:沿用通用设置", SOON)?;

    // What does not fit is not saved, and says so.
    tab(&mut on, "所有任务")?;
    fill(&mut on, "音画同步等字", "70000")?;
    on.ui.submit("label:音画同步等字")?;
    on.ui.wait_for("text:/不能长于「排队到开播」/")?;
    assert_eq!(on.app.load_config().delivery.sync_hold_timeout_ms, None);
    Ok(())
}

#[test]
fn a_script_of_ones_own_is_written_and_put_to_use() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "自定义脚本")?;
    on.ui.wait_for("text:填写并保存下方配置后生效。")?;
    on.ui.press("保存配置")?;
    on.ui.wait_for("text:请填写可执行程序。")?;
    fill(&mut on, "可执行程序或解释器", "C:/语音 工具/tts.exe")?;
    on.ui.press("保存配置")?;
    on.ui.wait_for("text:请填写配置标识（ID）。")?;
    fill(&mut on, "配置标识（ID）", "my-tts")?;
    on.ui.wait_for("text:未保存草稿")?;
    on.ui.press("保存配置")?;
    on.ui.wait_for("text:已保存配置并回读确认。")?;
    on.ui.wait_for_gone("text:未保存草稿", SOON)?;
    assert_eq!(bound(&on.app.load_config(), VoiceSlot::Tts), VoiceBinding::Disabled);

    on.ui.press("保存并用于播报")?;
    on.wait_saved("the script speaking", |c| {
        bound(c, VoiceSlot::Tts)
            == VoiceBinding::Profile {
                profile_id: "my-tts".to_owned(),
            }
    });
    on.ui.wait_for("text:当前使用")?;

    // One in use is saved again without being chosen again.
    fill(&mut on, "可执行程序或解释器", "C:/语音 工具/other.exe")?;
    on.ui.press("保存配置")?;
    on.ui.wait_for_gone("text:未保存草稿", SOON)?;
    on.ui.wait_for("text:已保存配置并回读确认。")?;
    on.ui.wait_for("text:当前使用")?;

    // One in use is not deleted.
    on.ui.press("label:删除配置")?;
    on.ui.wait_for("text:/配置正在使用，没有删除/")?;
    choose(&mut on, "播报来源", "关闭朗读")?;
    on.wait_saved("nothing speaking", |c| {
        bound(c, VoiceSlot::Tts) == VoiceBinding::Disabled
    });
    Ok(())
}

#[test]
fn a_deleted_script_is_put_back() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "自定义脚本")?;
    fill(&mut on, "可执行程序或解释器", "C:/tts.exe")?;
    fill(&mut on, "配置标识（ID）", "my-tts")?;
    on.ui.press("保存配置")?;
    on.ui.wait_for("text:已保存配置并回读确认。")?;
    on.ui.press("label:删除配置")?;
    on.ui.wait_for("text:/^已删除「/")?;
    on.ui.wait_for_gone("label:删除配置", SOON)?;
    on.ui.press("撤销")?;
    on.ui.wait_for_gone("text:/^已删除「/", SOON)?;
    // It is open again, as it was.
    on.ui.wait_for("label:删除配置")?;
    on.ui.press("保存并用于播报")?;
    on.wait_saved("the script speaking", |c| {
        bound(c, VoiceSlot::Tts)
            == VoiceBinding::Profile {
                profile_id: "my-tts".to_owned(),
            }
    });
    Ok(())
}

#[test]
fn a_script_is_saved_and_used_though_the_page_was_left() -> Result<(), String> {
    let mut on = voice("");
    let save = |on: &mut Running| {
        choose(on, "播报来源", "自定义脚本")?;
        fill(on, "可执行程序或解释器", "C:/tts.exe")?;
        fill(on, "配置标识（ID）", "my-tts")?;
        let held = on.hold("env");
        on.ui.press("保存并用于播报")?;
        on.leave()?;
        Ok::<_, String>(held)
    };
    let held = save(&mut on)?;
    on.keys_work(false);
    drop(held);
    on.ui.wait_for("text:/^语音配置没有保存：/")?;
    assert_eq!(bound(&on.app.load_config(), VoiceSlot::Tts), VoiceBinding::Disabled);

    on.keys_work(true);
    on.ui.press("role:button[语音与辅助]")?;
    on.ui.wait_for("role:header[语音与辅助]")?;
    drop(save(&mut on)?);
    on.wait_saved("the script speaking", |c| {
        bound(c, VoiceSlot::Tts)
            == VoiceBinding::Profile {
                profile_id: "my-tts".to_owned(),
            }
    });
    Ok(())
}

#[test]
fn trying_a_program_that_is_not_there_says_so() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "自定义脚本")?;
    fill(&mut on, "可执行程序或解释器", "Z:/没有/这里.exe")?;
    fill(&mut on, "配置标识（ID）", "gone")?;
    // It makes sound for nobody to hear: what comes back is only looked at.
    on.ui.press("静音自检")?;
    on.ui.wait_for_within("text:失败", Duration::from_secs(60))?;
    on.ui.wait_for("role:alert")?;
    // Trying it neither saves it nor puts it to use.
    let config = on.app.load_config();
    assert_eq!(bound(&config, VoiceSlot::Tts), VoiceBinding::Disabled);
    on.ui.wait_for("text:未保存草稿")?;
    Ok(())
}

#[test]
fn a_draft_is_not_lost_by_looking_elsewhere() -> Result<(), String> {
    let mut on = voice("");
    choose(&mut on, "播报来源", "自定义 HTTP API")?;
    fill(&mut on, "完整请求地址", DEAD)?;
    tab(&mut on, "视觉识别")?;
    on.ui.wait_for("text:辅助看图")?;
    tab(&mut on, "播报")?;
    on.ui.wait_for("label:完整请求地址")?;
    assert_eq!(on.ui.screen().input_text("label:完整请求地址")?, Some(DEAD));
    fill(&mut on, "JSON 请求体模板", "{")?;
    on.ui.wait_for("text:/JSON 解析错误/")?;
    // Leaving it asks first.
    on.ui.press("新建")?;
    on.ui.wait_for("text:当前草稿还没有保存。")?;
    on.ui.press("放弃修改")?;
    on.ui.wait_for_gone("text:未保存草稿", SOON)?;
    Ok(())
}

#[test]
fn the_microphone_is_not_held_shut_unless_asked() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "输入与唤醒")?;
    on.ui.wait_for("text:全双工直通")?;
    on.ui.press("label:AI 说话期间保持麦克风常开（全双工）")?;
    on.wait_saved("half duplex", |c| {
        c.audio_input.duplex.as_ref().and_then(|d| d.mode) == Some(DuplexMode::Gate)
    });
    on.ui.wait_for("text:半双工封麦")?;
    on.ui.press("label:随时开口打断")?;
    on.wait_saved("no barge-in", |c| {
        c.audio_input.duplex.as_ref().and_then(|d| d.barge_in) == Some(false)
    });
    Ok(())
}

#[test]
fn a_shortcut_to_talk_differs_from_the_others() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "输入与唤醒")?;
    tab(&mut on, "按住说话")?;
    on.wait_saved("push to talk", |c| c.audio_input.mic_mode == Some(MicMode::Ptt));
    // The only simulated platform that gives a view the raw keys.
    on.ui.set_environment("raw keys", |env| env.os = Os::Linux)?;
    on.ui.press("role:button[按住说话快捷键]")?;
    on.ui.wait_for("text:/按下新的组合键/")?;
    on.ui.press_key("alt+t")?;
    on.ui.wait_for("text:与「人工接管」快捷键冲突，请改用其他组合键。")?;
    assert_eq!(on.app.load_config().audio_input.ptt_shortcut, None);
    on.ui.press("role:button[按住说话快捷键]")?;
    on.ui.wait_for("text:/按下新的组合键/")?;
    on.ui.press_key("ctrl+alt+m")?;
    on.wait_saved("the shortcut", |c| {
        c.audio_input.ptt_shortcut.as_deref() == Some("Ctrl+Alt+M")
    });
    on.ui
        .wait_for_gone("text:与「人工接管」快捷键冲突，请改用其他组合键。", SOON)?;
    Ok(())
}

#[test]
fn wake_words_are_added_and_removed() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "输入与唤醒")?;
    // Without a word there is nothing to wake by.
    on.ui.press("label:启用唤醒词")?;
    on.ui.wait_for("text:请至少添加一个唤醒词。")?;
    assert!(!on.app.load_config().control.wake_enabled);
    on.ui.type_text("label:新增唤醒词", "小深")?;
    on.ui.submit("label:新增唤醒词")?;
    on.wait_saved("the word", |c| c.control.wake_words.iter().any(|w| w == "小深"));
    on.ui.press("label:启用唤醒词")?;
    on.wait_saved("waking on", |c| c.control.wake_enabled);
    // Nothing on this computer recognizes speech yet: one of two ways out.
    on.ui.wait_for("text:唤醒词需要本地识别")?;
    on.ui.press("关闭唤醒词")?;
    on.wait_saved("waking off", |c| !c.control.wake_enabled);
    on.ui.wait_for_gone("text:唤醒词需要本地识别", SOON)?;
    on.ui.wait_until("waking to be switched", SOON, |s| {
        s.enabled("label:启用唤醒词") == Ok(true)
    })?;
    on.ui.press("label:启用唤醒词")?;
    on.wait_saved("waking on again", |c| c.control.wake_enabled);
    on.ui.press("换成本地识别")?;
    on.ui.wait_for("text:正在为「识别」选择模型")?;
    on.ui.press("返回原设置")?;
    on.ui.wait_for("text:唤醒词列表")?;
    // The last word takes waking with it.
    on.ui.press("label:移除 小深")?;
    on.wait_saved("no word", |c| {
        c.control.wake_words.is_empty() && !c.control.wake_enabled
    });
    Ok(())
}

#[test]
fn a_service_that_listens_is_added() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "输入与唤醒")?;
    choose(&mut on, "识别来源", "兼容识别服务")?;
    fill(&mut on, "服务地址", DEAD)?;
    on.ui.press("保存并使用")?;
    on.wait_saved("the service listening", |c| {
        let route = c.routing.speech.provider();
        c.providers
            .get(route)
            .is_some_and(|p| p.endpoint.as_deref() == Some(DEAD) && p.model.as_deref() == Some("whisper-1"))
    });
    choose(&mut on, "识别来源", "关闭")?;
    on.wait_saved("nothing listening", |c| {
        c.routing.speech == RoleRoute::Named("disabled".to_owned())
    });
    Ok(())
}

#[test]
fn a_service_that_looks_is_added_and_its_failure_told() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "视觉识别")?;
    assert!(!on.ui.screen().enabled("role:button[测试识别] >> nth=0")?);
    on.ui.press("添加视觉服务")?;
    fill(&mut on, "服务地址", DEAD)?;
    on.ui.press("保存并使用")?;
    on.wait_saved("the service looking", |c| {
        c.assist
            .vision
            .as_ref()
            .and_then(|r| c.providers.get(r.provider()))
            .is_some_and(|p| p.vision == Some(true))
    });
    on.ui.press("role:button[测试识别] >> nth=0")?;
    on.ui.wait_for_within("role:alert", Duration::from_secs(60))?;
    // Every other setting saves all the same.
    on.ui.press("label:图像清晰度与尺寸")?;
    on.ui.press("role:checkbox[默认] >> nth=0")?;
    on.wait_saved("a longest side", |c| {
        c.providers.values().any(|p| p.vision_max_edge == Some(1_600))
    });
    Ok(())
}

#[test]
fn a_service_that_nothing_asks_says_so() -> Result<(), String> {
    let mut config = "[routing]\nbrain = \"main\"\n[assist]\nvision = \"eyes\"\n".to_owned();
    for id in ["main", "eyes"] {
        config.push_str(&format!(
            "[providers.{id}]\nkind = \"openai-compat\"\nendpoint = \"{DEAD}\"\nmodel = \"m\"\nvision = true\n"
        ));
    }
    let mut on = voice(&config);
    tab(&mut on, "视觉识别")?;
    on.ui
        .wait_for_within("text:当前对话模型自己能看图，用不到辅助看图模型。", SOON)?;
    choose(&mut on, "辅助看图", "未配置")?;
    on.ui
        .wait_for_gone("text:当前对话模型自己能看图，用不到辅助看图模型。", SOON)?;
    Ok(())
}

#[test]
fn models_are_searched_and_filtered() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    on.ui.wait_for_within("text:/SenseVoice/ >> nth=0", SOON)?;
    on.ui.type_text("label:搜索模型", "sherpa melo")?;
    on.ui.wait_for_gone("text:/SenseVoice/", SOON)?;
    on.ui.wait_for("text:/MeloTTS/ >> nth=0")?;
    tab(&mut on, "已安装")?;
    on.ui.wait_for("text:当前筛选条件下没有匹配的模型。")?;
    on.ui.press("清空筛选")?;
    on.ui.wait_for_within("text:/SenseVoice/ >> nth=0", SOON)?;
    // Details tell what a download takes before it starts.
    fill(&mut on, "搜索模型", "melo")?;
    on.ui.wait_for_gone("text:/SenseVoice/", SOON)?;
    on.ui.press("label:/MeloTTS.*的详情/ >> nth=0")?;
    on.ui.wait_for("text:本次合计下载")?;
    Ok(())
}

/// There is no such runtime for a Mac.
#[cfg(target_os = "macos")]
#[test]
fn what_this_computer_cannot_run_says_so_beforehand() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    tab(&mut on, "运行时")?;
    on.ui.wait_for_within("text:/没有.*的运行时。$/", SOON)?;
    assert!(!on.ui.screen().enabled("role:button[下载]")?);
    Ok(())
}

#[test]
fn a_place_to_get_models_from_is_kept_and_a_dead_one_told() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    on.ui.press("从链接添加")?;
    on.ui.press("解析远端清单")?;
    on.ui.wait_for("text:/请填写模型地址/")?;
    on.ui.press("新建来源")?;
    fill(&mut on, "来源标识（ID）", "dead")?;
    fill(&mut on, "Base URL", "http://127.0.0.1:9")?;
    fill(&mut on, "默认仓库", "owner/repo")?;
    on.ui.press("保存来源")?;
    on.ui.wait_for("text:已保存来源。")?;
    on.ui.press("解析远端清单")?;
    on.ui.wait_for_within("role:alert", Duration::from_secs(60))?;
    on.ui.press("删除来源")?;
    on.ui.wait_for("text:/^已删除「/")?;
    on.ui.wait_for_gone("role:button[编辑来源]", SOON)?;
    on.ui.press("撤销")?;
    on.ui.wait_for_gone("text:/^已删除「/", SOON)?;
    on.ui.press("label:已存来源")?;
    on.ui.wait_for("role:option[自定义模型源]")?;
    Ok(())
}

/// A place with one repository of two files, which it lists once and never again.
fn answers_once() -> String {
    const LISTED: &str = concat!(
        r#"{"sha":"abc","siblings":[{"rfilename":"model.onnx","size":9},"#,
        r#"{"rfilename":"tokens.txt","size":1}]}"#
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut waiting = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if waiting.is_empty() {
                let head = BufReader::new(stream.try_clone().unwrap()).lines();
                assert!(head.map_while(Result::ok).any(|line| line.is_empty()));
                let length = LISTED.len();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: \
                     close\r\n\r\n{LISTED}"
                )
                .unwrap();
            }
            waiting.push(stream);
        }
    });
    format!("http://{address}")
}

#[test]
fn another_address_ends_the_look_at_the_one_before() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    on.ui.press("从链接添加")?;
    on.ui.press("新建来源")?;
    fill(&mut on, "来源标识（ID）", "lan")?;
    fill(&mut on, "Base URL", &answers_once())?;
    fill(&mut on, "默认仓库", "owner/repo")?;
    on.ui.press("保存来源")?;
    on.ui.wait_for("text:已保存来源。")?;
    on.ui.press("解析远端清单")?;
    on.ui.wait_for("按所选文件重新解析")?;
    on.ui.press("按所选文件重新解析")?;
    on.ui.wait_for("正在解析…")?;
    fill(&mut on, "修订或分支", "v2")?;
    on.ui.wait_for("解析远端清单")?;
    on.ui.wait_until("it can be asked again", SOON, |s| s.enabled("label:解析远端清单") == Ok(true))?;
    assert!(!on.ui.screen().shows("按所选文件重新解析"));
    Ok(())
}

/// A file on this computer that takes its time to come. The address of it.
fn slow_file() -> String {
    const SIZE: usize = 8 << 20;
    fn answer(mut stream: TcpStream) -> std::io::Result<()> {
        let mut lines = BufReader::new(stream.try_clone()?).lines();
        let head = lines.next().transpose()?.unwrap_or_default().starts_with("HEAD");
        let mut from = None;
        for line in lines.by_ref() {
            let line = line?.to_ascii_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(range) = line.strip_prefix("range: bytes=") {
                from = range.split('-').next().and_then(|n| n.parse::<usize>().ok());
            }
        }
        let start = from.unwrap_or(0).min(SIZE);
        let (status, range) = match from {
            Some(_) => (
                "206 Partial Content",
                format!("Content-Range: bytes {start}-{}/{SIZE}\r\n", SIZE - 1),
            ),
            None => ("200 OK", String::new()),
        };
        let left = SIZE - start;
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {left}\r\nETag: \"a\"\r\nAccept-Ranges: \
             bytes\r\n{range}Connection: close\r\n\r\n"
        )?;
        if !head {
            for _ in 0..left / 4096 {
                stream.write_all(&[7; 4096])?;
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    format!("http://{address}/one.gguf")
}

#[test]
fn a_download_is_paused_gone_on_with_and_given_up() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    on.ui.press("从链接添加")?;
    fill(&mut on, "模型地址或仓库", &slow_file())?;
    choose(&mut on, "类型提示", "识别")?;
    on.ui.press("解析远端清单")?;
    on.ui.wait_for("role:button[开始下载]")?;
    on.ui.press("开始下载")?;
    on.ui.wait_for("role:button[暂停]")?;
    on.ui.press("role:button[暂停]")?;
    on.ui.wait_for("text:/^已暂停 · / >> nth=0")?;
    on.ui.press("role:button[继续]")?;
    on.ui.wait_for("role:button[暂停]")?;
    on.ui.press("role:button[暂停]")?;
    on.ui.wait_for("text:/^已暂停 · / >> nth=0")?;
    // One that stopped is given up all the same.
    on.ui.press("role:button[取消]")?;
    on.ui.wait_for_gone("text:/^下载队列/", SOON)?;
    on.ui.wait_for("role:button[开始下载]")?;
    Ok(())
}

#[test]
fn a_model_on_the_disk_that_is_not_one_is_refused() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "模型下载")?;
    on.ui.press("导入本地")?;
    assert!(!on.ui.screen().enabled("role:button[确认导入]")?);
    fill(&mut on, "模型文件或目录", "Z:/没有/这里")?;
    on.ui.press("确认导入")?;
    on.ui.wait_for("role:alert")?;
    on.ui.press("label:关闭导入本地")?;
    on.ui.press("清理缓存")?;
    on.ui.wait_for("text:没有可清理的内容。")?;
    Ok(())
}

#[test]
fn a_model_of_ones_own_is_imported_used_and_removed() -> Result<(), String> {
    let mut on = voice("");
    // What it is shows from its files. It is never loaded here.
    let folder = on.config_path().with_file_name("my-voice");
    std::fs::create_dir_all(&folder).unwrap();
    for file in ["model.onnx", "tokens.txt", "lexicon.txt"] {
        std::fs::write(folder.join(file), file).unwrap();
    }
    tab(&mut on, "模型下载")?;
    on.ui.press("导入本地")?;
    fill(&mut on, "模型文件或目录", &folder.to_string_lossy())?;
    fill(&mut on, "显示名称", "我的声音")?;
    on.ui.press("确认导入")?;
    on.ui.wait_for_within("text:已导入「我的声音」。", SOON)?;
    // It is there without the many others that are not.
    tab(&mut on, "已安装")?;
    on.ui.wait_for("text:本地导入与独立收据")?;
    on.ui.press("用于播报")?;
    on.wait_saved("the model speaking", |c| {
        matches!(bound(c, VoiceSlot::Tts), VoiceBinding::Package { .. })
    });
    on.ui.wait_for("text:「我的声音」已用于播报。")?;

    tab(&mut on, "播报")?;
    on.ui.wait_for("text:当前本地播报模型")?;
    fill(&mut on, "语速", "1.5")?;
    on.ui.submit("label:语速")?;
    on.wait_saved("faster", |c| match bound(c, VoiceSlot::Tts) {
        VoiceBinding::Package { options, .. } => options.get("speed").and_then(|v| v.as_f64()) == Some(1.5),
        _ => false,
    });

    // One in use is stopped first, and its own files are left alone.
    tab(&mut on, "模型下载")?;
    on.ui.press("详情")?;
    on.ui.press("解除登记")?;
    on.ui.wait_for("text:/正在使用这个包/")?;
    on.ui.press("停用并移除")?;
    on.wait_saved("nothing speaking", |c| {
        bound(c, VoiceSlot::Tts) == VoiceBinding::Disabled
    });
    on.ui.wait_for_gone("text:本地导入与独立收据", SOON)?;
    assert!(folder.join("model.onnx").exists());
    Ok(())
}

#[test]
fn a_search_leads_to_what_is_folded_or_on_another_tab() -> Result<(), String> {
    let mut on = voice("");
    for (query, shown) in [
        ("播报等待时间", "label:等待首段可播声音"),
        ("麦克风、按住说话", "text:麦克风输入方式"),
        ("自定义语音脚本", "label:配置标识（ID）"),
        ("语音模型下载", "label:搜索模型"),
        ("辅助看图与识别文字", "text:图像清晰度与尺寸"),
    ] {
        on.ui.clear("label:搜索设置")?;
        on.ui.type_text("label:搜索设置", query)?;
        on.ui.submit("label:搜索设置")?;
        on.ui.wait_for(shown)?;
    }
    Ok(())
}

#[test]
fn a_value_that_is_refused_keeps_no_other_from_saving() -> Result<(), String> {
    let mut on = voice("");
    tab(&mut on, "输入与唤醒")?;
    on.ui.press("label:说完判断与音频编码")?;
    fill(&mut on, "提前识别起点", "700")?;
    on.ui.submit("label:提前识别起点")?;
    on.ui.wait_for("text:/不能晚于最短静默时间/")?;
    tab(&mut on, "持续开启")?;
    on.wait_saved("the microphone open", |c| {
        c.audio_input.mic_mode == Some(MicMode::Continuous) && c.control.early_asr_ms == 250
    });
    Ok(())
}

/// Two texts on each other, or one past the edge of what it is in.
fn misplaced(on: &Running, found: &mut Vec<String>) {
    let nodes = on.ui.screen().layout_nodes();
    let edges = |b: &Bounds<Points>| {
        let (x, y) = (f32::from(b.origin.x), f32::from(b.origin.y));
        (x, y, x + f32::from(b.size.width), y + f32::from(b.size.height))
    };
    let texts: Vec<_> = nodes
        .iter()
        .filter(|n| !n.hidden)
        .filter_map(|n| Some((n, n.text.as_ref()?.text.text.to_string(), edges(&n.bounds))))
        .collect();
    for (i, (node, text, a)) in texts.iter().enumerate() {
        let around = nodes.iter().find(|n| n.id == node.parent && n.scroll.is_none());
        if around.is_some_and(|n| a.2 > edges(&n.bounds).2 + 1.0) {
            found.push(format!("「{text}」 runs out"));
        }
        for (_, other, b) in &texts[i + 1..] {
            if a.2.min(b.2) - a.0.max(b.0) > 2.0 && a.3.min(b.3) - a.1.max(b.1) > 2.0 {
                found.push(format!("「{text}」 is on 「{other}」"));
            }
        }
    }
}

#[test]
fn everything_has_its_place_in_the_smallest_window() -> Result<(), String> {
    let mut on = voice("[control]\nwake_enabled = true\nwake_words = [\"小深\"]\n[audio_input]\nmic_mode = \"ptt\"\n");
    let mut found = Vec::new();
    on.ui.set_viewport(Size::new(px(720.0), px(500.0)))?;
    on.ui.press("label:等待时间")?;
    on.ui.press("label:进度队列、缓冲与容量")?;
    misplaced(&on, &mut found);
    for (source, shown) in [
        ("OpenAI 兼容接口", "text:添加一个服务后生效。"),
        ("本地模型（下载中心）", "text:选择一个模型后生效。"),
        ("自定义脚本", "label:可执行程序或解释器"),
        ("自定义 HTTP API", "label:完整请求地址"),
    ] {
        choose(&mut on, "播报来源", source)?;
        on.ui.wait_for(shown)?;
        misplaced(&on, &mut found);
    }
    tab(&mut on, "输入与唤醒")?;
    choose(&mut on, "识别来源", "兼容识别服务")?;
    on.ui.press("label:说完判断与音频编码")?;
    on.ui.press("label:半双工外放防啸叫参数")?;
    misplaced(&on, &mut found);
    tab(&mut on, "视觉识别")?;
    on.ui.press("添加视觉服务")?;
    on.ui.press("label:图像清晰度与尺寸")?;
    misplaced(&on, &mut found);
    tab(&mut on, "模型下载")?;
    on.ui.press("label:/MeloTTS.*的详情/ >> nth=0")?;
    on.ui.wait_for("text:本次合计下载")?;
    on.ui.press("从链接添加")?;
    on.ui.press("新建来源")?;
    misplaced(&on, &mut found);
    on.ui.press("导入本地")?;
    misplaced(&on, &mut found);
    assert!(found.is_empty(), "{found:#?}");
    Ok(())
}
