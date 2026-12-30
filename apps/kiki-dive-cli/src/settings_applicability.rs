//! Which saved settings each engine really uses, for the settings page to show.
//!
//! The answer depends on the rest of the configuration, so this reads the whole of it. A
//! setting that is not listed here applies as saved.

use cua_brain::catalog::{ResolvedRoute, Tariff};
use kiki_dive_runtime::config::{
    AppConfig as DeskAppConfig, SkydiveAccessMethod, SkydiveVideoQualityPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::brain_run::{BrainConfig, resolve_chat_media};
use crate::skydive_cli::{SkydiveConnectCliOverrides, SkydiveVideoPlan, resolve_skydive_video};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingsEngine {
    Chat,
    Skydive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Applicability {
    /// Used as saved.
    Applied,
    /// Used, but with the value in [`SettingApplicability::effective`].
    Adjusted,
    /// This engine never reads it in the current configuration.
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SettingApplicability {
    /// Path in `deskdive.toml`, e.g. `skydive.video.fps`.
    pub field: String,
    pub engine: SettingsEngine,
    pub status: Applicability,
    /// For [`Applicability::NotApplicable`] and [`Applicability::Adjusted`]: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The value in use, when it is not simply the saved one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective: Option<Value>,
}

struct Report {
    engine: SettingsEngine,
    entries: Vec<SettingApplicability>,
}

impl Report {
    fn push(
        &mut self,
        field: &str,
        status: Applicability,
        reason: Option<&str>,
        effective: Option<Value>,
    ) {
        self.entries.push(SettingApplicability {
            field: field.to_owned(),
            engine: self.engine,
            status,
            reason: reason.map(str::to_owned),
            effective,
        });
    }

    fn applied(&mut self, field: &str) {
        self.push(field, Applicability::Applied, None, None);
    }

    fn not_used(&mut self, field: &str, reason: &str) {
        self.push(field, Applicability::NotApplicable, Some(reason), None);
    }

    /// `reason: None` means the setting is used.
    fn used_unless(&mut self, field: &str, reason: Option<&str>) {
        match reason {
            None => self.applied(field),
            Some(reason) => self.not_used(field, reason),
        }
    }
}

/// Settings of the built-in service brain, which neither engine goes through.
const SERVICE_BRAIN_FIELDS: [&str; 3] = ["routing.decide", "routing.motor", "routing.verify"];

fn chat(app: &DeskAppConfig) -> Vec<SettingApplicability> {
    let mut report = Report {
        engine: SettingsEngine::Chat,
        entries: Vec::new(),
    };
    let brain = BrainConfig::from_app(app).ok();
    let route = brain.as_ref().and_then(BrainConfig::route);

    report.used_unless(
        "control.max_session_micro_usd",
        match route.map(|route: &ResolvedRoute| route.tariff) {
            None => Some("还没有选好对话模型。"),
            Some(None) => Some("当前对话模型没有价格资料，算不出花费，不会按上限停下。"),
            Some(Some(Tariff::FreeLocal)) => Some("当前对话模型在本机运行，不计费。"),
            Some(Some(_)) => None,
        },
    );
    let sees_screen = brain.as_ref().is_some_and(|brain| {
        brain
            .route()
            .into_iter()
            .chain(&brain.fallback_routes)
            .all(ResolvedRoute::supports_vision)
    });
    report.used_unless(
        "assist.vision",
        if app.assist.vision.is_none() || !sees_screen {
            None
        } else {
            Some("当前对话模型自己能看图，用不到辅助看图模型。")
        },
    );
    report.applied("assist.ocr");
    report.applied("memory.enabled");
    report.applied("memory.profile");
    report.applied("control.verify_roi");
    report.not_used(
        "control.action_block_enabled",
        "通用对话始终把同一画面上确定的动作一次做完。",
    );
    for field in SERVICE_BRAIN_FIELDS {
        report.not_used(field, "通用对话由对话模型自己判断、操作和核对。");
    }
    if let Ok(media) = resolve_chat_media(app, route.map(|route| route.provider_name.as_str())) {
        report.push(
            "media",
            Applicability::Applied,
            None,
            Some(json!({
                "max_edge": media.max_edge,
                "jpeg_quality": media.jpeg_quality,
            })),
        );
    }
    report.entries
}

fn skydive(app: &DeskAppConfig) -> Vec<SettingApplicability> {
    let mut report = Report {
        engine: SettingsEngine::Skydive,
        entries: Vec::new(),
    };
    let settings = &app.skydive;

    report.not_used(
        "control.max_session_micro_usd",
        "SkyDive 的费用由服务端结算，本机拿不到花费。",
    );
    report.not_used("assist.vision", "SkyDive 自己能看画面。");
    report.not_used("assist.ocr", "SkyDive 自己能看画面。");
    report.applied("memory.enabled");
    report.applied("memory.profile");
    report.not_used("control.verify_roi", "SkyDive 连续看画面，不做动作前后的截图对比。");
    report.not_used("control.action_block_enabled", "SkyDive 自己安排连续动作。");
    for field in SERVICE_BRAIN_FIELDS {
        report.not_used(field, "SkyDive 自己判断、操作和核对。");
    }
    for field in ["media", "ui.media_transform.channel_overrides.skydive"] {
        report.not_used(
            field,
            "SkyDive 发送实时视频，不发截图。画面大小和帧率在视频设置里调。",
        );
    }
    report.not_used("a11y", "SkyDive 只看画面，不读取控件结构。");
    report.push(
        "skydive.history_retention_days",
        Applicability::Applied,
        None,
        Some(match settings.history_retention_days {
            0 => json!("unlimited"),
            days => json!(days),
        }),
    );
    report.applied("skydive.save_directory");
    match settings.access_method {
        SkydiveAccessMethod::Relay => report.applied("ui.skydive_gateway.media_mode"),
        SkydiveAccessMethod::LocalOauth => report.push(
            "ui.skydive_gateway.media_mode",
            Applicability::NotApplicable,
            Some("用账号登录时固定直连，登录凭据不会交给中继。"),
            Some(json!("direct")),
        ),
    }

    let SkydiveVideoPlan { video, adjustments } =
        resolve_skydive_video(&settings.video, &SkydiveConnectCliOverrides::default());
    let adjusted = |field: &str| {
        adjustments
            .iter()
            .find(|adjustment| adjustment.field == field)
            .map(|adjustment| adjustment.reason.as_str())
    };
    for (path, field, value) in [
        ("skydive.video.width", "resolution", video.width),
        ("skydive.video.height", "resolution", video.height),
        ("skydive.video.fps", "fps", video.fps),
    ] {
        let reason = adjusted(field);
        let status = match reason {
            Some(_) => Applicability::Adjusted,
            None => Applicability::Applied,
        };
        report.push(path, status, reason, Some(json!(value)));
    }
    report.applied("skydive.video.max_patches");
    report.applied("skydive.video.quality_policy");
    report.used_unless(
        "skydive.video.bitrate_bps",
        (settings.video.quality_policy == SkydiveVideoQualityPolicy::Adaptive)
            .then_some("自适应时按画面大小和帧率自动计算码率。"),
    );
    report.entries
}

/// Every setting that at least one engine ignores, limits or uses only sometimes.
#[must_use]
pub fn settings_applicability(app: &DeskAppConfig) -> Vec<SettingApplicability> {
    let mut entries = chat(app);
    entries.extend(skydive(app));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry<'a>(
        entries: &'a [SettingApplicability],
        engine: SettingsEngine,
        field: &str,
    ) -> &'a SettingApplicability {
        entries
            .iter()
            .find(|entry| entry.engine == engine && entry.field == field)
            .unwrap_or_else(|| panic!("{field}"))
    }

    fn app(toml: &str) -> DeskAppConfig {
        DeskAppConfig::from_toml_str(toml).expect("config")
    }

    #[test]
    fn every_ignored_or_limited_setting_says_why() {
        for entry in settings_applicability(&DeskAppConfig::default()) {
            assert_eq!(
                entry.reason.is_some(),
                entry.status != Applicability::Applied,
                "{entry:?}"
            );
        }
    }

    #[test]
    fn only_settings_that_exist_are_reported() {
        for entry in settings_applicability(&DeskAppConfig::default()) {
            // Nothing reads an unknown key, so only a real one can be wrong.
            let wrong = format!("version = 1\n{} = [[[]]]\n", entry.field);
            let loaded = kiki_dive_runtime::config::load_app_config_lenient_str(&wrong).expect("TOML");
            assert!(!loaded.invalid_fields.is_empty(), "{} is no setting", entry.field);
        }
    }

    #[test]
    fn cost_cap_applies_only_to_models_with_a_known_price() {
        let chat_status = |kind: &str, model: &str, endpoint: &str| {
            let app = app(&format!(
                "version = 1\n[providers.p]\nkind = \"{kind}\"\nmodel = \"{model}\"\nendpoint = \"{endpoint}\"\n[routing]\nbrain = \"p\"\n"
            ));
            let entries = settings_applicability(&app);
            entry(&entries, SettingsEngine::Chat, "control.max_session_micro_usd").clone()
        };
        let priced = chat_status("deepseek", "deepseek-chat", "https://api.deepseek.com");
        assert_eq!(priced.status, Applicability::Applied, "{priced:?}");
        let unpriced = chat_status(
            "openai-compat",
            "some-unlisted-model",
            "https://example.invalid/v1",
        );
        assert_eq!(unpriced.status, Applicability::NotApplicable, "{unpriced:?}");
        assert_eq!(
            entry(
                &settings_applicability(&DeskAppConfig::default()),
                SettingsEngine::Skydive,
                "control.max_session_micro_usd"
            )
            .status,
            Applicability::NotApplicable
        );
    }

    #[test]
    fn skydive_video_reports_what_is_really_sent() {
        let app = app(
            "version = 1\n[routing]\n[skydive.video]\nwidth = 1920\nheight = 1080\nfps = 240\nquality_policy = \"adaptive\"\n",
        );
        let entries = settings_applicability(&app);
        let of = |field: &str| entry(&entries, SettingsEngine::Skydive, field);
        assert_eq!(of("skydive.video.fps").status, Applicability::Adjusted);
        assert_eq!(of("skydive.video.fps").effective, Some(json!(60)));
        assert_eq!(of("skydive.video.width").status, Applicability::Adjusted);
        assert_ne!(of("skydive.video.width").effective, Some(json!(1920)));
        assert_eq!(
            of("skydive.video.bitrate_bps").status,
            Applicability::NotApplicable
        );
        assert_eq!(of("media").status, Applicability::NotApplicable);
        assert_eq!(
            of("ui.skydive_gateway.media_mode").effective,
            Some(json!("direct"))
        );
        assert_eq!(
            of("skydive.history_retention_days").effective,
            Some(json!("unlimited"))
        );
    }
}
