//! Contract error taxonomy shared by RustCUA protocol boundaries.

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Stable wire error codes returned inside `CoreIpcResponse::Error`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpcErrorCode {
    ProtocolMismatch,
    Busy,
    Blocked,
    LeaseInvalid,
    LeaseExpired,
    DomainMismatch,
    InstanceMismatch,
    HolderMismatch,
    InvalidRequest,
    InvalidData,
    NotFound,
    RevisionConflict,
    ControlUnavailable,
    IoError,
    HumanTakeoverActive,
    UipiElevatedWindow,
    BackgroundStrictDenied,
    BrowserBackendUnavailable,
    Unauthorized,
    StaleBinding,
    StalePage,
    RequiresAction,
}

impl IpcErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::Busy => "busy",
            Self::Blocked => "blocked",
            Self::LeaseInvalid => "lease_invalid",
            Self::LeaseExpired => "lease_expired",
            Self::DomainMismatch => "domain_mismatch",
            Self::InstanceMismatch => "instance_mismatch",
            Self::HolderMismatch => "holder_mismatch",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidData => "invalid_data",
            Self::NotFound => "not_found",
            Self::RevisionConflict => "revision_conflict",
            Self::ControlUnavailable => "control_unavailable",
            Self::IoError => "io_error",
            Self::HumanTakeoverActive => "human_takeover_active",
            Self::UipiElevatedWindow => "uipi_elevated_window",
            Self::BackgroundStrictDenied => "background_strict_denied",
            Self::BrowserBackendUnavailable => "browser_backend_unavailable",
            Self::Unauthorized => "unauthorized",
            Self::StaleBinding => "stale_binding",
            Self::StalePage => "stale_page",
            Self::RequiresAction => "requires_action",
        }
    }
}

impl fmt::Display for IpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed contract violation raised before a request reaches the control owner.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ContractError {
    #[error("protocol version mismatch: expected {expected}, got {actual}")]
    ProtocolMismatch { expected: u32, actual: u32 },
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("invalid lease: {0}")]
    InvalidLease(String),
    #[error("invalid data: {0}")]
    InvalidData(String),
    #[error("serialization failed: {0}")]
    Serialization(String),
}

impl ContractError {
    /// Wire error code corresponding to this contract violation.
    pub fn code(&self) -> IpcErrorCode {
        match self {
            Self::ProtocolMismatch { .. } => IpcErrorCode::ProtocolMismatch,
            Self::InvalidRequest(_) => IpcErrorCode::InvalidRequest,
            Self::InvalidLease(_) => IpcErrorCode::LeaseInvalid,
            Self::InvalidData(_) => IpcErrorCode::InvalidData,
            Self::Serialization(_) => IpcErrorCode::InvalidData,
        }
    }
}
