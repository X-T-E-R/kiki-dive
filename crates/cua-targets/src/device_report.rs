//! What each saved or detected device can do right now, and why not when it cannot.
//!
//! Saving a device proves nothing about it: readiness comes only from the live probe.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    AndroidDeviceRecord, AndroidPhoneAdapter, TargetCapabilities, TargetDeviceState, TargetKind,
    UuBusTargetRecord, UuycDeviceRecord, discover_healthy_providers, discover_uuyc_cli, list_uuyc_devices,
    resolve_cua_provider_bus_dir,
};

/// A device entry from the user's configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedDevice {
    pub id: String,
    pub kind: TargetKind,
    pub label: String,
    /// ADB serial, `host:port`, remote session id or paired device id.
    pub address: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceReadiness {
    /// The AI has working tools for it.
    Ready,
    /// Online, but a person holds control or has to allow it first.
    NeedsPerson,
    /// The remote window is open on this computer; the AI works it through the local desktop.
    ViaLocalDesktop,
    /// Nothing connects to it now. Connecting may make it usable.
    NotConnected,
    /// Known to be off or out of reach: connecting has to wait for it.
    Offline,
    /// This version has nothing that could control it.
    Unsupported,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceReport {
    /// Configuration key for saved devices, live target id otherwise.
    pub id: String,
    pub kind: TargetKind,
    pub label: String,
    pub saved: bool,
    pub readiness: DeviceReadiness,
    /// Why it is not [`DeviceReadiness::Ready`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the AI can do with it right now.
    pub capabilities: TargetCapabilities,
    /// Address the tools accept, when one is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// Id the UU client connects and disconnects it by. Only computers paired there have
    /// one, saved or not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_id: Option<String>,
    /// A phone reached over the network, which `adb connect` can bring back.
    #[serde(default)]
    pub wireless: bool,
}

/// Outcome of looking for one family of devices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe<T> {
    /// The program that talks to these devices is not installed or not running.
    Missing,
    Failed(String),
    Found(Vec<T>),
}

impl<T> Probe<T> {
    fn found(&self) -> &[T] {
        match self {
            Self::Found(items) => items,
            Self::Missing | Self::Failed(_) => &[],
        }
    }
}

#[derive(Clone, Debug)]
pub struct DeviceProbe {
    pub phones: Probe<AndroidDeviceRecord>,
    /// Remote sessions published on the local provider bus.
    pub remote_sessions: Vec<UuBusTargetRecord>,
    /// Computers paired in the UU client.
    pub paired_computers: Probe<UuycDeviceRecord>,
}

impl DeviceProbe {
    /// Why phones could not be looked for. Without it, no phone means there is none.
    #[must_use]
    pub fn phones_error(&self) -> Option<String> {
        match &self.phones {
            Probe::Missing => Some("没有找到 adb，请先安装 Android 平台工具。".to_owned()),
            Probe::Failed(error) => Some(format!("查找手机失败：{error}")),
            Probe::Found(_) => None,
        }
    }

    /// Why the UU client's computers could not be listed. Not having the client is no error.
    #[must_use]
    pub fn paired_computers_error(&self) -> Option<String> {
        match &self.paired_computers {
            Probe::Failed(error) => Some(format!("读取 UU 远程的设备列表失败：{error}")),
            Probe::Missing | Probe::Found(_) => None,
        }
    }
}

/// Look for phones, remote sessions and paired computers at the same time, giving each
/// `timeout`.
pub async fn probe_devices(timeout: Duration, cancel: CancellationToken) -> DeviceProbe {
    let phones = async {
        let Some(adapter) = AndroidPhoneAdapter::discover() else {
            return Probe::Missing;
        };
        match adapter
            .with_timeout(timeout)
            .discover_devices(cancel.clone())
            .await
        {
            Ok(records) => Probe::Found(records),
            Err(error) => Probe::Failed(error.for_people()),
        }
    };
    let sessions = async {
        let Some(bus_dir) = resolve_cua_provider_bus_dir() else {
            return Vec::new();
        };
        let providers = discover_healthy_providers(&bus_dir, timeout, cancel.clone()).await;
        let listed = futures::future::join_all(providers.iter().map(|client| {
            tokio::time::timeout(timeout, client.list_targets(cancel.clone()))
        }))
        .await;
        listed
            .into_iter()
            .filter_map(|result| result.ok()?.ok())
            .flatten()
            .collect()
    };
    let paired = async {
        let cli = tokio::task::spawn_blocking(|| discover_uuyc_cli(None, None)).await;
        let Some(path) = cli.ok().and_then(|cli| cli.path) else {
            return Probe::Missing;
        };
        match list_uuyc_devices(&path, timeout, cancel.clone()).await {
            Ok(devices) => Probe::Found(devices),
            Err(error) => Probe::Failed(error.for_people()),
        }
    };
    let (phones, remote_sessions, paired_computers) = tokio::join!(phones, sessions, paired);
    DeviceProbe {
        phones,
        remote_sessions,
        paired_computers,
    }
}

fn phone_report(record: &AndroidDeviceRecord) -> DeviceReport {
    let info = record.to_target_device_info(false);
    let online = record.is_adb_online();
    let (readiness, reason) = match record.state {
        _ if online => (DeviceReadiness::Ready, None),
        TargetDeviceState::Unauthorized => (
            DeviceReadiness::NeedsPerson,
            Some("请在手机上允许这台电脑进行 USB 调试。".to_owned()),
        ),
        _ => (
            DeviceReadiness::NotConnected,
            Some("手机已断开，请重新插线或重新连接。".to_owned()),
        ),
    };
    DeviceReport {
        id: info.id,
        kind: TargetKind::AndroidPhone,
        label: info.label,
        saved: false,
        readiness,
        reason,
        capabilities: TargetCapabilities {
            observe: online,
            screenshot: online,
            input: online,
            text_input: online,
            ..TargetCapabilities::default()
        },
        address: Some(record.serial.clone()),
        paired_id: None,
        wireless: is_wireless_address(&record.serial),
    }
}

fn session_report(session: &UuBusTargetRecord) -> DeviceReport {
    let info = session.to_target_device_info();
    let (readiness, reason) = match info.state {
        TargetDeviceState::OnlineControllable => (DeviceReadiness::Ready, None),
        TargetDeviceState::HumanTakeover => (
            DeviceReadiness::NeedsPerson,
            Some("有人正在操作这台电脑，结束接管后 AI 才能继续。".to_owned()),
        ),
        TargetDeviceState::ViewOnly | TargetDeviceState::OnlineObserved => (
            DeviceReadiness::NeedsPerson,
            Some("这台电脑目前只能查看，不能操作。".to_owned()),
        ),
        TargetDeviceState::Unauthorized | TargetDeviceState::ConnectedPendingAuth => (
            DeviceReadiness::NeedsPerson,
            Some("需要先在远程软件里允许控制。".to_owned()),
        ),
        TargetDeviceState::Offline => {
            (DeviceReadiness::NotConnected, Some("远程连接已断开。".to_owned()))
        }
    };
    DeviceReport {
        id: info.id,
        kind: TargetKind::RemoteDesktop,
        label: info.label,
        saved: false,
        readiness,
        reason,
        // The bus publishes clipboard support, but no tool uses it.
        capabilities: TargetCapabilities {
            clipboard: false,
            ..info.capabilities
        },
        address: Some(session.id.clone()),
        paired_id: None,
        wireless: false,
    }
}

fn paired_report(device: &UuycDeviceRecord) -> DeviceReport {
    let (readiness, reason) = if device.connected {
        (
            DeviceReadiness::ViaLocalDesktop,
            "已打开远程窗口，AI 通过操作本机上的这个窗口来使用它。",
        )
    } else if device.online {
        (
            DeviceReadiness::NotConnected,
            "电脑在线但还没有连接，连接后 AI 可以操作它的远程窗口。",
        )
    } else {
        (DeviceReadiness::Offline, "请先打开那台电脑和它的 UU 远程。")
    };
    DeviceReport {
        id: format!("uuyc:{}", device.device_id),
        kind: TargetKind::RemoteDesktop,
        label: device.name.clone(),
        saved: false,
        readiness,
        reason: Some(reason.to_owned()),
        capabilities: TargetCapabilities::default(),
        address: Some(device.device_id.clone()),
        paired_id: Some(device.device_id.clone()),
        wireless: false,
    }
}

fn unavailable(saved: &SavedDevice, readiness: DeviceReadiness, reason: String) -> DeviceReport {
    DeviceReport {
        id: saved.id.clone(),
        kind: saved.kind,
        label: saved.label.clone(),
        saved: true,
        readiness,
        reason: Some(reason),
        capabilities: TargetCapabilities::default(),
        address: saved.address.clone(),
        paired_id: None,
        wireless: saved.kind == TargetKind::AndroidPhone
            && saved.address.as_deref().is_some_and(is_wireless_address),
    }
}

fn missing_phone_reason(saved: &SavedDevice, probe: &DeviceProbe) -> String {
    probe.phones_error().unwrap_or_else(|| {
        if saved.address.as_deref().is_some_and(is_wireless_address) {
            "手机没有连上，请确认它与电脑在同一网络并已打开无线调试。".to_owned()
        } else {
            "没有检测到这台手机，请插上数据线并打开 USB 调试。".to_owned()
        }
    })
}

fn missing_remote_reason(probe: &DeviceProbe) -> String {
    probe.paired_computers_error().unwrap_or_else(|| {
        if probe.paired_computers == Probe::Missing {
            "没有检测到远程连接；目前支持 UU 远程和已接入本机总线的远程会话。".to_owned()
        } else {
            "UU 远程里没有这台电脑，也没有打开的远程会话。".to_owned()
        }
    })
}

/// `host:port`, the form `adb connect` takes.
#[must_use]
pub fn is_wireless_address(address: &str) -> bool {
    address
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0))
}

/// One report per saved device, followed by detected devices nobody saved yet.
#[must_use]
pub fn device_reports(saved: &[SavedDevice], probe: &DeviceProbe) -> Vec<DeviceReport> {
    let mut live: Vec<DeviceReport> = probe
        .phones
        .found()
        .iter()
        .map(phone_report)
        .chain(probe.remote_sessions.iter().map(session_report))
        .chain(probe.paired_computers.found().iter().map(paired_report))
        .collect();
    let mut reports = Vec::with_capacity(saved.len() + live.len());
    for device in saved {
        if device.kind == TargetKind::IsolatedSeat {
            reports.push(unavailable(
                device,
                DeviceReadiness::Unsupported,
                "未支持：这个版本还不能在隔离桌面里执行操作。".to_owned(),
            ));
            continue;
        }
        let matched = live.iter().position(|report| {
            report.kind == device.kind
                && device
                    .address
                    .as_deref()
                    .is_some_and(|address| report.address.as_deref() == Some(address))
        });
        reports.push(match matched {
            Some(index) => DeviceReport {
                id: device.id.clone(),
                label: device.label.clone(),
                saved: true,
                ..live.remove(index)
            },
            None => {
                let reason = if device.kind == TargetKind::AndroidPhone {
                    missing_phone_reason(device, probe)
                } else {
                    missing_remote_reason(probe)
                };
                unavailable(device, DeviceReadiness::NotConnected, reason)
            }
        });
    }
    reports.append(&mut live);
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_adb_devices_l;

    fn saved(id: &str, kind: TargetKind, address: &str) -> SavedDevice {
        SavedDevice {
            id: id.to_owned(),
            kind,
            label: format!("我的 {id}"),
            address: (!address.is_empty()).then(|| address.to_owned()),
        }
    }

    fn session(id: &str, takeover: bool) -> UuBusTargetRecord {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "label": id,
            "online": true,
            "state": "active",
            "takeoverActive": takeover,
            "capabilities": ["screenshot", "click", "type", "key", "clipboard"],
        }))
        .expect("session record")
    }

    fn paired(id: &str, online: bool, connected: bool) -> UuycDeviceRecord {
        UuycDeviceRecord {
            device_id: id.to_owned(),
            name: id.to_owned(),
            online,
            connected,
            os: None,
        }
    }

    #[test]
    fn saving_a_device_does_not_make_it_available() {
        let probe = DeviceProbe {
            phones: Probe::Missing,
            remote_sessions: Vec::new(),
            paired_computers: Probe::Missing,
        };
        let reports = device_reports(
            &[
                saved("phone", TargetKind::AndroidPhone, "192.168.1.9:5555"),
                saved("office", TargetKind::RemoteDesktop, "10.0.0.8"),
                saved("seat", TargetKind::IsolatedSeat, ""),
            ],
            &probe,
        );
        let readiness: Vec<_> = reports.iter().map(|report| report.readiness).collect();
        assert_eq!(
            readiness,
            [
                DeviceReadiness::NotConnected,
                DeviceReadiness::NotConnected,
                DeviceReadiness::Unsupported,
            ]
        );
        for report in &reports {
            assert!(report.saved && report.reason.is_some(), "{report:?}");
            assert_eq!(report.capabilities, TargetCapabilities::default());
        }
        assert!(reports[0].reason.as_deref().unwrap().contains("adb"));
    }

    #[test]
    fn live_devices_report_what_the_tools_can_do() {
        let probe = DeviceProbe {
            phones: Probe::Found(parse_adb_devices_l(
                "List of devices attached\nABC123 device model:Pixel\nXYZ789 unauthorized\n",
            )),
            remote_sessions: vec![session("uu:1", false), session("uu:2", true)],
            paired_computers: Probe::Found(vec![
                paired("pc-1", true, true),
                paired("pc-2", true, false),
                paired("pc-3", false, false),
            ]),
        };
        let reports = device_reports(
            &[saved("my-phone", TargetKind::AndroidPhone, "ABC123")],
            &probe,
        );
        let by_id = |id: &str| reports.iter().find(|report| report.id == id).expect(id);
        assert_eq!(reports.len(), 7);

        let phone = by_id("my-phone");
        assert_eq!((phone.readiness, phone.saved), (DeviceReadiness::Ready, true));
        assert!(phone.capabilities.input && phone.capabilities.screenshot);
        assert_eq!(by_id("android:XYZ789").readiness, DeviceReadiness::NeedsPerson);

        let remote = by_id("uu:1");
        assert_eq!(remote.readiness, DeviceReadiness::Ready);
        assert!(remote.capabilities.input && !remote.capabilities.clipboard);
        assert_eq!(by_id("uu:2").readiness, DeviceReadiness::NeedsPerson);
        assert!(!by_id("uu:2").capabilities.input);

        // Pairing alone never gives the AI remote tools.
        assert_eq!(by_id("uuyc:pc-1").readiness, DeviceReadiness::ViaLocalDesktop);
        assert_eq!(by_id("uuyc:pc-1").capabilities, TargetCapabilities::default());
        assert_eq!(by_id("uuyc:pc-2").readiness, DeviceReadiness::NotConnected);
        assert_eq!(by_id("uuyc:pc-3").readiness, DeviceReadiness::Offline);
    }

    #[test]
    fn a_look_that_failed_is_told_apart_from_finding_nothing() {
        let look = |phones, paired_computers| DeviceProbe {
            phones,
            remote_sessions: Vec::new(),
            paired_computers,
        };
        let failed = look(Probe::Failed("adb exited".into()), Probe::Failed("no answer".into()));
        assert!(device_reports(&[], &failed).is_empty());
        assert_eq!(failed.phones_error().as_deref(), Some("查找手机失败：adb exited"));
        assert_eq!(
            failed.paired_computers_error().as_deref(),
            Some("读取 UU 远程的设备列表失败：no answer")
        );
        let none = look(Probe::Found(Vec::new()), Probe::Missing);
        assert_eq!((none.phones_error(), none.paired_computers_error()), (None, None));
        assert!(look(Probe::Missing, Probe::Missing).phones_error().is_some());
    }

    #[test]
    fn a_paired_computer_keeps_its_id_once_saved() {
        let probe = DeviceProbe {
            phones: Probe::Missing,
            remote_sessions: vec![session("uu:1", false)],
            paired_computers: Probe::Found(vec![
                paired("pc-1", true, false),
                paired("pc-2", true, true),
            ]),
        };
        let reports = device_reports(
            &[
                saved("office", TargetKind::RemoteDesktop, "pc-1"),
                saved("gone", TargetKind::RemoteDesktop, "pc-9"),
            ],
            &probe,
        );
        let ids: Vec<_> = reports
            .iter()
            .map(|report| (report.id.as_str(), report.paired_id.as_deref()))
            .collect();
        assert_eq!(
            ids,
            [
                ("office", Some("pc-1")),
                ("gone", None),
                ("uu:1", None),
                ("uuyc:pc-2", Some("pc-2")),
            ]
        );
    }

    #[test]
    fn only_phones_on_the_network_can_be_connected_again() {
        let probe = DeviceProbe {
            phones: Probe::Found(parse_adb_devices_l(
                "List of devices attached\nABC123 device\n192.168.1.7:5555 offline\n",
            )),
            remote_sessions: Vec::new(),
            paired_computers: Probe::Missing,
        };
        let reports = device_reports(
            &[
                saved("away", TargetKind::AndroidPhone, "192.168.1.9:5555"),
                saved("cable", TargetKind::AndroidPhone, "XYZ789"),
                saved("vnc", TargetKind::RemoteDesktop, "10.0.0.8:5900"),
            ],
            &probe,
        );
        let wireless: Vec<_> = reports.iter().map(|report| report.wireless).collect();
        assert_eq!(wireless, [true, false, false, false, true]);
    }

    #[test]
    fn wireless_addresses_need_a_port() {
        assert!(is_wireless_address("192.168.1.9:5555"));
        assert!(!is_wireless_address("192.168.1.9"));
        assert!(!is_wireless_address("ABC123"));
        assert!(!is_wireless_address("host:0"));
    }
}
