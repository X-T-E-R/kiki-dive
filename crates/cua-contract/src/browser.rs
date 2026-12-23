//! Thin browser execution protocol types (`ego.v1`) shared by `E1` and
//! `crates/cua-browser`.
//!
//! All TaskSpace, Page, snapshot, handOff, and finish lifecycle is delegated to
//! the official `ego-browser nodejs` runtime. This contract carries only
//! capability negotiation, `ego_run` / `ego_status` requests, and execution
//! receipts without platform, async, process, or model dependencies.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::authority::{ClientIdentity, ExecutionEpoch};

/// Capability identifier negotiated over `CoreIpcResponse::Status`.
pub const EGO_CAPABILITY_V1: &str = "ego.v1";

/// Default browser script timeout in milliseconds (120 s).
pub const BROWSER_DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// Minimum allowed browser script timeout in milliseconds (1 s).
pub const BROWSER_MIN_TIMEOUT_MS: u64 = 1_000;

/// Maximum allowed browser script timeout in milliseconds (600 s).
pub const BROWSER_MAX_TIMEOUT_MS: u64 = 600_000;

/// Optional service capabilities advertised in `CoreIpcResponse::Status`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceCapabilities {
    #[serde(default)]
    pub ego_v1: bool,
    #[serde(default)]
    pub desktop_batch: bool,
    #[serde(default)]
    pub observe_view: bool,
}

impl ServiceCapabilities {
    pub const fn is_empty(&self) -> bool {
        !self.ego_v1 && !self.desktop_batch && !self.observe_view
    }
}

/// Top-level browser execution request carried over `CoreIpcRequest::Browser`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserCall {
    pub command_id: Uuid,
    pub caller: ClientIdentity,
    pub epoch: ExecutionEpoch,
    pub request: BrowserRequest,
}

/// Compact Ego browser request: probe CLI status or execute an ESM script via
/// `ego-browser nodejs`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum BrowserRequest {
    Status,
    Run {
        script: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
}

/// Execution receipt returned by `CoreIpcResponse::Browser`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserReceipt {
    pub command_id: Uuid,
    pub epoch: ExecutionEpoch,
    pub ok: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub screenshots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
}
