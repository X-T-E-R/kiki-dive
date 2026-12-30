//! Form B cross-target and external tool adapters (`cua-targets`).
//!
//! Strictly excluded from Form A (`divekit-bridge --no-default-features` and
//! `kiki-dive-runtime --no-default-features`). Provides:
//! - Thin canonical tool descriptor & runner boundary ([`catalog_export`]) ready
//!   for Wave D to register into the single B1 `DiveToolCatalog`.
//! - Ego Browser Use adapter ([`ego`]) reusing `cua_brain::browser_tools` and
//!   `cua_browser::EgoRunner`.
//! - Android Phone Use adapter ([`phone`]) over official `adb` CLI with safe
//!   `Command::arg` arrays and verified PNG readback.
//! - External MCP Client ([`mcp_client`]) built directly on `rmcp 3.16.0` (stdio
//!   over `WinJobObject`-supervised pipes + Streamable HTTP/SSE) with reference-only
//!   persisted config (`KeyRef`), optional tool allowlists, and immediate revocation.
//! - Remote and isolated seat contract ([`remote`]) with human-takeover /
//!   offline / view-only guards that never silently fall back to the local
//!   primary desktop, plus an optional Windows hidden desktop handle guard.

pub mod catalog_export;
pub mod device_report;
pub mod ego;
pub mod mcp_client;
pub mod mcp_pool;
pub mod phone;
mod program_lookup;
pub mod remote;
pub mod uu_remote;

#[cfg(windows)]
pub mod win_process;

use serde::{Deserialize, Serialize};

pub use catalog_export::{TargetToolDescriptor, TargetToolRunner, validate_tool_name};
pub use cua_brain::key_ref::{KeyRef, SecretValue};
pub use device_report::{
    DeviceProbe, DeviceReadiness, DeviceReport, Probe, SavedDevice, V1BusProbe,
    device_report_from_target_record, device_reports, device_reports_from_snapshot,
    is_wireless_address, phone_record_matches_identity, probe_devices, probe_v1_bus,
    snapshot_adapter_error, strip_phone_prefix,
};
pub use ego::{EGO_RUN_TOOL, EGO_STATUS_TOOL, EgoTargetAdapter};
pub use mcp_client::{
    McpClient, McpClientRegistry, McpRuntimeSecrets, McpServerConfig, McpServerInfo,
    McpServerStatus, McpToolInfo, McpToolNotice, McpToolNoticeKind, McpTransportConfig,
};
pub use mcp_pool::{
    McpConnectionPool, McpConnectionReport, McpConnectionState, McpPoolRequest, McpTransportKind,
};
pub use phone::{
    AndroidDeviceRecord, AndroidPhoneAdapter, PHONE_DEVICES_TOOL, PHONE_KEYEVENT_TOOL,
    PHONE_SCREENSHOT_TOOL, PHONE_SWIPE_TOOL, PHONE_TAP_TOOL, PHONE_TEXT_TOOL, PhoneActionReceipt,
    PhoneRuntimeBridge, PhoneScreenshot, connect_wireless_phone_via_sdk,
    connect_wireless_phone_with_client, discover_adb_path, map_android_error, parse_adb_devices_l,
    probe_adb_devices_via_sdk, validate_android_serial,
};
pub use remote::{
    GuardedRemoteTarget, IsolatedDesktopInfo, IsolatedDesktopSeat, REMOTE_ACTION_TOOL,
    REMOTE_INSPECT_TOOL, REMOTE_OBSERVE_TOOL, RemoteTargetAction, RemoteTargetAdapter,
    parse_remote_action, parse_remote_action_with_target, remote_action_properties,
    remote_tool_descriptors,
};
pub use uu_remote::{
    CUA_PROVIDER_PROTOCOL, CuaProviderHealth, CuaProviderLease, CuaProviderLeaseSummary,
    DEFAULT_BUS_HEALTH_TIMEOUT_MS, DEFAULT_BUS_REQUEST_TIMEOUT_MS, DEFAULT_LEASE_TTL_MS,
    DEFAULT_UUYC_ACTION_TIMEOUT_MS, DEFAULT_UUYC_QUERY_TIMEOUT_MS, REMOTE_TAKEOVER_TOOL,
    REMOTE_TARGETS_TOOL, RemoteDriverError, SystemUuycCliExecutor, UU_PROVIDER_ID, UuActRequest,
    UuBusTargetDimensions, UuBusTargetRecord, UuObserveRequest, UuRemoteBusClient,
    UuRemoteBusTarget, UuRemoteFleetRunner, UuTakeoverRequest, UuTakeoverResponse,
    UuycCliDiscovery, UuycCliExecutor, UuycCommandOutput, UuycDeviceRecord, connect_uuyc_device,
    connect_uuyc_device_with_executor, disconnect_uuyc_device, disconnect_uuyc_device_with_executor,
    discover_default_healthy_providers, discover_healthy_providers, discover_uuyc_cli,
    list_uuyc_devices, list_uuyc_devices_with_executor, map_remote_action_to_bus, now_unix_ms,
    parse_uuyc_json_output,
    resolve_cua_provider_bus_dir, resolve_cua_provider_bus_dir_with_env, scan_provider_leases,
    strip_utf8_bom, validate_loopback_endpoint, validate_uuyc_device_id,
};

/// Logical category of an execution target or external tool provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    LocalDesktop,
    EgoBrowser,
    AndroidPhone,
    RemoteDesktop,
    IsolatedSeat,
    ExternalMcp,
}

/// Authoritative availability and control state of a target device or seat.
///
/// Control requests are permitted ONLY in [`TargetDeviceState::OnlineControllable`].
/// Discovery, transport handshakes, and bare handle creation report
/// [`TargetDeviceState::OnlineObserved`] or [`TargetDeviceState::ConnectedPendingAuth`]
/// rather than claiming verified controllability prematurely.
/// Any non-controllable state produces a structured refusal and NEVER falls back
/// to the local primary desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetDeviceState {
    /// Verified online and explicitly authorized for active control/execution.
    OnlineControllable,
    /// Online/discovered for passive metadata or observation, but not yet
    /// authorized and verified for active input/control.
    OnlineObserved,
    /// Transport connected, awaiting explicit authorization and/or tool verification.
    ConnectedPendingAuth,
    HumanTakeover,
    Unauthorized,
    Offline,
    ViewOnly,
}

impl TargetDeviceState {
    /// Returns `true` only when active input/control operations may proceed.
    pub const fn is_controllable(self) -> bool {
        matches!(self, Self::OnlineControllable)
    }

    /// Returns `true` when passive observation/inspection is permitted.
    pub const fn is_observable(self) -> bool {
        matches!(
            self,
            Self::OnlineControllable
                | Self::OnlineObserved
                | Self::HumanTakeover
                | Self::ViewOnly
        )
    }

    /// Enforces that `target_id` is currently controllable, returning a
    /// structured refusal error without local-desktop fallback otherwise.
    pub fn ensure_controllable(self, target_id: &str) -> Result<(), TargetError> {
        match self {
            Self::OnlineControllable => Ok(()),
            Self::OnlineObserved => Err(TargetError::Unauthorized {
                target_id: target_id.to_owned(),
                reason: "target is observed online but not yet authorized and verified for control"
                    .to_owned(),
            }),
            Self::ConnectedPendingAuth => Err(TargetError::Unauthorized {
                target_id: target_id.to_owned(),
                reason: "target transport is connected but awaiting explicit authorization"
                    .to_owned(),
            }),
            Self::HumanTakeover => Err(TargetError::HumanTakeover {
                target_id: target_id.to_owned(),
            }),
            Self::Unauthorized => Err(TargetError::Unauthorized {
                target_id: target_id.to_owned(),
                reason: "target authorization required before control".to_owned(),
            }),
            Self::Offline => Err(TargetError::Offline {
                target_id: target_id.to_owned(),
                reason: "target is offline".to_owned(),
            }),
            Self::ViewOnly => Err(TargetError::ViewOnly {
                target_id: target_id.to_owned(),
            }),
        }
    }

    /// Enforces that `target_id` may be passively observed.
    pub fn ensure_observable(self, target_id: &str) -> Result<(), TargetError> {
        match self {
            Self::OnlineControllable
            | Self::OnlineObserved
            | Self::HumanTakeover
            | Self::ViewOnly => Ok(()),
            Self::ConnectedPendingAuth | Self::Unauthorized => Err(TargetError::Unauthorized {
                target_id: target_id.to_owned(),
                reason: "target authorization required before observation".to_owned(),
            }),
            Self::Offline => Err(TargetError::Offline {
                target_id: target_id.to_owned(),
                reason: "target is offline".to_owned(),
            }),
        }
    }

    /// Derive the legacy Form B [`TargetDeviceState`] view directly from a
    /// canonical [`divekit_devices::TargetRecord`] without maintaining a parallel state machine.
    #[must_use]
    pub fn from_device_record(
        record: &divekit_devices::TargetRecord,
        emergency_latched: bool,
    ) -> Self {
        if emergency_latched || record.control.holder == divekit_devices::ControlHolder::Human {
            return Self::HumanTakeover;
        }
        match record.connection.phase {
            divekit_devices::ConnectionPhase::NeedsAuth => Self::ConnectedPendingAuth,
            divekit_devices::ConnectionPhase::Ready => {
                let can_input = record
                    .caps
                    .usable
                    .iter()
                    .any(|c| matches!(c.as_str(), "input" | "act" | "click"));
                let can_observe = record
                    .caps
                    .usable
                    .iter()
                    .any(|c| matches!(c.as_str(), "observe" | "screenshot"));
                if can_input {
                    Self::OnlineControllable
                } else if can_observe {
                    Self::ViewOnly
                } else {
                    Self::OnlineObserved
                }
            }
            divekit_devices::ConnectionPhase::Connecting
            | divekit_devices::ConnectionPhase::Verifying
            | divekit_devices::ConnectionPhase::Degraded
            | divekit_devices::ConnectionPhase::Ambiguous => Self::OnlineObserved,
            divekit_devices::ConnectionPhase::Detached
            | divekit_devices::ConnectionPhase::Stopped
            | divekit_devices::ConnectionPhase::Lost
            | divekit_devices::ConnectionPhase::Disconnecting => match record.presence {
                divekit_devices::TargetPresence::Online | divekit_devices::TargetPresence::Discovered => {
                    Self::OnlineObserved
                }
                _ => Self::Offline,
            },
        }
    }
}

/// Logical or physical surface bounds of a target device in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Capabilities actually verified and available on a probed target device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetCapabilities {
    #[serde(default)]
    pub observe: bool,
    #[serde(default)]
    pub input: bool,
    #[serde(default)]
    pub screenshot: bool,
    #[serde(default)]
    pub text_input: bool,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub custom_tools: bool,
}

/// Unified metadata and runtime state for a discovered or configured target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDeviceInfo {
    pub id: String,
    pub kind: TargetKind,
    pub label: String,
    pub state: TargetDeviceState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<TargetBounds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub capabilities: TargetCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Structured error surface shared across all Form B cross-target adapters.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    #[error("unicode text input requires scrcpy control channel: {0}")]
    UnsupportedUnicodeText(String),

    #[error("target not found: {target_id}")]
    NotFound { target_id: String },

    #[error("human takeover active on target '{target_id}'; refusing control without local fallback")]
    HumanTakeover { target_id: String },

    #[error("target '{target_id}' is unauthorized: {reason}")]
    Unauthorized { target_id: String, reason: String },

    #[error("target '{target_id}' is offline: {reason}")]
    Offline { target_id: String, reason: String },

    #[error("target '{target_id}' is view-only; refusing mutating action")]
    ViewOnly { target_id: String },

    #[error("MCP server '{server_id}' is disabled")]
    ServerDisabled { server_id: String },

    #[error("MCP server '{server_id}' is disconnected")]
    Disconnected { server_id: String },

    #[error("MCP tool '{tool_name}' on server '{server_id}' is not in the explicit allowlist")]
    ToolNotAllowed {
        server_id: String,
        tool_name: String,
    },

    #[error("operation '{operation}' timed out after {timeout_ms} ms")]
    Timeout { operation: String, timeout_ms: u64 },

    #[error("operation '{operation}' was cancelled")]
    Cancelled { operation: String },

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("transport error: {0}")]
    Transport(String),

    #[error("failed to start '{program}': {reason}")]
    NotStarted {
        program: String,
        /// There is no such program, as opposed to one that does not run.
        missing: bool,
        reason: String,
    },

    #[error("execution failed: {0}")]
    ExecutionFailed(String),
}

impl TargetError {
    /// Stable machine-readable error code for IPC, UI diagnostics, and tool receipts.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::UnsupportedUnicodeText(_) => "unicode_input_requires_scrcpy",
            Self::NotFound { .. } => "target_not_found",
            Self::HumanTakeover { .. } => "human_takeover_active",
            Self::Unauthorized { .. } => "target_unauthorized",
            Self::Offline { .. } => "target_offline",
            Self::ViewOnly { .. } => "target_view_only",
            Self::ServerDisabled { .. } => "mcp_server_disabled",
            Self::Disconnected { .. } => "mcp_server_disconnected",
            Self::ToolNotAllowed { .. } => "mcp_tool_not_allowed",
            Self::Timeout { .. } => "timeout",
            Self::Cancelled { .. } => "cancelled",
            Self::Protocol(_) => "protocol_error",
            Self::Transport(_) => "transport_error",
            Self::NotStarted { .. } => "program_not_started",
            Self::ExecutionFailed(_) => "execution_failed",
        }
    }

    pub(crate) fn not_started(program: impl Into<String>, error: &std::io::Error) -> Self {
        Self::NotStarted {
            program: program.into(),
            missing: error.kind() == std::io::ErrorKind::NotFound,
            reason: error.to_string(),
        }
    }

    /// What went wrong, for the person at the computer: a sentence of its own, with
    /// what the other side said in brackets. [`Display`](std::fmt::Display) is for
    /// models and logs.
    #[must_use]
    pub fn for_people(&self) -> String {
        let (told, said) = match self {
            Self::InvalidArguments(said) => ("填写的内容不对", said),
            Self::UnsupportedUnicodeText(said) => {
                ("当前连接不支持输入中文或特殊字符，需要启用 scrcpy 控制通道", said)
            }
            Self::NotFound { target_id } => ("没有找到", target_id),
            Self::HumanTakeover { .. } => return "有人正在操作它，结束后才能继续。".to_owned(),
            Self::Unauthorized { reason, .. } => ("那边还没有允许控制", reason),
            Self::Offline { reason, .. } => ("没有连上", reason),
            Self::ViewOnly { .. } => return "它只能查看，不能操作。".to_owned(),
            Self::ServerDisabled { .. } => return "这台服务已经关闭。".to_owned(),
            Self::Disconnected { .. } => return "连接已经断开。".to_owned(),
            Self::ToolNotAllowed { tool_name, .. } => ("没有允许使用这个工具", tool_name),
            Self::Timeout { timeout_ms, .. } => {
                return format!("等了 {} 秒没有回应。", timeout_ms.div_ceil(1000));
            }
            Self::Cancelled { .. } => return "已经取消。".to_owned(),
            Self::NotStarted { program, missing: true, .. } => {
                return format!("没有找到程序 {program}，请先安装它，或填写它的完整路径。");
            }
            Self::NotStarted { program, reason, .. } => {
                return format!("程序 {program} 没能启动（{reason}）。");
            }
            Self::Protocol(said) => ("没有正常回应", said),
            Self::Transport(said) => ("连接失败", said),
            Self::ExecutionFailed(said) => ("程序返回了错误", said),
        };
        format!("{told}（{}）。", said.trim())
    }

    /// Cross-target refusals and failures NEVER authorize silent fallback to
    /// the local primary desktop.
    pub const fn allows_local_fallback(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn people_are_told_what_to_do_about_a_program_that_is_not_there() {
        let not_there = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(
            TargetError::not_started("npx", &not_there).for_people(),
            "没有找到程序 npx，请先安装它，或填写它的完整路径。"
        );
        let refused = std::io::Error::other("bad image");
        assert_eq!(
            TargetError::not_started("npx", &refused).for_people(),
            "程序 npx 没能启动（bad image）。"
        );
        let slow = TargetError::Timeout {
            operation: "initialize".to_owned(),
            timeout_ms: 30_000,
        };
        assert_eq!(slow.for_people(), "等了 30 秒没有回应。");
    }
}
