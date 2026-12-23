//! Read-only SSH fleet discovery (`~/.ssh/config` + `zenterm`-compatible host
//! inventory JSON profiles), per-host reconnect/health aggregation, and
//! `AgentGraphSnapshot` v1 publisher for remote hosts and headless workers.
//!
//! Inherits `#![forbid(unsafe_code)]` from `src/ssh/mod.rs`, never stores or
//! logs credentials/secrets, and never imports TUI modules.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::security::redact_text;
use crate::synergy::agent_graph::{
    AGENT_GRAPH_SCHEMA_VERSION, AgentEdgeDto, AgentEdgeKind, AgentGraphSnapshot, AgentKind,
    AgentNodeDto, AgentRuntimeMode, AgentStatus, INFRA_HOST_NODE_PREFIX, MAX_GRAPH_EDGES,
    MAX_GRAPH_NODES, PartitionOptions, PartitionedAgentGraph, filter_logical_agent_graph,
    partition_agent_graph_with_options,
};
use crate::synergy::{ConnectionPhase, HostKeyChallenge, RemoteHostSummary, RemoteSessionError};

use super::reconnect::{
    HostReconnectMachine, IsolatedReconnectDialer, JitterSource, ReconnectAttemptOutcome,
    ReconnectCoordinator, ReconnectDialer, ReconnectPolicy, ReconnectTarget,
};
use super::transport::{
    RemoteHeadlessLaunch, RemoteSessionTarget, SshInvocationOptions, build_remote_headless_argv,
    build_remote_headless_launch,
};
use super::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SERVER_ALIVE_COUNT_MAX, DEFAULT_SERVER_ALIVE_INTERVAL,
    DEFAULT_SSH_PORT, MAX_PATH_BYTES, ResolvedHost, SshConfig, SshConfigError, expand_tilde,
    load_ssh_config, ssh_word_safe, validate_host, validate_local_path, validate_proxy_jump,
    validate_user,
};

/// Upper bound on hosts tracked inside a single [`RemoteFleet`].
pub const MAX_FLEET_HOSTS: usize = 256;
/// Upper bound on remote headless workers tracked inside a single [`RemoteFleet`].
pub const MAX_FLEET_WORKERS: usize = 512;
/// Maximum byte size accepted for a `zenterm`-compatible host inventory JSON file.
pub const MAX_INVENTORY_BYTES: usize = 1024 * 1024;
/// Maximum character length for a retained host label.
pub const MAX_LABEL_CHARS: usize = 128;
/// Maximum character length for a retained tag.
pub const MAX_TAG_CHARS: usize = 64;
/// Maximum tags retained per host profile.
pub const MAX_HOST_TAGS: usize = 16;
/// Maximum character length for a retained redacted error string.
pub const MAX_ERROR_CHARS: usize = 256;
/// Default local controller node ID used when linking remote headless workers.
pub const DEFAULT_CONTROLLER_ID: &str = "local-controller";
/// Label prefix tagging purely infrastructural `ssh-host:* -> worker` edges so
/// visual partitioning can separate host membership from logical DAG edges.
pub const INFRA_HOST_EDGE_TAG: &str = "infra:host";

/// Errors produced during read-only fleet discovery or bounded registration.
#[derive(Debug, Error)]
pub enum FleetError {
    #[error("host inventory exceeds max size ({len} > {max} bytes)")]
    Oversize { len: usize, max: usize },
    #[error("invalid host profile: {0}")]
    InvalidProfile(String),
    #[error("ssh config error: {0}")]
    Config(#[from] SshConfigError),
    #[error("i/o error reading `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid host inventory JSON: {0}")]
    Json(String),
    #[error("fleet exceeded maximum host count ({0})")]
    HostLimit(usize),
    #[error("fleet exceeded maximum worker count ({0})")]
    WorkerLimit(usize),
}

/// Origin from which a [`HostProfile`] was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSource {
    SshConfig,
    ZentermProfile,
    Manual,
}

/// Secret-free SSH host profile discovered from `~/.ssh/config` or a
/// `zenterm`-compatible host inventory JSON file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostProfile {
    pub host_id: String,
    pub label: String,
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: Option<String>,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Option<String>,
    pub default_cwd: Option<String>,
    pub tags: Vec<String>,
    pub source: HostSource,
    pub resolved: ResolvedHost,
}

impl HostProfile {
    /// Construct a host profile from a resolved `~/.ssh/config` alias.
    pub fn from_resolved(resolved: ResolvedHost, source: HostSource) -> Self {
        let host_id = resolved.alias.clone();
        let label = resolved.alias.clone();
        let alias = resolved.alias.clone();
        let hostname = resolved.hostname.clone();
        let port = resolved.port;
        let user = resolved.user.clone();
        let identity_files = resolved.identity_files.clone();
        let proxy_jump = resolved.proxy_jump.clone();
        let mut safe_resolved = resolved;
        // Agent forwarding stays disabled regardless of profile/config input.
        safe_resolved.forward_agent = false;
        Self {
            host_id,
            label,
            alias,
            hostname,
            port,
            user,
            identity_files,
            proxy_jump,
            default_cwd: None,
            tags: Vec::new(),
            source,
            resolved: safe_resolved,
        }
    }
}

/// Remote headless worker attached to a fleet host and optionally linked to
/// a logical parent/controller agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteWorkerNode {
    pub worker_id: String,
    pub host_id: String,
    pub label: String,
    /// Optional logical parent/controller ID. When `None`, the worker is an
    /// independent agent running on `host_id` and will NOT be collapsed into a
    /// shared DAG cluster with unrelated agents on the same SSH host.
    pub controller_id: Option<String>,
    pub edge_kind: AgentEdgeKind,
    pub cwd: String,
    pub worktree: String,
    pub status: AgentStatus,
    pub summary: String,
    pub heartbeat_ms: u64,
    pub session_ref: Option<String>,
    pub from_sequence: Option<u64>,
}

impl RemoteWorkerNode {
    /// Create a worker node linked to a logical controller via `AgentEdgeKind::Spawn`.
    pub fn spawned(
        worker_id: impl Into<String>,
        host_id: impl Into<String>,
        controller_id: impl Into<String>,
    ) -> Self {
        let worker_id = worker_id.into();
        let label = worker_id.clone();
        let controller = controller_id.into();
        Self {
            worker_id,
            host_id: host_id.into(),
            label,
            controller_id: (!controller.is_empty()).then_some(controller),
            edge_kind: AgentEdgeKind::Spawn,
            cwd: String::new(),
            worktree: "main".to_owned(),
            status: AgentStatus::Running,
            summary: String::new(),
            heartbeat_ms: 0,
            session_ref: None,
            from_sequence: None,
        }
    }

    /// Create an independent remote headless worker running on `host_id` with
    /// no logical parent/controller edge.
    pub fn independent(worker_id: impl Into<String>, host_id: impl Into<String>) -> Self {
        let worker_id = worker_id.into();
        let label = worker_id.clone();
        Self {
            worker_id,
            host_id: host_id.into(),
            label,
            controller_id: None,
            edge_kind: AgentEdgeKind::Spawn,
            cwd: String::new(),
            worktree: "main".to_owned(),
            status: AgentStatus::Running,
            summary: String::new(),
            heartbeat_ms: 0,
            session_ref: None,
            from_sequence: None,
        }
    }

    /// Switch the controller link edge kind (e.g. `AgentEdgeKind::SharedGoal`).
    pub fn with_edge_kind(mut self, kind: AgentEdgeKind) -> Self {
        self.edge_kind = kind;
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = truncate_chars(&label.into(), MAX_LABEL_CHARS);
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = cwd.into();
        self
    }

    pub fn with_status(mut self, status: AgentStatus) -> Self {
        self.status = status;
        self
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = redact_and_truncate(&summary.into(), MAX_ERROR_CHARS);
        self
    }

    pub fn with_heartbeat_ms(mut self, heartbeat_ms: u64) -> Self {
        self.heartbeat_ms = heartbeat_ms;
        self
    }

    pub fn with_session_ref(mut self, session_ref: impl Into<String>) -> Self {
        self.session_ref = Some(session_ref.into());
        self
    }

    pub fn with_from_sequence(mut self, seq: u64) -> Self {
        self.from_sequence = Some(seq);
        self
    }
}

/// Aggregated per-host status combining discovery metadata, RTT, and reconnect state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetHostStatus {
    pub host_id: String,
    pub label: String,
    pub alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub phase: ConnectionPhase,
    pub rtt_ms: Option<u64>,
    pub reconnect_attempt: u32,
    pub missed_probes: u32,
    pub active_sessions: u32,
    pub last_error: Option<String>,
    pub mitm_alert: bool,
    pub source: HostSource,
    pub default_cwd: Option<String>,
    pub tags: Vec<String>,
}

impl FleetHostStatus {
    /// Project onto the transport-agnostic `crate::synergy::RemoteHostSummary`
    /// consumed by `TuiDashboard` without any terminal UI dependency.
    pub fn to_remote_host_summary(&self) -> RemoteHostSummary {
        let alias = if !self.alias.is_empty() {
            self.alias.clone()
        } else {
            self.label.clone()
        };
        let phase = if self.mitm_alert {
            ConnectionPhase::HostKeyPrompt
        } else {
            self.phase
        };
        let last_error = match (&self.last_error, self.mitm_alert) {
            (Some(err), _) => Some(redact_and_truncate(err, MAX_ERROR_CHARS)),
            (None, true) => Some("MITM alert: host key changed or revoked".to_owned()),
            (None, false) => None,
        };
        RemoteHostSummary {
            id: self.host_id.clone(),
            alias,
            host: self.hostname.clone(),
            port: self.port,
            user: self.user.clone(),
            phase,
            latency_ms: self.rtt_ms,
            active_sessions: self.active_sessions,
            last_error,
        }
    }
}

#[derive(Debug, Clone)]
struct FleetHostEntry {
    profile: HostProfile,
    rtt_ms: Option<u64>,
    active_sessions: u32,
    last_error_override: Option<String>,
}

/// Multi-host SSH fleet aggregating discovery, per-host reconnect machines,
/// remote headless workers, dashboard summaries, and `AgentGraphSnapshot` output.
#[derive(Debug)]
pub struct RemoteFleet {
    ssh_config: SshConfig,
    hosts: BTreeMap<String, FleetHostEntry>,
    reconnect: ReconnectCoordinator,
    workers: BTreeMap<String, RemoteWorkerNode>,
    controller_id: String,
}

impl Default for RemoteFleet {
    fn default() -> Self {
        Self::new(SshConfig::default())
    }
}

impl RemoteFleet {
    pub fn new(ssh_config: SshConfig) -> Self {
        Self {
            ssh_config,
            hosts: BTreeMap::new(),
            reconnect: ReconnectCoordinator::new(),
            workers: BTreeMap::new(),
            controller_id: DEFAULT_CONTROLLER_ID.to_owned(),
        }
    }

    pub fn with_controller_id(mut self, controller_id: impl Into<String>) -> Self {
        let id = controller_id.into();
        if !id.is_empty() {
            self.controller_id = id;
        }
        self
    }

    /// Build a fleet read-only from an optional `~/.ssh/config` path and an
    /// optional `zenterm`-compatible host inventory JSON profile.
    pub fn from_discovery(
        ssh_config_path: Option<&Path>,
        profile_path: Option<&Path>,
        now_ms: u64,
    ) -> Result<Self, FleetError> {
        let (config, profiles) = discover_fleet_hosts(ssh_config_path, profile_path)?;
        let mut fleet = Self::new(config);
        for profile in profiles {
            fleet.register_profile(profile, now_ms)?;
        }
        Ok(fleet)
    }

    pub fn ssh_config(&self) -> &SshConfig {
        &self.ssh_config
    }

    pub fn controller_id(&self) -> &str {
        &self.controller_id
    }

    pub fn host_count(&self) -> usize {
        self.hosts.len()
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    pub fn profile(&self, host_id: &str) -> Option<&HostProfile> {
        self.hosts.get(host_id).map(|entry| &entry.profile)
    }

    pub fn host_machine(&self, host_id: &str) -> Option<&HostReconnectMachine> {
        self.reconnect.host(host_id)
    }

    pub fn host_machine_mut(&mut self, host_id: &str) -> Option<&mut HostReconnectMachine> {
        self.reconnect.host_mut(host_id)
    }

    /// Register or refresh a single host profile and ensure its reconnect machine exists.
    pub fn register_profile(
        &mut self,
        mut profile: HostProfile,
        now_ms: u64,
    ) -> Result<(), FleetError> {
        validate_profile(&profile)?;
        profile.resolved.forward_agent = false;
        let host_id = profile.host_id.clone();
        if self.hosts.len() >= MAX_FLEET_HOSTS && !self.hosts.contains_key(&host_id) {
            return Err(FleetError::HostLimit(MAX_FLEET_HOSTS));
        }
        let policy = ReconnectPolicy::from_resolved_host(&profile.resolved);
        self.hosts
            .entry(host_id.clone())
            .and_modify(|entry| entry.profile = profile.clone())
            .or_insert(FleetHostEntry {
                profile,
                rtt_ms: None,
                active_sessions: 0,
                last_error_override: None,
            });
        if self.reconnect.host(&host_id).is_none() {
            self.reconnect.register_host(host_id, policy, now_ms);
        }
        Ok(())
    }

    /// Register all concrete non-wildcard aliases declared in `self.ssh_config`.
    pub fn register_ssh_config_hosts(&mut self, now_ms: u64) -> Result<usize, FleetError> {
        let aliases = self.ssh_config.aliases();
        let mut added = 0;
        for alias in aliases {
            if self.hosts.len() >= MAX_FLEET_HOSTS && !self.hosts.contains_key(&alias) {
                return Err(FleetError::HostLimit(MAX_FLEET_HOSTS));
            }
            let resolved = self.ssh_config.resolve(&alias);
            let profile = HostProfile::from_resolved(resolved, HostSource::SshConfig);
            self.register_profile(profile, now_ms)?;
            added += 1;
        }
        Ok(added)
    }

    /// Merge `zenterm`-compatible host profiles into the fleet.
    pub fn merge_zenterm_profiles(
        &mut self,
        profiles: Vec<HostProfile>,
        now_ms: u64,
    ) -> Result<usize, FleetError> {
        let mut merged = 0;
        for profile in profiles {
            self.register_profile(profile, now_ms)?;
            merged += 1;
        }
        Ok(merged)
    }

    /// Synchronize live `SshTransport::hosts()` summaries into fleet state
    /// without clearing an active fail-closed `MitmAlert`.
    pub fn sync_from_transport(&mut self, summaries: &[RemoteHostSummary], now_ms: u64) {
        let mut jitter = super::reconnect::ZeroJitter;
        for summary in summaries {
            let Some(entry) = self.hosts.get_mut(&summary.id) else {
                continue;
            };
            entry.rtt_ms = summary.latency_ms;
            entry.active_sessions = summary.active_sessions;
            entry.last_error_override = summary
                .last_error
                .as_deref()
                .map(|e| redact_and_truncate(e, MAX_ERROR_CHARS));
            let Some(machine) = self.reconnect.host_mut(&summary.id) else {
                continue;
            };
            if machine.state().is_halted_for_mitm() {
                continue;
            }
            match summary.phase {
                ConnectionPhase::Connected => {
                    let _ = machine.on_connected(now_ms);
                }
                ConnectionPhase::Reconnecting { .. } => {
                    let reason = entry
                        .last_error_override
                        .clone()
                        .unwrap_or_else(|| "reconnecting".to_owned());
                    machine.on_attempt_failed(now_ms, reason, &mut jitter);
                }
                ConnectionPhase::Failed => {
                    let reason = entry
                        .last_error_override
                        .clone()
                        .unwrap_or_else(|| "connection failed".to_owned());
                    machine.on_disconnect(now_ms, reason);
                }
                ConnectionPhase::Disconnected => {
                    let reason = entry
                        .last_error_override
                        .clone()
                        .unwrap_or_else(|| "disconnected".to_owned());
                    machine.on_disconnect(now_ms, reason);
                }
                ConnectionPhase::Connecting
                | ConnectionPhase::Handshaking
                | ConnectionPhase::HostKeyPrompt => {}
            }
        }
    }

    /// Record a successful connection for `host_id` and update RTT.
    pub fn record_connected(
        &mut self,
        host_id: &str,
        rtt_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<(), HostKeyChallenge> {
        let Some(machine) = self.reconnect.host_mut(host_id) else {
            return Ok(());
        };
        machine.on_connected(now_ms)?;
        if let Some(entry) = self.hosts.get_mut(host_id) {
            entry.rtt_ms = rtt_ms;
            entry.last_error_override = None;
        }
        Ok(())
    }

    /// Record a healthy keepalive response and optional RTT measurement.
    pub fn record_probe_ok(&mut self, host_id: &str, rtt_ms: Option<u64>, now_ms: u64) {
        if let Some(machine) = self.reconnect.host_mut(host_id) {
            machine.on_probe_ok(now_ms);
        }
        if let Some(entry) = self.hosts.get_mut(host_id)
            && rtt_ms.is_some()
        {
            entry.rtt_ms = rtt_ms;
        }
    }

    /// Record a failed keepalive probe and advance backoff if timed out.
    pub fn record_probe_failed(
        &mut self,
        host_id: &str,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) {
        if let Some(machine) = self.reconnect.host_mut(host_id) {
            machine.on_probe_failed(now_ms, jitter);
        }
    }

    /// Record a non-MITM connection failure with a redacted error summary.
    pub fn record_attempt_failed(
        &mut self,
        host_id: &str,
        reason: impl Into<String>,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) {
        let clean = redact_and_truncate(&reason.into(), MAX_ERROR_CHARS);
        if let Some(machine) = self.reconnect.host_mut(host_id) {
            machine.on_attempt_failed(now_ms, clean.clone(), jitter);
        }
        if let Some(entry) = self.hosts.get_mut(host_id) {
            entry.rtt_ms = None;
            entry.last_error_override = Some(clean);
        }
    }

    /// Transition `host_id` into fail-closed `MitmAlert`, halting auto-reconnect.
    pub fn record_mitm_alert(&mut self, host_id: &str, challenge: HostKeyChallenge) {
        if let Some(machine) = self.reconnect.host_mut(host_id) {
            machine.on_attempt_mitm(challenge);
        }
        if let Some(entry) = self.hosts.get_mut(host_id) {
            entry.rtt_ms = None;
        }
    }

    /// Poll silent keepalive timeouts across all tracked hosts independently.
    pub fn poll_watchdogs(&mut self, now_ms: u64, jitter: &mut dyn JitterSource) {
        let ids: Vec<String> = self.hosts.keys().cloned().collect();
        for id in ids {
            if let Some(machine) = self.reconnect.host_mut(&id) {
                machine.poll_watchdog(now_ms, jitter);
            }
        }
    }

    /// Step all due reconnect targets synchronously (deterministic test hook).
    pub fn step_reconnects(
        &mut self,
        targets: &[ReconnectTarget],
        now_ms: u64,
        jitter: &mut dyn JitterSource,
        dialer: &mut dyn ReconnectDialer,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let outcomes = self.reconnect.step_all_due(targets, now_ms, jitter, dialer);
        self.apply_reconnect_outcomes(&outcomes);
        outcomes
    }

    /// Non-blocking dispatch across all due fleet targets on isolated per-host
    /// workers so one slow or unreachable VPN/SSH host never stalls healthy hosts.
    pub fn dispatch_reconnects(
        &mut self,
        targets: &[ReconnectTarget],
        now_ms: u64,
        dialer: Arc<dyn IsolatedReconnectDialer>,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let outcomes = self.reconnect.dispatch_all_due(targets, now_ms, dialer);
        self.apply_reconnect_outcomes(&outcomes);
        outcomes
    }

    /// Non-blocking poll reaping completed per-host reconnect workers.
    pub fn poll_reconnects(
        &mut self,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let outcomes = self.reconnect.poll_completed(now_ms, jitter);
        self.apply_reconnect_outcomes(&outcomes);
        outcomes
    }

    fn apply_reconnect_outcomes(&mut self, outcomes: &[(String, ReconnectAttemptOutcome)]) {
        for (host_id, outcome) in outcomes {
            if let Some(entry) = self.hosts.get_mut(host_id) {
                match outcome {
                    ReconnectAttemptOutcome::Connected { .. } => {
                        entry.last_error_override = None;
                    }
                    ReconnectAttemptOutcome::RetryScheduled { reason, .. } => {
                        entry.rtt_ms = None;
                        entry.last_error_override =
                            Some(redact_and_truncate(reason, MAX_ERROR_CHARS));
                    }
                    ReconnectAttemptOutcome::HaltedMitm { .. }
                    | ReconnectAttemptOutcome::HostKeyUnknown { .. }
                    | ReconnectAttemptOutcome::HaltedCancelled => {
                        entry.rtt_ms = None;
                    }
                    ReconnectAttemptOutcome::InProgress { .. }
                    | ReconnectAttemptOutcome::NotDue => {}
                }
            }
        }
    }

    /// Build fail-closed `known_hosts` reconnect targets for all fleet hosts,
    /// including resolved `ProxyJump` hop chains.
    pub fn build_reconnect_targets(&self, default_known_hosts: &Path) -> Vec<ReconnectTarget> {
        self.hosts
            .values()
            .map(|entry| {
                ReconnectTarget::from_resolved_host(
                    &entry.profile.host_id,
                    &self.ssh_config,
                    &entry.profile.resolved,
                    default_known_hosts,
                )
                .unwrap_or_else(|_| {
                    ReconnectTarget::new(
                        entry.profile.host_id.clone(),
                        entry.profile.hostname.clone(),
                        entry.profile.port,
                        entry
                            .profile
                            .resolved
                            .user_known_hosts_file
                            .clone()
                            .unwrap_or_else(|| default_known_hosts.to_path_buf()),
                    )
                })
            })
            .collect()
    }

    /// Build a hardened argv-only remote headless `zenpi` command for `host_id`
    /// without any unsupported `--from-sequence` CLI flag.
    pub fn build_remote_headless_argv(
        &self,
        host_id: &str,
        opts: &SshInvocationOptions,
        session: &RemoteSessionTarget,
        remote_binary: &str,
    ) -> Result<Vec<String>, RemoteSessionError> {
        let entry = self.hosts.get(host_id).ok_or_else(|| {
            RemoteSessionError::InvalidRequest(format!("unknown host `{host_id}`"))
        })?;
        let resolved = self
            .ssh_config
            .resolve_jump_chain(&entry.profile.resolved)
            .map_err(RemoteSessionError::InvalidRequest)?
            .pop()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))?;
        build_remote_headless_argv(&resolved, opts, session, remote_binary)
    }

    /// Build a hardened remote headless launch command paired with its optional
    /// stdin LF-JSONL `{"type":"resume","from_sequence":N}\n` frame.
    pub fn build_remote_headless_launch(
        &self,
        host_id: &str,
        opts: &SshInvocationOptions,
        session: &RemoteSessionTarget,
        from_sequence: Option<u64>,
        remote_binary: &str,
    ) -> Result<RemoteHeadlessLaunch, RemoteSessionError> {
        let entry = self.hosts.get(host_id).ok_or_else(|| {
            RemoteSessionError::InvalidRequest(format!("unknown host `{host_id}`"))
        })?;
        let resolved = self
            .ssh_config
            .resolve_jump_chain(&entry.profile.resolved)
            .map_err(RemoteSessionError::InvalidRequest)?
            .pop()
            .ok_or_else(|| RemoteSessionError::InvalidRequest("empty hop chain".to_owned()))?;
        build_remote_headless_launch(&resolved, opts, session, from_sequence, remote_binary)
    }

    /// Return resolved connection settings + optional default project CWD for
    /// opening a remote project identically across `zenterm` and `zenpi`.
    pub fn resolve_project_host(&self, host_id: &str) -> Option<(ResolvedHost, Option<String>)> {
        let entry = self.hosts.get(host_id)?;
        Some((
            entry.profile.resolved.clone(),
            entry.profile.default_cwd.clone(),
        ))
    }

    /// Register or update a remote headless worker node linked to its host and controller.
    pub fn upsert_worker(&mut self, worker: RemoteWorkerNode) -> Result<(), FleetError> {
        if worker.worker_id.is_empty() || worker.worker_id.chars().any(char::is_control) {
            return Err(FleetError::InvalidProfile(
                "worker_id must be non-empty and free of control characters".to_owned(),
            ));
        }
        if !self.hosts.contains_key(&worker.host_id) {
            return Err(FleetError::InvalidProfile(format!(
                "unknown fleet host `{}` for worker `{}`",
                worker.host_id, worker.worker_id
            )));
        }
        if self.workers.len() >= MAX_FLEET_WORKERS && !self.workers.contains_key(&worker.worker_id)
        {
            return Err(FleetError::WorkerLimit(MAX_FLEET_WORKERS));
        }
        let mut clean = worker;
        clean.summary = redact_and_truncate(&clean.summary, MAX_ERROR_CHARS);
        clean.label = truncate_chars(&clean.label, MAX_LABEL_CHARS);
        if clean.controller_id.as_deref().is_some_and(str::is_empty) {
            clean.controller_id = None;
        }
        self.workers.insert(clean.worker_id.clone(), clean);
        self.refresh_active_session_counts();
        Ok(())
    }

    pub fn remove_worker(&mut self, worker_id: &str) -> Option<RemoteWorkerNode> {
        let removed = self.workers.remove(worker_id);
        if removed.is_some() {
            self.refresh_active_session_counts();
        }
        removed
    }

    pub fn workers(&self) -> impl Iterator<Item = &RemoteWorkerNode> {
        self.workers.values()
    }

    pub fn workers_on_host(&self, host_id: &str) -> Vec<&RemoteWorkerNode> {
        self.workers
            .values()
            .filter(|w| w.host_id == host_id)
            .collect()
    }

    /// Return aggregated status for a single host.
    pub fn host_status(&self, host_id: &str) -> Option<FleetHostStatus> {
        let entry = self.hosts.get(host_id)?;
        let snap = self
            .reconnect
            .host(host_id)
            .map(HostReconnectMachine::snapshot);
        let (phase, reconnect_attempt, missed_probes, last_error, mitm_alert) = match snap {
            Some(s) => (
                s.phase,
                s.attempt,
                s.missed_probes,
                s.last_error
                    .or_else(|| entry.last_error_override.clone())
                    .map(|e| redact_and_truncate(&e, MAX_ERROR_CHARS)),
                s.state.is_halted_for_mitm(),
            ),
            None => (
                ConnectionPhase::Disconnected,
                0,
                0,
                entry.last_error_override.clone(),
                false,
            ),
        };
        Some(FleetHostStatus {
            host_id: entry.profile.host_id.clone(),
            label: entry.profile.label.clone(),
            alias: entry.profile.alias.clone(),
            hostname: entry.profile.hostname.clone(),
            port: entry.profile.port,
            user: entry.profile.user.clone().unwrap_or_default(),
            phase,
            rtt_ms: entry.rtt_ms,
            reconnect_attempt,
            missed_probes,
            active_sessions: entry.active_sessions,
            last_error,
            mitm_alert,
            source: entry.profile.source,
            default_cwd: entry.profile.default_cwd.clone(),
            tags: entry.profile.tags.clone(),
        })
    }

    /// Return rich status rows for all fleet hosts in deterministic sorted order.
    pub fn host_statuses(&self) -> Vec<FleetHostStatus> {
        self.hosts
            .keys()
            .filter_map(|id| self.host_status(id))
            .collect()
    }

    /// Return `crate::synergy::RemoteHostSummary` rows ready for `TuiDashboard`
    /// without importing any TUI module.
    pub fn fleet_summaries(&self) -> Vec<RemoteHostSummary> {
        self.host_statuses()
            .into_iter()
            .map(|status| status.to_remote_host_summary())
            .collect()
    }

    /// Publish remote host health and remote headless worker nodes/edges into
    /// `AgentGraphSnapshot` v1 (`runtime_mode = RemoteSsh`, `Disconnected` when
    /// backing off, `Red` on MITM alert, `Spawn`/`SharedGoal` edges linking
    /// workers to their controller).
    pub fn publish_to_agent_graph(&self, snapshot: &mut AgentGraphSnapshot, generated_ms: u64) {
        snapshot.schema_version = AGENT_GRAPH_SCHEMA_VERSION;
        snapshot.generated_ms = snapshot.generated_ms.max(generated_ms);

        let mut agent_index: BTreeMap<String, usize> = snapshot
            .agents
            .iter()
            .enumerate()
            .map(|(idx, node)| (node.id.clone(), idx))
            .collect();
        let mut edge_index: BTreeMap<(String, String, AgentEdgeKind), usize> = snapshot
            .edges
            .iter()
            .enumerate()
            .map(|(idx, edge)| ((edge.from.clone(), edge.to.clone(), edge.kind), idx))
            .collect();

        // Publish each remote host node with live RTT, reconnect attempt, and MITM alert status.
        for status in self.host_statuses() {
            let node_id = host_node_id(&status.host_id);
            let node_status = host_agent_status(&status);
            let summary = format_host_summary(&status);
            let host_label = if !status.alias.is_empty() {
                status.alias.clone()
            } else {
                status.hostname.clone()
            };
            let node = AgentNodeDto {
                id: node_id,
                label: status.label.clone(),
                kind: AgentKind::Shell,
                runtime_mode: AgentRuntimeMode::RemoteSsh,
                host: host_label,
                cwd: status.default_cwd.clone().unwrap_or_default(),
                worktree: "main".to_owned(),
                status: node_status,
                summary,
                attention: u32::from(status.mitm_alert),
                heartbeat_ms: generated_ms,
                session_ref: None,
                block_id: None,
            };
            upsert_graph_node(&mut snapshot.agents, &mut agent_index, node);
        }

        // Publish remote headless worker nodes and link them to their controller and host.
        for worker in self.workers.values() {
            let host_status = self.host_status(&worker.host_id);
            let (effective_status, host_label, attention, summary) = match &host_status {
                Some(hs) if hs.mitm_alert => (
                    AgentStatus::Red,
                    display_host(hs),
                    1,
                    format!(
                        "MITM alert on {}: {}",
                        display_host(hs),
                        hs.last_error
                            .as_deref()
                            .unwrap_or("host key changed or revoked")
                    ),
                ),
                Some(hs) if is_host_offline(hs) => {
                    let detail = format_host_summary(hs);
                    (
                        AgentStatus::Disconnected,
                        display_host(hs),
                        0,
                        if worker.summary.is_empty() {
                            detail
                        } else {
                            format!("{} | {detail}", worker.summary)
                        },
                    )
                }
                Some(hs) => (
                    worker.status,
                    display_host(hs),
                    u32::from(matches!(
                        worker.status,
                        AgentStatus::Red | AgentStatus::WaitingApproval
                    )),
                    worker.summary.clone(),
                ),
                None => (
                    AgentStatus::Disconnected,
                    worker.host_id.clone(),
                    0,
                    worker.summary.clone(),
                ),
            };

            if let Some(controller_id) = worker.controller_id.as_deref() {
                if !agent_index.contains_key(controller_id) {
                    let controller_node = AgentNodeDto {
                        id: controller_id.to_owned(),
                        label: controller_id.to_owned(),
                        kind: AgentKind::ZenpiHeadless,
                        runtime_mode: AgentRuntimeMode::Headless,
                        host: "local".to_owned(),
                        cwd: snapshot.project_root.clone(),
                        worktree: "main".to_owned(),
                        status: AgentStatus::Running,
                        summary: "fleet controller".to_owned(),
                        attention: 0,
                        heartbeat_ms: generated_ms,
                        session_ref: None,
                        block_id: None,
                    };
                    upsert_graph_node(&mut snapshot.agents, &mut agent_index, controller_node);
                }

                let edge_label = match &host_status {
                    Some(hs) if hs.mitm_alert => format!("{host_label} (mitm)"),
                    Some(hs)
                        if hs.reconnect_attempt > 0
                            && !matches!(hs.phase, ConnectionPhase::Connected) =>
                    {
                        format!("{host_label} (retry #{})", hs.reconnect_attempt)
                    }
                    Some(hs) => match hs.rtt_ms {
                        Some(rtt) => format!("{host_label} ({rtt}ms)"),
                        None => host_label.clone(),
                    },
                    None => host_label.clone(),
                };
                let controller_edge = AgentEdgeDto {
                    from: controller_id.to_owned(),
                    to: worker.worker_id.clone(),
                    kind: worker.edge_kind,
                    label: edge_label,
                    pending_messages: 0,
                };
                upsert_graph_edge(&mut snapshot.edges, &mut edge_index, controller_edge);
            }

            let worker_node = AgentNodeDto {
                id: worker.worker_id.clone(),
                label: worker.label.clone(),
                kind: AgentKind::ZenpiHeadless,
                runtime_mode: AgentRuntimeMode::RemoteSsh,
                host: host_label.clone(),
                cwd: worker.cwd.clone(),
                worktree: worker.worktree.clone(),
                status: effective_status,
                summary: redact_and_truncate(&summary, MAX_ERROR_CHARS),
                attention,
                heartbeat_ms: worker.heartbeat_ms.max(generated_ms),
                session_ref: worker.session_ref.clone(),
                block_id: None,
            };
            upsert_graph_node(&mut snapshot.agents, &mut agent_index, worker_node);

            // Infrastructural host-membership edge (`ssh-host:<id> -> worker`),
            // explicitly tagged and cleanly excluded from visual DAG clusters
            // when partitioned with `PartitionOptions::logical_only()`.
            let host_edge = AgentEdgeDto {
                from: host_node_id(&worker.host_id),
                to: worker.worker_id.clone(),
                kind: AgentEdgeKind::SharedGoal,
                label: match worker.from_sequence {
                    Some(seq) => format!("{INFRA_HOST_EDGE_TAG} seq:{seq}"),
                    None => INFRA_HOST_EDGE_TAG.to_owned(),
                },
                pending_messages: 0,
            };
            upsert_graph_edge(&mut snapshot.edges, &mut edge_index, host_edge);
        }
    }

    /// Convenience helper creating a standalone `AgentGraphSnapshot` v1 containing
    /// all remote hosts and headless workers in this fleet (full wire export).
    pub fn to_agent_graph_snapshot(
        &self,
        project_root: &str,
        generated_ms: u64,
    ) -> AgentGraphSnapshot {
        let mut snapshot = AgentGraphSnapshot {
            schema_version: AGENT_GRAPH_SCHEMA_VERSION,
            project_root: project_root.to_owned(),
            generated_ms,
            agents: Vec::new(),
            edges: Vec::new(),
        };
        self.publish_to_agent_graph(&mut snapshot, generated_ms);
        snapshot
    }

    /// Build a logical-only `AgentGraphSnapshot` v1 dropping `ssh-host:*`
    /// infrastructure anchor nodes and host-membership edges while retaining
    /// each agent's `host` metadata and logical inter-agent edges.
    pub fn to_logical_agent_graph_snapshot(
        &self,
        project_root: &str,
        generated_ms: u64,
    ) -> AgentGraphSnapshot {
        let full = self.to_agent_graph_snapshot(project_root, generated_ms);
        filter_logical_agent_graph(&full)
    }

    /// Partition this fleet's agent graph using [`PartitionOptions::logical_only`]
    /// so unrelated independent agents on the same SSH host stay in
    /// `independent_cards` rather than collapsing into one visual DAG blob.
    pub fn partition_logical_agent_graph(
        &self,
        project_root: &str,
        generated_ms: u64,
    ) -> PartitionedAgentGraph {
        let full = self.to_agent_graph_snapshot(project_root, generated_ms);
        partition_agent_graph_with_options(&full, &PartitionOptions::logical_only())
    }

    fn refresh_active_session_counts(&mut self) {
        let mut counts: BTreeMap<String, u32> = BTreeMap::new();
        for worker in self.workers.values() {
            let count = counts.entry(worker.host_id.clone()).or_insert(0);
            *count = count.saturating_add(1);
        }
        for (host_id, entry) in &mut self.hosts {
            entry.active_sessions = counts.get(host_id).copied().unwrap_or(0);
        }
    }
}

/// Return `$HOME/.ssh/config` when `HOME` is set.
pub fn default_ssh_config_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ssh").join("config"))
}

/// Discover SSH hosts read-only from `~/.ssh/config`.
pub fn discover_hosts_from_ssh_config(
    config_path: &Path,
) -> Result<(SshConfig, Vec<HostProfile>), FleetError> {
    let config = load_ssh_config(config_path)?;
    let profiles = config
        .aliases()
        .into_iter()
        .take(MAX_FLEET_HOSTS)
        .map(|alias| HostProfile::from_resolved(config.resolve(&alias), HostSource::SshConfig))
        .collect();
    Ok((config, profiles))
}

/// Discover and merge SSH hosts read-only from optional `~/.ssh/config` and
/// optional `zenterm`-compatible host inventory JSON profile.
pub fn discover_fleet_hosts(
    ssh_config_path: Option<&Path>,
    profile_path: Option<&Path>,
) -> Result<(SshConfig, Vec<HostProfile>), FleetError> {
    let (config, ssh_profiles) = match ssh_config_path {
        Some(path) => discover_hosts_from_ssh_config(path)?,
        None => (SshConfig::default(), Vec::new()),
    };
    let mut merged: BTreeMap<String, HostProfile> = BTreeMap::new();
    for profile in ssh_profiles {
        merged.insert(profile.host_id.clone(), profile);
    }
    if let Some(path) = profile_path {
        let zenterm_profiles = load_zenterm_profiles(path, Some(&config))?;
        for profile in zenterm_profiles {
            if merged.len() >= MAX_FLEET_HOSTS && !merged.contains_key(&profile.host_id) {
                return Err(FleetError::HostLimit(MAX_FLEET_HOSTS));
            }
            merged.insert(profile.host_id.clone(), profile);
        }
    }
    Ok((config, merged.into_values().collect()))
}

/// Read-only loader for a `zenterm`-compatible host inventory JSON file.
/// Refuses symlinks, non-regular files, and files exceeding `MAX_INVENTORY_BYTES`.
pub fn load_zenterm_profiles(
    path: &Path,
    ssh_config: Option<&SshConfig>,
) -> Result<Vec<HostProfile>, FleetError> {
    let meta = fs::symlink_metadata(path).map_err(|source| FleetError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(FleetError::InvalidProfile(format!(
            "refusing non-regular inventory path `{}`",
            path.display()
        )));
    }
    if meta.len() > MAX_INVENTORY_BYTES as u64 {
        return Err(FleetError::Oversize {
            len: meta.len().min(usize::MAX as u64) as usize,
            max: MAX_INVENTORY_BYTES,
        });
    }
    let file = File::open(path).map_err(|source| FleetError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_INVENTORY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| FleetError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    parse_zenterm_profiles_bytes(&bytes, ssh_config)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawInventoryDoc {
    List(Vec<RawZentermHost>),
    Envelope {
        #[serde(default, alias = "profiles")]
        hosts: Vec<RawZentermHost>,
    },
}

/// Secret-free deserialization schema matching `zenterm`-compatible host
/// inventory JSON entries. Any credential/secret/password/passphrase/key
/// fields present in external files are ignored and never stored or logged.
#[derive(Deserialize)]
struct RawZentermHost {
    #[serde(default, alias = "host_id")]
    id: Option<String>,
    #[serde(default, alias = "name", alias = "display_name")]
    label: Option<String>,
    #[serde(default, alias = "ssh_alias")]
    alias: Option<String>,
    #[serde(default, alias = "host", alias = "address")]
    hostname: Option<String>,
    #[serde(default, alias = "username")]
    user: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    identity_file: Option<String>,
    #[serde(default)]
    identity_files: Vec<String>,
    #[serde(default, alias = "jump_host")]
    proxy_jump: Option<String>,
    #[serde(default, alias = "cwd", alias = "remote_path", alias = "project_path")]
    default_cwd: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    server_alive_interval: Option<u32>,
    #[serde(default)]
    server_alive_count_max: Option<u32>,
    #[serde(default)]
    connect_timeout: Option<u32>,
}

/// Parse bounded `zenterm`-compatible host inventory JSON bytes without
/// retaining or logging any secret/password fields.
pub fn parse_zenterm_profiles_bytes(
    bytes: &[u8],
    ssh_config: Option<&SshConfig>,
) -> Result<Vec<HostProfile>, FleetError> {
    if bytes.len() > MAX_INVENTORY_BYTES {
        return Err(FleetError::Oversize {
            len: bytes.len(),
            max: MAX_INVENTORY_BYTES,
        });
    }
    let doc: RawInventoryDoc =
        serde_json::from_slice(bytes).map_err(|err| FleetError::Json(err.to_string()))?;
    let raw_hosts = match doc {
        RawInventoryDoc::List(list) => list,
        RawInventoryDoc::Envelope { hosts } => hosts,
    };
    if raw_hosts.len() > MAX_FLEET_HOSTS {
        return Err(FleetError::HostLimit(MAX_FLEET_HOSTS));
    }

    let mut seen_ids = BTreeSet::new();
    let mut profiles = Vec::with_capacity(raw_hosts.len());
    for raw in raw_hosts {
        let profile = build_profile_from_raw(raw, ssh_config)?;
        if !seen_ids.insert(profile.host_id.clone()) {
            return Err(FleetError::InvalidProfile(format!(
                "duplicate host id `{}`",
                profile.host_id
            )));
        }
        profiles.push(profile);
    }
    Ok(profiles)
}

fn build_profile_from_raw(
    raw: RawZentermHost,
    ssh_config: Option<&SshConfig>,
) -> Result<HostProfile, FleetError> {
    let lookup_alias = raw
        .alias
        .as_deref()
        .or(raw.id.as_deref())
        .or(raw.hostname.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            FleetError::InvalidProfile("host entry requires alias, id, or hostname".to_owned())
        })?;
    if !ssh_word_safe(lookup_alias) {
        return Err(FleetError::InvalidProfile(format!(
            "disallowed host identifier `{lookup_alias}`"
        )));
    }

    let base = ssh_config
        .map(|cfg| cfg.resolve(lookup_alias))
        .unwrap_or_else(|| ResolvedHost {
            alias: lookup_alias.to_owned(),
            hostname: lookup_alias.to_owned(),
            user: None,
            port: DEFAULT_SSH_PORT,
            identity_files: Vec::new(),
            proxy_jump: None,
            forward_agent: false,
            server_alive_interval: DEFAULT_SERVER_ALIVE_INTERVAL,
            server_alive_count_max: DEFAULT_SERVER_ALIVE_COUNT_MAX,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            user_known_hosts_file: None,
        });

    let hostname = raw
        .hostname
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(base.hostname);
    validate_host(&hostname).map_err(FleetError::InvalidProfile)?;

    let user = match raw.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) => {
            validate_user(u).map_err(FleetError::InvalidProfile)?;
            Some(u.to_owned())
        }
        None => base.user,
    };

    let port = match raw.port {
        Some(0) => {
            return Err(FleetError::InvalidProfile(
                "port must be between 1 and 65535".to_owned(),
            ));
        }
        Some(p) => p,
        None => base.port,
    };

    let proxy_jump = match raw
        .proxy_jump
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(jump) => {
            validate_proxy_jump(jump).map_err(FleetError::InvalidProfile)?;
            if jump.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(jump.to_owned())
            }
        }
        None => base.proxy_jump,
    };

    let mut identity_files = Vec::new();
    for raw_key in raw
        .identity_file
        .iter()
        .chain(raw.identity_files.iter())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        let path = expand_tilde(raw_key);
        validate_local_path(&path).map_err(FleetError::InvalidProfile)?;
        if !identity_files.contains(&path) {
            identity_files.push(path);
        }
    }
    for path in base.identity_files {
        if !identity_files.contains(&path) {
            identity_files.push(path);
        }
    }

    let default_cwd = match raw
        .default_cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(cwd) => {
            if cwd.len() > MAX_PATH_BYTES || cwd.chars().any(char::is_control) {
                return Err(FleetError::InvalidProfile("invalid default_cwd".to_owned()));
            }
            Some(cwd.to_owned())
        }
        None => None,
    };

    let host_id = raw
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(lookup_alias)
        .to_owned();
    if !ssh_word_safe(&host_id) {
        return Err(FleetError::InvalidProfile(format!(
            "disallowed host_id `{host_id}`"
        )));
    }

    let alias = raw
        .alias
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(lookup_alias)
        .to_owned();
    if !ssh_word_safe(&alias) {
        return Err(FleetError::InvalidProfile(format!(
            "disallowed alias `{alias}`"
        )));
    }

    let label = raw
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_LABEL_CHARS))
        .unwrap_or_else(|| alias.clone());

    let tags: Vec<String> = raw
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
        .map(|t| truncate_chars(&t, MAX_TAG_CHARS))
        .take(MAX_HOST_TAGS)
        .collect();

    let resolved = ResolvedHost {
        alias: alias.clone(),
        hostname: hostname.clone(),
        user: user.clone(),
        port,
        identity_files: identity_files.clone(),
        proxy_jump: proxy_jump.clone(),
        // Always disable agent forwarding regardless of source profile.
        forward_agent: false,
        server_alive_interval: raw
            .server_alive_interval
            .unwrap_or(base.server_alive_interval),
        server_alive_count_max: raw
            .server_alive_count_max
            .unwrap_or(base.server_alive_count_max),
        connect_timeout: raw.connect_timeout.unwrap_or(base.connect_timeout),
        user_known_hosts_file: base.user_known_hosts_file,
    };

    Ok(HostProfile {
        host_id,
        label,
        alias,
        hostname,
        port,
        user,
        identity_files,
        proxy_jump,
        default_cwd,
        tags,
        source: HostSource::ZentermProfile,
        resolved,
    })
}

fn validate_profile(profile: &HostProfile) -> Result<(), FleetError> {
    if !ssh_word_safe(&profile.host_id) {
        return Err(FleetError::InvalidProfile(format!(
            "disallowed host_id `{}`",
            profile.host_id
        )));
    }
    if !ssh_word_safe(&profile.alias) {
        return Err(FleetError::InvalidProfile(format!(
            "disallowed alias `{}`",
            profile.alias
        )));
    }
    validate_host(&profile.hostname).map_err(FleetError::InvalidProfile)?;
    validate_host(&profile.resolved.hostname).map_err(FleetError::InvalidProfile)?;
    if let Some(user) = &profile.user {
        validate_user(user).map_err(FleetError::InvalidProfile)?;
    }
    if profile.port == 0 {
        return Err(FleetError::InvalidProfile(
            "port must be between 1 and 65535".to_owned(),
        ));
    }
    if let Some(jump) = &profile.proxy_jump {
        validate_proxy_jump(jump).map_err(FleetError::InvalidProfile)?;
    }
    for key in &profile.identity_files {
        validate_local_path(key).map_err(FleetError::InvalidProfile)?;
    }
    Ok(())
}

fn host_node_id(host_id: &str) -> String {
    format!("{INFRA_HOST_NODE_PREFIX}{host_id}")
}

fn display_host(status: &FleetHostStatus) -> String {
    if !status.alias.is_empty() {
        status.alias.clone()
    } else {
        status.hostname.clone()
    }
}

fn is_host_offline(status: &FleetHostStatus) -> bool {
    !matches!(status.phase, ConnectionPhase::Connected)
}

fn host_agent_status(status: &FleetHostStatus) -> AgentStatus {
    if status.mitm_alert {
        return AgentStatus::Red;
    }
    match status.phase {
        ConnectionPhase::Connected if status.active_sessions > 0 => AgentStatus::Running,
        ConnectionPhase::Connected => AgentStatus::Idle,
        ConnectionPhase::Disconnected
        | ConnectionPhase::Connecting
        | ConnectionPhase::Handshaking
        | ConnectionPhase::Reconnecting { .. }
        | ConnectionPhase::Failed => AgentStatus::Disconnected,
        ConnectionPhase::HostKeyPrompt => AgentStatus::WaitingApproval,
    }
}

fn format_host_summary(status: &FleetHostStatus) -> String {
    if status.mitm_alert {
        return status
            .last_error
            .clone()
            .unwrap_or_else(|| "MITM alert: host key changed or revoked".to_owned());
    }
    match status.phase {
        ConnectionPhase::Connected => match status.rtt_ms {
            Some(rtt) => format!("connected ({rtt}ms)"),
            None => "connected".to_owned(),
        },
        ConnectionPhase::Reconnecting {
            attempt,
            next_retry_ms,
        } => match &status.last_error {
            Some(err) => format!("backoff #{attempt} (next {next_retry_ms}ms): {err}"),
            None => format!("backoff #{attempt} (next {next_retry_ms}ms)"),
        },
        ConnectionPhase::Failed => status
            .last_error
            .as_deref()
            .map(|err| format!("failed: {err}"))
            .unwrap_or_else(|| "failed".to_owned()),
        ConnectionPhase::Disconnected => status
            .last_error
            .clone()
            .unwrap_or_else(|| "disconnected".to_owned()),
        ConnectionPhase::Connecting => "connecting".to_owned(),
        ConnectionPhase::Handshaking => "handshaking".to_owned(),
        ConnectionPhase::HostKeyPrompt => "host key confirmation required".to_owned(),
    }
}

fn upsert_graph_node(
    agents: &mut Vec<AgentNodeDto>,
    index: &mut BTreeMap<String, usize>,
    node: AgentNodeDto,
) {
    if let Some(&idx) = index.get(&node.id) {
        agents[idx] = node;
    } else if agents.len() < MAX_GRAPH_NODES {
        let idx = agents.len();
        index.insert(node.id.clone(), idx);
        agents.push(node);
    }
}

fn upsert_graph_edge(
    edges: &mut Vec<AgentEdgeDto>,
    index: &mut BTreeMap<(String, String, AgentEdgeKind), usize>,
    edge: AgentEdgeDto,
) {
    let key = (edge.from.clone(), edge.to.clone(), edge.kind);
    if let Some(&idx) = index.get(&key) {
        edges[idx] = edge;
    } else if edges.len() < MAX_GRAPH_EDGES {
        let idx = edges.len();
        index.insert(key, idx);
        edges.push(edge);
    }
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn redact_and_truncate(value: &str, max_chars: usize) -> String {
    truncate_chars(&redact_text(value, &[]), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::known_hosts::record_tofu_entry;
    use crate::ssh::reconnect::ZeroJitter;
    use crate::ssh::transport::PresentedHostKey;
    use crate::synergy::agent_graph::{
        parse_agent_graph_bytes, partition_agent_graph, to_json_bytes,
    };
    use tempfile::TempDir;

    fn sample_challenge(host: &str) -> HostKeyChallenge {
        HostKeyChallenge {
            host: host.to_owned(),
            port: 22,
            key_type: "ssh-ed25519".to_owned(),
            fingerprint_sha256: "SHA256:newbadkey".to_owned(),
            previous_fingerprint: Some("SHA256:goodkey".to_owned()),
            is_mismatch: true,
        }
    }

    struct StubDialer {
        key: PresentedHostKey,
        establish_ok: bool,
    }

    impl ReconnectDialer for StubDialer {
        fn fetch_host_key(&mut self, _host_id: &str) -> Result<PresentedHostKey, String> {
            Ok(self.key.clone())
        }

        fn establish(&mut self, _host_id: &str) -> Result<(), String> {
            if self.establish_ok {
                Ok(())
            } else {
                Err("connection refused".to_owned())
            }
        }
    }

    #[test]
    fn discovers_ssh_config_and_zenterm_profiles_without_leaking_secrets() {
        let dir = TempDir::new().unwrap();
        let ssh_cfg_path = dir.path().join("config");
        fs::write(
            &ssh_cfg_path,
            r#"
            Host gpu-01
              HostName 10.0.1.20
              User ops
              Port 2222
              ProxyJump bastion.example:2200
              ForwardAgent yes
            Host *
              ServerAliveInterval 15
            "#,
        )
        .unwrap();

        let profile_path = dir.path().join("zenterm_hosts.json");
        fs::write(
            &profile_path,
            r#"{
              "hosts": [
                {
                  "id": "gpu-01",
                  "label": "GPU Lab 01",
                  "alias": "gpu-01",
                  "default_cwd": "/srv/models",
                  "tags": ["gpu", "prod"],
                  "password": "SUPER_SECRET_PASSWORD_999",
                  "passphrase": "TOP_SECRET_PASSPHRASE",
                  "private_key": "-----BEGIN OPENSSH PRIVATE KEY-----",
                  "api_token": "sk-secret-token-12345"
                },
                {
                  "id": "build-02",
                  "name": "Build Node 02",
                  "host": "10.0.1.30",
                  "username": "ci",
                  "port": 2202,
                  "jump_host": "bastion.example",
                  "project_path": "/work/repo"
                }
              ]
            }"#,
        )
        .unwrap();

        let fleet = RemoteFleet::from_discovery(Some(&ssh_cfg_path), Some(&profile_path), 100)
            .expect("discovery");
        assert_eq!(fleet.host_count(), 2);

        let gpu = fleet.profile("gpu-01").unwrap();
        assert_eq!(gpu.label, "GPU Lab 01");
        assert_eq!(gpu.hostname, "10.0.1.20");
        assert_eq!(gpu.port, 2222);
        assert_eq!(gpu.user.as_deref(), Some("ops"));
        assert_eq!(gpu.proxy_jump.as_deref(), Some("bastion.example:2200"));
        assert!(!gpu.resolved.forward_agent);
        assert_eq!(gpu.default_cwd.as_deref(), Some("/srv/models"));
        assert_eq!(gpu.source, HostSource::ZentermProfile);
        assert_eq!(gpu.resolved.server_alive_interval, 15);

        let build = fleet.profile("build-02").unwrap();
        assert_eq!(build.hostname, "10.0.1.30");
        assert_eq!(build.user.as_deref(), Some("ci"));
        assert_eq!(build.port, 2202);
        assert_eq!(build.default_cwd.as_deref(), Some("/work/repo"));

        // Verify zero secret leakage across debug output, summaries, and graph JSON.
        let dbg = format!("{fleet:?}");
        let summaries_json = serde_json::to_string(&fleet.fleet_summaries()).unwrap();
        let graph_json =
            String::from_utf8(to_json_bytes(&fleet.to_agent_graph_snapshot("/proj", 200)).unwrap())
                .unwrap();
        for secret in [
            "SUPER_SECRET_PASSWORD_999",
            "TOP_SECRET_PASSPHRASE",
            "OPENSSH PRIVATE KEY",
            "sk-secret-token-12345",
        ] {
            assert!(!dbg.contains(secret));
            assert!(!summaries_json.contains(secret));
            assert!(!graph_json.contains(secret));
        }
    }

    #[test]
    fn rejects_symlink_inventory_oversize_and_option_injection() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("hosts.json");
        fs::write(&real, "[]").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("hosts-link.json");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(load_zenterm_profiles(&link, None).is_err());
        }

        let oversize = vec![b' '; MAX_INVENTORY_BYTES + 1];
        assert!(matches!(
            parse_zenterm_profiles_bytes(&oversize, None),
            Err(FleetError::Oversize { .. })
        ));

        let injected = br#"[{"alias":"-oProxyCommand=id","hostname":"10.0.0.1"}]"#;
        assert!(parse_zenterm_profiles_bytes(injected, None).is_err());
    }

    #[test]
    fn publishes_backoff_mitm_rtt_and_worker_edges_into_agent_graph() {
        let cfg = crate::ssh::parse_ssh_config(
            "Host ok-host\n  HostName 10.0.0.1\n  User ops\n\
             Host retry-host\n  HostName 10.0.0.2\n  User ops\n\
             Host mitm-host\n  HostName 10.0.0.3\n  User ops\n",
        )
        .unwrap();
        let mut fleet = RemoteFleet::new(cfg).with_controller_id("master");
        fleet.register_ssh_config_hosts(0).unwrap();

        let mut jitter = ZeroJitter;
        fleet.record_connected("ok-host", Some(14), 100).unwrap();
        fleet.record_attempt_failed("retry-host", "tcp reset", 100, &mut jitter);
        fleet.record_mitm_alert("mitm-host", sample_challenge("10.0.0.3"));

        fleet
            .upsert_worker(
                RemoteWorkerNode::spawned("w-ok", "ok-host", "master")
                    .with_cwd("/repo")
                    .with_from_sequence(42)
                    .with_session_ref("sess-ok"),
            )
            .unwrap();
        fleet
            .upsert_worker(
                RemoteWorkerNode::spawned("w-retry", "retry-host", "master")
                    .with_edge_kind(AgentEdgeKind::SharedGoal),
            )
            .unwrap();
        fleet
            .upsert_worker(RemoteWorkerNode::spawned("w-mitm", "mitm-host", "master"))
            .unwrap();

        let summaries = fleet.fleet_summaries();
        assert_eq!(summaries.len(), 3);
        let ok_sum = summaries.iter().find(|s| s.id == "ok-host").unwrap();
        assert_eq!(ok_sum.phase, ConnectionPhase::Connected);
        assert_eq!(ok_sum.latency_ms, Some(14));
        assert_eq!(ok_sum.active_sessions, 1);

        let retry_sum = summaries.iter().find(|s| s.id == "retry-host").unwrap();
        assert!(matches!(
            retry_sum.phase,
            ConnectionPhase::Reconnecting { attempt: 1, .. }
        ));

        let mitm_sum = summaries.iter().find(|s| s.id == "mitm-host").unwrap();
        assert_eq!(mitm_sum.phase, ConnectionPhase::HostKeyPrompt);
        assert!(mitm_sum.last_error.as_deref().unwrap().contains("MITM"));

        // Publish into AgentGraphSnapshot v1 and validate round-trip + partitioning.
        let snap = fleet.to_agent_graph_snapshot("/proj", 500);
        let encoded = to_json_bytes(&snap).unwrap();
        let decoded = parse_agent_graph_bytes(&encoded).unwrap();
        assert_eq!(decoded, snap);

        let find = |id: &str| snap.agents.iter().find(|a| a.id == id).unwrap();
        assert_eq!(
            find("ssh-host:ok-host").runtime_mode,
            AgentRuntimeMode::RemoteSsh
        );
        assert_eq!(find("ssh-host:ok-host").status, AgentStatus::Running);
        assert_eq!(
            find("ssh-host:retry-host").status,
            AgentStatus::Disconnected
        );
        assert_eq!(find("ssh-host:mitm-host").status, AgentStatus::Red);
        assert_eq!(find("w-ok").status, AgentStatus::Running);
        assert_eq!(find("w-retry").status, AgentStatus::Disconnected);
        assert_eq!(find("w-mitm").status, AgentStatus::Red);
        assert_eq!(find("w-mitm").attention, 1);

        assert!(
            snap.edges
                .iter()
                .any(|e| e.from == "master" && e.to == "w-ok" && e.kind == AgentEdgeKind::Spawn)
        );
        assert!(snap.edges.iter().any(|e| e.from == "master"
            && e.to == "w-retry"
            && e.kind == AgentEdgeKind::SharedGoal));
        assert!(snap.edges.iter().any(|e| {
            e.from == "ssh-host:ok-host" && e.to == "w-ok" && e.kind == AgentEdgeKind::SharedGoal
        }));

        let partitioned = partition_agent_graph(&snap);
        assert_eq!(partitioned.dag_clusters.len(), 1);
        assert!(partitioned.independent_cards.is_empty());
    }

    #[test]
    fn step_reconnects_preserves_mitm_halt_and_sync_does_not_override_mitm() {
        let dir = TempDir::new().unwrap();
        let kh = dir.path().join("known_hosts");
        let good_key = PresentedHostKey {
            key_type: "ssh-ed25519".to_owned(),
            key_blob: vec![7u8; 32],
        };
        let bad_key = PresentedHostKey {
            key_type: "ssh-ed25519".to_owned(),
            key_blob: vec![9u8; 32],
        };
        record_tofu_entry(&kh, "10.0.0.9", 22, &good_key.key_type, &good_key.key_blob).unwrap();

        let cfg = crate::ssh::parse_ssh_config("Host node\n  HostName 10.0.0.9\n").unwrap();
        let mut fleet = RemoteFleet::new(cfg);
        fleet.register_ssh_config_hosts(0).unwrap();

        let mut jitter = ZeroJitter;
        fleet.record_attempt_failed("node", "drop", 0, &mut jitter);
        let targets = fleet.build_reconnect_targets(&kh);
        let mut dialer = StubDialer {
            key: bad_key,
            establish_ok: true,
        };
        let outcomes = fleet.step_reconnects(&targets, 1_000, &mut jitter, &mut dialer);
        assert!(matches!(
            outcomes[0].1,
            ReconnectAttemptOutcome::HaltedMitm { .. }
        ));
        assert!(fleet.host_status("node").unwrap().mitm_alert);

        // Even if transport sync reports Connected, fail-closed MITM halt must stick.
        fleet.sync_from_transport(
            &[RemoteHostSummary {
                id: "node".to_owned(),
                alias: "node".to_owned(),
                host: "10.0.0.9".to_owned(),
                port: 22,
                user: String::new(),
                phase: ConnectionPhase::Connected,
                latency_ms: Some(5),
                active_sessions: 1,
                last_error: None,
            }],
            2_000,
        );
        assert!(fleet.host_status("node").unwrap().mitm_alert);
        assert_eq!(
            fleet
                .host_status("node")
                .unwrap()
                .to_remote_host_summary()
                .phase,
            ConnectionPhase::HostKeyPrompt
        );
    }
}
