//! Non-blocking per-host SSH keepalive watchdog, exponential-backoff
//! auto-reconnect state machine, and fail-closed `known_hosts` re-verification.
//!
//! Inherits `#![forbid(unsafe_code)]` from `src/ssh/mod.rs` and stays strictly
//! free of TUI imports or blocking sleeps so callers remain deterministic and
//! never stall local panes or healthy remote hosts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;

use crate::synergy::{ConnectionPhase, HostKeyChallenge};

use super::known_hosts::{HostKeyVerification, verify_host_key};
use super::transport::PresentedHostKey;
use super::{
    DEFAULT_SERVER_ALIVE_COUNT_MAX, DEFAULT_SERVER_ALIVE_INTERVAL, ResolvedHost, SshConfig,
};

/// Upper bound on concurrent isolated per-host reconnect workers.
pub const MAX_IN_FLIGHT_RECONNECTS: usize = 64;

/// Default exponential-backoff schedule in milliseconds:
/// `1s -> 2s -> 4s -> 8s -> 15s` (capped at `15s`).
pub const DEFAULT_BACKOFF_SCHEDULE_MS: &[u64] = &[1_000, 2_000, 4_000, 8_000, 15_000];
pub const DEFAULT_INITIAL_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_MAX_BACKOFF_MS: u64 = 15_000;
pub const DEFAULT_BACKOFF_MULTIPLIER: u32 = 2;
/// Maximum symmetric jitter amplitude expressed in basis points (`20%`).
pub const DEFAULT_MAX_JITTER_BPS: u16 = 2_000;
const MAX_ALLOWED_JITTER_BPS: u16 = 5_000;

/// Deterministic jitter hook allowing production callers to plug in bounded
/// randomness while tests inject exact reproducible offsets without sleeping.
pub trait JitterSource: Send {
    /// Return a signed factor in `-10_000..=10_000` scaling `max_jitter_bps`.
    fn next_jitter_bps(&mut self, attempt: u32, base_delay_ms: u64) -> i32;
}

/// Zero-jitter source producing exact schedule delays (`1s, 2s, 4s, 8s, 15s`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn next_jitter_bps(&mut self, _attempt: u32, _base_delay_ms: u64) -> i32 {
        0
    }
}

/// Fixed deterministic jitter factor in `-10_000..=10_000`.
#[derive(Debug, Clone, Copy)]
pub struct FixedJitter(pub i32);

impl JitterSource for FixedJitter {
    fn next_jitter_bps(&mut self, _attempt: u32, _base_delay_ms: u64) -> i32 {
        self.0.clamp(-10_000, 10_000)
    }
}

/// Per-host keepalive and exponential-backoff configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub multiplier: u32,
    /// Symmetric jitter bound in basis points of the base delay (`0..=5_000`).
    pub max_jitter_bps: u16,
    /// Optional cap on consecutive retry attempts (`None` = retry until halted).
    pub max_attempts: Option<u32>,
    /// Keepalive probe interval (`0` disables watchdog timeout).
    pub server_alive_interval_ms: u64,
    /// Missed probes tolerated before declaring a silent network drop.
    pub server_alive_count_max: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay_ms: DEFAULT_INITIAL_BACKOFF_MS,
            max_delay_ms: DEFAULT_MAX_BACKOFF_MS,
            multiplier: DEFAULT_BACKOFF_MULTIPLIER,
            max_jitter_bps: 0,
            max_attempts: None,
            server_alive_interval_ms: u64::from(DEFAULT_SERVER_ALIVE_INTERVAL) * 1_000,
            server_alive_count_max: DEFAULT_SERVER_ALIVE_COUNT_MAX,
        }
    }
}

impl ReconnectPolicy {
    /// Derive keepalive settings from a resolved OpenSSH config stanza while
    /// preserving the capped `1s -> 15s` reconnect backoff schedule.
    pub fn from_resolved_host(host: &ResolvedHost) -> Self {
        Self {
            server_alive_interval_ms: u64::from(host.server_alive_interval).saturating_mul(1_000),
            server_alive_count_max: if host.server_alive_interval == 0 {
                0
            } else {
                host.server_alive_count_max.max(1)
            },
            ..Self::default()
        }
    }

    pub fn with_jitter_bps(mut self, bps: u16) -> Self {
        self.max_jitter_bps = bps.min(MAX_ALLOWED_JITTER_BPS);
        self
    }

    pub fn with_max_attempts(mut self, max_attempts: Option<u32>) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Compute the unjittered capped exponential delay for 1-based `attempt`.
    pub fn base_delay_ms(&self, attempt: u32) -> u64 {
        let initial = self.initial_delay_ms.max(1);
        let cap = self.max_delay_ms.max(initial);
        let mult = u64::from(self.multiplier.max(1));
        let exp = attempt.saturating_sub(1);
        let mut delay = initial;
        for _ in 0..exp {
            if delay >= cap {
                return cap;
            }
            delay = delay.saturating_mul(mult).min(cap);
        }
        delay.min(cap)
    }

    /// Compute the jittered delay for 1-based `attempt`, never exceeding `max_delay_ms`.
    pub fn compute_delay_ms(&self, attempt: u32, jitter: &mut dyn JitterSource) -> u64 {
        let base = self.base_delay_ms(attempt);
        let cap = self.max_delay_ms.max(self.initial_delay_ms.max(1));
        let max_bps = self.max_jitter_bps.min(MAX_ALLOWED_JITTER_BPS);
        if max_bps == 0 {
            return base;
        }
        let max_delta = base.saturating_mul(u64::from(max_bps)) / 10_000;
        let factor = i64::from(jitter.next_jitter_bps(attempt, base).clamp(-10_000, 10_000));
        let delta = (i128::from(max_delta) * i128::from(factor)) / 10_000;
        let adjusted = i128::from(base).saturating_add(delta);
        if adjusted <= 1 {
            1.min(cap)
        } else if adjusted >= i128::from(cap) {
            cap
        } else {
            adjusted as u64
        }
    }
}

/// Bounded keepalive probe tracker detecting silent drops and half-open sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepaliveWatchdog {
    interval_ms: u64,
    count_max: u32,
    missed_probes: u32,
    last_ok_ms: u64,
    last_probe_sent_ms: Option<u64>,
    probe_in_flight: bool,
}

impl KeepaliveWatchdog {
    pub fn new(interval_ms: u64, count_max: u32, now_ms: u64) -> Self {
        Self {
            interval_ms,
            count_max: if interval_ms == 0 {
                0
            } else {
                count_max.max(1)
            },
            missed_probes: 0,
            last_ok_ms: now_ms,
            last_probe_sent_ms: None,
            probe_in_flight: false,
        }
    }

    pub fn from_policy(policy: &ReconnectPolicy, now_ms: u64) -> Self {
        Self::new(
            policy.server_alive_interval_ms,
            policy.server_alive_count_max,
            now_ms,
        )
    }

    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    pub fn count_max(&self) -> u32 {
        self.count_max
    }

    pub fn missed_probes(&self) -> u32 {
        self.missed_probes
    }

    pub fn probe_in_flight(&self) -> bool {
        self.probe_in_flight
    }

    /// Returns `true` once missed probes reach `ServerAliveCountMax`.
    pub fn is_timed_out(&self) -> bool {
        self.interval_ms > 0 && self.missed_probes >= self.count_max
    }

    /// Returns `true` when callers should dispatch a new non-blocking probe.
    pub fn should_send_probe(&self, now_ms: u64) -> bool {
        if self.interval_ms == 0 || self.is_timed_out() || self.probe_in_flight {
            return false;
        }
        let anchor = self.last_probe_sent_ms.unwrap_or(self.last_ok_ms);
        now_ms.saturating_sub(anchor) >= self.interval_ms
    }

    pub fn mark_probe_sent(&mut self, now_ms: u64) {
        if self.interval_ms == 0 {
            return;
        }
        self.probe_in_flight = true;
        self.last_probe_sent_ms = Some(now_ms);
    }

    /// Record a successful keepalive response and clear missed-probe debt.
    pub fn on_probe_ok(&mut self, now_ms: u64) {
        self.missed_probes = 0;
        self.last_ok_ms = now_ms;
        self.last_probe_sent_ms = None;
        self.probe_in_flight = false;
    }

    /// Record a failed probe; returns `true` when the link is declared dropped.
    pub fn on_probe_failed(&mut self, now_ms: u64) -> bool {
        self.probe_in_flight = false;
        self.last_probe_sent_ms = Some(now_ms);
        if self.interval_ms == 0 {
            return false;
        }
        self.missed_probes = self.missed_probes.saturating_add(1);
        self.is_timed_out()
    }

    /// Advance silent timeout detection against `now_ms`, catching half-open
    /// sockets that neither acknowledge nor RST in-flight keepalive probes.
    /// Handles both incremental ticks and jump-ahead deterministic clocks.
    pub fn poll_timeout(&mut self, now_ms: u64) -> bool {
        if self.interval_ms == 0 {
            return false;
        }
        if self.is_timed_out() {
            return true;
        }
        let anchor = self.last_probe_sent_ms.unwrap_or(self.last_ok_ms);
        let elapsed = now_ms.saturating_sub(anchor);
        if elapsed < self.interval_ms {
            return false;
        }
        let intervals = (elapsed / self.interval_ms).min(u64::from(u32::MAX)) as u32;
        if self.probe_in_flight || self.missed_probes > 0 || intervals >= self.count_max {
            self.missed_probes = self.missed_probes.saturating_add(intervals);
            self.last_probe_sent_ms =
                Some(anchor.saturating_add(u64::from(intervals).saturating_mul(self.interval_ms)));
            self.probe_in_flight = false;
        }
        self.is_timed_out()
    }

    pub fn reset(&mut self, now_ms: u64) {
        self.on_probe_ok(now_ms);
    }
}

/// Non-blocking reconnect lifecycle state for a single remote host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectState {
    Healthy,
    Disconnected,
    BackingOff { attempt: u32, next_retry_ms: u64 },
    Reconnecting { attempt: u32 },
    MitmAlert { challenge: HostKeyChallenge },
    Cancelled,
}

impl ReconnectState {
    /// Project internal reconnect state onto transport-agnostic `ConnectionPhase`.
    pub fn to_connection_phase(&self) -> ConnectionPhase {
        match self {
            Self::Healthy => ConnectionPhase::Connected,
            Self::Disconnected | Self::Cancelled => ConnectionPhase::Disconnected,
            Self::BackingOff {
                attempt,
                next_retry_ms,
            } => ConnectionPhase::Reconnecting {
                attempt: *attempt,
                next_retry_ms: *next_retry_ms,
            },
            Self::Reconnecting { attempt } => ConnectionPhase::Reconnecting {
                attempt: *attempt,
                next_retry_ms: 0,
            },
            Self::MitmAlert { .. } => ConnectionPhase::HostKeyPrompt,
        }
    }

    pub fn is_halted_for_mitm(&self) -> bool {
        matches!(self, Self::MitmAlert { .. })
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::MitmAlert { .. } | Self::Cancelled)
    }
}

/// Immutable status snapshot safe to share across threads or publish upward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostReconnectSnapshot {
    pub host_id: String,
    pub phase: ConnectionPhase,
    pub state: ReconnectState,
    pub attempt: u32,
    pub missed_probes: u32,
    pub last_error: Option<String>,
}

/// Per-host disconnect detector and capped exponential-backoff state machine.
#[derive(Debug, Clone)]
pub struct HostReconnectMachine {
    host_id: String,
    policy: ReconnectPolicy,
    watchdog: KeepaliveWatchdog,
    state: ReconnectState,
    attempt: u32,
    last_error: Option<String>,
}

impl HostReconnectMachine {
    pub fn new(host_id: impl Into<String>, policy: ReconnectPolicy, now_ms: u64) -> Self {
        let watchdog = KeepaliveWatchdog::from_policy(&policy, now_ms);
        Self {
            host_id: host_id.into(),
            policy,
            watchdog,
            state: ReconnectState::Disconnected,
            attempt: 0,
            last_error: None,
        }
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn policy(&self) -> &ReconnectPolicy {
        &self.policy
    }

    pub fn watchdog(&self) -> &KeepaliveWatchdog {
        &self.watchdog
    }

    pub fn watchdog_mut(&mut self) -> &mut KeepaliveWatchdog {
        &mut self.watchdog
    }

    pub fn state(&self) -> &ReconnectState {
        &self.state
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn connection_phase(&self) -> ConnectionPhase {
        self.state.to_connection_phase()
    }

    pub fn snapshot(&self) -> HostReconnectSnapshot {
        HostReconnectSnapshot {
            host_id: self.host_id.clone(),
            phase: self.connection_phase(),
            state: self.state.clone(),
            attempt: self.attempt,
            missed_probes: self.watchdog.missed_probes(),
            last_error: self.last_error.clone(),
        }
    }

    pub fn is_due(&self, now_ms: u64) -> bool {
        matches!(
            self.state,
            ReconnectState::BackingOff { next_retry_ms, .. } if now_ms >= next_retry_ms
        )
    }

    /// Mark connection healthy and reset attempt counter + watchdog.
    /// Fail-closed: refuses to leave `MitmAlert`.
    pub fn on_connected(&mut self, now_ms: u64) -> Result<(), HostKeyChallenge> {
        if let ReconnectState::MitmAlert { challenge } = &self.state {
            return Err(challenge.clone());
        }
        self.attempt = 0;
        self.last_error = None;
        self.watchdog.reset(now_ms);
        self.state = ReconnectState::Healthy;
        Ok(())
    }

    /// Record a healthy keepalive response; ignored when halted or cancelled.
    pub fn on_probe_ok(&mut self, now_ms: u64) {
        if matches!(self.state, ReconnectState::Healthy) {
            self.watchdog.on_probe_ok(now_ms);
        }
    }

    /// Record a missed keepalive probe or failed reconnect probe.
    /// When `Healthy`, stays `Healthy` until `ServerAliveCountMax` misses occur,
    /// then immediately schedules exponential backoff.
    pub fn on_probe_failed(
        &mut self,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) -> &ReconnectState {
        if self.state.is_terminal() {
            return &self.state;
        }
        match self.state {
            ReconnectState::Healthy => {
                if self.watchdog.on_probe_failed(now_ms) {
                    self.last_error = Some(format!(
                        "keepalive timeout after {} missed probes",
                        self.watchdog.missed_probes()
                    ));
                    self.schedule_next_retry(now_ms, jitter);
                }
            }
            ReconnectState::Disconnected
            | ReconnectState::BackingOff { .. }
            | ReconnectState::Reconnecting { .. } => {
                self.last_error = Some("reconnect probe failed".to_owned());
                self.schedule_next_retry(now_ms, jitter);
            }
            ReconnectState::MitmAlert { .. } | ReconnectState::Cancelled => {}
        }
        &self.state
    }

    /// Poll silent keepalive timeout against `now_ms`.
    pub fn poll_watchdog(&mut self, now_ms: u64, jitter: &mut dyn JitterSource) -> &ReconnectState {
        if matches!(self.state, ReconnectState::Healthy) && self.watchdog.poll_timeout(now_ms) {
            self.last_error = Some(format!(
                "silent drop detected after {} missed probes",
                self.watchdog.missed_probes()
            ));
            self.schedule_next_retry(now_ms, jitter);
        }
        &self.state
    }

    /// Transition to `Disconnected` (preserving `MitmAlert` fail-closed).
    pub fn on_disconnect(&mut self, now_ms: u64, reason: impl Into<String>) -> &ReconnectState {
        if self.state.is_halted_for_mitm() {
            return &self.state;
        }
        self.watchdog.reset(now_ms);
        self.last_error = Some(reason.into());
        self.state = ReconnectState::Disconnected;
        &self.state
    }

    /// Advance into `BackingOff` using capped exponential backoff + jitter.
    /// Refuses to schedule past `MitmAlert` or `Cancelled`.
    pub fn schedule_next_retry(
        &mut self,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) -> &ReconnectState {
        if self.state.is_terminal() {
            return &self.state;
        }
        let next_attempt = self.attempt.saturating_add(1);
        if self
            .policy
            .max_attempts
            .is_some_and(|max| next_attempt > max)
        {
            self.last_error = Some(format!("reconnect halted after {} attempts", self.attempt));
            self.state = ReconnectState::Cancelled;
            return &self.state;
        }
        let delay_ms = self.policy.compute_delay_ms(next_attempt, jitter);
        self.attempt = next_attempt;
        self.state = ReconnectState::BackingOff {
            attempt: next_attempt,
            next_retry_ms: now_ms.saturating_add(delay_ms),
        };
        &self.state
    }

    /// Record a non-MITM reconnect failure and advance to the next backoff slot.
    pub fn on_attempt_failed(
        &mut self,
        now_ms: u64,
        reason: impl Into<String>,
        jitter: &mut dyn JitterSource,
    ) -> &ReconnectState {
        if self.state.is_terminal() {
            return &self.state;
        }
        self.last_error = Some(reason.into());
        self.schedule_next_retry(now_ms, jitter)
    }

    /// Fail-closed MITM halt: stops auto-reconnect and refuses manual retries.
    pub fn on_attempt_mitm(&mut self, challenge: HostKeyChallenge) -> &ReconnectState {
        self.last_error = Some(format!(
            "MITM alert: host key changed or revoked for `{}`",
            challenge.host
        ));
        self.state = ReconnectState::MitmAlert { challenge };
        &self.state
    }

    /// Consume a due backoff window and transition into `Reconnecting`.
    pub fn begin_attempt(&mut self, now_ms: u64) -> Option<u32> {
        match self.state {
            ReconnectState::BackingOff {
                attempt,
                next_retry_ms,
            } if now_ms >= next_retry_ms => {
                self.state = ReconnectState::Reconnecting { attempt };
                Some(attempt)
            }
            _ => None,
        }
    }

    /// Trigger an immediate 1-key manual reconnect attempt.
    /// Fail-closed: refuses to retry past `MitmAlert`.
    pub fn trigger_retry(&mut self) -> Result<u32, HostKeyChallenge> {
        if let ReconnectState::MitmAlert { challenge } = &self.state {
            return Err(challenge.clone());
        }
        let attempt = self.attempt.saturating_add(1);
        self.attempt = attempt;
        self.last_error = None;
        self.state = ReconnectState::Reconnecting { attempt };
        Ok(attempt)
    }

    /// Cancel auto-reconnect. Preserves `MitmAlert` so security alerts cannot
    /// be silently cleared by cancellation.
    pub fn cancel(&mut self) -> &ReconnectState {
        if self.state.is_halted_for_mitm() {
            return &self.state;
        }
        self.state = ReconnectState::Cancelled;
        &self.state
    }
}

/// One intermediate `ProxyJump` hop verified fail-closed before probing or
/// establishing the final destination host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectJumpHop {
    pub hostname: String,
    pub port: u16,
    pub known_hosts_path: Option<PathBuf>,
}

/// Target metadata used for fail-closed `known_hosts` verification on reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconnectTarget {
    pub host_id: String,
    pub hostname: String,
    pub port: u16,
    pub known_hosts_path: PathBuf,
    /// Ordered `ProxyJump` hops resolved consistently with `build_ssh_argv`.
    pub proxy_jump_hops: Vec<ReconnectJumpHop>,
}

impl ReconnectTarget {
    pub fn new(
        host_id: impl Into<String>,
        hostname: impl Into<String>,
        port: u16,
        known_hosts_path: PathBuf,
    ) -> Self {
        Self {
            host_id: host_id.into(),
            hostname: hostname.into(),
            port,
            known_hosts_path,
            proxy_jump_hops: Vec::new(),
        }
    }

    pub fn with_proxy_jump_hops(mut self, hops: Vec<ReconnectJumpHop>) -> Self {
        self.proxy_jump_hops = hops;
        self
    }

    /// Derive a reconnect target from a resolved `~/.ssh/config` host,
    /// unifying `ProxyJump` hop verification with `build_ssh_argv`.
    pub fn from_resolved_host(
        host_id: impl Into<String>,
        config: &SshConfig,
        resolved: &ResolvedHost,
        default_known_hosts: &Path,
    ) -> Result<Self, String> {
        let chain = config.resolve_jump_chain(resolved)?;
        let (final_host, jump_hops) = chain
            .split_last()
            .ok_or_else(|| "empty resolved SSH jump chain".to_owned())?;
        let hops = jump_hops
            .iter()
            .map(|hop| ReconnectJumpHop {
                hostname: hop.hostname.clone(),
                port: hop.port,
                known_hosts_path: hop.user_known_hosts_file.clone(),
            })
            .collect();
        Ok(Self {
            host_id: host_id.into(),
            hostname: final_host.hostname.clone(),
            port: final_host.port,
            known_hosts_path: final_host
                .user_known_hosts_file
                .clone()
                .unwrap_or_else(|| default_known_hosts.to_path_buf()),
            proxy_jump_hops: hops,
        })
    }
}

/// Pluggable synchronous dialer invoked only for non-halted hosts during
/// deterministic reconnect steps.
pub trait ReconnectDialer: Send {
    fn fetch_host_key(&mut self, host_id: &str) -> Result<PresentedHostKey, String>;
    fn establish(&mut self, host_id: &str) -> Result<(), String>;
    fn fetch_jump_host_key(
        &mut self,
        host_id: &str,
        hop: &ReconnectJumpHop,
    ) -> Result<PresentedHostKey, String> {
        let _ = hop;
        self.fetch_host_key(host_id)
    }
}

/// Thread-safe per-host dialer executed inside an isolated worker per host so
/// one slow or hanging VPN/SSH target never blocks healthy hosts or local panes.
pub trait IsolatedReconnectDialer: Send + Sync + 'static {
    fn fetch_host_key(&self, target: &ReconnectTarget) -> Result<PresentedHostKey, String>;
    fn establish(&self, target: &ReconnectTarget) -> Result<(), String>;
    fn fetch_jump_host_key(
        &self,
        target: &ReconnectTarget,
        hop: &ReconnectJumpHop,
    ) -> Result<PresentedHostKey, String> {
        let jump_target = ReconnectTarget {
            host_id: target.host_id.clone(),
            hostname: hop.hostname.clone(),
            port: hop.port,
            known_hosts_path: hop
                .known_hosts_path
                .clone()
                .unwrap_or_else(|| target.known_hosts_path.clone()),
            proxy_jump_hops: Vec::new(),
        };
        self.fetch_host_key(&jump_target)
    }
}

/// Structured outcome of a single non-blocking reconnect step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectAttemptOutcome {
    /// Non-blocking isolated per-host dial worker is currently running.
    InProgress {
        attempt: u32,
    },
    Connected {
        attempt: u32,
        fingerprint_sha256: String,
    },
    HaltedMitm {
        challenge: HostKeyChallenge,
    },
    HaltedCancelled,
    HostKeyUnknown {
        challenge: HostKeyChallenge,
        next_retry_ms: u64,
    },
    RetryScheduled {
        attempt: u32,
        next_retry_ms: u64,
        reason: String,
    },
    NotDue,
}

#[derive(Debug)]
enum IsolatedDialResult {
    Connected { fingerprint_sha256: String },
    Mitm { challenge: HostKeyChallenge },
    Unknown { challenge: HostKeyChallenge },
    Failed(String),
}

#[derive(Debug)]
struct InFlightReconnect {
    attempt: u32,
    cancelled: bool,
    rx: mpsc::Receiver<IsolatedDialResult>,
    handle: Option<thread::JoinHandle<()>>,
}

/// Multi-host non-blocking coordinator ensuring a slow, hanging, failed, or
/// MITM-halted host never stalls keepalive checks or reconnects for any other host.
#[derive(Debug, Default)]
pub struct ReconnectCoordinator {
    hosts: BTreeMap<String, HostReconnectMachine>,
    in_flight: BTreeMap<String, InFlightReconnect>,
}

impl ReconnectCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_host(
        &mut self,
        host_id: impl Into<String>,
        policy: ReconnectPolicy,
        now_ms: u64,
    ) {
        let host_id = host_id.into();
        self.hosts.insert(
            host_id.clone(),
            HostReconnectMachine::new(host_id, policy, now_ms),
        );
    }

    pub fn host(&self, host_id: &str) -> Option<&HostReconnectMachine> {
        self.hosts.get(host_id)
    }

    pub fn host_mut(&mut self, host_id: &str) -> Option<&mut HostReconnectMachine> {
        self.hosts.get_mut(host_id)
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    pub fn is_in_flight(&self, host_id: &str) -> bool {
        self.in_flight.contains_key(host_id)
    }

    /// Cancel auto-reconnect for `host_id` without clearing an active `MitmAlert`.
    /// Any already-running worker for `host_id` is marked cancelled so late
    /// non-MITM completions are ignored while MITM detections still fail closed.
    pub fn cancel_host(&mut self, host_id: &str) -> Option<ReconnectState> {
        if let Some(worker) = self.in_flight.get_mut(host_id) {
            worker.cancelled = true;
        }
        self.hosts
            .get_mut(host_id)
            .map(|machine| machine.cancel().clone())
    }

    /// Return immutable status snapshots for all tracked hosts in sorted order.
    pub fn summaries(&self) -> Vec<HostReconnectSnapshot> {
        self.hosts
            .values()
            .map(HostReconnectMachine::snapshot)
            .collect()
    }

    /// Non-blocking dispatch: launch an isolated per-host worker for `target`
    /// and return immediately (`InProgress`) without waiting on slow or hanging
    /// network I/O. Poll completion via [`Self::poll_completed`].
    pub fn dispatch_host_reconnect(
        &mut self,
        target: &ReconnectTarget,
        now_ms: u64,
        manual_retry: bool,
        dialer: Arc<dyn IsolatedReconnectDialer>,
    ) -> ReconnectAttemptOutcome {
        let Some(machine) = self.hosts.get_mut(&target.host_id) else {
            return ReconnectAttemptOutcome::NotDue;
        };

        // Fail-closed: never probe or dial past an active MITM alert.
        if let ReconnectState::MitmAlert { challenge } = machine.state() {
            return ReconnectAttemptOutcome::HaltedMitm {
                challenge: challenge.clone(),
            };
        }

        // Already dialing this host on its own isolated worker thread.
        if let Some(worker) = self.in_flight.get(&target.host_id) {
            return ReconnectAttemptOutcome::InProgress {
                attempt: worker.attempt,
            };
        }

        if self.in_flight.len() >= MAX_IN_FLIGHT_RECONNECTS {
            return ReconnectAttemptOutcome::NotDue;
        }

        let attempt = if manual_retry {
            match machine.trigger_retry() {
                Ok(n) => n,
                Err(challenge) => {
                    return ReconnectAttemptOutcome::HaltedMitm { challenge };
                }
            }
        } else {
            match machine.begin_attempt(now_ms) {
                Some(n) => n,
                None => {
                    return if matches!(machine.state(), ReconnectState::Cancelled) {
                        ReconnectAttemptOutcome::HaltedCancelled
                    } else {
                        ReconnectAttemptOutcome::NotDue
                    };
                }
            }
        };

        let (tx, rx) = mpsc::channel();
        let target_clone = target.clone();
        let thread_name = format!(
            "zenpi-ssh-reconn-{}",
            target
                .host_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .take(24)
                .collect::<String>()
        );
        match thread::Builder::new().name(thread_name).spawn(move || {
            let result = execute_isolated_reconnect(&target_clone, dialer.as_ref());
            let _ = tx.send(result);
        }) {
            Ok(handle) => {
                self.in_flight.insert(
                    target.host_id.clone(),
                    InFlightReconnect {
                        attempt,
                        cancelled: false,
                        rx,
                        handle: Some(handle),
                    },
                );
                ReconnectAttemptOutcome::InProgress { attempt }
            }
            Err(err) => {
                let mut jitter = ZeroJitter;
                schedule_failure(
                    machine,
                    now_ms,
                    format!("reconnect worker spawn failed: {err}"),
                    &mut jitter,
                )
            }
        }
    }

    /// Non-blocking dispatch across all due targets. One stalled or unreachable
    /// host NEVER delays dispatching or completing any unrelated host.
    pub fn dispatch_all_due(
        &mut self,
        targets: &[ReconnectTarget],
        now_ms: u64,
        dialer: Arc<dyn IsolatedReconnectDialer>,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let mut outcomes = Vec::with_capacity(targets.len());
        for target in targets {
            let outcome = self.dispatch_host_reconnect(target, now_ms, false, Arc::clone(&dialer));
            outcomes.push((target.host_id.clone(), outcome));
        }
        outcomes
    }

    /// Non-blocking poll reaping every finished per-host reconnect worker while
    /// leaving still-hanging workers isolated in the background.
    pub fn poll_completed(
        &mut self,
        now_ms: u64,
        jitter: &mut dyn JitterSource,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let mut ready: Vec<(
            String,
            u32,
            bool,
            Result<IsolatedDialResult, mpsc::TryRecvError>,
        )> = Vec::new();
        for (host_id, worker) in &self.in_flight {
            match worker.rx.try_recv() {
                Ok(res) => ready.push((host_id.clone(), worker.attempt, worker.cancelled, Ok(res))),
                Err(mpsc::TryRecvError::Disconnected) => ready.push((
                    host_id.clone(),
                    worker.attempt,
                    worker.cancelled,
                    Err(mpsc::TryRecvError::Disconnected),
                )),
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let mut outcomes = Vec::with_capacity(ready.len());
        for (host_id, attempt, cancelled, received) in ready {
            if let Some(mut worker) = self.in_flight.remove(&host_id)
                && let Some(handle) = worker.handle.take()
            {
                let _ = handle.join();
            }
            let Some(machine) = self.hosts.get_mut(&host_id) else {
                continue;
            };
            let outcome = match received {
                Ok(IsolatedDialResult::Mitm { challenge }) => {
                    // Fail-closed: MITM detection overrides even a concurrent cancel.
                    machine.on_attempt_mitm(challenge.clone());
                    ReconnectAttemptOutcome::HaltedMitm { challenge }
                }
                _ if cancelled || matches!(machine.state(), ReconnectState::Cancelled) => {
                    ReconnectAttemptOutcome::HaltedCancelled
                }
                Ok(IsolatedDialResult::Connected { fingerprint_sha256 }) => {
                    if let Err(challenge) = machine.on_connected(now_ms) {
                        ReconnectAttemptOutcome::HaltedMitm { challenge }
                    } else {
                        ReconnectAttemptOutcome::Connected {
                            attempt,
                            fingerprint_sha256,
                        }
                    }
                }
                Ok(IsolatedDialResult::Unknown { challenge }) => {
                    machine.on_attempt_failed(
                        now_ms,
                        format!("unknown host key for `{}` during reconnect", challenge.host),
                        jitter,
                    );
                    let next_retry_ms = match machine.state() {
                        ReconnectState::BackingOff { next_retry_ms, .. } => *next_retry_ms,
                        _ => now_ms,
                    };
                    ReconnectAttemptOutcome::HostKeyUnknown {
                        challenge,
                        next_retry_ms,
                    }
                }
                Ok(IsolatedDialResult::Failed(reason)) => {
                    schedule_failure(machine, now_ms, reason, jitter)
                }
                Err(_) => schedule_failure(
                    machine,
                    now_ms,
                    "reconnect worker terminated unexpectedly".to_owned(),
                    jitter,
                ),
            };
            outcomes.push((host_id, outcome));
        }
        outcomes
    }

    /// Execute one synchronous reconnect step for `target`, mandatorily
    /// re-verifying every `ProxyJump` hop and the final target against
    /// `known_hosts` before invoking `dialer.establish`.
    pub fn step_host_reconnect(
        &mut self,
        target: &ReconnectTarget,
        now_ms: u64,
        manual_retry: bool,
        jitter: &mut dyn JitterSource,
        dialer: &mut dyn ReconnectDialer,
    ) -> ReconnectAttemptOutcome {
        let Some(machine) = self.hosts.get_mut(&target.host_id) else {
            return ReconnectAttemptOutcome::NotDue;
        };

        // Fail-closed: never probe or dial past an active MITM alert.
        if let ReconnectState::MitmAlert { challenge } = machine.state() {
            return ReconnectAttemptOutcome::HaltedMitm {
                challenge: challenge.clone(),
            };
        }

        if let Some(worker) = self.in_flight.get(&target.host_id) {
            return ReconnectAttemptOutcome::InProgress {
                attempt: worker.attempt,
            };
        }

        let attempt = if manual_retry {
            match machine.trigger_retry() {
                Ok(n) => n,
                Err(challenge) => {
                    return ReconnectAttemptOutcome::HaltedMitm { challenge };
                }
            }
        } else {
            match machine.begin_attempt(now_ms) {
                Some(n) => n,
                None => {
                    return if matches!(machine.state(), ReconnectState::Cancelled) {
                        ReconnectAttemptOutcome::HaltedCancelled
                    } else {
                        ReconnectAttemptOutcome::NotDue
                    };
                }
            }
        };

        for hop in &target.proxy_jump_hops {
            let hop_key = match dialer.fetch_jump_host_key(&target.host_id, hop) {
                Ok(key) => key,
                Err(reason) => {
                    return schedule_failure(machine, now_ms, reason, jitter);
                }
            };
            let kh_path = hop
                .known_hosts_path
                .as_deref()
                .unwrap_or(&target.known_hosts_path);
            let hop_verification = match verify_host_key(
                kh_path,
                &hop.hostname,
                hop.port,
                &hop_key.key_type,
                &hop_key.key_blob,
            ) {
                Ok(res) => res,
                Err(err) => {
                    return schedule_failure(
                        machine,
                        now_ms,
                        format!("jump hop known_hosts verification error: {err}"),
                        jitter,
                    );
                }
            };
            match hop_verification {
                HostKeyVerification::Verified { .. } => {}
                HostKeyVerification::Mismatch(challenge)
                | HostKeyVerification::Revoked(challenge) => {
                    machine.on_attempt_mitm(challenge.clone());
                    return ReconnectAttemptOutcome::HaltedMitm { challenge };
                }
                HostKeyVerification::Unknown(challenge) => {
                    machine.on_attempt_failed(
                        now_ms,
                        format!(
                            "unknown jump host key for `{}` during reconnect",
                            challenge.host
                        ),
                        jitter,
                    );
                    let next_retry_ms = match machine.state() {
                        ReconnectState::BackingOff { next_retry_ms, .. } => *next_retry_ms,
                        _ => now_ms,
                    };
                    return ReconnectAttemptOutcome::HostKeyUnknown {
                        challenge,
                        next_retry_ms,
                    };
                }
            }
        }

        let presented = match dialer.fetch_host_key(&target.host_id) {
            Ok(key) => key,
            Err(reason) => {
                return schedule_failure(machine, now_ms, reason, jitter);
            }
        };

        let verification = match verify_host_key(
            &target.known_hosts_path,
            &target.hostname,
            target.port,
            &presented.key_type,
            &presented.key_blob,
        ) {
            Ok(res) => res,
            Err(err) => {
                return schedule_failure(
                    machine,
                    now_ms,
                    format!("known_hosts verification error: {err}"),
                    jitter,
                );
            }
        };

        match verification {
            HostKeyVerification::Mismatch(challenge) | HostKeyVerification::Revoked(challenge) => {
                machine.on_attempt_mitm(challenge.clone());
                ReconnectAttemptOutcome::HaltedMitm { challenge }
            }
            HostKeyVerification::Unknown(challenge) => {
                // Never auto-trust an unpinned key during auto-reconnect.
                machine.on_attempt_failed(
                    now_ms,
                    format!("unknown host key for `{}` during reconnect", challenge.host),
                    jitter,
                );
                let next_retry_ms = match machine.state() {
                    ReconnectState::BackingOff { next_retry_ms, .. } => *next_retry_ms,
                    _ => now_ms,
                };
                ReconnectAttemptOutcome::HostKeyUnknown {
                    challenge,
                    next_retry_ms,
                }
            }
            HostKeyVerification::Verified { fingerprint_sha256 } => {
                match dialer.establish(&target.host_id) {
                    Ok(()) => {
                        if let Err(challenge) = machine.on_connected(now_ms) {
                            return ReconnectAttemptOutcome::HaltedMitm { challenge };
                        }
                        ReconnectAttemptOutcome::Connected {
                            attempt,
                            fingerprint_sha256,
                        }
                    }
                    Err(reason) => schedule_failure(machine, now_ms, reason, jitter),
                }
            }
        }
    }

    /// Independently step every due target synchronously (for deterministic tests).
    /// Production callers with network I/O should use [`Self::dispatch_all_due`]
    /// + [`Self::poll_completed`] so slow hosts run in isolated per-host workers.
    pub fn step_all_due(
        &mut self,
        targets: &[ReconnectTarget],
        now_ms: u64,
        jitter: &mut dyn JitterSource,
        dialer: &mut dyn ReconnectDialer,
    ) -> Vec<(String, ReconnectAttemptOutcome)> {
        let mut outcomes = Vec::with_capacity(targets.len());
        for target in targets {
            let outcome = self.step_host_reconnect(target, now_ms, false, jitter, dialer);
            outcomes.push((target.host_id.clone(), outcome));
        }
        outcomes
    }
}

fn execute_isolated_reconnect(
    target: &ReconnectTarget,
    dialer: &dyn IsolatedReconnectDialer,
) -> IsolatedDialResult {
    for hop in &target.proxy_jump_hops {
        let hop_key = match dialer.fetch_jump_host_key(target, hop) {
            Ok(key) => key,
            Err(reason) => return IsolatedDialResult::Failed(reason),
        };
        let kh_path = hop
            .known_hosts_path
            .as_deref()
            .unwrap_or(&target.known_hosts_path);
        match verify_host_key(
            kh_path,
            &hop.hostname,
            hop.port,
            &hop_key.key_type,
            &hop_key.key_blob,
        ) {
            Ok(HostKeyVerification::Verified { .. }) => {}
            Ok(
                HostKeyVerification::Mismatch(challenge) | HostKeyVerification::Revoked(challenge),
            ) => return IsolatedDialResult::Mitm { challenge },
            Ok(HostKeyVerification::Unknown(challenge)) => {
                return IsolatedDialResult::Unknown { challenge };
            }
            Err(err) => {
                return IsolatedDialResult::Failed(format!(
                    "jump hop known_hosts verification error: {err}"
                ));
            }
        }
    }

    let presented = match dialer.fetch_host_key(target) {
        Ok(key) => key,
        Err(reason) => return IsolatedDialResult::Failed(reason),
    };
    match verify_host_key(
        &target.known_hosts_path,
        &target.hostname,
        target.port,
        &presented.key_type,
        &presented.key_blob,
    ) {
        Ok(HostKeyVerification::Mismatch(challenge) | HostKeyVerification::Revoked(challenge)) => {
            IsolatedDialResult::Mitm { challenge }
        }
        Ok(HostKeyVerification::Unknown(challenge)) => IsolatedDialResult::Unknown { challenge },
        Ok(HostKeyVerification::Verified { fingerprint_sha256 }) => {
            match dialer.establish(target) {
                Ok(()) => IsolatedDialResult::Connected { fingerprint_sha256 },
                Err(reason) => IsolatedDialResult::Failed(reason),
            }
        }
        Err(err) => IsolatedDialResult::Failed(format!("known_hosts verification error: {err}")),
    }
}

fn schedule_failure(
    machine: &mut HostReconnectMachine,
    now_ms: u64,
    reason: String,
    jitter: &mut dyn JitterSource,
) -> ReconnectAttemptOutcome {
    machine.on_attempt_failed(now_ms, reason.clone(), jitter);
    match machine.state() {
        ReconnectState::BackingOff {
            attempt,
            next_retry_ms,
        } => ReconnectAttemptOutcome::RetryScheduled {
            attempt: *attempt,
            next_retry_ms: *next_retry_ms,
            reason,
        },
        ReconnectState::Cancelled => ReconnectAttemptOutcome::HaltedCancelled,
        ReconnectState::MitmAlert { challenge } => ReconnectAttemptOutcome::HaltedMitm {
            challenge: challenge.clone(),
        },
        _ => ReconnectAttemptOutcome::NotDue,
    }
}
