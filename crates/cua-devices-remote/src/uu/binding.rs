//! Anti-hijack UU Remote device<->window binding state machine.
//!
//! Guarantees:
//! - Never auto-binds solely because a session exists, a connect produced one
//!   new window, or titles matched. Auto-binding requires an authoritative
//!   official device<->window association field matching `device_id`.
//! - Reuses an existing verified live binding (exact [`WindowInstanceId`])
//!   without re-running `uuyc-cli device connect`.
//! - Explicitly expires bindings when the [`WindowInstanceId`] disappears or
//!   the numeric HWND is reused by another process / process start time /
//!   instance generation.
//! - Refuses to bind an instance already bound to another device.
//! - Validates `device_id` before every CLI call; `disconnect` with an invalid
//!   ID performs zero executor invocations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{RemoteDriverError, redact_diagnostic_text};
use crate::types::{InputDomainRequirement, RemoteTargetKey};
use crate::uu::cli::{
    UuycCliExecutor, UuycDeviceStatusSnapshot, connect_device_with_executor,
    disconnect_device_with_executor, extract_connect_official_hwnd, query_status_with_executor,
    validate_uuyc_device_id,
};
use crate::uu::topology::{
    ClassifiedUuWindow, UuTopologySnapshot, UuWindowState, WindowInstanceId,
};

/// Default short-lived attribution retention window (2 minutes).
pub const DEFAULT_ATTRIBUTION_TTL_MS: u64 = 120_000;

/// Proof recorded for a binding. Only [`BindingProof::OfficialDeviceAssociation`]
/// permits automatic binding; [`BindingProof::ExplicitConfirmation`] is created
/// solely by [`UuBindingEngine::confirm_bind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BindingProof {
    OfficialDeviceAssociation {
        device_id: String,
        source: String,
        field: String,
    },
    ExplicitConfirmation {
        device_id: String,
        confirmed_at_ms: u64,
    },
}

impl BindingProof {
    #[must_use]
    pub fn is_official(&self) -> bool {
        matches!(self, Self::OfficialDeviceAssociation { .. })
    }

    #[must_use]
    pub fn is_explicit(&self) -> bool {
        matches!(self, Self::ExplicitConfirmation { .. })
    }

    #[must_use]
    pub fn device_id(&self) -> &str {
        match self {
            Self::OfficialDeviceAssociation { device_id, .. }
            | Self::ExplicitConfirmation { device_id, .. } => device_id,
        }
    }
}

/// One verified device<->window binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundUuSession {
    pub device_id: String,
    pub instance: WindowInstanceId,
    pub stage_hwnd: isize,
    pub label: String,
    pub bound_at_ms: u64,
    pub binding_proof: BindingProof,
}

/// Expired binding record returned by [`UuBindingEngine::verify_or_expire_bindings`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpiredBinding {
    pub device_id: String,
    pub previous: BoundUuSession,
    /// `"window_instance_gone"`, `"hwnd_reused"`, `"stage_changed"`,
    /// `"official_device_conflict"`, or `"official_device_inactive"`.
    pub reason: String,
    pub replacement_instance: Option<WindowInstanceId>,
}

/// Candidate window presented for explicit confirmation (never silently bound).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuBindingCandidate {
    pub instance: WindowInstanceId,
    pub stage_hwnd: isize,
    pub label: String,
    pub state: UuWindowState,
    pub thumbnail_png: Option<Vec<u8>>,
}

impl UuBindingCandidate {
    #[must_use]
    pub fn from_session(session: &ClassifiedUuWindow, thumbnail_png: Option<Vec<u8>>) -> Self {
        Self {
            instance: session.instance,
            stage_hwnd: session.stage_hwnd,
            label: session.label.clone(),
            state: session.state,
            thumbnail_png,
        }
    }
}

/// Result of [`UuBindingEngine::connect_and_bind`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UuConnectOutcome {
    Bound {
        session: BoundUuSession,
        reused_existing: bool,
    },
    Candidate {
        device_id: String,
        candidates: Vec<UuBindingCandidate>,
        reason: String,
    },
    PendingWindow {
        device_id: String,
        reason: String,
    },
}

/// Short-lived record of a UU connect operation that may spawn a new window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectAttribution {
    pub id: u64,
    pub device_id: String,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

/// Result of [`UuBindingEngine::disconnect_device_safe`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UuDisconnectReport {
    pub device_id: String,
    pub status_snapshot: UuycDeviceStatusSnapshot,
    /// True only when the post-disconnect status readback succeeded and this
    /// device ID is not connected.
    pub target_gone: bool,
    pub sibling_connected_ids: Vec<String>,
    pub lost_sibling_ids: Vec<String>,
    pub binding_expired: Option<BoundUuSession>,
    /// True only when residual window topology was actually sampled AFTER the
    /// disconnect command completed.
    pub residual_windows_observed: bool,
    /// Residual UU windows observed after disconnect completed.
    /// `None` when no topology provider was supplied or the post-disconnect
    /// snapshot failed (residual window state is unknown, never falsely empty).
    pub lingering_windows: Option<Vec<WindowInstanceId>>,
    pub warnings: Vec<String>,
}

/// Injectable topology snapshot provider so binding tests never need real GUI
/// windows.
pub trait UuTopologyProvider: Send + Sync {
    fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError>;

    /// Returns visible monitor rectangles and work areas for dynamic rescue bounds.
    /// Defaults to live Win32 monitor enumeration on Windows when not overridden by a provider.
    fn monitors(&self) -> Result<Vec<crate::uu::topology::MonitorRect>, RemoteDriverError> {
        #[cfg(windows)]
        {
            crate::uu::topology::enumerate_live_monitors()
        }
        #[cfg(not(windows))]
        {
            Ok(Vec::new())
        }
    }
}

impl<F> UuTopologyProvider for F
where
    F: Fn() -> Result<UuTopologySnapshot, RemoteDriverError> + Send + Sync,
{
    fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError> {
        self()
    }
}

impl UuTopologyProvider for UuTopologySnapshot {
    fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError> {
        Ok(self.clone())
    }
}

fn live_candidate_thumbnail(session: &ClassifiedUuWindow) -> Option<Vec<u8>> {
    crate::uu::win32_bridge::capture_uu_window_png(
        session.hwnd,
        Some(session.canvas_bounds),
        &crate::uu::frame_math::BlackBarOptions::default(),
    )
}

/// Production topology provider backed by live Win32 window and monitor
/// enumeration.
#[derive(Clone, Copy, Debug, Default)]
pub struct LiveUuTopologyProvider;

impl UuTopologyProvider for LiveUuTopologyProvider {
    fn snapshot(&self) -> Result<UuTopologySnapshot, RemoteDriverError> {
        #[cfg(windows)]
        {
            let raw = crate::uu::topology::enumerate_live_uu_windows()?;
            let monitors = crate::uu::topology::enumerate_live_monitors()?;
            Ok(crate::uu::topology::classify_uu_windows(&raw, &monitors))
        }
        #[cfg(not(windows))]
        {
            Err(RemoteDriverError::Unsupported(
                "Live UU topology provider is only supported on Windows".to_owned(),
            ))
        }
    }

    fn monitors(&self) -> Result<Vec<crate::uu::topology::MonitorRect>, RemoteDriverError> {
        #[cfg(windows)]
        {
            crate::uu::topology::enumerate_live_monitors()
        }
        #[cfg(not(windows))]
        {
            Err(RemoteDriverError::Unsupported(
                "Live UU monitor enumeration is only supported on Windows".to_owned(),
            ))
        }
    }
}

/// Computes the required input domains for write actions targeting a UU device:
/// `[remote:uu-device:<id>, local:desktop]` with `requires_local_desktop = true`.
#[must_use]
pub fn required_write_domains(device_id: &str) -> InputDomainRequirement {
    RemoteTargetKey::UuDevice {
        device_id: device_id.trim().to_owned(),
    }
    .write_input_domains()
}

struct AttributionQueue {
    seq: u64,
    ttl_ms: u64,
    entries: VecDeque<ConnectAttribution>,
}

impl AttributionQueue {
    fn new(ttl_ms: u64) -> Self {
        Self {
            seq: 0,
            ttl_ms,
            entries: VecDeque::new(),
        }
    }

    fn begin(&mut self, device_id: &str, now_ms: u64) -> u64 {
        self.seq = self.seq.saturating_add(1);
        let id = self.seq;
        self.entries.push_back(ConnectAttribution {
            id,
            device_id: device_id.to_owned(),
            started_at_ms: now_ms,
            finished_at_ms: None,
        });
        self.prune(now_ms);
        id
    }

    fn finish(&mut self, id: u64, now_ms: u64) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == id) {
            entry.finished_at_ms = Some(now_ms);
        }
        self.prune(now_ms);
    }

    fn prune(&mut self, now_ms: u64) {
        let ttl = self.ttl_ms;
        self.entries.retain(|entry| match entry.finished_at_ms {
            None => true,
            Some(finished) => now_ms.saturating_sub(finished) <= ttl,
        });
    }

    fn snapshot(&mut self, now_ms: u64) -> Vec<ConnectAttribution> {
        self.prune(now_ms);
        self.entries.iter().cloned().collect()
    }
}

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

enum ReuseVerdict {
    Reuse,
    Invalidate(String),
}

enum ReuseCheck {
    Reused(BoundUuSession),
    Proceed,
}

/// Decides whether a still-live topology binding can be reused without
/// re-running `device connect`, using the current `uuyc-cli device status`
/// readback to eliminate contradictions (device disconnected, hwnd attributed
/// to another device, or official hwnd mismatch).
fn evaluate_reuse_status(
    device_id: &str,
    existing: &BoundUuSession,
    status: &UuycDeviceStatusSnapshot,
) -> ReuseVerdict {
    // Even when a partial/mixed status response marks `status_unavailable`,
    // any positive attribution parsed from the same response proving another
    // device owns this window or this device owns a different window MUST
    // immediately invalidate the stale binding rather than reusing it.
    if let Some((other_id, _)) = status
        .connected_window_hwnds
        .iter()
        .find(|(other_id, hwnd)| other_id.as_str() != device_id && **hwnd == existing.instance.hwnd)
    {
        return ReuseVerdict::Invalidate(format!(
            "bound hwnd {:#x} for '{device_id}' is attributed by uuyc-cli status to another device '{other_id}'",
            existing.instance.hwnd
        ));
    }
    if let Some(official_hwnd) = status.official_window_hwnd
        && official_hwnd != existing.instance.hwnd
    {
        return ReuseVerdict::Invalidate(format!(
            "uuyc-cli status reports window hwnd {official_hwnd:#x} for '{device_id}', which differs from bound hwnd {:#x}",
            existing.instance.hwnd
        ));
    }
    if status.is_status_unavailable() {
        // Topology instance/stage consistency was already verified by
        // `verify_or_expire_bindings`, and no positive contradiction exists in
        // this snapshot; cautiously keep the verified live binding instead of
        // reconnecting blindly while CLI status is temporarily unavailable.
        return ReuseVerdict::Reuse;
    }
    if status.is_explicitly_disconnected() {
        return ReuseVerdict::Invalidate(format!(
            "uuyc-cli status explicitly reports '{device_id}' disconnected"
        ));
    }
    if !status.is_connected() {
        return ReuseVerdict::Invalidate(format!(
            "uuyc-cli status does not confirm '{device_id}' connected"
        ));
    }
    ReuseVerdict::Reuse
}

/// Optional thumbnail capture hook used to populate `Candidate.thumbnail_png`.
type ThumbnailHook = Arc<dyn Fn(&ClassifiedUuWindow) -> Option<Vec<u8>> + Send + Sync>;

/// Stateful anti-hijack binding engine for UU Remote devices.
pub struct UuBindingEngine {
    bindings: RwLock<HashMap<String, BoundUuSession>>,
    connect_lock: tokio::sync::Mutex<()>,
    attribution: Mutex<AttributionQueue>,
    now_ms: Box<dyn Fn() -> u64 + Send + Sync>,
    thumbnail_hook: Option<ThumbnailHook>,
}

impl Default for UuBindingEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl UuBindingEngine {
    fn with_clock_and_ttl(
        now_ms: impl Fn() -> u64 + Send + Sync + 'static,
        ttl_ms: u64,
    ) -> Self {
        Self {
            bindings: RwLock::new(HashMap::new()),
            connect_lock: tokio::sync::Mutex::new(()),
            attribution: Mutex::new(AttributionQueue::new(ttl_ms)),
            now_ms: Box::new(now_ms),
            thumbnail_hook: None,
        }
    }

    /// Creates an engine using the system clock and default attribution TTL.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock_and_ttl(system_now_ms, DEFAULT_ATTRIBUTION_TTL_MS)
    }

    /// Creates an engine with an injectable millisecond clock (for deterministic tests).
    #[must_use]
    pub fn with_now_ms(now_ms: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self::with_clock_and_ttl(now_ms, DEFAULT_ATTRIBUTION_TTL_MS)
    }

    /// Creates an engine with a custom attribution retention TTL.
    #[must_use]
    pub fn with_attribution_ttl_ms(ttl_ms: u64) -> Self {
        Self::with_clock_and_ttl(system_now_ms, ttl_ms)
    }

    /// Configures an optional thumbnail capture hook used to populate
    /// [`UuBindingCandidate::thumbnail_png`] for candidate windows.
    ///
    /// The default engine has no hook (pure/side-effect-free for tests). Use
    /// [`Self::with_live_thumbnail_capture`] for the real non-activating Win32
    /// capture path.
    #[must_use]
    pub fn with_thumbnail_hook(
        mut self,
        hook: impl Fn(&ClassifiedUuWindow) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        self.thumbnail_hook = Some(Arc::new(hook));
        self
    }

    /// Configures candidate thumbnails to be captured through the real
    /// non-activating Win32 capture pipeline (`capture_uu_window_png`).
    #[must_use]
    pub fn with_live_thumbnail_capture(self) -> Self {
        self.with_thumbnail_hook(live_candidate_thumbnail)
    }

    fn candidate_for_session(&self, session: &ClassifiedUuWindow) -> UuBindingCandidate {
        let thumbnail_png = self
            .thumbnail_hook
            .as_ref()
            .and_then(|hook| hook(session));
        UuBindingCandidate::from_session(session, thumbnail_png)
    }

    fn now(&self) -> u64 {
        (self.now_ms)()
    }

    /// Returns a clone of the current binding for `device_id`.
    #[must_use]
    pub fn binding(&self, device_id: &str) -> Option<BoundUuSession> {
        self.bindings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .get(device_id)
            .cloned()
    }

    /// Returns all active bindings.
    #[must_use]
    pub fn active_bindings(&self) -> Vec<BoundUuSession> {
        self.bindings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// Returns the binding currently holding `instance`, if any.
    #[must_use]
    pub fn binding_for_instance(&self, instance: &WindowInstanceId) -> Option<BoundUuSession> {
        self.bindings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .find(|bound| bound.instance == *instance)
            .cloned()
    }

    /// Returns recent short-lived connect attribution records, pruning expired
    /// finished entries against the configured TTL.
    #[must_use]
    pub fn recent_connect_attributions(&self) -> Vec<ConnectAttribution> {
        let now = self.now();
        self.attribution
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot(now)
    }

    fn begin_attribution(&self, device_id: &str, now_ms: u64) -> u64 {
        self.attribution
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .begin(device_id, now_ms)
    }

    fn finish_attribution(&self, id: u64, now_ms: u64) {
        self.attribution
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .finish(id, now_ms);
    }

    /// Verifies an existing live binding against the current CLI status.
    /// Returns `Reused` when conflict-free, or removes the stale/conflicting
    /// binding and returns `Proceed` so the normal connect/candidate flow runs.
    fn check_reuse_status(
        &self,
        device_id: &str,
        status: &UuycDeviceStatusSnapshot,
    ) -> ReuseCheck {
        let Some(existing) = self.binding(device_id) else {
            return ReuseCheck::Proceed;
        };
        match evaluate_reuse_status(device_id, &existing, status) {
            ReuseVerdict::Reuse => ReuseCheck::Reused(existing),
            ReuseVerdict::Invalidate(reason) => {
                self.bindings
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(device_id);
                tracing::warn!(
                    device_id = %device_id,
                    reason = %reason,
                    "invalidated existing UU binding before reuse/connect"
                );
                ReuseCheck::Proceed
            }
        }
    }

    /// Immediately expires any binding whose exact [`WindowInstanceId`] is no
    /// longer in `topology`, including numeric HWND reuse where `pid`,
    /// `process_start_time_100ns`, or `instance_generation` changed.
    ///
    /// Also expires a binding when the same outer window instance reports:
    /// - a changed inner `stage_hwnd` (`"stage_changed"`),
    /// - an `official_device_id` naming a different device
    ///   (`"official_device_conflict"`), or
    /// - an explicit inactive official state (`"official_device_inactive"`).
    ///
    /// Existing bindings are never silently rewritten with a new stage or label;
    /// a changed/conflicting window must be re-attributed with fresh evidence.
    pub fn verify_or_expire_bindings(&self, topology: &UuTopologySnapshot) -> Vec<ExpiredBinding> {
        let live_by_instance: HashMap<WindowInstanceId, &ClassifiedUuWindow> = topology
            .sessions
            .iter()
            .map(|session| (session.instance, session))
            .collect();
        let live_by_hwnd: HashMap<isize, &ClassifiedUuWindow> = topology
            .sessions
            .iter()
            .map(|session| (session.hwnd, session))
            .collect();

        let mut guard = self.bindings.write().unwrap_or_else(|p| p.into_inner());
        let mut expired_entries: Vec<(String, BoundUuSession, String, Option<WindowInstanceId>)> =
            Vec::new();
        for (device_id, bound) in guard.iter() {
            if let Some(session) = live_by_instance.get(&bound.instance) {
                if let Some(official) = session.official_device_id.as_deref() {
                    if official != device_id.as_str() {
                        expired_entries.push((
                            device_id.clone(),
                            bound.clone(),
                            "official_device_conflict".to_owned(),
                            None,
                        ));
                        continue;
                    }
                    if session.official_connected == Some(false) {
                        expired_entries.push((
                            device_id.clone(),
                            bound.clone(),
                            "official_device_inactive".to_owned(),
                            None,
                        ));
                        continue;
                    }
                } else if session.official_connected == Some(false) {
                    expired_entries.push((
                        device_id.clone(),
                        bound.clone(),
                        "official_device_inactive".to_owned(),
                        None,
                    ));
                    continue;
                }
                if session.stage_hwnd != bound.stage_hwnd {
                    expired_entries.push((
                        device_id.clone(),
                        bound.clone(),
                        "stage_changed".to_owned(),
                        None,
                    ));
                    continue;
                }
                // Same exact instance, same stage, non-conflicting active
                // official association: keep binding unchanged.
                continue;
            }
            let replacement = live_by_hwnd
                .get(&bound.instance.hwnd)
                .map(|session| session.instance);
            let reason = if replacement.is_some() {
                "hwnd_reused"
            } else {
                "window_instance_gone"
            };
            expired_entries.push((
                device_id.clone(),
                bound.clone(),
                reason.to_owned(),
                replacement,
            ));
        }

        let mut expired = Vec::with_capacity(expired_entries.len());
        for (device_id, previous, reason, replacement_instance) in expired_entries {
            guard.remove(&device_id);
            expired.push(ExpiredBinding {
                device_id,
                previous,
                reason,
                replacement_instance,
            });
        }
        expired
    }

    /// Explicitly binds a live window instance to `device_id` after verifying
    /// the instance exists in `topology` and is not already bound to another
    /// device.
    pub fn confirm_bind(
        &self,
        device_id: &str,
        instance: WindowInstanceId,
        topology: &UuTopologySnapshot,
    ) -> Result<BoundUuSession, RemoteDriverError> {
        let safe_id = validate_uuyc_device_id(device_id)?;
        let _expired = self.verify_or_expire_bindings(topology);

        let session = topology.find_session_by_instance(&instance).ok_or_else(|| {
            let reused = topology
                .sessions
                .iter()
                .any(|s| s.hwnd == instance.hwnd && s.instance != instance);
            RemoteDriverError::TargetStopped {
                target_id: format!("uu:{}", instance.hwnd),
                reason: if reused {
                    format!(
                        "cannot bind: hwnd {:#x} now belongs to a different window instance (HWND reuse detected)",
                        instance.hwnd
                    )
                } else {
                    format!(
                        "cannot bind: window instance at hwnd {:#x} is not present in current topology",
                        instance.hwnd
                    )
                },
            }
        })?;

        if let Some(official) = session.official_device_id.as_deref()
            && official != safe_id
        {
            return Err(RemoteDriverError::InvalidArguments(format!(
                "cannot bind window instance at hwnd {:#x} to '{safe_id}': window metadata reports official device '{official}'",
                instance.hwnd
            )));
        }
        if session.official_connected == Some(false) {
            return Err(RemoteDriverError::TargetStopped {
                target_id: format!("uu:{}", instance.hwnd),
                reason: format!(
                    "cannot bind: window metadata reports device session inactive for '{safe_id}'; re-verify connection before binding"
                ),
            });
        }

        let now = self.now();
        let bound = BoundUuSession {
            device_id: safe_id.clone(),
            instance: session.instance,
            stage_hwnd: session.stage_hwnd,
            label: session.label.clone(),
            bound_at_ms: now,
            binding_proof: BindingProof::ExplicitConfirmation {
                device_id: safe_id.clone(),
                confirmed_at_ms: now,
            },
        };

        let mut guard = self.bindings.write().unwrap_or_else(|p| p.into_inner());
        for (other_device, existing) in guard.iter() {
            if other_device != &safe_id && existing.instance == instance {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "window instance at hwnd {:#x} is already bound to device '{other_device}'; refusing to hijack it for '{safe_id}'",
                    instance.hwnd
                )));
            }
        }
        guard.insert(safe_id, bound.clone());
        Ok(bound)
    }

    /// Connects one specific UU device under the UU-only attribution lock and
    /// attempts anti-hijack binding.
    ///
    /// Reuses an already-bound live instance without re-running connect ONLY
    /// after verifying `uuyc-cli device status` confirms this `device_id` is
    /// connected and no other device claims the bound window handle. If the CLI
    /// explicitly reports this device disconnected or another device claims the
    /// bound hwnd, the stale/conflicting binding is invalidated immediately and
    /// the normal connect/candidate flow runs.
    ///
    /// Returns `Bound` automatically ONLY when an authoritative official
    /// device<->window association field matches this `device_id`; otherwise
    /// returns `Candidate` (one or more heuristic windows) or `PendingWindow`.
    pub async fn connect_and_bind<E: UuycCliExecutor, T: UuTopologyProvider>(
        &self,
        executor: &E,
        cli_path: &Path,
        device_id: &str,
        topology: &T,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<UuConnectOutcome, RemoteDriverError> {
        let safe_id = validate_uuyc_device_id(device_id)?;

        let initial_topology = topology.snapshot()?;
        let _expired = self.verify_or_expire_bindings(&initial_topology);
        let mut prechecked_status: Option<UuycDeviceStatusSnapshot> = None;
        if self.binding(&safe_id).is_some() {
            let status = query_status_with_executor(
                executor,
                cli_path,
                &safe_id,
                timeout,
                cancel.clone(),
            )
            .await?;
            if let ReuseCheck::Reused(session) = self.check_reuse_status(&safe_id, &status) {
                return Ok(UuConnectOutcome::Bound {
                    session,
                    reused_existing: true,
                });
            }
            prechecked_status = Some(status);
        }

        let _connect_guard = self.connect_lock.lock().await;

        // Re-check after acquiring the serialized UU connect lock: another task
        // may have bound this device while we waited.
        let before_topology = topology.snapshot()?;
        let _expired = self.verify_or_expire_bindings(&before_topology);
        if self.binding(&safe_id).is_some() {
            let status = match prechecked_status.take() {
                Some(status) => status,
                None => {
                    query_status_with_executor(
                        executor,
                        cli_path,
                        &safe_id,
                        timeout,
                        cancel.clone(),
                    )
                    .await?
                }
            };
            if let ReuseCheck::Reused(session) = self.check_reuse_status(&safe_id, &status) {
                return Ok(UuConnectOutcome::Bound {
                    session,
                    reused_existing: true,
                });
            }
            prechecked_status = Some(status);
        }

        let before_status = match prechecked_status {
            Some(status) => status,
            None => {
                query_status_with_executor(executor, cli_path, &safe_id, timeout, cancel.clone())
                    .await?
            }
        };
        let before_connected_ids: HashSet<String> = before_status
            .connected_device_ids
            .iter()
            .cloned()
            .collect();
        let before_instances: HashSet<WindowInstanceId> = before_topology
            .sessions
            .iter()
            .map(|session| session.instance)
            .collect();

        let started_ms = self.now();
        let attribution_id = self.begin_attribution(&safe_id, started_ms);
        let connect_result = connect_device_with_executor(
            executor,
            cli_path,
            &safe_id,
            timeout,
            cancel.clone(),
        )
        .await;
        self.finish_attribution(attribution_id, self.now());
        let connect_response = connect_result?;

        let after_status =
            query_status_with_executor(executor, cli_path, &safe_id, timeout, cancel.clone())
                .await?;
        let after_topology = topology.snapshot()?;
        let _expired = self.verify_or_expire_bindings(&after_topology);

        if after_status.is_status_unavailable() {
            return Ok(UuConnectOutcome::PendingWindow {
                device_id: safe_id,
                reason: format!(
                    "status_unavailable after connect: {}",
                    after_status.error.as_deref().unwrap_or("unknown status error")
                ),
            });
        }
        if !after_status.is_connected() {
            return Ok(UuConnectOutcome::PendingWindow {
                device_id: safe_id,
                reason: "uuyc-cli status reported device explicitly disconnected after connect; no window bound"
                    .to_owned(),
            });
        }

        // Bindings held by other devices (after expiration) cannot be hijacked
        // even by an official status/connect window handle match.
        let bound_to_other: HashSet<WindowInstanceId> = self
            .bindings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(other_id, _)| other_id.as_str() != safe_id.as_str())
            .map(|(_, bound)| bound.instance)
            .collect();

        let connect_hwnd = extract_connect_official_hwnd(&connect_response, &safe_id);
        let status_hwnd = after_status.official_window_hwnd;

        // 1. Authoritative official device<->window association lookup across
        //    live sessions (after connect), requiring no conflicting metadata and
        //    no existing binding to another device.
        let mut official_matches: Vec<(&ClassifiedUuWindow, String, String)> = Vec::new();
        for session in &after_topology.sessions {
            if bound_to_other.contains(&session.instance) {
                continue;
            }
            if session.official_connected == Some(false) {
                continue;
            }
            if let Some(meta_device) = session.official_device_id.as_deref() {
                if meta_device == safe_id {
                    official_matches.push((
                        session,
                        "window_metadata".to_owned(),
                        "officialDeviceId".to_owned(),
                    ));
                }
                // A window whose official metadata names a different device must
                // never be matched through hwnd alone.
                continue;
            }
            if status_hwnd == Some(session.instance.hwnd) {
                official_matches.push((
                    session,
                    "uuyc_cli_status".to_owned(),
                    "window_hwnd".to_owned(),
                ));
            } else if connect_hwnd == Some(session.instance.hwnd) {
                official_matches.push((
                    session,
                    "uuyc_cli_connect".to_owned(),
                    "window_hwnd".to_owned(),
                ));
            }
        }

        if official_matches.len() == 1
            && let Some((session, source, field)) = official_matches.first()
        {
            let now = self.now();
            let bound = BoundUuSession {
                device_id: safe_id.clone(),
                instance: session.instance,
                stage_hwnd: session.stage_hwnd,
                label: session.label.clone(),
                bound_at_ms: now,
                binding_proof: BindingProof::OfficialDeviceAssociation {
                    device_id: safe_id.clone(),
                    source: source.clone(),
                    field: field.clone(),
                },
            };
            self.bindings
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .insert(safe_id, bound.clone());
            return Ok(UuConnectOutcome::Bound {
                session: bound,
                reused_existing: false,
            });
        }
        if official_matches.len() > 1 {
            let mut seen = HashSet::new();
            let mut candidates = Vec::new();
            for (session, _, _) in official_matches {
                if seen.insert(session.instance) {
                    candidates.push(self.candidate_for_session(session));
                }
            }
            return Ok(UuConnectOutcome::Candidate {
                device_id: safe_id,
                candidates,
                reason: "multiple authoritative official device<->window associations reported; explicit confirmation required"
                    .to_owned(),
            });
        }

        // 2. No authoritative association: compute genuine new window instances
        //    by full WindowInstanceId set difference (never by raw hwnd, count,
        //    title, or timing alone).
        let mut new_windows: Vec<&ClassifiedUuWindow> = after_topology
            .sessions
            .iter()
            .filter(|session| !before_instances.contains(&session.instance))
            .filter(|session| !bound_to_other.contains(&session.instance))
            .filter(|session| session.official_connected != Some(false))
            .filter(|session| {
                session
                    .official_device_id
                    .as_deref()
                    .is_none_or(|official| official == safe_id)
            })
            .collect();
        // Keep deterministic ordering by hwnd for stable candidate lists.
        new_windows.sort_by_key(|session| session.hwnd);

        if new_windows.is_empty() {
            let already_connected_note = if before_connected_ids.contains(&safe_id) {
                " (device was already reported connected before connect)"
            } else {
                ""
            };
            return Ok(UuConnectOutcome::PendingWindow {
                device_id: safe_id,
                reason: format!(
                    "no new UU window appeared after connect{already_connected_note}; existing windows (including old window A) were not auto-bound"
                ),
            });
        }

        let candidates: Vec<UuBindingCandidate> = new_windows
            .iter()
            .map(|session| self.candidate_for_session(session))
            .collect();
        let reason = if candidates.len() == 1 {
            "single new window without authoritative official device<->window association; timing/title heuristic only, explicit confirmation required".to_owned()
        } else {
            format!(
                "{} new windows without authoritative official device<->window association; explicit confirmation required",
                candidates.len()
            )
        };
        Ok(UuConnectOutcome::Candidate {
            device_id: safe_id,
            candidates,
            reason,
        })
    }

    /// Safely disconnects ONE specific device:
    /// 1. validates `device_id` BEFORE any CLI call (invalid/empty => zero calls)
    /// 2. captures sibling connected IDs before disconnect
    /// 3. runs `uuyc-cli device disconnect <id> --json` and re-reads `status`
    /// 4. verifies that specific ID is gone while reporting any lost siblings
    /// 5. expires the binding and samples residual windows from `topology` ONLY
    ///    AFTER the disconnect command completes (when a provider was supplied);
    ///    `None` or a failed snapshot leaves residual state explicitly unknown
    ///    (`residual_windows_observed = false`, `lingering_windows = None`)
    pub async fn disconnect_device_safe<E: UuycCliExecutor, T: UuTopologyProvider>(
        &self,
        executor: &E,
        cli_path: &Path,
        device_id: &str,
        topology: Option<&T>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<UuDisconnectReport, RemoteDriverError> {
        let safe_id = validate_uuyc_device_id(device_id)?;

        let before_status =
            query_status_with_executor(executor, cli_path, &safe_id, timeout, cancel.clone())
                .await?;
        let before_siblings: HashSet<String> = before_status
            .connected_device_ids
            .iter()
            .filter(|id| *id != &safe_id)
            .cloned()
            .collect();

        let snapshot =
            disconnect_device_with_executor(executor, cli_path, &safe_id, timeout, cancel).await?;

        let target_gone = !snapshot.is_status_unavailable() && !snapshot.is_connected();
        let sibling_connected_ids: Vec<String> = snapshot
            .connected_device_ids
            .iter()
            .filter(|id| *id != &safe_id)
            .cloned()
            .collect();
        let after_siblings: HashSet<String> = sibling_connected_ids.iter().cloned().collect();
        let mut warnings = Vec::new();
        let lost_sibling_ids: Vec<String> = if snapshot.is_status_unavailable() {
            warnings.push(
                "status_unavailable after disconnect: cannot verify target disconnect or sibling connections"
                    .to_owned(),
            );
            Vec::new()
        } else {
            let mut lost: Vec<String> = before_siblings
                .difference(&after_siblings)
                .cloned()
                .collect();
            lost.sort();
            for id in &lost {
                warnings.push(format!(
                    "sibling device '{id}' was connected before disconnect but is not reported connected afterward"
                ));
            }
            lost
        };

        let binding_expired = self
            .bindings
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&safe_id);

        // Residual window topology MUST be sampled only after the disconnect
        // command has completed; an absent/failed provider means unknown, not 0.
        let mut residual_windows_observed = false;
        let mut lingering_windows: Option<Vec<WindowInstanceId>> = None;
        match topology {
            Some(provider) => match provider.snapshot() {
                Ok(topology_after) => {
                    residual_windows_observed = true;
                    let mut lingering = Vec::new();
                    if let Some(bound) = &binding_expired
                        && topology_after.find_session_by_instance(&bound.instance).is_some()
                    {
                        lingering.push(bound.instance);
                    }
                    for session in &topology_after.sessions {
                        if session.official_device_id.as_deref() == Some(safe_id.as_str())
                            && !lingering.contains(&session.instance)
                        {
                            lingering.push(session.instance);
                        }
                    }
                    if !lingering.is_empty() {
                        warnings.push(format!(
                            "{} UU window(s) remain open after disconnecting '{safe_id}'; left untouched (no force-kill of unknown windows)",
                            lingering.len()
                        ));
                    }
                    lingering_windows = Some(lingering);
                }
                Err(err) => {
                    warnings.push(format!(
                        "post-disconnect topology snapshot failed; residual windows unobserved (unknown): {}",
                        redact_diagnostic_text(&err.to_string(), [])
                    ));
                }
            },
            None => {
                warnings.push(
                    "no topology provider supplied after disconnect; residual windows unobserved (unknown)"
                        .to_owned(),
                );
            }
        }

        Ok(UuDisconnectReport {
            device_id: safe_id,
            status_snapshot: snapshot,
            target_gone,
            sibling_connected_ids,
            lost_sibling_ids,
            binding_expired,
            residual_windows_observed,
            lingering_windows,
            warnings,
        })
    }

    /// Alias for [`Self::disconnect_device_safe`] emphasizing bind-state cleanup.
    pub async fn disconnect_and_unbind<E: UuycCliExecutor, T: UuTopologyProvider>(
        &self,
        executor: &E,
        cli_path: &Path,
        device_id: &str,
        topology: Option<&T>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<UuDisconnectReport, RemoteDriverError> {
        self.disconnect_device_safe(executor, cli_path, device_id, topology, timeout, cancel)
            .await
    }

    /// Instance-method convenience mirroring [`required_write_domains`].
    #[must_use]
    pub fn required_write_domains(&self, device_id: &str) -> InputDomainRequirement {
        required_write_domains(device_id)
    }
}
