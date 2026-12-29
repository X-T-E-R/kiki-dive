//! Canonical model-free DTOs for the four Kiki/Dive semantic surfaces
//! (Catalog & Lifecycle, Control & Input, Observation & Streaming, and
//! Derived Compatibility Views).
//!
//! Aligned 1:1 with `unified_dive_design_63a.md` (§2.3, §4.2–4.4, §6.1, §7).

use std::collections::BTreeMap;
use std::sync::Arc;

pub use cua_contract::arbiter::{
    ActorOrigin, ControlHolder, ControlKind, ControlPolicy, ControlState,
};
use cua_contract::{ArbiterError, MouseButton, PhysicalDomainKey, Rect};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Protocol version spoken by the versioned `cua-devices` sub-endpoint IPC.
pub const DEVICE_IPC_PROTOCOL_VERSION: u32 = 1;

/// Maximum micro-actions permitted in one `act` batch.
pub const MAX_ACTION_BATCH_STEPS: usize = 128;

/// Device target class (strictly physical/virtualized screen devices; browsers,
/// shells, and external MCP remain software capabilities outside the device tree).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    LocalDisplay,
    LocalWindow,
    UuRemote,
    PveVm,
    VncDesktop,
    V42Desktop,
    AndroidPhone,
}

/// How this target entered the directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetOrigin {
    System,
    Saved,
    Discovered,
    Paired,
    EphemeralWindow,
}

/// Discovery / reachability presence, strictly separated from [`ConnectionPhase`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPresence {
    Configured,
    Paired,
    Discovered,
    Online,
    Offline,
    Unknown,
}

/// Connection lifecycle phase for a target session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPhase {
    Detached,
    Connecting,
    Verifying,
    Ready,
    NeedsAuth,
    Stopped,
    Ambiguous,
    Degraded,
    Lost,
    Disconnecting,
}

/// Non-secret endpoint/routing descriptor for a target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetEndpoint {
    pub kind: String,
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_id: Option<String>,
}

/// Live connection state attached to a [`TargetRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionState {
    pub phase: ConnectionPhase,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self {
            phase: ConnectionPhase::Detached,
            generation: 0,
            live_ref: None,
            transport: None,
            reason: None,
        }
    }
}

/// Structured capability inventory separating static support, currently usable
/// operations, and explicit block reasons (never inferred solely from `online`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityState {
    #[serde(default)]
    pub supported: Vec<String>,
    #[serde(default)]
    pub usable: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked_by: BTreeMap<String, String>,
}

/// Physical and logical screen geometry versioned monotonically by `rev`.
pub type TargetGeometry = cua_screen_wire::TargetGeometry<Rect>;

/// Canonical directory record for a target device (63A §4.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetRecord {
    pub key: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub kind: DeviceKind,
    pub label: String,
    pub origin: TargetOrigin,
    pub saved: bool,
    #[serde(default)]
    pub endpoints: Vec<TargetEndpoint>,
    pub presence: TargetPresence,
    pub connection: ConnectionState,
    pub caps: CapabilityState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub geometry: Option<TargetGeometry>,
    #[serde(default)]
    pub input_domains: Vec<PhysicalDomainKey>,
    pub control: ControlState,
    pub revision: u64,
}

/// Target binding pinning an operation to a specific runtime instance, target key,
/// connection generation, and geometry revision (63A §4.2).
pub use cua_screen_wire::Binding;

/// Frame coordinate transform metadata attached to a [`FrameRef`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameTransform {
    pub delivered_px: (u32, u32),
    pub source_px: (u32, u32),
    pub content_rect: Rect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop_bounds: Option<Rect>,
    pub rotation: u16,
}

impl FrameTransform {
    /// Compare the observed source, not the ROI or scaled delivery raster, with live video.
    pub fn verify_source_geometry(&self, width: u32, height: u32, rotation: u16) -> Result<(), DeviceError> {
        if self.source_px != (width, height) || self.rotation != rotation || width == 0 || height == 0 {
            return Err(DeviceError::StaleObservation {
                reason: format!(
                    "frame source {}x{} @ {}°, live source {width}x{height} @ {rotation}°",
                    self.source_px.0, self.source_px.1, self.rotation
                ),
            });
        }
        Ok(())
    }
}

/// Authoritative reference to an observed frame used as an anti-stale geometry guard.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FrameRef {
    pub binding: Binding,
    /// `0` for passive observations (which must NEVER advance writer `observation_id`);
    /// monotonically increasing `>= 1` for active writer observations.
    pub observation_id: u64,
    pub source_seq: u64,
    pub captured_at_ms: u64,
    pub passive: bool,
    pub transform: FrameTransform,
}

/// Encoded image format for single-frame [`observe`](crate::DeviceRuntime::observe) calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameEncoding {
    #[default]
    Png,
    Jpeg,
    RgbaRaw,
}

/// Optional server-side visual overlay painted onto the final observed raster
/// before encoding. Omitted / `None` preserves zero-decode PNG passthrough.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveOverlay {
    #[default]
    None,
    Grid,
}

/// Options controlling `observe(binding, options)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObserveOptions {
    /// When `true`, strictly read-only passive observation that NEVER steals focus
    /// and NEVER advances the writer `observation_id`.
    #[serde(default)]
    pub passive: bool,
    #[serde(default)]
    pub encoding: FrameEncoding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<(u32, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roi: Option<Rect>,
    /// Explicit opt-in accessibility query (never implicitly enabled).
    #[serde(default)]
    pub include_accessibility: bool,
}

impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            passive: false,
            encoding: FrameEncoding::Png,
            quality: None,
            max_size: None,
            roi: None,
            include_accessibility: false,
        }
    }
}

/// Result of `observe(binding, options)` carrying zero-copy `Arc<[u8]>` frame payload.
#[derive(Clone, Debug)]
pub struct ObservedFrame {
    pub frame_ref: FrameRef,
    pub encoding: FrameEncoding,
    pub width: u32,
    pub height: u32,
    pub bytes: Arc<[u8]>,
    pub pointer: Option<(i32, i32)>,
    pub active_window_title: Option<String>,
}

/// Wire-serializable form of [`ObservedFrame`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WireObservedFrame {
    pub frame_ref: FrameRef,
    pub encoding: FrameEncoding,
    pub width: u32,
    pub height: u32,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<(i32, i32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window_title: Option<String>,
    /// Visual overlay already painted server-side onto `bytes` before encoding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_overlay: Option<ObserveOverlay>,
}

impl From<ObservedFrame> for WireObservedFrame {
    fn from(frame: ObservedFrame) -> Self {
        Self {
            frame_ref: frame.frame_ref,
            encoding: frame.encoding,
            width: frame.width,
            height: frame.height,
            bytes: frame.bytes.to_vec(),
            pointer: frame.pointer,
            active_window_title: frame.active_window_title,
            applied_overlay: None,
        }
    }
}

impl From<WireObservedFrame> for ObservedFrame {
    fn from(frame: WireObservedFrame) -> Self {
        Self {
            frame_ref: frame.frame_ref,
            encoding: frame.encoding,
            width: frame.width,
            height: frame.height,
            bytes: Arc::from(frame.bytes.into_boxed_slice()),
            pointer: frame.pointer,
            active_window_title: frame.active_window_title,
        }
    }
}

/// Freshness indicator for L0 snapshots (zero external probe).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotFreshness {
    Fresh,
    Stale,
    Cold,
    Refreshing,
}

/// Normalize an omitted/blank scope name into the single canonical `"default"` scope.
#[must_use]
pub fn normalize_scope(scope: &str) -> String {
    let trimmed = scope.trim();
    if trimmed.is_empty() {
        "default".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Scope selector for `snapshot(scope)` and target selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogScope {
    #[serde(default = "default_scope_name")]
    pub scope: String,
}

impl Default for CatalogScope {
    fn default() -> Self {
        Self {
            scope: default_scope_name(),
        }
    }
}

fn default_scope_name() -> String {
    "default".to_owned()
}

/// Configurable capacity and pacing knobs for [`crate::DeviceRuntime`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Bounded LRU capacity per idempotency ledger (`0` disables eviction cap / uses generous default).
    pub dedup_capacity: usize,
    /// Bounded broadcast/history ring size for `watch(after_rev)` before issuing `WatchEvent::Reset`.
    pub watch_history_capacity: usize,
    /// Default screen producer FPS when an offer omits `fps`.
    pub default_screen_fps: u32,
    /// Bounded per-adapter timeout in milliseconds when concurrently flushing held inputs
    /// on emergency stop, takeover, or lease release (`0` disables timeout).
    #[serde(default = "default_release_inputs_timeout_ms")]
    pub release_inputs_timeout_ms: u64,
}

fn default_release_inputs_timeout_ms() -> u64 {
    750
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            dedup_capacity: 2048,
            watch_history_capacity: 256,
            default_screen_fps: 15,
            release_inputs_timeout_ms: default_release_inputs_timeout_ms(),
        }
    }
}

/// Response from L0 `snapshot(scope)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SnapshotResponse {
    pub runtime_instance: Uuid,
    pub rev: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    pub records: Vec<TargetRecord>,
    pub freshness: SnapshotFreshness,
    pub emergency_latched: bool,
    pub emergency_epoch: u64,
    /// Per-adapter last discovery/refresh failure reasons (cleared when the adapter succeeds).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub adapter_errors: BTreeMap<String, String>,
}

/// Directory watch delta emitted by `watch(after_rev)` (with explicit `Reset` on lag).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchEvent {
    Upsert {
        rev: u64,
        record: TargetRecord,
    },
    Remove {
        rev: u64,
        key: String,
    },
    Selection {
        rev: u64,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected: Option<String>,
    },
    Emergency {
        rev: u64,
        latched: bool,
        epoch: u64,
        reason: String,
    },
    Reset {
        snapshot: SnapshotResponse,
    },
}

/// Target lifecycle operations exposed by Surface 1 (`lifecycle`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleOp {
    Refresh,
    Select,
    Pair,
    Connect,
    Disconnect,
    Reconnect,
    Forget,
    Bind,
    OpenClient,
}

/// Request envelope for target lifecycle operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleRequest {
    pub target: String,
    pub op: LifecycleOp,
    pub owner: String,
    pub call_id: String,
    #[serde(default = "default_scope_name")]
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Optional explicit non-blocking wait budget (0 = return `pending` immediately if async).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_ms: Option<u64>,
}

/// Terminal or in-flight status of a lifecycle operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleStatus {
    Ready,
    Pending,
    Cancelled,
    Unknown,
    Failed,
}

/// Receipt returned by `lifecycle(...)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LifecycleReceipt {
    pub operation_id: Uuid,
    pub status: LifecycleStatus,
    pub target_key: String,
    pub op: LifecycleOp,
    pub coalesced: bool,
    pub deduplicated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<TargetRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// Coordinate space used for pointer actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateMode {
    #[default]
    Normalized1000,
    Normalized01,
    TargetPixels,
    ImagePixels,
}

/// Identifies a Type step within a phone session using the action dedup key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasteReference {
    pub owner_id: String,
    pub call_id: String,
    #[serde(default)]
    pub step_index: usize,
}

/// One deterministic micro-action step inside [`ActionEnvelope`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionStep {
    Click {
        x: f64,
        y: f64,
        #[serde(default = "default_left_button")]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Move {
        x: f64,
        y: f64,
    },
    MouseDown {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default = "default_left_button")]
        button: MouseButton,
    },
    MouseUp {
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default = "default_left_button")]
        button: MouseButton,
    },
    Drag {
        start_x: f64,
        start_y: f64,
        end_x: f64,
        end_y: f64,
        #[serde(default = "default_left_button")]
        button: MouseButton,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
    },
    Type {
        text: String,
        #[serde(default)]
        submit: bool,
    },
    /// Independent receiver readback for a prior Android Type step (zero-based).
    ConfirmPaste {
        paste: PasteReference,
        consumed: bool,
    },
    Key {
        keys: Vec<String>,
    },
    KeyDown {
        key: String,
    },
    KeyUp {
        key: String,
    },
    HoldKey {
        key: String,
        duration_ms: u64,
    },
    Wait {
        duration_ms: u64,
    },
    ReleaseAll,
    /// Extended cross-device steps (Wave 1/2 adapters execute; local desktop reports unsupported).
    LongPress {
        x: f64,
        y: f64,
        duration_ms: u64,
    },
    Wake,
    Sleep,
    Launch {
        value: String,
    },
    OpenUrl {
        value: String,
    },
    Shell {
        argv: Vec<String>,
        #[serde(default)]
        root: bool,
    },
}

fn default_click_count() -> u8 {
    1
}

fn default_left_button() -> MouseButton {
    MouseButton::Left
}

/// Active write lease token returned by `DeviceRuntime::claim`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLease {
    pub lease_id: u64,
    pub runtime_instance: Uuid,
    pub owner_id: String,
    pub domains: Vec<PhysicalDomainKey>,
    pub epoch: u64,
    pub emergency_epoch: u64,
}

/// Signed envelope for executing `1..=MAX_ACTION_BATCH_STEPS` micro-actions on a bound target.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionEnvelope {
    pub binding: Binding,
    pub lease_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<u64>,
    pub owner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_ref: Option<FrameRef>,
    pub call_id: String,
    #[serde(default)]
    pub coordinate_mode: CoordinateMode,
    pub steps: Vec<ActionStep>,
    #[serde(default = "default_true")]
    pub observe_after: bool,
    /// None follows the target policy. Explicit false yields even with last-actor-wins.
    #[serde(default, alias = "override_soft_takeover")]
    pub override_human_takeover: Option<bool>,
}

fn default_true() -> bool {
    true
}

/// Exact delivery semantics distinguishing pre-dispatch refusal, accepted,
/// verified execution, and post-dispatch uncertainty (never auto-replayed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    NotDispatched,
    Accepted,
    ExecutedWithEvidence,
    Unknown,
}

/// Unconfirmed held-input cleanup diagnostic recorded when releasing inputs on a live
/// adapter fails or times out (H3: never pretend inputs were cleanly released).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupUnconfirmedInfo {
    pub target_key: String,
    pub adapter_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    pub reason: String,
    pub recorded_at_ms: u64,
}

/// Receipt returned by `DeviceRuntime::act`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub call_id: String,
    /// A clipboard restore actually pending for this action, including on partial delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste: Option<PasteReference>,
    pub delivery_status: DeliveryStatus,
    pub outcome: String,
    pub completed_steps: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_unknown_step: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<FrameRef>,
    pub deduplicated: bool,
    /// Diagnostic reason when `observe_after = true` failed or returned a stale pre-action frame (F4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observe_after_error: Option<String>,
    /// Diagnostic reason when ephemeral post-action held-input release failed on a live session (H3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_unconfirmed: Option<String>,
}

/// Receipt returned by `takeover`, `release`, `human_preempt_begin`, `human_gesture_end`, or `emergency_stop`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlTransitionReceipt {
    pub target_key: Option<String>,
    pub domains: Vec<PhysicalDomainKey>,
    pub control: Option<ControlState>,
    pub emergency_latched: bool,
    pub emergency_epoch: u64,
    pub revoked_epoch: u64,
    pub released_adapters: Vec<String>,
    /// Adapters whose held-input cleanup failed or timed out during this transition (H3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_unconfirmed: Vec<String>,
}

/// Window metadata returned by `LocalDesktopAdapter` window enumeration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LocalWindowEntry {
    pub hwnd: String,
    pub title: String,
    pub process_name: Option<String>,
    pub bounds: Rect,
    pub dpi: Option<f32>,
    pub elevated_uipi: bool,
    pub visible: bool,
}

/// Structured machine-readable error surface for `cua-devices`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum DeviceError {
    #[error("protocol version mismatch: client={client_version}, server={server_version}")]
    ProtocolVersionMismatch {
        client_version: u32,
        server_version: u32,
    },
    #[error("missing capability: {capability}")]
    UnsupportedCapability { capability: String },
    #[error("target not found: {target}")]
    TargetNotFound { target: String },
    #[error("invalid request: {message}")]
    InvalidRequest { message: String },
    #[error("duplicate call_id '{call_id}' with mismatched payload")]
    CallIdPayloadMismatch { call_id: String },
    #[error("stale observation: {reason}")]
    StaleObservation { reason: String },
    #[error("epoch revoked (expected >= {current_epoch}, got {supplied_epoch})")]
    EpochRevoked {
        current_epoch: u64,
        supplied_epoch: u64,
    },
    #[error("human takeover active on {domain}: {reason}")]
    HumanTakeoverActive { domain: String, reason: String },
    #[error("emergency stop is latched (epoch {epoch})")]
    EmergencyStopLatched { epoch: u64 },
    #[error("resource busy: {detail}")]
    ResourceBusy { detail: String },
    #[error("not permitted: {reason}")]
    NotPermitted { reason: String },
    #[error("target unavailable ({target}): {reason}")]
    TargetUnavailable { target: String, reason: String },
    #[error("uipi elevated window blocked: {detail}")]
    UipiElevatedWindow { detail: String },
    #[error("operation cancelled: {reason}")]
    Cancelled { reason: String },
    #[error("persistence rejected: {reason}")]
    PersistenceRejected { reason: String },
    #[error("transport failed before dispatch: {message}")]
    TransportBeforeDispatch { message: String },
    #[error("delivery unknown after write send: {message}")]
    DeliveryUnknownAfterSend { message: String },
    #[error("adapter failure: {message}")]
    AdapterFailure { message: String },
}

impl DeviceError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ProtocolVersionMismatch { .. } => "protocol_version_mismatch",
            Self::UnsupportedCapability { .. } => "unsupported_capability",
            Self::TargetNotFound { .. } => "target_not_found",
            Self::InvalidRequest { .. } => "invalid_request",
            Self::CallIdPayloadMismatch { .. } => "call_id_payload_mismatch",
            Self::StaleObservation { .. } => "stale_observation",
            Self::EpochRevoked { .. } => "epoch_revoked",
            Self::HumanTakeoverActive { .. } => "human_takeover_active",
            Self::EmergencyStopLatched { .. } => "emergency_stop_latched",
            Self::ResourceBusy { .. } => "resource_busy",
            Self::NotPermitted { .. } => "not_permitted",
            Self::TargetUnavailable { .. } => "target_unavailable",
            Self::UipiElevatedWindow { .. } => "uipi_elevated_window",
            Self::Cancelled { .. } => "cancelled",
            Self::PersistenceRejected { .. } => "persistence_rejected",
            Self::TransportBeforeDispatch { .. } => "transport_before_dispatch",
            Self::DeliveryUnknownAfterSend { .. } => "delivery_unknown_after_send",
            Self::AdapterFailure { .. } => "adapter_failure",
        }
    }
}

impl From<ArbiterError> for DeviceError {
    fn from(err: ArbiterError) -> Self {
        match err {
            ArbiterError::EmergencyStopLatched { epoch } => Self::EmergencyStopLatched { epoch },
            ArbiterError::EpochRevoked {
                current_epoch,
                supplied_epoch,
            } => Self::EpochRevoked {
                current_epoch,
                supplied_epoch,
            },
            ArbiterError::HumanTakeoverActive { domain, reason } => {
                Self::HumanTakeoverActive { domain, reason }
            }
            ArbiterError::NotPermitted { reason } => Self::NotPermitted { reason },
        }
    }
}

impl From<cua_screen_wire::StreamFrameError> for DeviceError {
    fn from(err: cua_screen_wire::StreamFrameError) -> Self {
        Self::InvalidRequest {
            message: err.to_string(),
        }
    }
}

/// Monotonic wall-clock timestamp helper in Unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    cua_contract::now_unix_ms()
}

/// True when `display_name` is empty or one of the auto-generated Android phone
/// placeholders (`<serial>`, `phone:<serial>`, `Android (<serial>)`,
/// `Android Phone (<serial>)`), ignoring leading/trailing whitespace and ASCII case.
#[must_use]
pub fn is_default_phone_display_name(display_name: &str, target_id: &str) -> bool {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let target_trimmed = target_id.trim();
    let serial = if target_trimmed.len() >= 6 && target_trimmed[..6].eq_ignore_ascii_case("phone:") {
        target_trimmed[6..].trim()
    } else {
        target_trimmed
    };
    if trimmed.eq_ignore_ascii_case(target_trimmed) || trimmed.eq_ignore_ascii_case(serial) {
        return true;
    }
    let default_android = format!("Android ({serial})");
    let default_android_phone = format!("Android Phone ({serial})");
    trimmed.eq_ignore_ascii_case(&default_android)
        || trimmed.eq_ignore_ascii_case(&default_android_phone)
}
