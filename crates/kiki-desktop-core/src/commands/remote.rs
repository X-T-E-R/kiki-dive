//! Other devices the assistant can work on.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use cua_targets::{AndroidPhoneAdapter, DeviceProbe, DeviceReport, Probe, TargetError};
use deskdive::config::TargetsSettings;
use rust_cua::{capability_report::device_reports, redact::redact_text};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::{DesktopAppState, MonitorTargetDto, list_monitors};

/// Asked for the first time, `adb` starts a server of its own before it answers.
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossTargetsProbeDto {
    /// The Ego browser, which the assistant drives through its command line.
    pub ego_available: bool,
    pub ego_cli_version: Option<String>,
    /// Why it is not available.
    pub ego_detail: Option<String>,
    /// Every saved device, then those found that nobody saved yet.
    pub devices: Vec<DeviceReport>,
    /// Why phones could not be looked for. Without it, no phone in `devices`
    /// means that there is none.
    pub android_error: Option<String>,
    pub uu_remote: UuRemoteProbeDto,
}

/// What remote computers come through. The computers are among the devices.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuRemoteProbeDto {
    /// A remote desktop program on this computer offers its sessions.
    pub bus_connected: bool,
    pub provider_name: Option<String>,
    /// The UU client can be told to connect to its paired computers.
    pub cli_available: bool,
    /// Why its computers could not be listed.
    pub devices_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveDevicesProbeDto {
    pub monitors: Vec<MonitorTargetDto>,
    /// Why `monitors` is empty although there may be some.
    pub monitors_error: Option<String>,
    pub cross_targets: CrossTargetsProbeDto,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuDeviceActionReceipt {
    pub ok: bool,
    pub device_id: String,
    pub action: String,
    pub detail: String,
}

/// Looks for the browser, phones and remote computers. Takes seconds.
///
/// # Errors
/// The configuration, which holds the saved devices, cannot be read.
pub async fn probe_cross_targets(state: &DesktopAppState) -> Result<CrossTargetsProbeDto, String> {
    Ok(probe_targets(&state.readable_config()?.targets).await)
}

/// [`probe_cross_targets`] and the monitors of this computer.
///
/// # Errors
/// As [`probe_cross_targets`].
pub async fn probe_live_devices(state: &DesktopAppState) -> Result<LiveDevicesProbeDto, String> {
    let (monitors, cross_targets) = tokio::join!(list_monitors(state), probe_cross_targets(state));
    Ok(live_devices(monitors, cross_targets?))
}

fn live_devices(
    monitors: Result<Vec<MonitorTargetDto>, String>,
    cross_targets: CrossTargetsProbeDto,
) -> LiveDevicesProbeDto {
    let (monitors, monitors_error) = match monitors {
        Ok(monitors) => (monitors, None),
        Err(err) => (Vec::new(), Some(err)),
    };
    LiveDevicesProbeDto {
        monitors,
        monitors_error,
        cross_targets,
    }
}

pub(super) async fn probe_targets(targets: &TargetsSettings) -> CrossTargetsProbeDto {
    let bus_dir = cua_targets::resolve_cua_provider_bus_dir();
    let (browser, found, uu_remote) = tokio::join!(
        probe_browser(),
        device_reports(targets, PROBE_TIMEOUT),
        probe_uu_remote_from_dir(bus_dir.as_deref())
    );
    let (ego_available, ego_cli_version, ego_detail) = match browser {
        Ok(version) => (true, version, None),
        Err(reason) => (false, None, Some(reason)),
    };
    CrossTargetsProbeDto {
        ego_available,
        ego_cli_version,
        ego_detail,
        devices: found.devices,
        android_error: found.phones_error,
        uu_remote: UuRemoteProbeDto {
            devices_error: found.paired_computers_error,
            ..uu_remote
        },
    }
}

async fn probe_uu_remote_from_dir(bus_dir: Option<&Path>) -> UuRemoteProbeDto {
    let providers = match bus_dir {
        Some(dir) => cua_targets::discover_healthy_providers(dir, PROBE_TIMEOUT, CancellationToken::new()).await,
        None => Vec::new(),
    };
    let primary = providers
        .iter()
        .find(|provider| provider.lease().provider_id == cua_targets::UU_PROVIDER_ID)
        .or(providers.first());
    let cli = tokio::task::spawn_blocking(|| cua_targets::discover_uuyc_cli(None, None)).await;
    UuRemoteProbeDto {
        bus_connected: primary.is_some(),
        provider_name: primary.map(|provider| provider.lease().display_name.clone()),
        cli_available: cli.is_ok_and(|cli| cli.available),
        devices_error: None,
    }
}

/// The browser's version if it says one, or why it cannot be used.
async fn probe_browser() -> Result<Option<String>, String> {
    let adapter = cua_targets::EgoTargetAdapter::discover().ok_or("未检测到可用浏览器工具。")?;
    let status = tokio::time::timeout(PROBE_TIMEOUT, adapter.probe_status(CancellationToken::new()))
        .await
        .map_err(|_| "检测浏览器工具超时。")?;
    let said = |text: Option<String>| {
        text.map(|text| redact_text(text.trim()))
            .filter(|text| !text.is_empty())
    };
    if status.available {
        Ok(said(status.cli_version))
    } else {
        Err(said(status.error).unwrap_or_else(|| "浏览器工具没有响应。".to_owned()))
    }
}

const NO_ADB: &str = "没有找到 adb，请先安装 Android 平台工具。";

/// Connects a phone over the network. `address` is `host:port`. Saving the
/// phone is a change of the settings like any other.
///
/// `Ok` means `adb` knows the phone now; whether the assistant can use it is
/// the report's `readiness`.
pub async fn connect_wireless_phone(address: &str) -> Result<DeviceReport, String> {
    let address = address.trim();
    if !cua_targets::is_wireless_address(address) {
        return Err(NOT_AN_ADDRESS.to_owned());
    }
    let adapter = AndroidPhoneAdapter::discover().ok_or(NO_ADB)?;
    let connected = adapter.connect_wireless(address, CancellationToken::new()).await;
    let phone = connected.map_err(|err| wireless_failure(&err))?;
    let probe = DeviceProbe {
        phones: Probe::Found(vec![phone]),
        remote_sessions: Vec::new(),
        paired_computers: Probe::Missing,
    };
    let report = cua_targets::device_reports(&[], &probe).pop();
    report.ok_or_else(|| "手机没有连上。".to_owned())
}

const NOT_AN_ADDRESS: &str = "请填手机无线调试里显示的 IP 地址和端口，例如 192.168.1.20:5555。";

fn wireless_failure(err: &TargetError) -> String {
    match err {
        TargetError::InvalidArguments(_) => NOT_AN_ADDRESS.to_owned(),
        TargetError::Offline { reason, .. } => format!("{NO_ANSWER}（{}）。", redact_text(reason)),
        TargetError::Timeout { .. } => format!("{NO_ANSWER}。"),
        err => failed("连接手机", err),
    }
}

const NO_ANSWER: &str = "手机没有连上，请确认它与电脑在同一网络并已打开无线调试";

/// What a program printed may be in `err`.
fn failed(what: &str, err: &TargetError) -> String {
    format!("{what}失败：{}", redact_text(&err.for_people()))
}

/// The UU client's command line, and `device_id` as it takes it.
async fn uu_client(device_id: &str) -> Result<(PathBuf, String), String> {
    let safe_id = cua_targets::validate_uuyc_device_id(device_id)
        .map_err(|_| "这台电脑的设备标识不能用，请刷新设备后再试。".to_owned())?;
    let cli = tokio::task::spawn_blocking(|| cua_targets::discover_uuyc_cli(None, None)).await;
    let path = cli.ok().and_then(|cli| cli.path);
    let path = path.ok_or("未检测到网易 UU 远程命令行工具（uuyc-cli），请先安装 UU 远程客户端。")?;
    Ok((path, safe_id))
}

const UU_ACTION_TIMEOUT: Duration = Duration::from_millis(cua_targets::DEFAULT_UUYC_ACTION_TIMEOUT_MS);

/// `device_id` is the `address` of a paired computer's [`DeviceReport`].
pub async fn connect_uu_device(device_id: String) -> Result<UuDeviceActionReceipt, String> {
    let (cli, safe_id) = uu_client(&device_id).await?;
    cua_targets::connect_uuyc_device(&cli, &safe_id, UU_ACTION_TIMEOUT, CancellationToken::new())
        .await
        .map_err(|err| failed("连接远程电脑", &err))?;
    Ok(UuDeviceActionReceipt {
        ok: true,
        device_id: safe_id,
        action: "connect".to_owned(),
        detail: "已发起 UU 远程连接。".to_owned(),
    })
}

pub async fn disconnect_uu_device(device_id: String) -> Result<UuDeviceActionReceipt, String> {
    let (cli, safe_id) = uu_client(&device_id).await?;
    let status =
        cua_targets::disconnect_uuyc_device(&cli, &safe_id, UU_ACTION_TIMEOUT, CancellationToken::new())
            .await
            .map_err(|err| failed("断开远程电脑", &err))?;
    uu_disconnect_receipt_from_value(safe_id, status)
}

/// Reports success only when the post-disconnect status readback explicitly
/// confirms the device is no longer connected. A still-connected device or an
/// unavailable status readback stays an error carrying the real state and raw
/// `error` detail, so callers and the UI take the refusal branch instead of
/// claiming the connection was closed.
fn uu_disconnect_receipt_from_value(
    safe_id: String,
    status: serde_json::Value,
) -> Result<UuDeviceActionReceipt, String> {
    let ok = status.get("ok").and_then(serde_json::Value::as_bool);
    let connected = status.get("connected").and_then(serde_json::Value::as_bool);
    let status_unavailable = status
        .get("statusUnavailable")
        .and_then(serde_json::Value::as_bool);
    let raw_error = status
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|detail| !detail.is_empty());

    if ok == Some(true) && connected == Some(false) && status_unavailable == Some(false) {
        return Ok(UuDeviceActionReceipt {
            ok: true,
            device_id: safe_id,
            action: "disconnect".to_owned(),
            detail: "已断开 UU 远程连接。".to_owned(),
        });
    }

    let state = format!(
        "ok={}，connected={}，statusUnavailable={}",
        bool_state_label(ok),
        bool_state_label(connected),
        bool_state_label(status_unavailable),
    );
    let why = match (connected, status_unavailable) {
        (Some(true), _) => "设备在断开后仍处于已连接状态",
        (_, Some(true)) => "断开后状态回读不可用，无法确认设备是否已断开",
        _ => "未确认设备已断开",
    };
    Err(match raw_error {
        Some(detail) => format!("断开 UU 远程连接失败：{why}（{state}）。错误详情：{detail}"),
        None => format!("断开 UU 远程连接失败：{why}（{state}）。"),
    })
}

fn bool_state_label(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "缺失",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uu_device_commands_reject_empty_and_flag_device_ids_without_spawning() {
        assert!(connect_uu_device("".to_owned()).await.is_err());
        assert!(connect_uu_device("--all".to_owned()).await.is_err());
        assert!(disconnect_uu_device("   ".to_owned()).await.is_err());
        assert!(disconnect_uu_device("-f".to_owned()).await.is_err());
        assert!(disconnect_uu_device("dev-1\nrm".to_owned()).await.is_err());
    }

    #[tokio::test]
    async fn an_empty_bus_offers_no_remote_computers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let probe = probe_uu_remote_from_dir(Some(dir.path())).await;
        assert_eq!((probe.bus_connected, probe.provider_name), (false, None));
    }

    #[test]
    fn monitors_that_cannot_be_read_are_not_shown_as_none() {
        let nothing = CrossTargetsProbeDto {
            ego_available: false,
            ego_cli_version: None,
            ego_detail: None,
            devices: Vec::new(),
            android_error: None,
            uu_remote: UuRemoteProbeDto::default(),
        };
        let failed = live_devices(Err("无法读取显示设备列表。".to_owned()), nothing.clone());
        assert_eq!(failed.monitors_error.as_deref(), Some("无法读取显示设备列表。"));
        assert_eq!(live_devices(Ok(Vec::new()), nothing).monitors_error, None);
    }

    #[tokio::test]
    async fn a_phone_that_does_not_connect_is_an_error_in_the_users_words() {
        for address in ["", "192.168.1.20", "192.168.1.20:", ":5555", "-s:5555x"] {
            assert_eq!(connect_wireless_phone(address).await.unwrap_err(), NOT_AN_ADDRESS);
        }
        let refused = wireless_failure(&TargetError::Offline {
            target_id: "android:192.168.1.20:5555".to_owned(),
            reason: "failed to connect to 192.168.1.20:5555".to_owned(),
        });
        assert_eq!(
            refused,
            "手机没有连上，请确认它与电脑在同一网络并已打开无线调试（failed to connect to 192.168.1.20:5555）。"
        );
    }

    struct DisconnectStatusStub {
        status_stdout: &'static str,
        status_exit: i32,
        status_stderr: &'static str,
    }

    impl DisconnectStatusStub {
        fn ok_status(status_stdout: &'static str) -> Self {
            Self {
                status_stdout,
                status_exit: 0,
                status_stderr: "",
            }
        }

        fn failing_status(status_exit: i32, status_stderr: &'static str) -> Self {
            Self {
                status_stdout: "",
                status_exit,
                status_stderr,
            }
        }
    }

    impl cua_targets::UuycCliExecutor for DisconnectStatusStub {
        fn run_uuyc<'a>(
            &'a self,
            _cli_path: &'a Path,
            args: &'a [String],
            _timeout: Duration,
            _cancel: CancellationToken,
        ) -> futures::future::BoxFuture<'a, Result<cua_targets::UuycCommandOutput, TargetError>>
        {
            let (status_code, stdout, stderr) = match args.get(1).map(String::as_str) {
                Some("disconnect") => (
                    0,
                    serde_json::json!({
                        "ok": true,
                        "device_id": args.get(2).cloned().unwrap_or_default(),
                    })
                    .to_string(),
                    String::new(),
                ),
                Some("status") => (
                    self.status_exit,
                    self.status_stdout.to_owned(),
                    self.status_stderr.to_owned(),
                ),
                other => panic!("unexpected uuyc-cli command: {other:?}"),
            };
            Box::pin(async move {
                Ok(cua_targets::UuycCommandOutput {
                    status_code: Some(status_code),
                    stdout,
                    stderr,
                })
            })
        }
    }

    async fn disconnect_value(
        stub: &DisconnectStatusStub,
    ) -> Result<UuDeviceActionReceipt, String> {
        let value = cua_targets::disconnect_uuyc_device_with_executor(
            stub,
            Path::new("uuyc-cli.exe"),
            "dev-900",
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await
        .expect("disconnect status snapshot");
        uu_disconnect_receipt_from_value("dev-900".to_owned(), value)
    }

    #[tokio::test]
    async fn uu_disconnect_receipt_three_state_honesty() {
        // State 1: explicitly disconnected -> Ok with honest completion detail.
        let disconnected = DisconnectStatusStub::ok_status(r#"{"connections":[]}"#);
        let receipt = disconnect_value(&disconnected)
            .await
            .expect("confirmed disconnect must be Ok");
        assert!(receipt.ok);
        assert_eq!(receipt.device_id, "dev-900");
        assert_eq!(receipt.action, "disconnect");
        assert_eq!(receipt.detail, "已断开 UU 远程连接。");

        // State 2: still connected -> Err carrying real state and raw error detail.
        let still_connected = DisconnectStatusStub::ok_status(
            r#"{"connections":[{"deviceId":"dev-900","connected":true}]}"#,
        );
        let err = disconnect_value(&still_connected)
            .await
            .expect_err("still connected must never report success");
        assert!(err.contains("connected=true"), "missing real state: {err}");
        assert!(
            err.contains("statusUnavailable=false"),
            "missing real state: {err}"
        );
        assert!(err.contains("仍处于已连接状态"), "missing reason: {err}");
        assert!(
            err.contains("设备 dev-900 在断开后仍处于已连接状态"),
            "missing raw error detail: {err}"
        );

        // State 3a: status readback unavailable (ok=false payload) -> Err keeps original error.
        let status_failed =
            DisconnectStatusStub::ok_status(r#"{"ok":false,"error":"CLI status offline"}"#);
        let err = disconnect_value(&status_failed)
            .await
            .expect_err("status unavailable must never report success");
        assert!(
            err.contains("statusUnavailable=true"),
            "missing real state: {err}"
        );
        assert!(err.contains("connected=false"), "missing real state: {err}");
        assert!(
            err.contains("CLI status offline"),
            "missing raw error detail: {err}"
        );

        // State 3b: status readback command failed (non-zero exit) -> Err keeps real error.
        let status_exit = DisconnectStatusStub::failing_status(1, "uuyc-cli crashed");
        let err = disconnect_value(&status_exit)
            .await
            .expect_err("status exit failure must never report success");
        assert!(
            err.contains("statusUnavailable=true"),
            "missing real state: {err}"
        );
        assert!(
            err.contains("uuyc-cli crashed"),
            "missing raw error detail: {err}"
        );
    }

    #[test]
    fn uu_disconnect_receipt_rejects_unconfirmed_or_malformed_status() {
        let ok_false = uu_disconnect_receipt_from_value(
            "dev-900".to_owned(),
            serde_json::json!({ "ok": false, "connected": false, "statusUnavailable": false }),
        )
        .expect_err("ok=false must not claim success");
        assert!(ok_false.contains("ok=false"), "unexpected: {ok_false}");

        let missing_fields =
            uu_disconnect_receipt_from_value("dev-900".to_owned(), serde_json::json!({}))
                .expect_err("missing fields must fail closed");
        assert!(
            missing_fields.contains("ok=缺失"),
            "unexpected: {missing_fields}"
        );
    }
}
