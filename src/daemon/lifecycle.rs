pub use divekit_contract::InstanceMetadata;

#[cfg(feature = "byok")]
mod byok_lifecycle {
    use serde::{Deserialize, Serialize};

    use super::InstanceMetadata;
    use crate::{
        config::{HudAnchor, HudStyle, InvalidField, SkinId, UplinkKind},
        control::{ActionPacing, ControlStatus, ExecutionMode},
        daemon::{GrantOwner, JobRef, UplinkCapabilities},
        i18n::Locale,
    };

fn deserialize_locale_compat<'de, D>(deserializer: D) -> Result<Locale, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let tag = String::deserialize(deserializer)?;
    Ok(Locale::from_tag(&tag).unwrap_or(Locale::En))
}

/// One coherent snapshot for the resident session's watch channel.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub revision: u64,
    pub mode: ExecutionMode,
    pub pacing: ActionPacing,
    pub motion_trail: bool,
    pub skin: SkinId,
    #[serde(default, deserialize_with = "deserialize_locale_compat")]
    pub locale: Locale,
    pub hud_anchor: HudAnchor,
    pub hud_style: HudStyle,
    pub muted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettingsPatch {
    pub mode: Option<ExecutionMode>,
    pub pacing: Option<ActionPacing>,
    pub motion_trail: Option<bool>,
    pub skin: Option<SkinId>,
    pub locale: Option<Locale>,
    pub hud_anchor: Option<HudAnchor>,
    pub hud_style: Option<HudStyle>,
    pub muted: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkInfo {
    pub name: String,
    pub kind: UplinkKind,
    pub capabilities: UplinkCapabilities,
    pub active_job: Option<JobRef>,
    pub permission_pending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SteerDelivery {
    Queued,
    Forwarded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteerReceipt {
    pub job_ref: JobRef,
    pub delivery: SteerDelivery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkProgressEntry {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkProgressPage {
    pub job_ref: JobRef,
    pub entries: Vec<UplinkProgressEntry>,
    pub next_cursor: u64,
    pub finished: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleMode {
    #[default]
    Standalone,
    Managed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceOwnerMode {
    #[default]
    Owner,
    Attached,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    #[serde(default)]
    pub lifecycle_mode: LifecycleMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_owner_mode: Option<DeviceOwnerMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative_device_runtime_instance: Option<String>,
    pub session: ControlStatus,
    pub grant_owner: Option<GrantOwner>,
    #[serde(default)]
    pub settings: RuntimeSettings,
    #[serde(default)]
    pub active_route: Option<String>,
    #[serde(default)]
    pub active_jobs: usize,
    #[serde(default)]
    pub permission_pending: bool,
    #[serde(default)]
    pub instance: Option<InstanceMetadata>,
    #[serde(default)]
    pub recording: crate::recording::RecordingStatus,
    #[serde(default)]
    pub watch: crate::daemon::WatchStatus,
    #[serde(default)]
    pub voice_device: crate::audio::VoiceDeviceState,
    /// Entries of the settings file that are broken and run on defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_issues: Vec<InvalidField>,
    /// Set when the settings file cannot be read at all; the values the daemon
    /// started with stay in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
    /// Advertised Operator protocol version when an `OperatorRunner` is mounted.
    /// Remains `Some(1)` for strict v1 client compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_version: Option<u32>,
    /// Supported Operator protocol versions (e.g. `[1, 2]`) when an `OperatorRunner` is mounted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operator_versions: Vec<u32>,
    /// Additive Operator v2 capabilities advertised by this daemon instance.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operator_capabilities: Vec<String>,
    /// Canonical config file path currently owned by this daemon instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_path: Option<String>,
    /// Versioned `divekit-devices` sub-endpoint address hosted by this same owner process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_ipc_endpoint: Option<String>,
    /// Protocol version advertised by the mounted `divekit-devices` sub-endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_protocol_version: Option<u32>,
    /// Capabilities advertised by the mounted `divekit-devices` sub-endpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub device_capabilities: Vec<String>,
    /// Device UUID, which can differ from the resident instance nonce while attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_instance_id: Option<String>,
    /// Host process role serving this resident daemon (e.g. `"desktop_gui"` or `"cli_daemon"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_kind: Option<String>,
    /// Canonical path to the host executable owning this resident daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_exe: Option<String>,
    /// Build version string advertised by the host executable owning this resident daemon.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
}

/// Host identity advertised on [`DaemonStatus`] so callers can identify which
/// executable and host role own the resident IPC endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentityInfo {
    pub host_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_exe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_version: Option<String>,
}

/// Metadata describing a mounted `divekit-devices` sub-endpoint hosted inside the
/// same owner process as [`crate::daemon::DaemonServer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIpcAdvertisedInfo {
    #[serde(default)]
    pub owner_mode: DeviceOwnerMode,
    pub endpoint: String,
    pub protocol_version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub runtime_instance_id: String,
}

/// One setting that a hot apply did not put into force.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigApplyIssue {
    /// Dotted key of the setting or section.
    pub field: String,
    /// Sentence for the user.
    pub reason: String,
}

impl ConfigApplyIssue {
    pub fn new(field: impl Into<String>, reason: impl std::fmt::Display) -> Self {
        Self {
            field: field.into(),
            reason: kiki_dive_contract::sanitize_preserving_whitespace(&reason.to_string(), true),
        }
    }

    /// The setting, as the settings pages call it, and what is wrong with it.
    #[must_use]
    pub fn describe(&self) -> String {
        match self.setting() {
            Some(name) => format!("{name}：{}", self.reason),
            None => self.reason.clone(),
        }
    }

    fn setting(&self) -> Option<&'static str> {
        Some(match self.field.as_str() {
            "routing" => "模型服务",
            "routing.brain" => "对话模型",
            "routing.speech" => "语音识别",
            "routing.decide" => "任务分工 · 判断",
            "routing.motor" => "任务分工 · 操作",
            "routing.verify" => "任务分工 · 核对",
            "control" => "急停与控制",
            "control.execution_mode" => "执行方式",
            "control.pacing" => "操作节奏",
            "control.coexistence" => "人机协同",
            "control.wake_words" => "语音唤醒",
            "control.max_session_micro_usd" => "单次任务费用上限",
            "control.model_timeout_secs" => "单次请求默认超时",
            "control.operator_timeout_ms" => "Operator 默认总时限",
            "control.monitor_id" => "主视图显示器",
            "control.verify_roi" => "结果核对区域",
            "control.action_block_enabled" => "合并执行动作",
            "control.x11_repeat_key_gap_ms" => "重复按键间隔",
            "ui.hotkeys" => "全局快捷键",
            "ui.hotkeys.summon" => "「唤起助手」快捷键",
            "ui.hotkeys.takeover" => "「人工接管」快捷键",
            "ui.hotkeys.estop" => "「急停」快捷键",
            "ui.feedback" => "操作提示",
            "ui.hud_scale" => "屏幕提示缩放",
            "ui.plugins.active_ui_pack" => "外观包",
            "memory" => "本机记忆档",
            "uplinks" => "外部助手",
            "watch" => "屏幕观察",
            "delivery" => "消息播报",
            "delivery.tts.output_device" => "播报设备",
            "audio_input" => "语音输入",
            "audio_input.mic_device" => "麦克风",
            "audio_input.ptt_shortcut" => "「按住说话」快捷键",
            _ => return None,
        })
    }
}

/// Outcome of applying saved settings to a running daemon. Whatever is not
/// listed is in force.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigApplyReport {
    /// Items that could not be applied; the previous state stays in force.
    pub failed: Vec<ConfigApplyIssue>,
    /// Items this process reads only at startup and that changed since.
    pub restart_required: Vec<ConfigApplyIssue>,
}

impl ConfigApplyReport {
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.failed.is_empty() && self.restart_required.is_empty()
    }

    /// Whether `field` is in force now; a refusal is added to `failed`.
    pub(crate) fn record<T, E: std::fmt::Display>(
        &mut self,
        field: &str,
        result: Result<T, E>,
    ) -> bool {
        match result {
            Ok(_) => true,
            Err(error) => {
                self.failed.push(ConfigApplyIssue::new(field, error));
                false
            }
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.failed.extend(other.failed);
        self.restart_required.extend(other.restart_required);
    }

    /// All of `issues` as one sentence for the user.
    #[must_use]
    pub fn sentence(issues: &[ConfigApplyIssue]) -> String {
        issues
            .iter()
            .map(ConfigApplyIssue::describe)
            .collect::<Vec<_>>()
            .join("；")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB_REF: &str = "00000000-0000-0000-0000-000000000001";

    #[test]
    fn lifecycle_protocol_tolerates_unknown_fields() {
        let settings: RuntimeSettings = serde_json::from_str(
            r#"{"revision": 7, "muted": true, "future_field": "tolerated"}"#,
        )
        .expect("runtime settings tolerate unknown fields");
        assert_eq!(settings.revision, 7);
        assert!(settings.muted);

        let patch: RuntimeSettingsPatch = serde_json::from_str(
            r#"{"muted": false, "future_field": "tolerated"}"#,
        )
        .expect("runtime settings patch tolerates unknown fields");
        assert_eq!(patch.muted, Some(false));

        let uplink: UplinkInfo = serde_json::from_str(
            r#"{
                "name": "agent",
                "kind": "acp",
                "capabilities": {},
                "active_job": null,
                "permission_pending": false,
                "future_field": "tolerated"
            }"#,
        )
        .expect("uplink info tolerates unknown fields");
        assert_eq!(uplink.name, "agent");

        let receipt: SteerReceipt = serde_json::from_str(&format!(
            r#"{{"job_ref": "{JOB_REF}", "delivery": "queued", "future_field": "tolerated"}}"#
        ))
        .expect("steer receipt tolerates unknown fields");
        assert_eq!(
            receipt.job_ref,
            JobRef(uuid::Uuid::parse_str(JOB_REF).unwrap())
        );
        assert_eq!(receipt.delivery, SteerDelivery::Queued);

        let entry: UplinkProgressEntry = serde_json::from_str(
            r#"{"seq": 1, "timestamp_ms": 2, "message": "working", "future_field": "tolerated"}"#,
        )
        .expect("progress entry tolerates unknown fields");
        assert_eq!(entry.seq, 1);

        let page: UplinkProgressPage = serde_json::from_str(&format!(
            r#"{{
                "job_ref": "{JOB_REF}",
                "entries": [{{"seq": 1, "timestamp_ms": 2, "message": "working", "future_field": "tolerated"}}],
                "next_cursor": 3,
                "finished": false,
                "future_field": "tolerated"
            }}"#
        ))
        .expect("progress page tolerates unknown fields");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.next_cursor, 3);
        assert!(!page.finished);
    }
}
}

#[cfg(feature = "byok")]
pub use byok_lifecycle::*;
