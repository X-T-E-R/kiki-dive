//! Which tools the AI really has: device reports, and per-tool support, availability and
//! permission for each engine.

use std::collections::BTreeMap;
use std::time::Duration;

use cua_contract::DesktopDirectCapabilities;
use cua_targets::{
    DeviceProbe, DeviceReadiness, DeviceReport, McpConnectionReport, McpConnectionState, SavedDevice, TargetKind,
};
use deskdive::config::{TargetDeviceKind, TargetsSettings, ToolsSettings};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{redact::redact_text, tool_wiring::engine_permission};

/// Engines with their own `tools.permissions.<engine>` table.
pub const TOOL_ENGINES: [&str; 2] = ["chat", "skydive"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLayer {
    /// Something the AI does on this computer.
    Software,
    /// A device or service that has to be there first.
    Device,
}

/// One entry of `tools.permissions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCapabilityReport {
    /// Permission id, e.g. `window_list`.
    pub id: String,
    pub layer: CapabilityLayer,
    /// `false`: nothing executes it in this version, so its switch has no effect.
    pub supported: bool,
    /// The AI could use it right now if it is allowed to.
    pub available: bool,
    /// Why it is not supported or not available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The effective switch per engine; always `false` when unsupported.
    pub allowed: BTreeMap<String, bool>,
}

/// Live facts the tool report is derived from.
#[derive(Clone, Copy, Debug)]
pub struct ToolCapabilityFacts<'a> {
    /// What the local control service offers; `None` while it is not connected.
    pub desktop: Option<DesktopDirectCapabilities>,
    pub browser_available: bool,
    pub devices: &'a [DeviceReport],
    pub mcp: &'a [McpConnectionReport],
}

fn saved_devices(targets: &TargetsSettings) -> Vec<SavedDevice> {
    targets
        .devices
        .iter()
        .map(|(id, device)| SavedDevice {
            id: id.clone(),
            kind: match device.kind {
                TargetDeviceKind::Android => TargetKind::AndroidPhone,
                TargetDeviceKind::Remote => TargetKind::RemoteDesktop,
                TargetDeviceKind::Isolated => TargetKind::IsolatedSeat,
            },
            label: device.label.clone(),
            address: device
                .resource_id
                .clone()
                .or_else(|| device.serial.clone())
                .map(|address| address.trim().to_owned())
                .filter(|address| !address.is_empty()),
        })
        .collect()
}

/// `host:port` addresses of saved phones.
pub(crate) fn saved_wireless_phones(targets: &TargetsSettings) -> Vec<String> {
    saved_devices(targets)
        .into_iter()
        .filter(|device| device.kind == TargetKind::AndroidPhone)
        .filter_map(|device| device.address)
        .filter(|address| cua_targets::is_wireless_address(address))
        .collect()
}

/// What a look for devices found, and what it could not look for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceSurvey {
    /// Every saved device, then those found that nobody saved yet.
    pub devices: Vec<DeviceReport>,
    /// Why phones could not be looked for. Without it, no phone means there is none.
    pub phones_error: Option<String>,
    /// Why the UU client's computers could not be listed.
    pub paired_computers_error: Option<String>,
}

/// Probe this computer and describe every saved and every detected device.
pub async fn device_reports(targets: &TargetsSettings, timeout: Duration) -> DeviceSurvey {
    let probe = cua_targets::probe_devices(timeout, CancellationToken::new()).await;
    survey(targets, &probe)
}

/// The programs asked may have printed anything, so what they said is redacted.
fn survey(targets: &TargetsSettings, probe: &DeviceProbe) -> DeviceSurvey {
    let redacted = |text: Option<String>| text.map(|text| redact_text(&text));
    let mut devices = cua_targets::device_reports(&saved_devices(targets), probe);
    for device in &mut devices {
        device.reason = redacted(device.reason.take());
    }
    DeviceSurvey {
        devices,
        phones_error: redacted(probe.phones_error()),
        paired_computers_error: redacted(probe.paired_computers_error()),
    }
}

enum Status {
    Unsupported(&'static str),
    Unavailable(String),
    Available,
}

fn devices_status(devices: &[DeviceReport], kind: TargetKind, none: &str) -> Status {
    let mut of_kind = devices.iter().filter(|device| device.kind == kind);
    if of_kind
        .clone()
        .any(|device| device.readiness == DeviceReadiness::Ready)
    {
        return Status::Available;
    }
    let reason = of_kind.find_map(|device| {
        let reason = device.reason.as_deref()?;
        Some(format!("{}：{reason}", device.label))
    });
    Status::Unavailable(reason.unwrap_or_else(|| none.to_owned()))
}

fn mcp_status(servers: &[McpConnectionReport]) -> Status {
    let mut enabled = servers
        .iter()
        .filter(|server| server.state != McpConnectionState::Disabled)
        .peekable();
    if enabled.peek().is_none() {
        return Status::Unavailable("还没有添加或启用 MCP 服务。".to_owned());
    }
    if enabled
        .clone()
        .any(|server| server.state == McpConnectionState::Connected)
    {
        return Status::Available;
    }
    let reason = enabled
        .find_map(|server| {
            let error = server.error.as_deref()?;
            Some(format!("{}：{error}", server.name))
        })
        .unwrap_or_else(|| "还没有连接，开始对话或测试连接时会连上。".to_owned());
    Status::Unavailable(reason)
}

/// Support, availability and permission of every `tools.permissions` entry.
#[must_use]
pub fn tool_capability_reports(
    tools: &ToolsSettings,
    facts: &ToolCapabilityFacts<'_>,
) -> Vec<ToolCapabilityReport> {
    let service = |ready: bool, missing: &str| match facts.desktop {
        None => Status::Unavailable("本机控制服务未连接。".to_owned()),
        Some(_) if ready => Status::Available,
        Some(_) => Status::Unavailable(missing.to_owned()),
    };
    let windows_listed = facts.desktop.is_some_and(|desktop| desktop.list_windows);
    let clipboard = "未支持：AI 还没有读写剪贴板的工具。";
    use CapabilityLayer::{Device, Software};
    [
        ("desktop_input", Software, service(true, "")),
        (
            "window_list",
            Software,
            service(windows_listed, "当前系统不提供窗口列表。"),
        ),
        ("clipboard_read", Software, Status::Unsupported(clipboard)),
        ("clipboard_write", Software, Status::Unsupported(clipboard)),
        ("send_user_message", Software, service(true, "")),
        ("send_artifact", Software, service(true, "")),
        (
            "ego_browser",
            Software,
            if facts.browser_available {
                Status::Available
            } else {
                Status::Unavailable("没有检测到 Ego 浏览器。".to_owned())
            },
        ),
        ("mcp_external_tools", Software, mcp_status(facts.mcp)),
        (
            "android_device",
            Device,
            devices_status(facts.devices, TargetKind::AndroidPhone, "没有检测到手机。"),
        ),
        (
            "remote_desktop",
            Device,
            devices_status(
                facts.devices,
                TargetKind::RemoteDesktop,
                "没有检测到远程电脑。",
            ),
        ),
        (
            "isolated_seat",
            Device,
            Status::Unsupported("未支持：这个版本还不能在隔离桌面里执行操作。"),
        ),
    ]
    .into_iter()
    .map(|(id, layer, status)| {
        let supported = !matches!(status, Status::Unsupported(_));
        let available = matches!(status, Status::Available);
        ToolCapabilityReport {
            id: id.to_owned(),
            layer,
            supported,
            available,
            reason: match status {
                Status::Available => None,
                Status::Unavailable(reason) => Some(reason),
                Status::Unsupported(reason) => Some(reason.to_owned()),
            },
            allowed: TOOL_ENGINES
                .iter()
                .map(|engine| {
                    let allowed = supported && engine_permission(tools, engine, id);
                    ((*engine).to_owned(), allowed)
                })
                .collect(),
        }
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_targets::{DeviceProbe, Probe, parse_adb_devices_l};
    use deskdive::config::TargetDeviceConfig;

    fn phone_settings(address: &str) -> TargetsSettings {
        let mut targets = TargetsSettings::default();
        targets.devices.insert(
            "phone".to_owned(),
            TargetDeviceConfig {
                kind: TargetDeviceKind::Android,
                label: "测试机".to_owned(),
                serial: Some(address.to_owned()),
                provider: None,
                resource_id: None,
                credential_ref: None,
            },
        );
        targets
    }

    fn find<'a>(reports: &'a [ToolCapabilityReport], id: &str) -> &'a ToolCapabilityReport {
        reports.iter().find(|report| report.id == id).expect(id)
    }

    #[test]
    fn switches_without_an_executor_are_reported_as_unsupported() {
        let mut tools = ToolsSettings::default();
        for engine in TOOL_ENGINES {
            let table = tools.permissions.entry(engine.to_owned()).or_default();
            table.insert("clipboard_read".to_owned(), true);
            table.insert("isolated_seat".to_owned(), true);
        }
        let reports = tool_capability_reports(
            &tools,
            &ToolCapabilityFacts {
                desktop: Some(DesktopDirectCapabilities {
                    list_windows: true,
                    ..DesktopDirectCapabilities::default()
                }),
                browser_available: true,
                devices: &[],
                mcp: &[],
            },
        );
        for id in ["clipboard_read", "clipboard_write", "isolated_seat"] {
            let report = find(&reports, id);
            assert!(!report.supported && !report.available, "{report:?}");
            assert!(report.reason.as_deref().is_some_and(|r| r.starts_with("未支持")));
            assert!(report.allowed.values().all(|allowed| !allowed));
        }
        assert!(find(&reports, "window_list").available);
    }

    #[test]
    fn whatever_there_is_may_be_used_until_the_user_switches_it_off() {
        let facts = ToolCapabilityFacts {
            desktop: None,
            browser_available: false,
            devices: &[],
            mcp: &[],
        };
        let mut tools = ToolsSettings::default();
        let supported = |tools: &ToolsSettings| -> Vec<ToolCapabilityReport> {
            let reports = tool_capability_reports(tools, &facts);
            reports.into_iter().filter(|report| report.supported).collect()
        };
        let by_default = supported(&tools);
        assert!(!by_default.is_empty());
        for report in &by_default {
            let engines: Vec<_> = report.allowed.keys().map(String::as_str).collect();
            assert_eq!(engines, TOOL_ENGINES);
            assert!(report.allowed.values().all(|allowed| *allowed), "{report:?}");
        }
        let id = by_default[0].id.clone();
        let chat = tools.permissions.entry("chat".to_owned()).or_default();
        chat.insert(id.clone(), false);
        let reports = supported(&tools);
        let allowed = &find(&reports, &id).allowed;
        assert_eq!((allowed["chat"], allowed["skydive"]), (false, true));
    }

    #[test]
    fn a_failed_look_for_devices_is_reported_without_its_secrets() {
        let secret = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
        let failed = DeviceProbe {
            phones: Probe::Failed(format!("adb: token {secret}")),
            remote_sessions: Vec::new(),
            paired_computers: Probe::Failed(format!("uuyc: token {secret}")),
        };
        let found = survey(&TargetsSettings::default(), &failed);
        assert!(found.devices.is_empty());
        for error in [found.phones_error, found.paired_computers_error] {
            let error = error.expect("says why");
            assert!(error.contains("失败") && !error.contains(secret), "{error}");
        }
        let saved = survey(&phone_settings("ABC123"), &failed).devices;
        assert!(
            saved[0]
                .reason
                .as_deref()
                .is_some_and(|reason| !reason.contains(secret))
        );
    }

    #[test]
    fn a_saved_phone_is_available_only_while_it_is_connected() {
        let targets = phone_settings("192.168.1.9:5555");
        assert_eq!(saved_wireless_phones(&targets), ["192.168.1.9:5555"]);
        let report_for = |listing: &str| {
            let devices = cua_targets::device_reports(
                &saved_devices(&targets),
                &DeviceProbe {
                    phones: Probe::Found(parse_adb_devices_l(listing)),
                    remote_sessions: Vec::new(),
                    paired_computers: Probe::Missing,
                },
            );
            let reports = tool_capability_reports(
                &ToolsSettings::default(),
                &ToolCapabilityFacts {
                    desktop: None,
                    browser_available: false,
                    devices: &devices,
                    mcp: &[],
                },
            );
            find(&reports, "android_device").clone()
        };
        let offline = report_for("List of devices attached\n");
        assert!(offline.supported && !offline.available);
        assert!(offline.reason.is_some_and(|reason| reason.contains("测试机")));
        assert!(report_for("192.168.1.9:5555 device\n").available);
    }
}
