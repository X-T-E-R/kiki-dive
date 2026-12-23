//! Cross-project synergy platform contracts shared by TUI and SSH/Ops leaves.
//!
//! This module stays strictly terminal-independent and transport-independent:
//! leaves depend on these pure models and traits without importing one another.
#![forbid(unsafe_code)]

pub mod agent_graph;
pub mod bento;
pub mod bridge;
pub mod durable;
pub mod tokens;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Shared synergy envelope schema version.
pub const SYNERGY_SCHEMA_VERSION: u32 = 1;

/// Connection lifecycle state exposed to UI surfaces without transport coupling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ConnectionPhase {
    #[default]
    Disconnected,
    Connecting,
    Handshaking,
    HostKeyPrompt,
    Connected,
    Reconnecting {
        attempt: u32,
        next_retry_ms: u64,
    },
    Failed,
}

/// User decision on a host-key TOFU or mismatch challenge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKeyDecision {
    AcceptOnce,
    TrustAndSave,
    Reject,
}

/// Fail-closed host-key verification prompt envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostKeyChallenge {
    pub host: String,
    pub port: u16,
    pub key_type: String,
    pub fingerprint_sha256: String,
    #[serde(default)]
    pub previous_fingerprint: Option<String>,
    pub is_mismatch: bool,
}

/// Transport-agnostic summary row for a configured remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteHostSummary {
    pub id: String,
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub phase: ConnectionPhase,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub active_sessions: u32,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Deterministic scene checkpoint restored after disconnect or crash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRecoverySnapshot {
    pub schema_version: u32,
    pub workspace_id: String,
    pub page_id: String,
    #[serde(default)]
    pub host_id: Option<String>,
    pub cwd: String,
    pub layout: bento::BentoLayoutSpec,
    #[serde(default)]
    pub pty_ids: Vec<String>,
    #[serde(default)]
    pub headless_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    pub scrollback_tail: BTreeMap<String, String>,
    pub updated_ms: u64,
}

impl SessionRecoverySnapshot {
    pub fn validate(&self) -> Result<(), bento::BentoError> {
        if self.schema_version != SYNERGY_SCHEMA_VERSION {
            return Err(bento::BentoError::SchemaVersion {
                found: self.schema_version,
                expected: SYNERGY_SCHEMA_VERSION,
            });
        }
        self.layout.validate()
    }
}

/// Errors produced by implementations of [`RemoteSessionPort`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RemoteSessionError {
    #[error("remote host `{0}` is not connected")]
    NotConnected(String),
    #[error("host key rejected for `{0}`")]
    HostKeyRejected(String),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("timeout: {0}")]
    Timeout(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
}

/// Abstract port allowing UI views to inspect/control remote sessions and
/// disconnect recovery without depending on any concrete transport module.
pub trait RemoteSessionPort: Send {
    fn phase(&self) -> ConnectionPhase;
    fn hosts(&self) -> Vec<RemoteHostSummary>;
    fn pending_host_key(&self) -> Option<HostKeyChallenge>;
    fn resolve_host_key(
        &mut self,
        challenge: &HostKeyChallenge,
        decision: HostKeyDecision,
    ) -> Result<(), RemoteSessionError>;
    fn connect(&mut self, host_id: &str) -> Result<ConnectionPhase, RemoteSessionError>;
    fn disconnect(&mut self, host_id: &str) -> Result<(), RemoteSessionError>;
    fn retry_now(&mut self, host_id: &str) -> Result<ConnectionPhase, RemoteSessionError>;
    fn capture_recovery(&self) -> Option<SessionRecoverySnapshot>;
    fn resume_from_snapshot(
        &mut self,
        snapshot: &SessionRecoverySnapshot,
    ) -> Result<(), RemoteSessionError>;
}
