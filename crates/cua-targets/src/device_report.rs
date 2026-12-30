//! What each saved or detected device can do right now, and why not when it cannot.
//!
//! Saving a device proves nothing about it: readiness comes only from the live probe.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::{
    AndroidDeviceRecord, TargetCapabilities, TargetDeviceState, TargetKind, UU_PROVIDER_ID,
    UuBusTargetRecord, UuRemoteBusClient, UuycDeviceRecord, discover_healthy_providers,
    discover_uuyc_cli, list_uuyc_devices, probe_adb_devices_via_sdk, resolve_cua_provider_bus_dir,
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

/// Result of a single concurrent `kiki.cua.provider.v1` bus discovery and target list pass.
#[derive(Clone, Debug, Default)]
pub struct V1BusProbe {
    pub providers: Vec<Arc<UuRemoteBusClient>>,
    pub sessions: Vec<UuBusTargetRecord>,
    pub primary_provider_name: Option<String>,
}

/// Discovers healthy `kiki.cua.provider.v1` providers in `bus_dir` once and lists all their
/// targets concurrently under `timeout`.
pub async fn probe_v1_bus(
    bus_dir: &Path,
    timeout: Duration,
    cancel: CancellationToken,
) -> V1BusProbe {
    let providers = discover_healthy_providers(bus_dir, timeout, cancel.clone()).await;
    let primary_provider_name = providers
        .iter()
        .find(|p| p.lease().provider_id == UU_PROVIDER_ID)
        .or(providers.first())
        .map(|p| p.lease().display_name.clone());
    let listed = futures::future::join_all(providers.iter().map(|client| {
        tokio::time::timeout(timeout, client.list_targets(cancel.clone()))
    }))
    .await;
    let sessions = listed
        .into_iter()
        .filter_map(|result| result.ok()?.ok())
        .flatten()
        .collect();
    V1BusProbe {
        providers,
        sessions,
        primary_provider_name,
    }
}

/// Look for phones, remote sessions and paired computers at the same time, giving each
/// `timeout`.
pub async fn probe_devices(timeout: Duration, cancel: CancellationToken) -> DeviceProbe {
    let phones = async {
        match probe_adb_devices_via_sdk(timeout, cancel.clone()).await {
            None => Probe::Missing,
            Some(Ok(records)) => Probe::Found(records),
            Some(Err(error)) => Probe::Failed(error.for_people()),
        }
    };
    let sessions = async {
        let Some(bus_dir) = resolve_cua_provider_bus_dir() else {
            return Vec::new();
        };
        probe_v1_bus(&bus_dir, timeout, cancel.clone()).await.sessions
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

/// `host:port`, the form `adb connect` takes (delegated to `divekit-devices-android::adb`).
#[must_use]
pub fn is_wireless_address(address: &str) -> bool {
    divekit_devices_android::adb::is_wireless_tcp_address(address)
}

/// Strips a case-insensitive `phone:` or `android:` prefix from a phone key or serial.
#[must_use]
pub fn strip_phone_prefix(value: &str) -> &str {
    for prefix in ["phone:", "android:"] {
        if let Some(head) = value.get(..prefix.len())
            && head.eq_ignore_ascii_case(prefix)
        {
            return &value[prefix.len()..];
        }
    }
    value
}

/// Single authoritative phone identity matcher shared by `device_report` and `surfaces::phone`.
///
/// Matches a `DeviceKind::AndroidPhone` record against any canonical key (`phone:<serial>`),
/// bare serial, alias, `connection.live_ref`, or dual-endpoint entry (`usb:<serial>`,
/// `wireless:<host:port>`, or bare endpoint address).
#[must_use]
pub fn phone_record_matches_identity(
    record: &divekit_devices::TargetRecord,
    target_or_serial: &str,
) -> bool {
    if record.kind != divekit_devices::DeviceKind::AndroidPhone {
        return false;
    }
    let raw = target_or_serial.trim();
    if raw.is_empty() {
        return false;
    }
    let bare = strip_phone_prefix(raw);
    let matches_str = |candidate: &str| {
        let c = candidate.trim();
        let c_bare = strip_phone_prefix(c);
        c == raw || c == bare || c_bare == bare
    };
    matches_str(&record.key)
        || record.aliases.iter().any(|a| matches_str(a))
        || record.connection.live_ref.as_deref().is_some_and(matches_str)
        || record.endpoints.iter().any(|ep| {
            matches_str(&ep.address) || format!("{}:{}", ep.kind, ep.address) == raw
        })
}

/// Projects a single canonical [`divekit_devices::TargetRecord`] into a product [`DeviceReport`].
///
/// Local displays/windows (`DeviceKind::LocalDisplay` / `LocalWindow`) return `None` because
/// cross-target reports cover external phones and remote computers only.
#[must_use]
pub fn device_report_from_target_record(
    record: &divekit_devices::TargetRecord,
    emergency_latched: bool,
) -> Option<DeviceReport> {
    use divekit_devices::{ConnectionPhase, ControlHolder, DeviceKind, TargetPresence};

    let kind = match record.kind {
        DeviceKind::LocalDisplay | DeviceKind::LocalWindow => return None,
        DeviceKind::AndroidPhone => TargetKind::AndroidPhone,
        DeviceKind::UuRemote
        | DeviceKind::PveVm
        | DeviceKind::VncDesktop
        | DeviceKind::V42Desktop => TargetKind::RemoteDesktop,
    };

    let has_cap = |names: &[&str]| {
        record
            .caps
            .usable
            .iter()
            .any(|cap| names.iter().any(|wanted| cap == wanted))
    };
    let mut capabilities = TargetCapabilities {
        observe: has_cap(&["observe", "screenshot"]),
        screenshot: has_cap(&["screenshot", "observe"]),
        input: has_cap(&["input", "act", "click"]),
        text_input: has_cap(&["text_input", "type", "input", "act"]),
        clipboard: has_cap(&["clipboard"]),
        custom_tools: has_cap(&["custom_tools"]),
    };

    let state = TargetDeviceState::from_device_record(record, emergency_latched);
    let (readiness, reason) = if emergency_latched {
        capabilities.input = false;
        capabilities.text_input = false;
        (
            DeviceReadiness::NeedsPerson,
            Some("急停已触发，暂停自动控制。".to_owned()),
        )
    } else if record.control.holder == ControlHolder::Human {
        capabilities.input = false;
        capabilities.text_input = false;
        (
            DeviceReadiness::NeedsPerson,
            Some("有人正在操作这台设备，暂停自动控制。".to_owned()),
        )
    } else {
        match state {
            TargetDeviceState::OnlineControllable => (DeviceReadiness::Ready, None),
            TargetDeviceState::ConnectedPendingAuth | TargetDeviceState::Unauthorized => (
                DeviceReadiness::NeedsPerson,
                record.connection.reason.clone().or_else(|| {
                    Some(if kind == TargetKind::AndroidPhone {
                        "请在手机上允许这台电脑进行 USB 调试。".to_owned()
                    } else {
                        "需要授权后才能控制这台设备。".to_owned()
                    })
                }),
            ),
            TargetDeviceState::ViewOnly => (
                DeviceReadiness::NeedsPerson,
                record
                    .connection
                    .reason
                    .clone()
                    .or_else(|| Some("当前仅可查看画面，暂不能输入操作。".to_owned())),
            ),
            TargetDeviceState::HumanTakeover => {
                capabilities.input = false;
                capabilities.text_input = false;
                (
                    DeviceReadiness::NeedsPerson,
                    Some("有人正在操作这台设备，暂停自动控制。".to_owned()),
                )
            }
            TargetDeviceState::OnlineObserved => {
                if record.connection.phase == ConnectionPhase::Ready {
                    (
                        DeviceReadiness::ViaLocalDesktop,
                        Some("画面已打开，需要借助本机桌面操作。".to_owned()),
                    )
                } else {
                    (
                        DeviceReadiness::NotConnected,
                        record.connection.reason.clone().or_else(|| {
                            Some(if kind == TargetKind::AndroidPhone {
                                "手机已检测到但尚未就绪。".to_owned()
                            } else {
                                "尚未连接这台远程电脑。".to_owned()
                            })
                        }),
                    )
                }
            }
            TargetDeviceState::Offline => {
                capabilities = TargetCapabilities::default();
                let is_offline = record.presence == TargetPresence::Offline;
                (
                    if is_offline {
                        DeviceReadiness::Offline
                    } else {
                        DeviceReadiness::NotConnected
                    },
                    record.connection.reason.clone().or_else(|| {
                        Some(if is_offline {
                            "设备未开机或不在线。".to_owned()
                        } else if kind == TargetKind::AndroidPhone {
                            "手机已断开，请重新插线或重新连接。".to_owned()
                        } else {
                            "尚未连接这台远程电脑。".to_owned()
                        })
                    }),
                )
            }
        }
    };

    let (id, address, paired_id, wireless) = match record.kind {
        DeviceKind::AndroidPhone => {
            let serial = strip_phone_prefix(&record.key).to_owned();
            let wireless_endpoint = record
                .connection
                .live_ref
                .as_deref()
                .filter(|addr| is_wireless_address(addr))
                .or_else(|| {
                    record
                        .endpoints
                        .iter()
                        .map(|ep| ep.address.as_str())
                        .find(|addr| is_wireless_address(addr))
                })
                .map(str::to_owned);
            let has_usb = record
                .endpoints
                .iter()
                .any(|ep| ep.kind.eq_ignore_ascii_case("usb") && !is_wireless_address(&ep.address))
                || record
                    .connection
                    .live_ref
                    .as_deref()
                    .is_some_and(|live| !live.trim().is_empty() && !is_wireless_address(live));
            let wireless = is_wireless_address(&serial) || wireless_endpoint.is_some();
            let addr = if !has_usb {
                wireless_endpoint.unwrap_or_else(|| serial.clone())
            } else {
                serial.clone()
            };
            (format!("android:{serial}"), Some(addr), None, wireless)
        }
        DeviceKind::UuRemote => {
            let paired = record
                .key
                .strip_prefix("uu-device:")
                .map(str::to_owned)
                .or_else(|| {
                    record
                        .aliases
                        .iter()
                        .find_map(|a| a.strip_prefix("uu-device:").map(str::to_owned))
                })
                .or_else(|| {
                    record
                        .endpoints
                        .iter()
                        .find(|ep| ep.kind == "uuyc")
                        .map(|ep| ep.address.clone())
                });
            let addr = paired
                .clone()
                .or_else(|| record.connection.live_ref.clone())
                .or_else(|| Some(record.key.clone()));
            (record.key.clone(), addr, paired, false)
        }
        DeviceKind::PveVm | DeviceKind::VncDesktop | DeviceKind::V42Desktop => {
            let addr = record
                .endpoints
                .first()
                .map(|ep| ep.address.clone())
                .or_else(|| Some(record.key.clone()));
            (record.key.clone(), addr, None, false)
        }
        DeviceKind::LocalDisplay | DeviceKind::LocalWindow => unreachable!(),
    };

    Some(DeviceReport {
        id,
        kind,
        label: if record.label.trim().is_empty() {
            record.key.clone()
        } else {
            record.label.clone()
        },
        saved: record.saved,
        readiness,
        reason,
        capabilities,
        address,
        paired_id,
        wireless,
    })
}

/// Finds the first non-empty adapter error in `snapshot` whose adapter key matches any of `prefixes`.
#[must_use]
pub fn snapshot_adapter_error(
    snapshot: &divekit_devices::SnapshotResponse,
    prefixes: &[&str],
) -> Option<String> {
    snapshot.adapter_errors.iter().find_map(|(k, v)| {
        let lower = k.to_ascii_lowercase();
        if prefixes.iter().any(|p| lower.contains(p)) && !v.trim().is_empty() {
            Some(v.clone())
        } else {
            None
        }
    })
}

/// Projects a [`divekit_devices::SnapshotResponse`] (plus any transitional v1-only provider sessions
/// not already represented by a native record) onto the saved-device list so settings, CLI, and
/// capability reports consume one single source of truth from `divekit-devices`.
#[must_use]
pub fn device_reports_from_snapshot(
    saved: &[SavedDevice],
    snapshot: &divekit_devices::SnapshotResponse,
    extra_v1_sessions: &[UuBusTargetRecord],
) -> Vec<DeviceReport> {
    let mut live_entries: Vec<(DeviceReport, Option<&divekit_devices::TargetRecord>, Vec<String>)> =
        snapshot
            .records
            .iter()
            .filter_map(|rec| {
                let report = device_report_from_target_record(rec, snapshot.emergency_latched)?;
                let mut keys = Vec::with_capacity(rec.aliases.len() + rec.endpoints.len() * 2 + 2);
                keys.push(rec.key.clone());
                keys.extend(rec.aliases.iter().cloned());
                if let Some(ref live_ref) = rec.connection.live_ref {
                    keys.push(live_ref.clone());
                }
                for ep in &rec.endpoints {
                    keys.push(ep.address.clone());
                    keys.push(format!("{}:{}", ep.kind, ep.address));
                }
                Some((report, Some(rec), keys))
            })
            .collect();

    for session in extra_v1_sessions {
        let already_native = live_entries.iter().any(|(report, _, keys)| {
            report.id == session.id
                || report.address.as_deref() == Some(session.id.as_str())
                || keys.iter().any(|k| k == &session.id)
        });
        if !already_native {
            live_entries.push((session_report(session), None, vec![session.id.clone()]));
        }
    }

    let mut reports = Vec::with_capacity(saved.len() + live_entries.len());
    let phone_err = snapshot_adapter_error(snapshot, &["android", "phone", "adb"]);
    let remote_err = snapshot_adapter_error(snapshot, &["uu", "remote", "pve", "vnc"]);

    for device in saved {
        if device.kind == TargetKind::IsolatedSeat {
            reports.push(unavailable(
                device,
                DeviceReadiness::Unsupported,
                "未支持：这个版本还不能在隔离桌面里执行操作。".to_owned(),
            ));
            continue;
        }
        let matched = live_entries.iter().position(|(report, rec_opt, keys)| {
            if report.kind != device.kind {
                return false;
            }
            let Some(addr) = device.address.as_deref() else {
                return false;
            };
            if device.kind == TargetKind::AndroidPhone
                && let Some(rec) = rec_opt
                && phone_record_matches_identity(rec, addr)
            {
                return true;
            }
            report.address.as_deref() == Some(addr)
                || report.paired_id.as_deref() == Some(addr)
                || report.id == addr
                || keys.iter().any(|k| k == addr)
        });
        reports.push(match matched {
            Some(index) => {
                let (report, _, _) = live_entries.remove(index);
                let saved_wireless = device.kind == TargetKind::AndroidPhone
                    && device.address.as_deref().is_some_and(is_wireless_address);
                DeviceReport {
                    id: device.id.clone(),
                    label: device.label.clone(),
                    saved: true,
                    address: device.address.clone().or(report.address),
                    wireless: report.wireless || saved_wireless,
                    ..report
                }
            }
            None => {
                let reason = if device.kind == TargetKind::AndroidPhone {
                    if let Some(err) = &phone_err {
                        format!("查找手机失败：{err}")
                    } else if device
                        .address
                        .as_deref()
                        .is_some_and(is_wireless_address)
                    {
                        "还没有连上这台无线手机，点「连接」重连，或检查手机上的无线调试。".to_owned()
                    } else {
                        "还没有检测到这台手机，请确认数据线已插好并打开 USB 调试。".to_owned()
                    }
                } else if let Some(err) = &remote_err {
                    format!("读取远程设备列表失败：{err}")
                } else {
                    "还没有检测到这台远程电脑，请确认远程会话或客户端已打开。".to_owned()
                };
                unavailable(device, DeviceReadiness::NotConnected, reason)
            }
        });
    }

    reports.extend(live_entries.into_iter().map(|(report, _, _)| report));
    reports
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

    #[test]
    fn dual_endpoint_saved_wireless_phone_merges_into_single_ready_report_and_preserves_wireless() {
        use divekit_devices::{
            CapabilityState, ConnectionPhase, ConnectionState, ControlState, DeviceKind,
            SnapshotFreshness, SnapshotResponse, TargetEndpoint, TargetOrigin, TargetPresence,
            TargetRecord,
        };

        let dual_endpoint_phone = TargetRecord {
            key: "phone:SER1".to_owned(),
            aliases: vec!["SER1".to_owned()],
            kind: DeviceKind::AndroidPhone,
            label: "Pixel 9".to_owned(),
            origin: TargetOrigin::Discovered,
            saved: false,
            endpoints: vec![
                TargetEndpoint {
                    kind: "usb".to_owned(),
                    address: "SER1".to_owned(),
                    ssh_host: None,
                    route_id: None,
                },
                TargetEndpoint {
                    kind: "wireless".to_owned(),
                    address: "192.168.1.50:5555".to_owned(),
                    ssh_host: None,
                    route_id: None,
                },
            ],
            presence: TargetPresence::Online,
            connection: ConnectionState {
                phase: ConnectionPhase::Ready,
                generation: 1,
                live_ref: Some("SER1".to_owned()),
                transport: Some("scrcpy".to_owned()),
                reason: None,
            },
            caps: CapabilityState {
                supported: vec!["observe".into(), "act".into()],
                usable: vec!["observe".into(), "act".into()],
                blocked_by: Default::default(),
            },
            last_verified_at_ms: Some(1),
            stale_since_ms: None,
            geometry: None,
            input_domains: Vec::new(),
            control: ControlState::default(),
            revision: 1,
        };

        // Single-wireless phone whose canonical hardware key differs from its TCP address.
        let single_wireless_phone = TargetRecord {
            key: "phone:SER2".to_owned(),
            aliases: vec!["SER2".to_owned()],
            kind: DeviceKind::AndroidPhone,
            label: "Wireless Phone".to_owned(),
            origin: TargetOrigin::Discovered,
            saved: false,
            endpoints: vec![TargetEndpoint {
                kind: "wireless".to_owned(),
                address: "192.168.1.60:5555".to_owned(),
                ssh_host: None,
                route_id: None,
            }],
            presence: TargetPresence::Online,
            connection: ConnectionState {
                phase: ConnectionPhase::Ready,
                generation: 1,
                live_ref: Some("192.168.1.60:5555".to_owned()),
                transport: Some("scrcpy".to_owned()),
                reason: None,
            },
            caps: CapabilityState {
                supported: vec!["observe".into(), "act".into()],
                usable: vec!["observe".into(), "act".into()],
                blocked_by: Default::default(),
            },
            last_verified_at_ms: Some(1),
            stale_since_ms: None,
            geometry: None,
            input_domains: Vec::new(),
            control: ControlState::default(),
            revision: 1,
        };

        let snap = SnapshotResponse {
            runtime_instance: uuid::Uuid::new_v4(),
            rev: 1,
            selected: None,
            records: vec![dual_endpoint_phone.clone(), single_wireless_phone.clone()],
            freshness: SnapshotFreshness::Fresh,
            emergency_latched: false,
            emergency_epoch: 0,
            adapter_errors: Default::default(),
        };

        // Positive: saved wireless phone + USB-online dual-endpoint record -> ONE merged Ready entry,
        // plus unsaved single-wireless phone retaining wireless=true & TCP address.
        assert!(phone_record_matches_identity(&dual_endpoint_phone, "192.168.1.50:5555"));
        assert!(phone_record_matches_identity(&dual_endpoint_phone, "wireless:192.168.1.50:5555"));
        assert!(phone_record_matches_identity(&dual_endpoint_phone, "usb:SER1"));
        assert!(phone_record_matches_identity(&dual_endpoint_phone, "android:SER1"));

        let merged = device_reports_from_snapshot(
            &[saved("my-phone", TargetKind::AndroidPhone, "192.168.1.50:5555")],
            &snap,
            &[],
        );
        assert_eq!(
            merged.len(),
            2,
            "dual-endpoint saved phone must merge into 1 entry (not split into NotConnected + Ready): {merged:?}"
        );
        let first = &merged[0];
        assert_eq!(first.id, "my-phone");
        assert_eq!(first.label, "我的 my-phone");
        assert!(first.saved);
        assert_eq!(first.readiness, DeviceReadiness::Ready);
        assert_eq!(first.address.as_deref(), Some("192.168.1.50:5555"));
        assert!(first.wireless);

        let second = &merged[1];
        assert_eq!(second.id, "android:SER2");
        assert_eq!(second.readiness, DeviceReadiness::Ready);
        assert_eq!(second.address.as_deref(), Some("192.168.1.60:5555"));
        assert!(second.wireless);

        // Negative: saved wireless phone with no live record -> NotConnected, preserving saved identity.
        let empty_snap = SnapshotResponse {
            records: Vec::new(),
            ..snap
        };
        let offline = device_reports_from_snapshot(
            &[saved("my-phone", TargetKind::AndroidPhone, "192.168.1.50:5555")],
            &empty_snap,
            &[],
        );
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0].id, "my-phone");
        assert!(offline[0].saved && offline[0].wireless);
        assert_eq!(offline[0].readiness, DeviceReadiness::NotConnected);
        assert_eq!(offline[0].address.as_deref(), Some("192.168.1.50:5555"));
    }
}
