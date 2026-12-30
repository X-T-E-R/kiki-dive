//! Single-source host tool wiring for `kikidive`.
//!
//! One [`DiveToolCatalog`] owns every Form B tool declaration and invocation:
//! - B1 `send_user_message` / `send_artifact` (`builtin_send_user_message_entry`,
//!   `builtin_send_artifact_entry`);
//! - B3 Skydive display/focus controllers wrapped as [`DiveTool`] using the
//!   flat wire declarations from `cua_brain::skydive`;
//! - B4 cross-target runners (`Ego`, `AndroidPhoneAdapter`, `McpClientRegistry`,
//!   `GuardedRemoteTarget`) via [`TargetToolRunner`];
//! - native `desktop_observe` / `desktop_act` for `ToolChannel::Zenpi` backed by
//!   the live E1 service, `codec::declare`/`decode_call` and
//!   `FrameGate::compare_roi`.
//!
//! Two thin projections consume the same `Arc<FrozenToolView>`:
//! [`FrozenViewZenpiCatalog`] (+ [`DeliveryFallbackPort`]) for embedded `zenpi`
//! turns, and [`FrozenViewSkydiveExecutor`] for the Skydive decoupled session.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use cua_brain::catalog::{
    AcceptedDelivery, builtin_send_artifact_entry, builtin_send_user_message_entry, DeliveryPort,
    DiveTool, DiveToolCatalog, FrozenToolView, InvocationScope, SendArtifactArgs,
    SendUserMessageArgs, ToolCapability, ToolChannel, ToolConcurrency, ToolEntry,
    ToolError as CatalogToolError, TOOL_SEND_ARTIFACT, TOOL_SEND_USER_MESSAGE,
};
use cua_brain::codec::{self, DecodedActStep, DecodedStrokeSpan, Norm1000Rect};
use cua_brain::key_ref::{EnvAndFileKeyStore, KeyRef};
use cua_brain::skydive::{
    DisplayController, DisplayToolExecutor, FocusController, FocusToolExecutor, SessionFuture,
    SharedToolAuthorization, SkydiveToolCallRequest, SkydiveToolExecOutcome, SkydiveToolExecutor,
};
use cua_brain::turn_engine::{
    CallInvocationMeta, CatalogToolOutput, CatalogToolSpec, FallbackFinalRequest, FallbackPayload,
    FallbackPort, HostDeliveryTicket, PendingVisionFrame, ToolError as EngineToolError,
    ToolExecutionMode, ToolHost, ToolSideEffect, VisionFrameSlot, format_equal_length_ref,
};
use divekit_contract::{AxSummary, BatchCleanup, BatchReceipt, CaptureRequest, ClientIdentity, CoreAction, CoreIpcRequest, CoreIpcResponse, CursorCompositionMode, DesktopDirect, DesktopDirectCapabilities, DesktopDirectOutcome, DesktopDirectResponse, EffectiveA11yConfig, EffectiveMediaConfig, Envelope, ExecutionEpoch, ExecutionMode, ExecutionReceipt, HeldInputs, ImageFormat, InputDomain, IpcErrorCode, LeaseToken, MAX_BATCH_STEPS, MonitorInfo, NormPoint, ObservationMeta, ObserveViewRequest, Rect, ServiceCapabilities, SessionState, SettleOutcome, StepOutcome, StepReceipt, Target, ViewGeometry, WindowInfo};
use kiki_dive_contract::{ArtifactKind, DeliverySeverity, EffectiveDelivery, VisionA11ySettings};
use cua_targets::{
    TargetError, TargetToolDescriptor, TargetToolRunner,
};
use kiki_dive_runtime::config::{
    McpServerEntryConfig, McpTransportKind, PostActionMode, TargetDeviceKind, TargetsSettings,
    ToolsSettings,
};
use kiki_dive_runtime::daemon::{DaemonIpc as _, IpcRequest, IpcResponse, LocalIpcClient};
use kiki_dive_runtime::delivery::{ArcDeliveryPort, StoredEntryKind, UserMessageDeliveryService};
use divekit_desktop::desktop::Observation;
use divekit_frame::{FrameGate, RoiComparison};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::e1_client::{E1Client, E1ClientError};

/// Full capability set granted to a root host session (the single trusted host
/// decides which tools are visible through the frozen view filter).
#[must_use]
pub fn all_tool_capabilities() -> BTreeSet<ToolCapability> {
    BTreeSet::from([
        ToolCapability::HostDelivery,
        ToolCapability::ShellExecution,
        ToolCapability::ClipboardRead,
        ToolCapability::ClipboardWrite,
        ToolCapability::WindowQuery,
    ])
}

/// Protocol channels a mounted cross-target runner is projected onto.
#[must_use]
pub fn host_target_channels() -> BTreeSet<ToolChannel> {
    BTreeSet::from([ToolChannel::Zenpi, ToolChannel::Skydive])
}

/// Shared invocation parameters projected onto [`InvocationScope`] for every
/// catalog invocation on both protocol channels.
#[derive(Clone)]
pub struct HostInvocationConfig {
    pub session_id: String,
    pub task_id: String,
    pub epoch: ExecutionEpoch,
    pub granted_capabilities: BTreeSet<ToolCapability>,
    pub delivery_config: EffectiveDelivery,
    pub delivery_port: Option<Arc<dyn DeliveryPort>>,
    pub cancellation: CancellationToken,
}

impl HostInvocationConfig {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        task_id: impl Into<String>,
        epoch: ExecutionEpoch,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            task_id: task_id.into(),
            epoch,
            granted_capabilities: all_tool_capabilities(),
            delivery_config: EffectiveDelivery::default(),
            delivery_port: None,
            cancellation: CancellationToken::new(),
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    #[must_use]
    pub fn with_delivery_port(mut self, port: Arc<dyn DeliveryPort>) -> Self {
        self.delivery_port = Some(port);
        self
    }

    #[must_use]
    pub fn with_delivery_config(mut self, config: EffectiveDelivery) -> Self {
        self.delivery_config = config;
        self
    }

    #[must_use]
    pub fn with_granted_capabilities(mut self, capabilities: BTreeSet<ToolCapability>) -> Self {
        self.granted_capabilities = capabilities;
        self
    }

    /// Build one fresh [`InvocationScope`] for a single tool call.
    #[must_use]
    pub fn scope(
        &self,
        channel: ToolChannel,
        input_segment_id: &str,
        call_key: impl Into<String>,
        is_root_session: bool,
        cancellation: CancellationToken,
    ) -> InvocationScope {
        let mut delivery_config = self.delivery_config.clone();
        delivery_config.max_text_bytes =
            crate::operator::delivery::effective_max_text_bytes(delivery_config.max_text_bytes);
        InvocationScope::new(
            self.session_id.clone(),
            self.task_id.clone(),
            input_segment_id.to_owned(),
            call_key,
            channel,
            self.epoch,
            is_root_session,
            self.granted_capabilities.clone(),
            delivery_config,
            cancellation,
            self.delivery_port.clone(),
        )
    }
}

// ---------------------------------------------------------------------------
// B1 host delivery tools
// ---------------------------------------------------------------------------

/// Register the B1 `send_user_message` and `send_artifact` catalog entries.
pub fn register_builtin_delivery(catalog: &mut DiveToolCatalog) -> Result<(), CatalogToolError> {
    catalog.register_all(vec![
        builtin_send_user_message_entry(),
        builtin_send_artifact_entry(),
    ])
}

/// Register only the B1 host-delivery entries allowed by the engine permission
/// map (`send_user_message` / `send_artifact`).
pub fn register_delivery_tools_filtered(
    catalog: &mut DiveToolCatalog,
    allow_message: bool,
    allow_artifact: bool,
) -> Result<(), CatalogToolError> {
    let mut entries = Vec::new();
    if allow_message {
        entries.push(builtin_send_user_message_entry());
    }
    if allow_artifact {
        entries.push(builtin_send_artifact_entry());
    }
    catalog.register_all(entries)
}

/// Resolve one per-engine tool permission from `tools.permissions.<engine>.<id>`.
/// Every tool is allowed until the user switches it off.
#[must_use]
pub fn engine_permission(tools: &ToolsSettings, engine: &str, tool_id: &str) -> bool {
    tools
        .permissions
        .get(engine)
        .and_then(|engine_map| engine_map.get(tool_id))
        .copied()
        .unwrap_or(true)
}

// ---------------------------------------------------------------------------
// B3 Skydive display / focus controllers as DiveTools
// ---------------------------------------------------------------------------

fn flat_wire_to_catalog_declaration(wire: Value) -> Result<Value, CatalogToolError> {
    let object = wire.as_object().ok_or_else(|| {
        CatalogToolError::InvalidArguments("wire tool declaration must be a JSON object".into())
    })?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            CatalogToolError::InvalidArguments("wire tool declaration missing `name`".into())
        })?;
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.trim().is_empty())
        .ok_or_else(|| {
            CatalogToolError::InvalidArguments(format!(
                "wire tool declaration `{name}` missing `description`"
            ))
        })?;
    let parameters = object.get("parameters").cloned().ok_or_else(|| {
        CatalogToolError::InvalidArguments(format!(
            "wire tool declaration `{name}` missing `parameters`"
        ))
    })?;
    Ok(json!({
        "name": name,
        "description": description,
        "parameters": parameters,
    }))
}

struct SkydiveExecutorDiveTool {
    executor: Arc<dyn SkydiveToolExecutor>,
    tool_name: String,
    declaration: Value,
}

impl DiveTool for SkydiveExecutorDiveTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        Box::pin(async move {
            if scope.is_revoked() {
                return Err(CatalogToolError::Closed(format!(
                    "tool '{}' was revoked before execution",
                    self.tool_name
                )));
            }
            let call_id = if scope.call_key.trim().is_empty() {
                format!("host-{}", Uuid::new_v4().simple())
            } else {
                scope.call_key.clone()
            };
            let outcome = self
                .executor
                .execute_tool(SkydiveToolCallRequest {
                    call_id,
                    name: self.tool_name.clone(),
                    arguments: args,
                    input_video_capture_ntp_ms: None,
                })
                .await;
            match outcome {
                SkydiveToolExecOutcome::Succeeded { output, .. } => {
                    match serde_json::from_str::<Value>(&output) {
                        Ok(value) => Ok(value),
                        Err(_) => Ok(Value::String(output)),
                    }
                }
                SkydiveToolExecOutcome::Failed { code, message, .. } => {
                    let detail = format!("{code}: {message}");
                    if matches!(
                        code.as_str(),
                        "not_authorized"
                            | "unauthorized"
                            | "tool_revoked"
                            | "display_not_authorized"
                    ) {
                        Err(CatalogToolError::NotAuthorized(detail))
                    } else if code == "invalid_arguments" {
                        Err(CatalogToolError::InvalidArguments(detail))
                    } else if matches!(code.as_str(), "closed" | "cancelled") {
                        Err(CatalogToolError::Closed(detail))
                    } else {
                        Err(CatalogToolError::Internal(detail))
                    }
                }
            }
        })
    }
}

fn skydive_tool_concurrency(name: &str) -> ToolConcurrency {
    if matches!(name, "list_displays" | "window_query") {
        ToolConcurrency::ParallelReadOnly
    } else {
        ToolConcurrency::Sequential
    }
}

/// Project every flat wire declaration of a shared `cua_brain::skydive`
/// [`SkydiveToolExecutor`] into the single host [`DiveToolCatalog`]. Argument
/// validation and payload shaping stay inside the shared executor.
pub fn register_skydive_tool_executor(
    catalog: &mut DiveToolCatalog,
    executor: Arc<dyn SkydiveToolExecutor>,
) -> Result<(), CatalogToolError> {
    let channels = host_target_channels();
    let mut entries = Vec::new();
    for wire in executor.wire_tools() {
        let declaration = flat_wire_to_catalog_declaration(wire)?;
        let tool_name = declaration
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        entries.push(ToolEntry {
            tool: Arc::new(SkydiveExecutorDiveTool {
                executor: Arc::clone(&executor),
                tool_name: tool_name.clone(),
                declaration,
            }),
            required_capabilities: BTreeSet::new(),
            supported_channels: channels.clone(),
            root_session_only: false,
            concurrency: skydive_tool_concurrency(&tool_name),
        });
    }
    catalog.register_all(entries)
}

/// Wrap a `DisplayController` as catalog tools via the shared
/// `DisplayToolExecutor` (`list_displays` / `switch_display`).
pub fn register_display_tools(
    catalog: &mut DiveToolCatalog,
    controller: Arc<dyn DisplayController>,
) -> Result<(), CatalogToolError> {
    let executor: Arc<dyn SkydiveToolExecutor> = Arc::new(DisplayToolExecutor::new(controller));
    register_skydive_tool_executor(catalog, executor)
}

/// Wrap a `FocusController` as catalog tools via the shared
/// `FocusToolExecutor` (`window_query` / `focus_app` / `bind_target_window`).
pub fn register_focus_tools(
    catalog: &mut DiveToolCatalog,
    controller: Arc<dyn FocusController>,
) -> Result<(), CatalogToolError> {
    let executor: Arc<dyn SkydiveToolExecutor> = Arc::new(FocusToolExecutor::new(controller));
    register_skydive_tool_executor(catalog, executor)
}

// ---------------------------------------------------------------------------
// B4 cross-target runners
// ---------------------------------------------------------------------------

fn map_target_error(error: TargetError) -> CatalogToolError {
    let code = error.code();
    match error {
        TargetError::InvalidArguments(message) => CatalogToolError::InvalidArguments(message),
        TargetError::UnsupportedUnicodeText(_) => {
            CatalogToolError::InvalidArguments(format!("{code}: {error}"))
        }
        TargetError::NotFound { .. } => CatalogToolError::InvalidArguments(error.to_string()),
        TargetError::Cancelled { .. } => CatalogToolError::Closed(format!("{code}: {error}")),
        TargetError::Offline { .. } => CatalogToolError::Closed(format!("{code}: {error}")),
        TargetError::Unauthorized { .. }
        | TargetError::HumanTakeover { .. }
        | TargetError::ViewOnly { .. }
        | TargetError::ServerDisabled { .. }
        | TargetError::Disconnected { .. }
        | TargetError::ToolNotAllowed { .. } => {
            CatalogToolError::NotAuthorized(format!("{code}: {error}"))
        }
        TargetError::Timeout { .. }
        | TargetError::Protocol(_)
        | TargetError::Transport(_)
        | TargetError::NotStarted { .. }
        | TargetError::ExecutionFailed(_) => {
            CatalogToolError::Internal(format!("{code}: {error}"))
        }
    }
}

struct TargetRunnerTool {
    runner: Arc<dyn TargetToolRunner>,
    descriptor: TargetToolDescriptor,
    declaration: Value,
}

impl DiveTool for TargetRunnerTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        Box::pin(async move {
            let cancellation = scope.cancellation.clone();
            self.runner
                .invoke(&self.descriptor.name, args, cancellation)
                .await
                .map_err(map_target_error)
        })
    }
}

/// Register every currently authorized descriptor of `runner` into the single
/// catalog on `channels`. Read-only descriptors project as `ParallelReadOnly`.
pub fn register_target_runner(
    catalog: &mut DiveToolCatalog,
    runner: Arc<dyn TargetToolRunner>,
    channels: BTreeSet<ToolChannel>,
) -> Result<(), CatalogToolError> {
    let descriptors = runner.descriptors();
    let mut entries = Vec::with_capacity(descriptors.len());
    for descriptor in descriptors {
        descriptor
            .validate()
            .map_err(|error| CatalogToolError::InvalidArguments(error.to_string()))?;
        let declaration = descriptor.to_catalog_declaration();
        let concurrency = if descriptor.read_only {
            ToolConcurrency::ParallelReadOnly
        } else {
            ToolConcurrency::Sequential
        };
        entries.push(ToolEntry {
            tool: Arc::new(TargetRunnerTool {
                runner: Arc::clone(&runner),
                descriptor,
                declaration,
            }),
            required_capabilities: BTreeSet::new(),
            supported_channels: channels.clone(),
            root_session_only: false,
            concurrency,
        });
    }
    catalog.register_all(entries)
}

// ---------------------------------------------------------------------------
// Native desktop_observe / desktop_act (E1, Zenpi channel only)
// ---------------------------------------------------------------------------

/// Shared execution telemetry for the native desktop tools (feeds `BrainRunResult`
/// action counts, history ledger and B1 evidence receipt).
#[derive(Clone, Default)]
pub struct DesktopTelemetry {
    inner: Arc<Mutex<DesktopTelemetryInner>>,
}

#[derive(Default)]
struct DesktopTelemetryInner {
    actions: Vec<(CoreAction, StepOutcome)>,
    last_receipt: Option<ExecutionReceipt>,
    first_action_wall_ms: Option<u64>,
    first_reasoning_wall_ms: Option<u64>,
    first_visible_text_wall_ms: Option<u64>,
    first_complete_tool_call_wall_ms: Option<u64>,
    first_verified_effect_wall_ms: Option<u64>,
    completed_wall_ms: Option<u64>,
}

impl DesktopTelemetry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn actions(&self) -> Vec<(CoreAction, StepOutcome)> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .actions
            .clone()
    }

    #[must_use]
    pub fn last_receipt(&self) -> Option<ExecutionReceipt> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .last_receipt
            .clone()
    }

    #[must_use]
    pub fn actions_planned(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .actions
            .len()
    }

    #[must_use]
    pub fn actions_executed(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .actions
            .iter()
            .filter(|(_, outcome)| {
                matches!(
                    outcome,
                    StepOutcome::Executed | StepOutcome::AppliedUnverified
                )
            })
            .count()
    }

    #[must_use]
    pub fn first_action_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_action_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    pub fn record_reasoning_delta(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_reasoning_wall_ms
            .get_or_insert(wall_ms);
    }

    pub fn record_visible_text(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_visible_text_wall_ms
            .get_or_insert(wall_ms);
    }

    pub fn record_complete_tool_call(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_complete_tool_call_wall_ms
            .get_or_insert(wall_ms);
    }

    pub fn record_action(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_action_wall_ms
            .get_or_insert(wall_ms);
    }

    pub fn record_verified_effect(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_verified_effect_wall_ms
            .get_or_insert(wall_ms);
    }

    pub fn record_completed(&self, wall_ms: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .completed_wall_ms = Some(wall_ms);
    }

    #[must_use]
    pub fn first_reasoning_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_reasoning_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    #[must_use]
    pub fn first_visible_text_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_visible_text_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    #[must_use]
    pub fn first_complete_tool_call_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_complete_tool_call_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    #[must_use]
    pub fn first_verified_effect_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .first_verified_effect_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    #[must_use]
    pub fn completed_ms_since(&self, started_ms: u64) -> Option<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .completed_wall_ms
            .map(|at| at.saturating_sub(started_ms))
    }

    fn record_batch(
        &self,
        actions: &[CoreAction],
        receipt: &BatchReceipt,
        dispatch_wall_ms: u64,
        after_batch_wall_ms: u64,
    ) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(first_ms) =
            first_side_effect_dispatch_ms(actions, receipt, dispatch_wall_ms, after_batch_wall_ms)
        {
            inner.first_action_wall_ms.get_or_insert(first_ms);
        }
        for (index, action) in actions.iter().enumerate() {
            let outcome = receipt
                .items
                .iter()
                .find(|item| item.index == index)
                .map_or(StepOutcome::Planned, |item| item.outcome);
            inner.actions.push((action.clone(), outcome));
        }
        if let Some(last) = receipt
            .items
            .iter()
            .rev()
            .find_map(|item| item.receipt.clone())
        {
            inner.last_receipt = Some(last);
        }
    }
}

/// Compute the wall-clock timestamp of the first actually executed
/// side-effectful step in a batch, anchored at batch dispatch plus any
/// leading `wait_ms` before that step (excluding trailing `wait_ms` after it).
fn first_side_effect_dispatch_ms(
    actions: &[CoreAction],
    receipt: &BatchReceipt,
    dispatch_wall_ms: u64,
    after_batch_wall_ms: u64,
) -> Option<u64> {
    let first_idx = actions.iter().enumerate().find_map(|(index, action)| {
        if matches!(action, CoreAction::WaitMs(_) | CoreAction::Inspect { .. }) {
            return None;
        }
        let executed = receipt.items.iter().any(|item| {
            item.index == index
                && matches!(
                    item.outcome,
                    StepOutcome::Executed | StepOutcome::AppliedUnverified
                )
        });
        executed.then_some(index)
    })?;
    let leading_wait_ms: u64 = actions[..first_idx]
        .iter()
        .filter_map(|action| match action {
            CoreAction::WaitMs(ms) => Some(u64::from(*ms)),
            _ => None,
        })
        .fold(0_u64, u64::saturating_add);
    Some(
        dispatch_wall_ms
            .saturating_add(leading_wait_ms)
            .min(after_batch_wall_ms),
    )
}

/// Returns true only when a batch executed at least one real side-effectful
/// desktop step (never for pure `wait_ms`/`inspect`, `DryRun`/`Planned`, or
/// zero-executed/failed batches).
pub fn batch_has_side_effect(actions: &[CoreAction], receipt: &BatchReceipt) -> bool {
    actions.iter().enumerate().any(|(index, action)| {
        if matches!(action, CoreAction::WaitMs(_) | CoreAction::Inspect { .. }) {
            return false;
        }
        receipt.items.iter().any(|item| {
            item.index == index
                && matches!(
                    item.outcome,
                    StepOutcome::Executed
                        | StepOutcome::AppliedUnverified
                        | StepOutcome::InFlightUnknown
                )
        })
    })
}

#[derive(Clone)]
struct DesktopSnapshot {
    meta: ObservationMeta,
    frame: Arc<OnceLock<Option<Arc<image::RgbaImage>>>>,
    raw_image: Vec<u8>,
}

impl DesktopSnapshot {
    fn from_raw(meta: ObservationMeta, raw_image: Vec<u8>) -> Self {
        Self {
            meta,
            frame: Arc::new(OnceLock::new()),
            raw_image,
        }
    }

    fn decoded_frame(&self) -> Option<Arc<image::RgbaImage>> {
        self.frame
            .get_or_init(|| {
                if self.raw_image.is_empty() {
                    return None;
                }
                image::load_from_memory(&self.raw_image)
                    .ok()
                    .map(|decoded| Arc::new(decoded.to_rgba8()))
            })
            .clone()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum MonitorFocus {
    /// Follow the current foreground window, reusing its last monitor as the next capture hint.
    #[default]
    Automatic,
    /// Focused on one connected monitor ID while keeping all monitors shared.
    Monitor(String),
    /// Explicitly switched to the full virtual desktop via `monitor_id: "all"|"virtual"|"*"`.
    VirtualDesktop,
}

fn parse_monitor_focus(raw: &str) -> MonitorFocus {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("all")
        || trimmed.eq_ignore_ascii_case("virtual")
        || trimmed == "*"
    {
        MonitorFocus::VirtualDesktop
    } else {
        MonitorFocus::Monitor(trimmed.to_owned())
    }
}

fn rect_intersection(a: Rect, b: Rect) -> Option<Rect> {
    let left = i64::from(a.x).max(i64::from(b.x));
    let top = i64::from(a.y).max(i64::from(b.y));
    let right = (i64::from(a.x) + i64::from(a.width)).min(i64::from(b.x) + i64::from(b.width));
    let bottom = (i64::from(a.y) + i64::from(a.height)).min(i64::from(b.y) + i64::from(b.height));
    (right > left && bottom > top).then(|| Rect {
        x: left as i32,
        y: top as i32,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

fn rect_intersection_area(a: Rect, b: Rect) -> u64 {
    rect_intersection(a, b).map_or(0, |rect| u64::from(rect.width) * u64::from(rect.height))
}

fn primary_monitor_id(monitors: &[MonitorInfo]) -> Option<String> {
    monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .map(|m| m.id.clone())
}

fn select_monitor_for_window(
    monitors: &[MonitorInfo],
    active_window: Option<&WindowInfo>,
) -> Option<String> {
    if monitors.is_empty() {
        return None;
    }
    if let Some(win_bounds) = active_window.and_then(|w| w.bounds)
        && win_bounds.width > 0
        && win_bounds.height > 0
    {
        let mut best: Option<(&MonitorInfo, u64)> = None;
        for monitor in monitors {
            let area = rect_intersection_area(monitor.bounds, win_bounds);
            if area == 0 {
                continue;
            }
            let replace = match best {
                None => true,
                Some((prev, prev_area)) => {
                    area > prev_area || (area == prev_area && monitor.primary && !prev.primary)
                }
            };
            if replace {
                best = Some((monitor, area));
            }
        }
        if let Some((monitor, _)) = best {
            return Some(monitor.id.clone());
        }
    }
    primary_monitor_id(monitors)
}

#[derive(Default)]
struct ConsecutiveMissTracker {
    window_id: Option<String>,
    pointed: bool,
    count: u32,
}

impl ConsecutiveMissTracker {
    fn record(&mut self, window_id: Option<&str>, target: Option<[u16; 2]>, missed: bool) -> u32 {
        if !missed {
            self.reset();
            return 0;
        }
        // Alternating between two neighboring fields is still one failed attempt sequence.
        if self.window_id.as_deref() == window_id && self.pointed == target.is_some() {
            self.count = self.count.saturating_add(1);
        } else {
            self.window_id = window_id.map(str::to_owned);
            self.pointed = target.is_some();
            self.count = 1;
        }
        self.count
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Computes a 2x-density same-frame zoom rectangle around a 0..1000 target point
/// (approx 320x240 image-px equivalent, shifted inward at screen edges, 63a §3.2/§3.3).
fn compute_auto_zoom_around(point: [u16; 2], delivered_px: (u32, u32)) -> Norm1000Rect {
    let img_w = delivered_px.0.max(1);
    let img_h = delivered_px.1.max(1);
    let width = ((320u64 * 1000) / u64::from(img_w)).clamp(160, 400) as u16;
    let height = ((240u64 * 1000) / u64::from(img_h)).clamp(160, 400) as u16;
    let x = point[0]
        .saturating_sub(width / 2)
        .min(1000u16.saturating_sub(width));
    let y = point[1]
        .saturating_sub(height / 2)
        .min(1000u16.saturating_sub(height));
    Norm1000Rect {
        x,
        y,
        width,
        height,
    }
}

/// Verified early-finish signal emitted when `desktop_act` explicitly requests
/// `finish_on_success: true`, every step strictly returns `StepOutcome::Executed`,
/// and independent post-action observation confirms a real screen/focus/edit change.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct EarlyFinishSignal {
    pub call_id: Option<String>,
    pub observation_id: u64,
    pub executed_steps: usize,
    pub screen_change: String,
    pub evidence: Vec<String>,
    pub summary: String,
}

struct DesktopShared {
    lease: Mutex<Option<LeaseToken>>,
    observation: Mutex<Option<DesktopSnapshot>>,
    active_zoom: Mutex<Option<DesktopSnapshot>>,
    monitor_focus: Mutex<MonitorFocus>,
    batch_counter: AtomicU64,
    miss_tracker: Mutex<ConsecutiveMissTracker>,
    cursor_kind: Mutex<Option<String>>,
    last_topology_hash: AtomicU64,
    early_finish: Mutex<Option<EarlyFinishSignal>>,
    /// Single-call turn eligibility set by `RouteBoundBackend` (`None` = unconstrained
    /// direct unit test; `Some(None)` = mixed/ineligible turn; `Some(Some(id))` = only
    /// that single `desktop_act` call may emit `early_finish: true`).
    early_finish_eligible_call: Mutex<Option<Option<String>>>,
}

/// Live physical geometry of the floating assistant card (NSH capsule) read
/// directly from the desktop window host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssistantCardSnapshot {
    pub rect: Rect,
    pub in_screenshots: Option<bool>,
}

/// Host bridge allowing `DesktopE1Runtime` to read the floating assistant
/// card's latest live physical rectangle (including mid-run height growth) and
/// temporarily dodge it clear of pointer/drag/stroke paths without overwriting
/// the user's saved position or disabling `Alt+T` / manual takeover.
pub trait AssistantCardDodgeBridge: Send + Sync {
    fn current_card(&self) -> Option<AssistantCardSnapshot>;
    fn place_temporarily(&self, target: Rect) -> Option<Rect>;
    fn set_active_paths(
        &self,
        _screen_bounds: Rect,
        _points: Vec<(i32, i32)>,
        _segments: Vec<((i32, i32), (i32, i32))>,
    ) {
    }
    fn clear_active_paths(&self) {}
}

struct ActiveCardPathsGuard<'a> {
    bridge: Option<&'a Arc<dyn AssistantCardDodgeBridge>>,
}

impl Drop for ActiveCardPathsGuard<'_> {
    fn drop(&mut self) {
        if let Some(bridge) = self.bridge {
            bridge.clear_active_paths();
        }
    }
}

struct ActCancelGuard {
    client: E1Client,
    shared: Arc<DesktopShared>,
    task_id: Uuid,
    armed: bool,
}

impl ActCancelGuard {
    fn new(client: E1Client, shared: Arc<DesktopShared>, task_id: Uuid) -> Self {
        Self {
            client,
            shared,
            task_id,
            armed: false,
        }
    }

    fn arm(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActCancelGuard {
    fn drop(&mut self) {
        if self.armed
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            let shared = Arc::clone(&self.shared);
            let task_id = self.task_id;
            handle.spawn(async move {
                let (_, cleanup, _) = cancel_active_with_parts(client, shared, task_id).await;
                if !cleanup.confirmed {
                    tracing::error!(
                        error = ?cleanup.error,
                        "dropped desktop_act future could not confirm held-input release"
                    );
                }
            });
        }
    }
}

struct ChunkInterruption {
    code: String,
    message: String,
    cancelled: bool,
}

struct ChunkedActOutcome {
    receipt: BatchReceipt,
    interruption: Option<ChunkInterruption>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowDelta {
    None,
    Switched,
    TitleOrState,
}

fn classify_window_delta(before: Option<&WindowInfo>, after: Option<&WindowInfo>) -> WindowDelta {
    match (before, after) {
        (None, None) => WindowDelta::None,
        (Some(_), None) | (None, Some(_)) => WindowDelta::Switched,
        (Some(a), Some(b)) if a.id != b.id => WindowDelta::Switched,
        (Some(a), Some(b)) if a.title != b.title => WindowDelta::TitleOrState,
        _ => WindowDelta::None,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ChangeRegions {
    roi: Option<bool>,
    full: Option<bool>,
    window_switched: bool,
    window_title_changed: bool,
}

struct AdaptiveSettleSnapshot {
    snapshot: DesktopSnapshot,
    settle: SettleOutcome,
    meaningful_change: bool,
    roi_changed: bool,
    full_changed: Option<bool>,
}

/// Live E1 desktop owner for the native desktop tools (`desktop_observe`, `desktop_act`,
/// and Form B `DesktopDirect` functions).
pub struct DesktopE1Runtime {
    client: E1Client,
    holder: ClientIdentity,
    task_id: Uuid,
    capabilities: ServiceCapabilities,
    direct_capabilities: DesktopDirectCapabilities,
    cursor_mode: CursorCompositionMode,
    with_vision: Arc<AtomicBool>,
    media: EffectiveMediaConfig,
    a11y: EffectiveA11yConfig,
    vision_a11y: VisionA11ySettings,
    vision_slot: Option<VisionFrameSlot>,
    assistant_card: Option<Arc<dyn AssistantCardDodgeBridge>>,
    shared: Arc<DesktopShared>,
    telemetry: DesktopTelemetry,
    post_action: kiki_dive_runtime::config::PostActionSettings,
    verify_roi: Option<Rect>,
    observe_only: bool,
    operator_mode: bool,
    action_delivery_tracker: Option<Arc<OperatorActionDeliveryTracker>>,
    in_flight_stream: Option<Arc<AtomicBool>>,
}

impl DesktopE1Runtime {
    #[must_use]
    pub fn new(
        client: E1Client,
        holder: ClientIdentity,
        task_id: Uuid,
        capabilities: ServiceCapabilities,
        with_vision: bool,
        lease: Option<LeaseToken>,
    ) -> Self {
        Self {
            client,
            holder,
            task_id,
            capabilities,
            direct_capabilities: DesktopDirectCapabilities::default(),
            cursor_mode: CursorCompositionMode::Native,
            with_vision: Arc::new(AtomicBool::new(with_vision)),
            media: kiki_dive_contract::default_byok_vision(),
            a11y: EffectiveA11yConfig::default(),
            vision_a11y: VisionA11ySettings::default(),
            vision_slot: None,
            assistant_card: None,
            shared: Arc::new(DesktopShared {
                lease: Mutex::new(lease),
                observation: Mutex::new(None),
                active_zoom: Mutex::new(None),
                monitor_focus: Mutex::new(MonitorFocus::Automatic),
                batch_counter: AtomicU64::new(0),
                miss_tracker: Mutex::new(ConsecutiveMissTracker::default()),
                cursor_kind: Mutex::new(None),
                last_topology_hash: AtomicU64::new(0),
                early_finish: Mutex::new(None),
                early_finish_eligible_call: Mutex::new(None),
            }),
            telemetry: DesktopTelemetry::default(),
            post_action: Default::default(),
            verify_roi: None,
            observe_only: false,
            operator_mode: false,
            action_delivery_tracker: None,
            in_flight_stream: None,
        }
    }

    /// Share the backend's in-flight streaming flag so this runtime knows it is
    /// hosted by `RouteBoundBackend`, which publishes read-only `list_windows`
    /// tail state (`last`) strictly on committed non-error tool turns.
    #[must_use]
    pub fn with_in_flight_stream(mut self, in_flight_stream: Arc<AtomicBool>) -> Self {
        self.in_flight_stream = Some(in_flight_stream);
        self
    }

    #[must_use]
    fn defers_readonly_tail_publish(&self) -> bool {
        self.in_flight_stream.is_some()
    }

    /// Mark whether this runtime belongs to an Operator contract run (which must
    /// never bypass Operator independent final verification via `finish_on_success`).
    #[must_use]
    pub fn with_operator_mode(mut self, operator_mode: bool) -> Self {
        self.operator_mode = operator_mode;
        self
    }

    #[must_use]
    pub fn is_operator_mode(&self) -> bool {
        self.operator_mode || self.action_delivery_tracker.is_some()
    }

    /// Configure compact vision-mode UIA summary budgets (default enabled: 40 nodes, depth 4, 180 ms).
    #[must_use]
    pub fn with_vision_a11y(mut self, vision_a11y: VisionA11ySettings) -> Self {
        self.vision_a11y = vision_a11y;
        self
    }

    #[must_use]
    pub(crate) fn default_include_accessibility(&self) -> bool {
        if self.is_vision_enabled() {
            self.vision_a11y.is_active()
        } else {
            true
        }
    }

    pub fn record_early_finish(&self, signal: EarlyFinishSignal) {
        *self
            .shared
            .early_finish
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(signal);
    }

    #[must_use]
    pub fn take_early_finish(&self) -> Option<EarlyFinishSignal> {
        self.shared
            .early_finish
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub fn clear_early_finish(&self) {
        *self
            .shared
            .early_finish
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Constrain `early_finish` emission to a single verified `desktop_act` call ID
    /// for the active model turn (`Some(id)` when eligible, `None` for mixed/non-act batches).
    pub fn set_eligible_early_finish_call_id(&self, call_id: Option<String>) {
        *self
            .shared
            .early_finish_eligible_call
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(call_id);
    }

    #[must_use]
    pub fn is_early_finish_call_eligible(&self, tool_call_id: Option<&str>) -> bool {
        let guard = self
            .shared
            .early_finish_eligible_call
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        match guard.as_ref() {
            // Direct unit test without a model turn runner: preserve existing standalone behavior.
            None => true,
            Some(Some(expected)) => tool_call_id == Some(expected.as_str()),
            Some(None) => false,
        }
    }

    #[must_use]
    pub fn peek_early_finish(&self) -> Option<EarlyFinishSignal> {
        self.shared
            .early_finish
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Attach a host-owned per-action delivery tracker (Operator v2 blueprint §六).
    #[must_use]
    pub fn with_action_delivery_tracker(
        mut self,
        tracker: Arc<OperatorActionDeliveryTracker>,
    ) -> Self {
        self.action_delivery_tracker = Some(tracker);
        self
    }

    /// Enforce physical zero-input mode: removes write tools and refuses lease acquisition.
    #[must_use]
    pub fn with_observe_only(mut self, observe_only: bool) -> Self {
        self.observe_only = observe_only;
        self
    }

    #[must_use]
    pub fn is_observe_only(&self) -> bool {
        self.observe_only
    }

    #[must_use]
    pub fn a11y_text_cap_chars(&self) -> usize {
        self.a11y.text_cap_chars
    }

    /// Capture a fresh, non-derived E1 observation directly for Operator host evidence verification.
    pub async fn observe_fresh_for_operator(
        &self,
        include_accessibility: bool,
    ) -> Result<(ObservationMeta, Vec<u8>), E1ClientError> {
        let monitor_id = self.focused_monitor_id();
        let request = ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id,
                max_size: None,
            },
            source_id: None,
            include_accessibility,
            max_accessibility_nodes: include_accessibility.then_some(self.a11y.max_nodes),
            max_accessibility_depth: include_accessibility.then_some(self.a11y.max_depth),
            accessibility_text_cap_chars: include_accessibility.then_some(self.a11y.text_cap_chars),
            accessibility_timeout_ms: include_accessibility.then_some(self.a11y.timeout_ms),
            ..Default::default()
        };
        let snapshot = self.capture_view_unbounded_a11y(request).await?;
        Ok((snapshot.meta, snapshot.raw_image))
    }

    /// Enumerate visible top-level window titles via read-only E1 `ListWindows`.
    pub async fn list_visible_window_titles(&self) -> Option<Vec<String>> {
        self.client.list_visible_window_titles().await
    }

    #[must_use]
    pub fn with_direct_capabilities(mut self, caps: DesktopDirectCapabilities) -> Self {
        self.direct_capabilities = caps;
        self
    }

    #[must_use]
    pub fn with_cursor_mode(mut self, mode: CursorCompositionMode) -> Self {
        self.cursor_mode = mode;
        self
    }

    #[must_use]
    pub fn direct_capabilities(&self) -> DesktopDirectCapabilities {
        self.direct_capabilities
    }

    #[must_use]
    pub fn with_post_action_policy(mut self, policy: kiki_dive_runtime::config::PostActionSettings) -> Self {
        self.post_action = policy;
        self
    }

    /// Judge whether an action changed the screen only by this virtual-desktop region.
    #[must_use]
    pub fn with_verify_roi(mut self, verify_roi: Option<Rect>) -> Self {
        self.verify_roi = verify_roi;
        self
    }

    /// Attach a host bridge for live floating assistant card geometry and
    /// temporary pointer/path dodging.
    #[must_use]
    pub fn with_assistant_card(
        mut self,
        bridge: Option<Arc<dyn AssistantCardDodgeBridge>>,
    ) -> Self {
        self.assistant_card = bridge;
        self
    }

    /// Seed an explicitly configured default monitor ID (e.g. from `control.monitor_id`).
    #[must_use]
    pub fn with_monitor_id(self, monitor_id: Option<String>) -> Self {
        if let Some(id) = monitor_id
            && !id.trim().is_empty()
        {
            self.set_monitor_focus(parse_monitor_focus(&id));
        }
        self
    }

    /// Currently remembered focused monitor ID (`None` before the first view or when explicitly
    /// viewing the full virtual desktop).
    #[must_use]
    pub fn focused_monitor_id(&self) -> Option<String> {
        match self.current_monitor_focus() {
            MonitorFocus::Monitor(id) => Some(id),
            MonitorFocus::Automatic => self.latest_observation().and_then(|meta| meta.monitor_id),
            MonitorFocus::VirtualDesktop => None,
        }
    }

    fn current_monitor_focus(&self) -> MonitorFocus {
        self.shared
            .monitor_focus
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_monitor_focus(&self, focus: MonitorFocus) {
        *self
            .shared
            .monitor_focus
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = focus;
    }

    async fn list_monitors(&self) -> Option<Vec<MonitorInfo>> {
        match self.client.inner().request(CoreIpcRequest::ListMonitors).await {
            Ok(CoreIpcResponse::Monitors(topology)) if !topology.monitors.is_empty() => {
                Some(topology.monitors)
            }
            _ => None,
        }
    }

    /// Update whether the currently executing candidate model accepts visual
    /// attachments (used when falling back between text-only and multimodal routes
    /// without re-capturing the desktop).
    pub fn set_vision_enabled(&self, enabled: bool) {
        self.with_vision.store(enabled, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_vision_enabled(&self) -> bool {
        self.with_vision.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn vision_a11y_budget(&self) -> Option<EffectiveA11yConfig> {
        self.vision_a11y.effective_budget()
    }

    /// Apply the resolved media budget (`max_edge` / `max_width` / `max_height`,
    /// encoding format and JPEG quality) to every observation request.
    #[must_use]
    pub fn with_media(mut self, media: EffectiveMediaConfig) -> Self {
        self.media = media;
        self
    }

    /// Apply the resolved accessibility budget (depth, nodes, text cap, timeout)
    /// used whenever accessibility summaries are requested.
    #[must_use]
    pub fn with_a11y(mut self, a11y: EffectiveA11yConfig) -> Self {
        self.a11y = a11y;
        self
    }

    /// Attach the shared [`VisionFrameSlot`] consumed by `MeteredVisionBackend`
    /// so tool-observed screenshots travel as native multimodal images.
    #[must_use]
    pub fn with_vision_slot(mut self, slot: VisionFrameSlot) -> Self {
        self.vision_slot = Some(slot);
        self
    }

    #[must_use]
    pub fn capabilities(&self) -> ServiceCapabilities {
        self.capabilities
    }

    #[must_use]
    pub fn telemetry(&self) -> DesktopTelemetry {
        self.telemetry.clone()
    }

    #[must_use]
    pub fn latest_observation(&self) -> Option<ObservationMeta> {
        self.shared
            .observation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|snapshot| snapshot.meta.clone())
    }

    /// Capture and record the initial desktop observation before the first turn,
    /// focusing the foreground window's monitor (or primary display) while keeping
    /// all connected monitors listed and switchable.
    pub async fn observe_initial(&self) -> Result<ObservationMeta, E1ClientError> {
        let include_accessibility = self.default_include_accessibility();
        let snapshot = self
            .observe_focused_with_context(include_accessibility, "initial_screen", None)
            .await?;
        Ok(snapshot.meta)
    }

    async fn observe_focused(
        &self,
        include_accessibility: bool,
    ) -> Result<DesktopSnapshot, E1ClientError> {
        self.observe_focused_with_context(include_accessibility, "desktop_observe", None)
            .await
    }

    async fn observe_focused_with_context(
        &self,
        include_accessibility: bool,
        source: &str,
        tool_call_id: Option<&str>,
    ) -> Result<DesktopSnapshot, E1ClientError> {
        let mut automatic = self.current_monitor_focus() == MonitorFocus::Automatic;
        let mut monitor_id = self.focused_monitor_id();
        if automatic && monitor_id.is_none() {
            monitor_id = self.list_monitors().await.as_deref().and_then(primary_monitor_id);
        }
        let request = |monitor_id| ObserveViewRequest {
            capture: CaptureRequest { monitor_id, max_size: None },
            include_accessibility,
            ..Default::default()
        };
        let snapshot = match self.capture_view(request(monitor_id.clone())).await {
            Ok(snapshot) => snapshot,
            Err(error @ E1ClientError::Ipc {
                code: IpcErrorCode::InvalidRequest | IpcErrorCode::StaleBinding, ..
            }) if monitor_id.is_some() => {
                let Some(monitors) = self.list_monitors().await else { return Err(error) };
                if monitors.iter().any(|m| Some(&m.id) == monitor_id.as_ref()) {
                    return Err(error);
                }
                // A disconnected display stops being a valid pin.
                automatic = true;
                self.set_monitor_focus(MonitorFocus::Automatic);
                self.capture_view(request(primary_monitor_id(&monitors))).await?
            }
            Err(error) => return Err(error),
        };
        if automatic && snapshot.meta.monitors.len() > 1
            && let Some(id) = select_monitor_for_window(
                &snapshot.meta.monitors, snapshot.meta.active_window.as_ref(),
            )
            && Some(&id) != snapshot.meta.monitor_id.as_ref()
        {
            // Don't publish the probe to either the model or the action channel.
            return self
                .observe_request_with_context(request(Some(id)), source, tool_call_id)
                .await;
        }
        Ok(self.publish_snapshot_with_context(snapshot, source, tool_call_id))
    }

    /// Take the single initial native multimodal frame prepared by
    /// `observe_initial`, consuming it from `vision_slot` so it is never
    /// double-encoded or re-sent after a non-visual tool call. Reuses the
    /// already-captured E1 snapshot across fallback candidates without
    /// re-capturing.
    #[must_use]
    pub fn initial_vision_frame(&self, caption: &str) -> Option<PendingVisionFrame> {
        if !self.is_vision_enabled() {
            if let Some(slot) = &self.vision_slot {
                slot.clear();
            }
            return None;
        }
        if let Some(slot) = &self.vision_slot
            && let Some(mut pending) = slot.take()
        {
            pending.caption = caption.to_owned();
            pending.source = "initial_screen".to_owned();
            pending.tool_call_id = None;
            return Some(pending);
        }
        let snapshot = self.latest_snapshot()?;
        prepare_vision_frame(
            &snapshot,
            &self.media,
            caption.to_owned(),
            "initial_screen",
            None,
        )
    }

    fn invalidate_actionable_observation(&self) {
        *self
            .shared
            .observation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        *self
            .shared
            .active_zoom
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        if let Some(slot) = &self.vision_slot {
            slot.clear();
        }
    }

    fn invalidate_zoom(&self) {
        *self
            .shared
            .active_zoom
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        if let Some(slot) = &self.vision_slot {
            slot.clear_zoom();
        }
    }

    #[must_use]
    pub fn active_zoom_meta(&self) -> Option<ObservationMeta> {
        self.shared
            .active_zoom
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|snap| snap.meta.clone())
    }

    fn set_active_zoom_snapshot(
        &self,
        snapshot: DesktopSnapshot,
        source: &str,
        tool_call_id: Option<&str>,
    ) -> DesktopSnapshot {
        *self
            .shared
            .active_zoom
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(snapshot.clone());
        if self.is_vision_enabled()
            && let Some(slot) = &self.vision_slot
            && let Some(zoom_frame) = prepare_vision_frame(
                &snapshot,
                &self.media,
                format!("Same-frame zoom crop of obs {}", snapshot.meta.observation_id),
                source,
                tool_call_id,
            )
        {
            slot.set_zoom(zoom_frame);
        }
        snapshot
    }

    /// Update the ephemeral `<desktop_turn>` JSON tail on `vision_slot` (63a §2.3).
    pub fn publish_tail_state(
        &self,
        meta: Option<&ObservationMeta>,
        last: Option<Value>,
        held: Option<&HeldInputs>,
    ) {
        self.publish_tail_state_with_ax(meta, last, held, true);
    }

    /// Update the ephemeral `<desktop_turn>` JSON tail with explicit control over whether
    /// `tail["ax"]` is attached (used to avoid duplicating identical AX summaries when the
    /// same observation's tool receipt already delivered `ax`).
    pub fn publish_tail_state_with_ax(
        &self,
        meta: Option<&ObservationMeta>,
        last: Option<Value>,
        held: Option<&HeldInputs>,
        include_tail_ax: bool,
    ) {
        let Some(slot) = &self.vision_slot else {
            return;
        };
        let mut map = serde_json::Map::new();
        map.insert("device".into(), json!("local"));
        map.insert("vision".into(), json!(self.is_vision_enabled()));
        map.insert(
            "control".into(),
            json!(if self.direct_capabilities.any() {
                "direct+input"
            } else {
                "input"
            }),
        );
        if let Some(meta) = meta {
            map.insert("frame".into(), json!(format!("v{}", meta.observation_id)));
            map.insert("coord_scope".into(), json!("full"));
            if let Some(mid) = &meta.monitor_id {
                map.insert("monitor_id".into(), json!(mid));
            }
            let prev_hash = self
                .shared
                .last_topology_hash
                .swap(meta.topology_hash, Ordering::AcqRel);
            if prev_hash != meta.topology_hash && !meta.monitors.is_empty() {
                let ids: Vec<&str> = meta.monitors.iter().map(|m| m.id.as_str()).collect();
                map.insert("monitors".into(), json!(ids));
            }
            map.insert(
                "image_px".into(),
                json!([meta.geometry.image_width, meta.geometry.image_height]),
            );
            let (aspect_w, aspect_h) = if meta.geometry.source_bounds.width > 0
                && meta.geometry.source_bounds.height > 0
            {
                (
                    meta.geometry.source_bounds.width,
                    meta.geometry.source_bounds.height,
                )
            } else {
                (meta.geometry.image_width, meta.geometry.image_height)
            };
            if let Some(equal_len) = format_equal_length_ref(aspect_w, aspect_h) {
                map.insert("equal_len".into(), json!(equal_len));
            }
            if let Some(pointer) = &meta.pointer {
                let px = (pointer.point.x.clamp(0.0, 1.0) * 1000.0).round() as u16;
                let py = (pointer.point.y.clamp(0.0, 1.0) * 1000.0).round() as u16;
                map.insert("pointer".into(), json!([px, py]));
            }
            if let Some(kind) = self
                .shared
                .cursor_kind
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                map.insert("cursor".into(), json!(kind));
            }
            if let Some(active) = &meta.active_window {
                map.insert(
                    "active".into(),
                    compact_active_window_json(active, meta.geometry.source_bounds),
                );
            }
            if let Some(bridge) = &self.assistant_card
                && let Some(card) = bridge.current_card()
                && let Some(rect) =
                    codec::physical_rect_intersection_norm1000(card.rect, meta.geometry.source_bounds)
            {
                let mut card_obj = serde_json::Map::new();
                card_obj.insert("rect".into(), json!(rect));
                if let Some(in_shots) = card.in_screenshots {
                    card_obj.insert("in_screenshots".into(), json!(in_shots));
                }
                map.insert("assistant_card".into(), Value::Object(card_obj));
            }
            if let Some(zoom_meta) = self.active_zoom_meta()
                && let Some(rect) =
                    physical_roi_to_norm1000(zoom_meta.geometry.roi, meta.geometry.source_bounds)
            {
                map.insert(
                    "zoom".into(),
                    json!({"x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height}),
                );
                map.insert(
                    "zoom_image_px".into(),
                    json!([
                        zoom_meta.geometry.image_width,
                        zoom_meta.geometry.image_height
                    ]),
                );
            }
            // Non-vision mode publishes the full compact AX tree (with rect); vision mode
            // publishes a lightweight bounded interactive control summary (omitting rect)
            // when enabled and non-empty, both through the single `compact_ax_json` path.
            if include_tail_ax
                && let Some(ax) = &meta.accessibility
            {
                if !self.is_vision_enabled() {
                    map.insert("ax".into(), compact_ax_json(ax, meta.geometry.source_bounds, true));
                } else if let Some(budget) = self.vision_a11y.effective_budget()
                    && ax.status == divekit_contract::AxStatus::Ok
                    && !ax.nodes.is_empty()
                {
                    // Re-project cached AX summaries through the active vision route's compact
                    // budget (e.g. when falling back from a text-only primary to a visual route
                    // without recapturing the screenshot).
                    let mut bounded = ax.clone();
                    bound_ax_summary_for_budget(&mut bounded, budget);
                    if !bounded.nodes.is_empty() {
                        map.insert(
                            "ax".into(),
                            compact_ax_json(&bounded, meta.geometry.source_bounds, false),
                        );
                    }
                }
            }
        }
        if let Some(h) = held
            && (!h.keys.is_empty() || !h.buttons.is_empty())
        {
            map.insert("held".into(), json!(h));
        }
        if let Some(last_val) = last {
            map.insert("last".into(), last_val);
        }
        slot.set_tail_state(map);
    }

    fn apply_observation_budget(&self, mut request: ObserveViewRequest) -> ObserveViewRequest {
        if request.capture.max_size.is_none()
            && let Some((width, height)) = self.media.max_size()
        {
            request.capture.max_size = Some((width.min(16_384), height.min(16_384)));
        }
        request.format = self.media.format;
        request.quality = match self.media.format {
            ImageFormat::Jpeg => Some(self.media.jpeg_quality),
            ImageFormat::Png => None,
        };
        request.resize_filter = Some(self.media.resize_filter);
        request.png_compression = Some(self.media.png_compression);
        request.png_filter = Some(self.media.png_filter);
        request.jpeg_subsampling = Some(self.media.jpeg_subsampling);
        if request.include_accessibility {
            let budget = if self.is_vision_enabled() {
                self.vision_a11y.effective_budget().unwrap_or(self.a11y)
            } else {
                self.a11y
            };
            request.max_accessibility_nodes.get_or_insert(budget.max_nodes);
            request.max_accessibility_depth.get_or_insert(budget.max_depth);
            request
                .accessibility_text_cap_chars
                .get_or_insert(budget.text_cap_chars);
            request
                .accessibility_timeout_ms
                .get_or_insert(budget.timeout_ms);
        }
        request
    }

    fn normalize_snapshot_accessibility(&self, snapshot: &mut DesktopSnapshot) {
        if self.is_vision_enabled()
            && let Some(budget) = self.vision_a11y.effective_budget()
            && let Some(ax) = snapshot.meta.accessibility.as_mut()
        {
            bound_ax_summary_for_budget(ax, budget);
        }
    }

    /// One full-resolution picture of a screen for a helper model. Leaves the observation
    /// the chat model works from untouched.
    pub(crate) async fn capture_screen_image(
        &self,
        monitor_id: Option<String>,
    ) -> Result<(&'static str, Vec<u8>), E1ClientError> {
        let monitor_id =
            monitor_id.or_else(|| self.latest_observation().and_then(|meta| meta.monitor_id));
        let snapshot = self
            .capture_view(ObserveViewRequest {
                capture: CaptureRequest {
                    monitor_id,
                    max_size: None,
                },
                ..Default::default()
            })
            .await?;
        Ok((snapshot.meta.format.mime_type(), snapshot.raw_image))
    }

    async fn capture_view(
        &self,
        request: ObserveViewRequest,
    ) -> Result<DesktopSnapshot, E1ClientError> {
        let mut snapshot = self.capture_view_unbounded_a11y(request).await?;
        self.normalize_snapshot_accessibility(&mut snapshot);
        Ok(snapshot)
    }

    async fn capture_view_unbounded_a11y(
        &self,
        request: ObserveViewRequest,
    ) -> Result<DesktopSnapshot, E1ClientError> {
        let request = self.apply_observation_budget(request);
        if self.observe_only {
            let (meta, image) = self.client.observe_view_passive(request).await?;
            return Ok(DesktopSnapshot::from_raw(meta, image));
        }
        if self.direct_capabilities.cursor_composition {
            let direct_req = CoreIpcRequest::DesktopDirect {
                lease: None,
                envelope: None,
                request: DesktopDirect::ObserveView {
                    request: request.clone(),
                    cursor_mode: self.cursor_mode,
                },
            };
            match self.client.inner().request(direct_req).await {
                Ok(CoreIpcResponse::DesktopDirect(DesktopDirectResponse::ObservationView {
                    meta,
                    image,
                    cursor_kind,
                    ..
                })) => {
                    *self
                        .shared
                        .cursor_kind
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = cursor_kind;
                    return Ok(DesktopSnapshot::from_raw(meta, image));
                }
                Ok(CoreIpcResponse::Error {
                    code: IpcErrorCode::InvalidData | IpcErrorCode::ControlUnavailable,
                    ..
                }) => {}
                Ok(CoreIpcResponse::Error { code, message }) => {
                    return Err(E1ClientError::Ipc { code, message });
                }
                Err(error) => {
                    return Err(E1ClientError::Transport(error.to_string()));
                }
                Ok(_) => {}
            }
        }
        let (meta, image) = self.client.observe_view(request).await?;
        Ok(DesktopSnapshot::from_raw(meta, image))
    }

    async fn wait_settle_after_action(
        &self,
        before_observation_id: u64,
        target_roi: Option<Rect>,
        include_accessibility: bool,
        source: &str,
        tool_call_id: Option<&str>,
    ) -> Result<Option<AdaptiveSettleSnapshot>, E1ClientError> {
        if self.post_action.mode != PostActionMode::Adaptive
            || !self.direct_capabilities.adaptive_settle
        {
            return Ok(None);
        }
        let monitor_id = self.focused_monitor_id();
        let observe = self.apply_observation_budget(ObserveViewRequest {
            capture: CaptureRequest {
                monitor_id,
                max_size: None,
            },
            include_accessibility,
            ..Default::default()
        });
        let direct_req = CoreIpcRequest::DesktopDirect {
            lease: None,
            envelope: None,
            request: DesktopDirect::WaitSettle {
                before_observation_id,
                target_roi,
                stable_ms: self.post_action.stable_ms,
                nochange_ms: self.post_action.nochange_ms,
                max_wait_ms: self.post_action.max_wait_ms,
                sample_ms: self.post_action.sample_ms,
                observe,
                cursor_mode: self.cursor_mode,
            },
        };
        match self.client.inner().request(direct_req).await {
            Ok(CoreIpcResponse::DesktopDirect(DesktopDirectResponse::SettledObservation {
                settle,
                meaningful_change,
                roi_changed,
                full_changed,
                meta,
                image,
                cursor_kind,
                ..
            })) => {
                *self
                    .shared
                    .cursor_kind
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = cursor_kind;
                let mut raw_snap = DesktopSnapshot::from_raw(meta, image);
                self.normalize_snapshot_accessibility(&mut raw_snap);
                let snap = self.publish_snapshot_with_context(raw_snap, source, tool_call_id);
                Ok(Some(AdaptiveSettleSnapshot {
                    snapshot: snap,
                    settle,
                    meaningful_change,
                    roi_changed,
                    full_changed,
                }))
            }
            Ok(CoreIpcResponse::Error {
                code: IpcErrorCode::InvalidData | IpcErrorCode::ControlUnavailable,
                ..
            }) => Ok(None),
            Ok(CoreIpcResponse::Error { code, message }) => {
                Err(E1ClientError::Ipc { code, message })
            }
            Err(error) => Err(E1ClientError::Transport(error.to_string())),
            Ok(other) => Err(E1ClientError::UnexpectedResponse(format!(
                "expected SettledObservation, got {other:?}"
            ))),
        }
    }

    fn dodge_card_for_remaining_steps(
        &self,
        before_meta: &ObservationMeta,
        steps: &[DecodedActStep],
        stroke_spans: &[DecodedStrokeSpan],
        start_idx: usize,
    ) {
        let Some(bridge) = &self.assistant_card else {
            return;
        };
        let (dodge_points, dodge_segments) =
            collect_remaining_dodge_geometry(steps, stroke_spans, start_idx);
        if dodge_points.is_empty() && dodge_segments.is_empty() {
            bridge.clear_active_paths();
            return;
        }
        let Some(card) = bridge.current_card() else {
            bridge.clear_active_paths();
            return;
        };
        let screen_bounds = monitor_bounds_for_card(before_meta, card.rect);
        bridge.set_active_paths(screen_bounds, dodge_points.clone(), dodge_segments.clone());
        let _ = kiki_dive_runtime::overlay::dodge::dodge_status_card_paths(
            screen_bounds,
            card.rect,
            &dodge_points,
            &dodge_segments,
            |_corner, candidate| bridge.place_temporarily(candidate),
        );
    }

    async fn query_execution_mode(&self) -> Option<ExecutionMode> {
        let ipc = LocalIpcClient::new(self.client.endpoint().to_path_buf());
        match ipc.request(IpcRequest::Status).await {
            Ok(IpcResponse::Status(status)) => Some(status.settings.mode),
            _ => None,
        }
    }

    async fn prepare_chunk_envelope(
        &self,
        observation_id: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Option<(LeaseToken, Envelope)>, E1ClientError> {
        // Acquire mutates daemon ownership. Record its reply even on cancellation so
        // the session can return the lease. Only the read-only status is disposable.
        let lease = self.ensure_lease().await?;
        let status = if let Some(token) = cancel {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Ok(None),
                status = self.client.status() => status?,
            }
        } else {
            self.client.status().await?
        };
        let batch_index = self.shared.batch_counter.fetch_add(1, Ordering::Relaxed);
        let envelope = Envelope {
            session_id: status.session_id,
            generation_id: status.generation_id,
            seq: status.next_seq,
            command_id: format!("brain-{}-b{batch_index}", self.task_id.simple()),
            observation_id: Some(observation_id),
            scene_revision: status.scene_revision,
        };
        Ok(Some((lease, envelope)))
    }

    /// Submits an expanded action sequence, transparently chunking across
    /// [`MAX_BATCH_STEPS`] (and safe mid-batch boundaries when a live floating
    /// card bridge is present in writable mode).
    ///
    /// Guarantees:
    /// - F1: honours session cancellation before and during every chunk
    ///   (including chunk 0), arms a drop-safe cancel guard against future
    ///   abort, and runs `cancel_active` + drain + post-abort release so held
    ///   mouse buttons are never stranded.
    /// - F2: re-checks live floating card geometry (and updates active paths
    ///   for mid-chunk `resize_expanded`) before each chunk when writable.
    /// - F3: preserves already-confirmed prefix items, marks interrupted
    ///   in-flight chunks as `StepOutcome::InFlightUnknown`, marks unsent
    ///   steps as `StepOutcome::Skipped`, and reports honest cleanup status.
    /// - F5: checks live `ExecutionMode` before dodging so `DryRun`/`Guide`
    ///   never moves the real floating assistant card.
    #[allow(clippy::too_many_arguments)]
    async fn submit_act_chunked(
        &self,
        before_meta: &ObservationMeta,
        steps: &[DecodedActStep],
        stroke_spans: &[DecodedStrokeSpan],
        actions: &[CoreAction],
        cancel: Option<&CancellationToken>,
    ) -> ChunkedActOutcome {
        let observation_id = before_meta.observation_id;
        let mut combined_items = Vec::with_capacity(actions.len());
        let mut combined_cleanup = BatchCleanup::default();
        let mut combined_held = HeldInputs::default();

        if cancel.is_some_and(CancellationToken::is_cancelled) {
            fill_remaining_steps(
                &mut combined_items,
                0..actions.len(),
                StepOutcome::Skipped,
                "cancelled",
                "Cancelled before execution started",
            );
            return ChunkedActOutcome {
                receipt: BatchReceipt {
                    source_observation_id: observation_id,
                    items: combined_items,
                    cleanup: combined_cleanup,
                    held: combined_held,
                },
                interruption: Some(ChunkInterruption {
                    code: "cancelled".to_owned(),
                    message: "Action cancelled before execution started".to_owned(),
                    cancelled: true,
                }),
            };
        }

        // Probe live execution mode once when a floating assistant card bridge is
        // mounted: only allow temporary card dodging when the daemon confirms a
        // writable execution mode (< DryRun). Unknown/unreachable status never
        // defaults to writable `Standard` and never moves the real card (F5).
        let allow_card_dodge = if self.assistant_card.is_some() {
            let mode = if let Some(token) = cancel {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => None,
                    m = self.query_execution_mode() => m,
                }
            } else {
                self.query_execution_mode().await
            };
            matches!(mode, Some(m) if m < ExecutionMode::DryRun)
        } else {
            false
        };
        let card_currently_visible = allow_card_dodge
            && self
                .assistant_card
                .as_ref()
                .and_then(|bridge| bridge.current_card())
                .is_some();
        let chunks = plan_act_chunks(actions, card_currently_visible);

        let _paths_guard = ActiveCardPathsGuard {
            bridge: allow_card_dodge
                .then_some(self.assistant_card.as_ref())
                .flatten(),
        };
        // F1a: Single drop-safe guard for the entire call; arm in place before
        // dispatching so chunk transitions never drop an armed guard and never
        // emit spurious CancelActive mid-stroke.
        let mut cancel_guard =
            ActCancelGuard::new(self.client.clone(), Arc::clone(&self.shared), self.task_id);
        let mut interruption: Option<ChunkInterruption> = None;
        let mut pre_dispatch_cancel_at: Option<usize> = None;

        let mut chunks = chunks.into_iter().peekable();
        let mut retry = false;
        while let Some(&(chunk_start, chunk_end)) = chunks.peek() {
            let chunk = &actions[chunk_start..chunk_end];
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                pre_dispatch_cancel_at = Some(chunk_start);
                break;
            }

            let (lease, envelope) = match self.prepare_chunk_envelope(observation_id, cancel).await {
                Ok(None) => {
                    pre_dispatch_cancel_at = Some(chunk_start);
                    break;
                }
                Ok(Some(v)) => v,
                Err(error) => {
                    let code = interruption_code(&error).to_owned();
                    if chunk_start > 0 {
                        let (_, cleanup, held) = cancel_active_with_parts(
                            self.client.clone(),
                            Arc::clone(&self.shared),
                            self.task_id,
                        )
                        .await;
                        combined_held = held;
                        combined_cleanup = cleanup;
                    }
                    let message = self.explain(error).await;
                    cancel_guard.disarm();
                    fill_remaining_steps(
                        &mut combined_items,
                        chunk_start..actions.len(),
                        StepOutcome::Skipped,
                        &code,
                        &message,
                    );
                    interruption = Some(ChunkInterruption {
                        code,
                        message,
                        cancelled: false,
                    });
                    break;
                }
            };

            // F1b + F2 + F5: skip dodging if cancelled while preparing, and only
            // dodge when live daemon mode was confirmed writable.
            if !cancel.is_some_and(CancellationToken::is_cancelled) && allow_card_dodge {
                self.dodge_card_for_remaining_steps(before_meta, steps, stroke_spans, chunk_start);
            }

            // F1b: Re-check after preparation & card-bridge callbacks so a token
            // cancelled during preparation never creates or polls `submit_fut`.
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                pre_dispatch_cancel_at = Some(chunk_start);
                break;
            }

            // Arm the single guard in place right before dispatching IPC submit_batch
            // so an external `join.abort()` releases held buttons without dropping an
            // existing armed guard on chunk transitions (F1a).
            cancel_guard.arm();

            // F1b: Track whether `submit_fut` was actually polled at least once.
            // If `biased` select resolves cancellation before `submit_fut` is ever
            // polled, we must drop it unsent rather than polling it in the drain path.
            let dispatched = AtomicBool::new(false);
            let mut submit_fut = std::pin::pin!(async {
                dispatched.store(true, Ordering::SeqCst);
                self.client.submit_batch(lease, envelope, chunk.to_vec()).await
            });
            let raced = if let Some(token) = cancel {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => None,
                    res = &mut submit_fut => Some(res),
                }
            } else {
                Some(submit_fut.as_mut().await)
            };

            match raced {
                None if !dispatched.load(Ordering::SeqCst) => {
                    pre_dispatch_cancel_at = Some(chunk_start);
                    break;
                }
                None => {
                    // Cancelled while this chunk was genuinely in flight (including chunk 0).
                    let (_, cleanup1, held1) = cancel_active_with_parts(
                        self.client.clone(),
                        Arc::clone(&self.shared),
                        self.task_id,
                    )
                    .await;
                    let drained =
                        tokio::time::timeout(Duration::from_millis(500), &mut submit_fut).await;
                    match drained {
                        Ok(Ok(chunk_receipt)) => {
                            for mut item in chunk_receipt.items {
                                item.index += chunk_start;
                                combined_items.push(item);
                            }
                            let next_idx = combined_items.len();
                            if next_idx < chunk_end {
                                fill_remaining_steps(
                                    &mut combined_items,
                                    next_idx..chunk_end,
                                    StepOutcome::InFlightUnknown,
                                    "cancelled",
                                    "Cancelled while chunk was in flight",
                                );
                            }
                        }
                        _ => {
                            fill_remaining_steps(
                                &mut combined_items,
                                chunk_start..chunk_end,
                                StepOutcome::InFlightUnknown,
                                "cancelled",
                                "Cancelled while chunk was in flight",
                            );
                        }
                    }
                    // Post-drain safety pass: guarantees release even if MouseDown
                    // landed at the exact microsecond of the first cancel_active.
                    let (_, cleanup2, held2) = cancel_active_with_parts(
                        self.client.clone(),
                        Arc::clone(&self.shared),
                        self.task_id,
                    )
                    .await;
                    combined_held = if held2.buttons.is_empty() && held2.keys.is_empty() {
                        held1
                    } else {
                        held2
                    };
                    combined_cleanup = if cleanup2.confirmed {
                        cleanup2
                    } else if cleanup1.confirmed {
                        cleanup1
                    } else {
                        cleanup2
                    };
                    cancel_guard.disarm();
                    fill_remaining_steps(
                        &mut combined_items,
                        chunk_end..actions.len(),
                        StepOutcome::Skipped,
                        "cancelled",
                        "Skipped after earlier chunk was cancelled",
                    );
                    interruption = Some(ChunkInterruption {
                        code: "cancelled".to_owned(),
                        message: "Action cancelled while in flight".to_owned(),
                        cancelled: true,
                    });
                    break;
                }
                Some(Ok(chunk_receipt)) => {
                    combined_held = chunk_receipt.held.clone();
                    if chunk_receipt.cleanup.attempted || chunk_receipt.cleanup.error.is_some() {
                        combined_cleanup = chunk_receipt.cleanup.clone();
                    }
                    let mut chunk_ok = !chunk_receipt.items.is_empty();
                    let mut failure_code: Option<String> = None;
                    let mut failure_detail: Option<String> = None;
                    for mut item in chunk_receipt.items {
                        item.index += chunk_start;
                        if !matches!(
                            item.outcome,
                            StepOutcome::Executed
                                | StepOutcome::AppliedUnverified
                                | StepOutcome::Planned
                        ) {
                            chunk_ok = false;
                            if failure_code.is_none() {
                                failure_code = item.code.clone();
                                failure_detail = item.detail.clone();
                            }
                        }
                        combined_items.push(item);
                    }
                    if !chunk_ok {
                        if !combined_held.buttons.is_empty() || !combined_held.keys.is_empty() {
                            let (after_held, cleanup) = self.release_held_in_place().await;
                            combined_held = after_held;
                            if let Some(c) = cleanup {
                                combined_cleanup = c;
                            }
                        }
                        cancel_guard.disarm();
                        fill_remaining_steps(
                            &mut combined_items,
                            chunk_end..actions.len(),
                            StepOutcome::Skipped,
                            failure_code.as_deref().unwrap_or("chunk_aborted"),
                            failure_detail
                                .as_deref()
                                .unwrap_or("Skipped after earlier chunk stopped"),
                        );
                        break;
                    }
                }
                Some(Err(error)) if !retry && self.lease_ran_out(&error) => {
                    // Re-enter preparation outside the cancellable submit future.
                    retry = true;
                    continue;
                }
                Some(Err(error)) => {
                    // F1 + F3: Run cleanup BEFORE `explain(error)` (which clears
                    // `shared.lease` on `Blocked`/`Revoked`), so even on chunk-0
                    // disconnect or mid-run Pause/Stop/IPC error we attempt
                    // held-input release and preserve honest cleanup status.
                    let code = interruption_code(&error).to_owned();
                    let (_, cleanup, held) = cancel_active_with_parts(
                        self.client.clone(),
                        Arc::clone(&self.shared),
                        self.task_id,
                    )
                    .await;
                    let message = self.explain(error).await;
                    combined_held = held;
                    combined_cleanup = cleanup;
                    cancel_guard.disarm();
                    fill_remaining_steps(
                        &mut combined_items,
                        chunk_start..chunk_end,
                        StepOutcome::InFlightUnknown,
                        &code,
                        &message,
                    );
                    fill_remaining_steps(
                        &mut combined_items,
                        chunk_end..actions.len(),
                        StepOutcome::Skipped,
                        &code,
                        "Skipped after earlier chunk was interrupted",
                    );
                    interruption = Some(ChunkInterruption {
                        code,
                        message,
                        cancelled: false,
                    });
                    break;
                }
            }
            retry = false;
            chunks.next();
        }

        if let Some(cancel_at) = pre_dispatch_cancel_at {
            if cancel_at > 0 {
                let (_, cleanup, held) = cancel_active_with_parts(
                    self.client.clone(),
                    Arc::clone(&self.shared),
                    self.task_id,
                )
                .await;
                combined_held = held;
                combined_cleanup = cleanup;
            }
            fill_remaining_steps(
                &mut combined_items,
                cancel_at..actions.len(),
                StepOutcome::Skipped,
                "cancelled",
                "Cancelled before dispatching chunk",
            );
            interruption = Some(ChunkInterruption {
                code: "cancelled".to_owned(),
                message: "Action cancelled before dispatching chunk".to_owned(),
                cancelled: true,
            });
        }

        cancel_guard.disarm();
        ChunkedActOutcome {
            receipt: BatchReceipt {
                source_observation_id: observation_id,
                items: combined_items,
                cleanup: combined_cleanup,
                held: combined_held,
            },
            interruption,
        }
    }

    async fn execute_direct(
        &self,
        mutating: bool,
        request: DesktopDirect,
    ) -> Result<DesktopDirectOutcome, E1ClientError> {
        match self.execute_direct_once(mutating, request.clone()).await {
            Err(error) if self.lease_ran_out(&error) => self.execute_direct_once(mutating, request).await,
            executed => executed,
        }
    }

    async fn execute_direct_once(
        &self,
        mutating: bool,
        request: DesktopDirect,
    ) -> Result<DesktopDirectOutcome, E1ClientError> {
        let (lease, envelope) = if mutating {
            let lease = self.ensure_lease().await?;
            let status = self.client.status().await?;
            let batch_index = self.shared.batch_counter.fetch_add(1, Ordering::Relaxed);
            let obs_id = self.latest_observation().map(|m| m.observation_id);
            let env = Envelope {
                session_id: status.session_id,
                generation_id: status.generation_id,
                seq: status.next_seq,
                command_id: format!("brain-{}-d{batch_index}", self.task_id.simple()),
                observation_id: obs_id,
                scene_revision: status.scene_revision,
            };
            (Some(lease), Some(env))
        } else {
            (None, None)
        };
        let wire = CoreIpcRequest::DesktopDirect {
            lease,
            envelope,
            request,
        };
        match self
            .client
            .inner()
            .request(wire)
            .await
            .map_err(|e| E1ClientError::Transport(e.to_string()))?
        {
            CoreIpcResponse::DesktopDirect(DesktopDirectResponse::Outcome(outcome)) => Ok(outcome),
            CoreIpcResponse::Busy { owner } => Err(E1ClientError::Busy(owner)),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected DesktopDirectOutcome, got {other:?}"
            ))),
        }
    }

    /// Preempt the currently running E1 batch/direct action and release held inputs
    /// without latching emergency stop (D09). Callers without a desktop lease
    /// (e.g., pure text Q&A) must never send a lease-less cancel or acquire a lease.
    pub async fn cancel_active_in_place(&self) -> (bool, bool) {
        let (cancelled, cleanup, _) =
            cancel_active_with_parts(self.client.clone(), Arc::clone(&self.shared), self.task_id)
                .await;
        (cancelled, cleanup.confirmed)
    }

    /// Release any held inputs in place via E1 `ReleaseAll` (used on pre-parse batch errors
    /// and mid-run steer preemption so modifiers/buttons never remain stuck across turns).
    /// Never fabricates an empty/confirmed release when lease or status cannot be read.
    pub async fn release_held_in_place(&self) -> (HeldInputs, Option<BatchCleanup>) {
        let lease = match self.ensure_lease().await {
            Ok(lease) => lease,
            Err(err) => {
                return (
                    HeldInputs::default(),
                    Some(BatchCleanup {
                        attempted: true,
                        confirmed: false,
                        error: Some(format!("lease unavailable for release: {err}")),
                    }),
                );
            }
        };
        let (held, cleanup) =
            release_held_with_parts(&self.client, &self.shared, self.task_id, lease).await;
        (held, Some(cleanup))
    }

    async fn observe_request_with_context(
        &self,
        request: ObserveViewRequest,
        source: &str,
        tool_call_id: Option<&str>,
    ) -> Result<DesktopSnapshot, E1ClientError> {
        Ok(self.publish_snapshot_with_context(
            self.capture_view(request).await?,
            source,
            tool_call_id,
        ))
    }

    fn publish_snapshot_with_context(
        &self,
        snapshot: DesktopSnapshot,
        source: &str,
        tool_call_id: Option<&str>,
    ) -> DesktopSnapshot {
        *self
            .shared
            .observation
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(snapshot.clone());
        if self.is_vision_enabled()
            && let Some(slot) = &self.vision_slot
            && let Some(pending) = prepare_vision_frame(
                &snapshot,
                &self.media,
                format!("Desktop observation {}", snapshot.meta.observation_id),
                source,
                tool_call_id,
            )
        {
            slot.set(pending);
        }
        self.publish_tail_state(Some(&snapshot.meta), None, None);
        snapshot
    }

    fn latest_snapshot(&self) -> Option<DesktopSnapshot> {
        self.shared
            .observation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Give the desktop back if any action of this run took it.
    pub async fn release_lease(&self) -> Result<(), E1ClientError> {
        let Some(lease) = self.take_lease() else {
            return Ok(());
        };
        match self.client.release_lease(&lease).await {
            // It went back when the user took over.
            Err(error) if matches!(lease_end(&error), Some(LeaseEnd::Revoked | LeaseEnd::Expired)) => Ok(()),
            released => released,
        }
    }

    fn take_lease(&self) -> Option<LeaseToken> {
        self.shared
            .lease
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    /// Whether the lease ran out while nobody else had the desktop: the same input
    /// can be made with a new one.
    fn lease_ran_out(&self, error: &E1ClientError) -> bool {
        lease_end(error) == Some(LeaseEnd::Expired) && self.take_lease().is_some()
    }

    /// Why an input was not made, for the model and the record of the conversation.
    /// The next one asks for a lease of its own, and what the screen showed before
    /// is not acted on again.
    async fn explain(&self, error: E1ClientError) -> String {
        if matches!(&error, E1ClientError::Ipc { code: IpcErrorCode::RevisionConflict, .. }) {
            self.invalidate_actionable_observation();
            return SCREEN_IS_OLD.to_owned();
        }
        match lease_end(&error) {
            Some(LeaseEnd::Blocked) => {
                self.take_lease();
                self.invalidate_actionable_observation();
                match self.client.status().await.map(|status| status.state) {
                    Ok(SessionState::Paused) => USER_HAS_CONTROL.to_owned(),
                    Ok(SessionState::Terminated) => STOPPED_BY_USER.to_owned(),
                    _ => coded(error),
                }
            }
            Some(LeaseEnd::Revoked) => {
                self.take_lease();
                self.invalidate_actionable_observation();
                USER_HAD_CONTROL.to_owned()
            }
            Some(LeaseEnd::Expired) | None => coded(error),
        }
    }

    async fn ensure_lease(&self) -> Result<LeaseToken, E1ClientError> {
        if self.observe_only {
            return Err(E1ClientError::Ipc {
                code: IpcErrorCode::Blocked,
                message: "observe mode forbids desktop input and lease acquisition".into(),
            });
        }
        if let Some(lease) = self
            .shared
            .lease
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            return Ok(lease);
        }
        let lease = self
            .client
            .acquire_lease(
                self.holder.clone(),
                InputDomain::local_desktop(),
                None,
            )
            .await?;
        *self
            .shared
            .lease
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(lease.clone());
        Ok(lease)
    }
}

const USER_HAS_CONTROL: &str = "human_takeover_active: 用户接管了键盘和鼠标，这一步没有执行完。用户交还之前不要再操作桌面。";
const USER_HAD_CONTROL: &str = "human_took_over: 用户刚才接管过键盘和鼠标，画面可能变了，这一步没有执行。先看一眼屏幕再继续。";
const SCREEN_IS_OLD: &str = "stale_screen: 手里的画面已经过时，这一步没有执行。先用 desktop_observe 看一眼屏幕再继续。";
const STOPPED_BY_USER: &str = "emergency_stop: 用户按了急停，这一步没有执行完。";

/// The service's reason behind its code, by which the conversation's record tells
/// it in the user's words.
fn coded(error: E1ClientError) -> String {
    match error {
        E1ClientError::Ipc { code, message } => format!("{}: {message}", code.as_str()),
        other => other.to_string(),
    }
}

/// Why the service did not take an input for its lease.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseEnd {
    /// The desktop is not the assistant's at the moment.
    Blocked,
    /// It was the user's in between.
    Revoked,
    Expired,
}

fn lease_end(error: &E1ClientError) -> Option<LeaseEnd> {
    let E1ClientError::Ipc { code, .. } = error else {
        return None;
    };
    match code {
        IpcErrorCode::Blocked => Some(LeaseEnd::Blocked),
        IpcErrorCode::LeaseInvalid => Some(LeaseEnd::Revoked),
        IpcErrorCode::LeaseExpired => Some(LeaseEnd::Expired),
        _ => None,
    }
}

fn observation_from_parts(meta: &ObservationMeta, frame: Arc<image::RgbaImage>) -> Observation {
    Observation {
        observation_id: meta.observation_id,
        captured_at: tokio::time::Instant::now(),
        frame,
        // Use the actual delivered physical ROI (matches `source_bounds` for full
        // screen views and preserves exact physical crop bounds for zoomed views).
        bounds: meta.geometry.roi,
        monitors: meta.monitors.clone(),
        active_window: meta.active_window.clone(),
        pointer: meta.pointer,
    }
}

async fn cancel_active_with_parts(
    client: E1Client,
    shared: Arc<DesktopShared>,
    task_id: Uuid,
) -> (bool, BatchCleanup, HeldInputs) {
    let Some(lease) = shared
        .lease
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return (
            false,
            BatchCleanup {
                attempted: false,
                confirmed: true,
                error: None,
            },
            HeldInputs::default(),
        );
    };
    match client.cancel_active(Some(lease.clone())).await {
        Ok((cancelled, true)) => (
            cancelled,
            BatchCleanup {
                attempted: true,
                confirmed: true,
                error: None,
            },
            HeldInputs::default(),
        ),
        Ok((cancelled, false)) => {
            let (held, fallback) = release_held_with_parts(&client, &shared, task_id, lease).await;
            (cancelled, fallback, held)
        }
        Err(err) => {
            let (held, mut fallback) =
                release_held_with_parts(&client, &shared, task_id, lease).await;
            if !fallback.confirmed && fallback.error.is_none() {
                fallback.error = Some(err.to_string());
            }
            (false, fallback, held)
        }
    }
}

async fn release_held_with_parts(
    client: &E1Client,
    shared: &Arc<DesktopShared>,
    task_id: Uuid,
    lease: LeaseToken,
) -> (HeldInputs, BatchCleanup) {
    let status = match client.status().await {
        Ok(status) => status,
        Err(err) => {
            return (
                HeldInputs::default(),
                BatchCleanup {
                    attempted: true,
                    confirmed: false,
                    error: Some(format!("status unavailable for release: {err}")),
                },
            );
        }
    };
    let obs_id = shared
        .observation
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.meta.observation_id)
        .or(status.observation_id)
        .unwrap_or(1);
    let batch_index = shared.batch_counter.fetch_add(1, Ordering::Relaxed);
    let envelope = Envelope {
        session_id: status.session_id,
        generation_id: status.generation_id,
        seq: status.next_seq,
        command_id: format!("brain-{}-rel{batch_index}", task_id.simple()),
        observation_id: Some(obs_id),
        scene_revision: status.scene_revision,
    };
    match client
        .submit_batch(lease, envelope, vec![CoreAction::ReleaseAll])
        .await
    {
        Ok(receipt) => {
            let confirmed = receipt.held.keys.is_empty() && receipt.held.buttons.is_empty();
            (
                receipt.held,
                BatchCleanup {
                    attempted: true,
                    confirmed,
                    error: (!confirmed).then(|| "inputs still held after release_all".into()),
                },
            )
        }
        Err(err) => (
            HeldInputs::default(),
            BatchCleanup {
                attempted: true,
                confirmed: false,
                error: Some(err.to_string()),
            },
        ),
    }
}

fn interruption_code(error: &E1ClientError) -> &'static str {
    error.code_str()
}

fn fill_remaining_steps(
    items: &mut Vec<StepReceipt>,
    range: std::ops::Range<usize>,
    outcome: StepOutcome,
    code: &str,
    detail: &str,
) {
    for idx in range {
        items.push(StepReceipt {
            index: idx,
            outcome,
            receipt: None,
            code: Some(code.to_owned()),
            detail: Some(detail.to_owned()),
        });
    }
}

/// Plans IPC dispatch chunk ranges `[start..end)` respecting [`MAX_BATCH_STEPS`].
/// Ordinary `<= 64`-step click/key/text sequences always stay in a single batch
/// (mid-chunk card height growth is handled live by `CapsuleMemory::resize_expanded`
/// using `active_dodge_paths`). Only when a visible floating card is currently on
/// screen AND an explicit mid-batch `WaitMs` precedes a new held-path entry
/// (`Drag` / `MouseDown` with no button currently held) do we also split at that
/// boundary so external card geometry changes during the pause are re-checked before
/// drawing.
fn plan_act_chunks(actions: &[CoreAction], visible_card_present: bool) -> Vec<(usize, usize)> {
    if actions.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut held_buttons = 0u32;
    let mut chunk_has_wait = false;

    for (idx, action) in actions.iter().enumerate() {
        let len = idx - start;
        let is_held_path_entry =
            matches!(action, CoreAction::Drag { .. } | CoreAction::MouseDown { .. });
        if len >= MAX_BATCH_STEPS
            || (visible_card_present
                && len > 0
                && held_buttons == 0
                && chunk_has_wait
                && is_held_path_entry)
        {
            chunks.push((start, idx));
            start = idx;
            chunk_has_wait = false;
        }
        match action {
            CoreAction::MouseDown { .. } => {
                held_buttons = held_buttons.saturating_add(1);
            }
            CoreAction::MouseUp { .. } => {
                held_buttons = held_buttons.saturating_sub(1);
            }
            CoreAction::ReleaseAll => {
                held_buttons = 0;
            }
            CoreAction::WaitMs(_) => {
                chunk_has_wait = true;
            }
            _ => {}
        }
    }
    if start < actions.len() {
        chunks.push((start, actions.len()));
    }
    chunks
}

/// `verify_roi` is the user's own choice of what counts; it applies to the screen it is on.
#[cfg(test)]
fn roi_verdict(
    before: &DesktopSnapshot,
    after: &DesktopSnapshot,
    verify_roi: Option<Rect>,
) -> Option<Value> {
    // Background updates outside the active window aren't evidence that it repainted.
    let viewport = before.meta.geometry.roi;
    let chosen = verify_roi.and_then(|roi| rect_intersection(viewport, roi));
    let active_window = before.meta.active_window.as_ref().and_then(|w| w.bounds)
        .filter(|w| w.width > 0 && w.height > 0
            && rect_intersection_area(viewport, *w) == u64::from(w.width) * u64::from(w.height));
    let roi = chosen.or(active_window).unwrap_or(viewport);
    roi_verdict_exact(before, after, roi)
}

/// Compares `before` and `after` strictly over `roi` without substituting the
/// active window. Cross-monitor or mismatched-geometry snapshots are reported as
/// `inconclusive` rather than falsely claiming unchanged.
fn roi_verdict_exact(
    before: &DesktopSnapshot,
    after: &DesktopSnapshot,
    roi: Rect,
) -> Option<Value> {
    let cross_source = before.meta.monitor_id != after.meta.monitor_id
        || before.meta.geometry.source_bounds != after.meta.geometry.source_bounds
        || before.meta.geometry.roi != after.meta.geometry.roi;
    let comparison = if cross_source {
        RoiComparison::Inconclusive
    } else if before.meta.geometry == after.meta.geometry
        && before.meta.monitors == after.meta.monitors
        && !before.raw_image.is_empty()
        && before.raw_image == after.raw_image
    {
        RoiComparison::Unchanged
    } else {
        let before = observation_from_parts(&before.meta, before.decoded_frame()?);
        let after = observation_from_parts(&after.meta, after.decoded_frame()?);
        FrameGate::default().compare_roi(&before, &after, roi)
    };
    let label = match comparison {
        RoiComparison::MeaningfulChange => "meaningful_change",
        RoiComparison::CursorFlickerOnly => "cursor_flicker_only",
        RoiComparison::Unchanged => "unchanged",
        RoiComparison::Inconclusive => "inconclusive",
    };
    Some(json!({
        "verdict": label,
        "roi": {
            "x": roi.x,
            "y": roi.y,
            "width": roi.width,
            "height": roi.height,
        },
        "source_bounds": {
            "x": before.meta.geometry.source_bounds.x,
            "y": before.meta.geometry.source_bounds.y,
            "width": before.meta.geometry.source_bounds.width,
            "height": before.meta.geometry.source_bounds.height,
        },
    }))
}

struct SettledVerdictResolution {
    comparison: Value,
    regions: ChangeRegions,
    verify_roi_unchanged_elsewhere: bool,
    verify_roi_unchanged_full_unknown: bool,
}

fn roi_verdict_changed_bool(before: &DesktopSnapshot, after: &DesktopSnapshot, roi: Rect) -> Option<bool> {
    roi_verdict_exact(before, after, roi).and_then(|v| match v["verdict"].as_str() {
        Some("meaningful_change") => Some(true),
        Some("unchanged" | "cursor_flicker_only") => Some(false),
        _ => None,
    })
}

/// F4b/F4c/F4d/F4e: Resolves a post-action settle verdict honestly.
///
/// When the daemon omitted `full_changed` (legacy v2 daemon or evicted baseline),
/// verifies full-frame pixels from the comparable returned snapshots if available;
/// otherwise never elevates local-only `NoChange` / unchanged `verify_roi` into a
/// global `unchanged` / `suspected_noop`, and never turns a pure window/title
/// delta into fabricated `full: true`.
#[allow(clippy::too_many_arguments)]
fn resolve_adaptive_settle_verdict(
    before: &DesktopSnapshot,
    final_snap: &DesktopSnapshot,
    verify_roi: Option<Rect>,
    target_roi: Option<Rect>,
    settle: SettleOutcome,
    meaningful_change: bool,
    roi_changed: bool,
    full_changed: Option<bool>,
) -> SettledVerdictResolution {
    let win_delta = classify_window_delta(
        before.meta.active_window.as_ref(),
        final_snap.meta.active_window.as_ref(),
    );
    let window_switched = win_delta == WindowDelta::Switched;
    let window_title_changed = win_delta == WindowDelta::TitleOrState;
    let switched_monitor = final_snap.meta.monitor_id != before.meta.monitor_id
        || final_snap.meta.geometry.source_bounds != before.meta.geometry.source_bounds;

    if switched_monitor {
        let regions = ChangeRegions {
            roi: None,
            full: None,
            window_switched,
            window_title_changed,
        };
        return SettledVerdictResolution {
            comparison: json!({
                "verdict": "inconclusive",
                "settle": settle,
                "cross_monitor": true,
                "window_changed": window_switched,
                "window_title_changed": window_title_changed,
                "clean_pixel_diff": false,
            }),
            regions,
            verify_roi_unchanged_elsewhere: false,
            verify_roi_unchanged_full_unknown: false,
        };
    }

    // Legacy v2 measured the raw full screen when no region or window change
    // accounts for its signal. Resized JPEGs may erase that change entirely.
    let effective_full = full_changed.or_else(|| {
        if meaningful_change && target_roi.is_none() && !window_switched
            && !window_title_changed && settle != SettleOutcome::Unknown
        {
            Some(true)
        } else if before.meta.geometry.roi == before.meta.geometry.source_bounds
            && final_snap.meta.geometry.roi == final_snap.meta.geometry.source_bounds
        {
            roi_verdict_changed_bool(before, final_snap, before.meta.geometry.roi)
        } else {
            None
        }
    });

    if let Some(explicit_roi) =
        verify_roi.and_then(|roi| rect_intersection(before.meta.geometry.roi, roi))
    {
        let chosen = roi_verdict_exact(before, final_snap, explicit_roi);
        let chosen_label = chosen
            .as_ref()
            .and_then(|v| v["verdict"].as_str())
            .unwrap_or("inconclusive");
        let explicit_changed = chosen_label == "meaningful_change";
        let explicit_unchanged = matches!(chosen_label, "unchanged" | "cursor_flicker_only");
        let mut verify_roi_unchanged_elsewhere = false;
        let mut verify_roi_unchanged_full_unknown = false;

        let (verdict_label, regions) = if explicit_changed {
            (
                "meaningful_change",
                ChangeRegions {
                    roi: Some(true),
                    full: Some(true),
                    window_switched,
                    window_title_changed,
                },
            )
        } else if explicit_unchanged && effective_full == Some(true) {
            verify_roi_unchanged_elsewhere = true;
            (
                "full_only_change",
                ChangeRegions {
                    roi: Some(false),
                    full: Some(true),
                    window_switched,
                    window_title_changed,
                },
            )
        } else if window_switched {
            (
                "window_changed",
                ChangeRegions {
                    roi: explicit_unchanged.then_some(false),
                    full: effective_full,
                    window_switched: true,
                    window_title_changed: false,
                },
            )
        } else if window_title_changed {
            (
                "window_title_changed",
                ChangeRegions {
                    roi: explicit_unchanged.then_some(false),
                    full: effective_full,
                    window_switched: false,
                    window_title_changed: true,
                },
            )
        } else if explicit_unchanged && effective_full.is_none() {
            verify_roi_unchanged_full_unknown = true;
            (
                "inconclusive",
                ChangeRegions {
                    roi: Some(false),
                    full: None,
                    window_switched: false,
                    window_title_changed: false,
                },
            )
        } else {
            (
                chosen_label,
                ChangeRegions {
                    roi: explicit_unchanged.then_some(false),
                    full: effective_full,
                    window_switched,
                    window_title_changed,
                },
            )
        };
        return SettledVerdictResolution {
            comparison: json!({
                "verdict": verdict_label,
                "settle": settle,
                "verify_roi_unchanged": explicit_unchanged,
                "roi_changed": regions.roi,
                "full_changed": regions.full,
                "window_changed": window_switched,
                "window_title_changed": window_title_changed,
                "roi": chosen.as_ref().map(|v| v["roi"].clone()),
                "source_bounds": chosen.as_ref().map(|v| v["source_bounds"].clone()),
            }),
            regions,
            verify_roi_unchanged_elsewhere,
            verify_roi_unchanged_full_unknown,
        };
    }

    let effective_roi: Option<bool> = match target_roi {
        Some(_) if settle != SettleOutcome::Unknown => Some(roi_changed),
        Some(roi) => roi_verdict_changed_bool(before, final_snap, roi),
        None => None,
    };

    let (verdict_label, regions) = match effective_full {
        Some(full) => {
            let label = if effective_roi == Some(true) {
                "meaningful_change"
            } else if full {
                if target_roi.is_some() {
                    "full_only_change"
                } else {
                    "meaningful_change"
                }
            } else if window_switched {
                "window_changed"
            } else if window_title_changed {
                "window_title_changed"
            } else if settle == SettleOutcome::Unknown {
                "inconclusive"
            } else {
                "unchanged"
            };
            (
                label,
                ChangeRegions {
                    roi: effective_roi,
                    full: Some(full),
                    window_switched,
                    window_title_changed,
                },
            )
        }
        None => {
            // No daemon `full_changed` AND no comparable full-screen frames:
            // never fabricate `full: true` on pure window/title delta and never
            // elevate local-only `NoChange` into global `unchanged` / `suspected_noop`.
            if effective_roi == Some(true) {
                (
                    "meaningful_change",
                    ChangeRegions {
                        roi: Some(true),
                        full: Some(true),
                        window_switched,
                        window_title_changed,
                    },
                )
            } else if window_switched {
                (
                    "window_changed",
                    ChangeRegions {
                        roi: effective_roi,
                        full: None,
                        window_switched: true,
                        window_title_changed: false,
                    },
                )
            } else if window_title_changed {
                (
                    "window_title_changed",
                    ChangeRegions {
                        roi: effective_roi,
                        full: None,
                        window_switched: false,
                        window_title_changed: true,
                    },
                )
            } else {
                (
                    "inconclusive",
                    ChangeRegions {
                        roi: effective_roi,
                        full: None,
                        window_switched: false,
                        window_title_changed: false,
                    },
                )
            }
        }
    };

    SettledVerdictResolution {
        comparison: json!({
            "verdict": verdict_label,
            "settle": settle,
            "roi_changed": regions.roi,
            "full_changed": regions.full,
            "window_changed": window_switched,
            "window_title_changed": window_title_changed,
            "clean_pixel_diff": full_changed.is_some(),
        }),
        regions,
        verify_roi_unchanged_elsewhere: false,
        verify_roi_unchanged_full_unknown: false,
    }
}

fn format_roi_label(monitor_id: Option<&str>, geometry: &ViewGeometry) -> String {
    let src = geometry.source_bounds;
    let roi = geometry.roi;
    let monitor_prefix = monitor_id
        .map(|id| format!("monitor={id}, "))
        .unwrap_or_default();
    if roi == src {
        format!(
            "{monitor_prefix}full source=({},{},{}x{}), img={}x{}",
            src.x, src.y, src.width, src.height, geometry.image_width, geometry.image_height
        )
    } else {
        format!(
            "{monitor_prefix}zoomed roi=({},{},{}x{}) within source=({},{},{}x{}), img={}x{}",
            roi.x,
            roi.y,
            roi.width,
            roi.height,
            src.x,
            src.y,
            src.width,
            src.height,
            geometry.image_width,
            geometry.image_height
        )
    }
}

/// Scale dimensions honoring an optional `(max_width, max_height)` box where
/// `u32::MAX` means unbounded on that axis. Never upscales.
fn vision_frame_dimensions(source: (u32, u32), max_size: Option<(u32, u32)>) -> (u32, u32) {
    let source_width = source.0.max(1);
    let source_height = source.1.max(1);
    let Some((max_width, max_height)) = max_size else {
        return (source_width, source_height);
    };
    let scale_width = if max_width == u32::MAX {
        1.0
    } else {
        f64::from(max_width.min(16_384)) / f64::from(source_width)
    };
    let scale_height = if max_height == u32::MAX {
        1.0
    } else {
        f64::from(max_height.min(16_384)) / f64::from(source_height)
    };
    let scale = scale_width.min(scale_height).min(1.0);
    let width = ((f64::from(source_width) * scale).round() as u32).clamp(1, source_width);
    let height = ((f64::from(source_height) * scale).round() as u32).clamp(1, source_height);
    (width, height)
}

/// Return true when E1's already-encoded bytes match the requested format and
/// dimension budget and can be passed through verbatim with zero re-encoding.
fn can_passthrough_e1_bytes(snapshot: &DesktopSnapshot, media: &EffectiveMediaConfig) -> bool {
    if snapshot.raw_image.is_empty() || snapshot.meta.format != media.format {
        return false;
    }
    let delivered = (
        snapshot.meta.geometry.image_width,
        snapshot.meta.geometry.image_height,
    );
    if delivered.0 == 0 || delivered.1 == 0 {
        return false;
    }
    vision_frame_dimensions(delivered, media.max_size()) == delivered
}

fn rect_to_json(rect: Rect) -> Value {
    json!({
        "x": rect.x,
        "y": rect.y,
        "width": rect.width,
        "height": rect.height,
    })
}

/// Prepare a native multimodal frame for the latest observation.
///
/// Hot path: when E1 already encoded `raw_image` in the requested format and
/// within `media.max_size()`, pass the exact E1 bytes through verbatim without
/// decoding RGBA or re-encoding (avoiding double lossy JPEG compression).
fn prepare_vision_frame(
    snapshot: &DesktopSnapshot,
    media: &EffectiveMediaConfig,
    caption: String,
    source: &str,
    tool_call_id: Option<&str>,
) -> Option<PendingVisionFrame> {
    let roi_label = Some(format_roi_label(
        snapshot.meta.monitor_id.as_deref(),
        &snapshot.meta.geometry,
    ));
    let roi = Some(rect_to_json(snapshot.meta.geometry.roi));
    let source_bounds = Some(rect_to_json(snapshot.meta.geometry.source_bounds));
    let monitor_id = snapshot.meta.monitor_id.clone();
    let tool_call_id = tool_call_id.map(str::to_owned);
    if can_passthrough_e1_bytes(snapshot, media) {
        return Some(PendingVisionFrame {
            observation_id: snapshot.meta.observation_id,
            mime_type: snapshot.meta.format.mime_type().to_owned(),
            bytes: snapshot.raw_image.clone(),
            caption,
            roi_label,
            width: snapshot.meta.geometry.image_width,
            height: snapshot.meta.geometry.image_height,
            monitor_id,
            source: source.to_owned(),
            roi,
            source_bounds,
            tool_call_id,
        });
    }
    let frame = snapshot.decoded_frame()?;
    let (width, height) = vision_frame_dimensions(frame.dimensions(), media.max_size());
    let resized = if (width, height) == frame.dimensions() {
        std::borrow::Cow::Borrowed(frame.as_ref())
    } else {
        std::borrow::Cow::Owned(
            divekit_frame::resize_rgba(frame.as_ref(), width, height, media.resize_filter)
                .ok()?,
        )
    };
    let bytes = divekit_frame::encode_image_view_with_options(
        resized.as_ref(),
        media.format,
        Some(media.jpeg_quality),
        media.jpeg_subsampling,
        media.png_compression,
        media.png_filter,
    )
    .ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some(PendingVisionFrame {
        observation_id: snapshot.meta.observation_id,
        mime_type: media.format.mime_type().to_owned(),
        bytes,
        caption,
        roi_label,
        width,
        height,
        monitor_id,
        source: source.to_owned(),
        roi,
        source_bounds,
        tool_call_id,
    })
}

#[cfg(test)]
async fn invoke_desktop_observe(
    runtime: &DesktopE1Runtime,
    args: Value,
) -> Result<Value, CatalogToolError> {
    invoke_desktop_observe_with_call(runtime, args, None).await
}

fn physical_roi_to_norm1000(roi: Rect, source_bounds: Rect) -> Option<Norm1000Rect> {
    let [left, top, right, bottom] = codec::physical_roi_crop_norm1000(roi, source_bounds)?;
    Some(Norm1000Rect {
        x: left,
        y: top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    })
}

fn physical_rect_center_norm1000(bounds: Rect, source_bounds: Rect) -> Option<[u16; 2]> {
    if source_bounds.width == 0 || source_bounds.height == 0 || bounds.width == 0 || bounds.height == 0
    {
        return None;
    }
    let cx = f64::from(bounds.x) + f64::from(bounds.width) * 0.5;
    let cy = f64::from(bounds.y) + f64::from(bounds.height) * 0.5;
    let nx = ((cx - f64::from(source_bounds.x)) / f64::from(source_bounds.width)).clamp(0.0, 1.0);
    let ny = ((cy - f64::from(source_bounds.y)) / f64::from(source_bounds.height)).clamp(0.0, 1.0);
    Some([(nx * 1000.0).round() as u16, (ny * 1000.0).round() as u16])
}

fn compact_active_window_json(active: &WindowInfo, source_bounds: Rect) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(active.id));
    obj.insert("app".into(), json!(active.app.as_deref().unwrap_or("")));
    obj.insert("title".into(), json!(active.title));
    if let Some(bounds) = active.bounds
        && let Some(rect) = codec::physical_rect_intersection_norm1000(bounds, source_bounds)
    {
        obj.insert("window_rect".into(), json!(rect));
    }
    Value::Object(obj)
}

/// Compact model-facing accessibility projection (63a §1.4/§2.3): converts physical
/// bounds to full-source `0..1000` `[x, y]` centers and optionally compact `[x1, y1, x2, y2]`
/// boundary rects (omitted for lightweight vision-mode tail summaries). Never emits password values.
fn compact_ax_json(ax: &AxSummary, source_bounds: Rect, include_rect: bool) -> Value {
    let nodes: Vec<Value> = ax
        .nodes
        .iter()
        .map(|node| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), json!(node.node_ref));
            obj.insert("role".into(), json!(node.role));
            if let Some(label) = &node.label {
                obj.insert("label".into(), json!(label));
            }
            if !node.is_password
                && let Some(val) = &node.value
            {
                obj.insert("value".into(), json!(val));
            }
            if !node.states.is_empty() {
                obj.insert("states".into(), json!(node.states));
            }
            if let Some(bounds) = node.bounds {
                if let Some(center) = physical_rect_center_norm1000(bounds, source_bounds) {
                    obj.insert("center".into(), json!(center));
                }
                if include_rect
                    && let Some(rect) =
                        codec::physical_rect_intersection_norm1000(bounds, source_bounds)
                {
                    obj.insert("rect".into(), json!(rect));
                }
            }
            Value::Object(obj)
        })
        .collect();
    let mut out = serde_json::Map::new();
    out.insert("status".into(), json!(ax.status));
    out.insert("coord_scope".into(), json!("full"));
    if let Some(wid) = &ax.window_id {
        out.insert("window_id".into(), json!(wid));
    }
    if let Some(title) = &ax.window_title {
        out.insert("window_title".into(), json!(title));
    }
    if !nodes.is_empty() {
        out.insert("nodes".into(), Value::Array(nodes));
    }
    Value::Object(out)
}

fn truncate_chars_in_place(text: &mut String, max_chars: usize) {
    if max_chars == 0 {
        return;
    }
    if let Some((byte_idx, _)) = text.char_indices().nth(max_chars) {
        text.truncate(byte_idx);
    }
}

fn is_interactive_or_labeled_ax_node(node: &divekit_contract::AxNodeSummary) -> bool {
    let has_text = node
        .label
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || node
            .value
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let interactive_role = matches!(
        node.role.as_str(),
        "Button"
            | "Edit"
            | "Text"
            | "ComboBox"
            | "CheckBox"
            | "RadioButton"
            | "MenuItem"
            | "TabItem"
            | "ListItem"
            | "TreeItem"
            | "Hyperlink"
            | "Slider"
            | "ScrollBar"
            | "Link"
            | "TextField"
            | "ToggleButton"
    );
    let interactive_state = node
        .states
        .iter()
        .any(|s| matches!(s.as_str(), "focused" | "editable" | "selected" | "checked"));
    has_text || interactive_role || interactive_state
}

/// Enforce compact UIA node-count and per-field text budgets client-side as a
/// bounded-token guardrail even when an upstream E1 provider returns more nodes.
fn bound_ax_summary_for_budget(ax: &mut AxSummary, budget: EffectiveA11yConfig) {
    let max_nodes = budget.max_nodes as usize;
    if ax.nodes.len() > max_nodes {
        let mut preferred = Vec::with_capacity(max_nodes);
        let mut rest = Vec::new();
        for (idx, node) in ax.nodes.iter().enumerate() {
            if is_interactive_or_labeled_ax_node(node) {
                if preferred.len() < max_nodes {
                    preferred.push(idx);
                }
            } else {
                rest.push(idx);
            }
        }
        if preferred.len() < max_nodes {
            let need = max_nodes - preferred.len();
            preferred.extend(rest.into_iter().take(need));
        }
        preferred.sort_unstable();
        let mut keep = preferred.into_iter().peekable();
        let mut cur = 0usize;
        ax.nodes.retain(|_| {
            let retain = keep.peek().copied() == Some(cur);
            if retain {
                keep.next();
            }
            cur += 1;
            retain
        });
        // X-01: Mark client-side truncation explicitly in `ax.detail` so downstream
        // `HostObservationSample::from_observation_meta` sets `ax_complete = false`.
        match ax.detail.as_mut() {
            None => {
                ax.detail = Some(format!("truncated_by_budget(max_nodes={max_nodes})"));
            }
            Some(detail) if detail.trim().is_empty() => {
                *detail = format!("truncated_by_budget(max_nodes={max_nodes})");
            }
            Some(detail) if !detail.to_ascii_lowercase().contains("truncat") => {
                detail.push_str(&format!("; truncated_by_budget(max_nodes={max_nodes})"));
            }
            Some(_) => {}
        }
    }
    let cap = budget.text_cap_chars;
    for node in &mut ax.nodes {
        if let Some(label) = node.label.as_mut() {
            truncate_chars_in_place(label, cap);
        }
        if let Some(value) = node.value.as_mut() {
            truncate_chars_in_place(value, cap);
        }
    }
}

/// Strict single-source-of-truth gate for `desktop_act` `finish_on_success: true`.
///
/// Only emits [`EarlyFinishSignal`] when ALL hold simultaneously:
/// 1. `finish_on_success` was explicitly requested (`true`);
/// 2. Not in Operator mode (never bypasses Operator final independent evidence / `HostDelivery`);
/// 3. No interruption, post-action observation succeeded, and `had_side_effect` is true;
/// 4. Every step in `receipt.items` strictly has `StepOutcome::Executed` (never
///    `AppliedUnverified`, `Failed`, `Interrupted`, `Skipped`, `Planned`, or `InFlightUnknown`);
/// 5. Independent post-action observation confirmed real change (`!verified_effect_evidence.is_empty()`),
///    not `suspected_noop`, and not `SettleOutcome::Animating`.
#[allow(clippy::too_many_arguments)]
fn evaluate_early_finish_signal(
    finish_on_success: bool,
    is_operator_mode: bool,
    had_side_effect: bool,
    interruption_none: bool,
    ok: bool,
    expected_steps: usize,
    receipt: &BatchReceipt,
    effect_label: &str,
    settle_outcome: Option<SettleOutcome>,
    verified_effect_evidence: &[String],
    after_observation_id: Option<u64>,
    screen_change: &str,
    tool_call_id: Option<&str>,
) -> Option<EarlyFinishSignal> {
    if !finish_on_success || is_operator_mode || !had_side_effect || !interruption_none || !ok {
        return None;
    }
    if receipt.items.is_empty() || receipt.items.len() != expected_steps {
        return None;
    }
    if !receipt
        .items
        .iter()
        .all(|item| item.outcome == StepOutcome::Executed)
    {
        return None;
    }
    if effect_label == "suspected_noop"
        || settle_outcome == Some(SettleOutcome::Animating)
        || verified_effect_evidence.is_empty()
    {
        return None;
    }
    let observation_id = after_observation_id?;
    Some(EarlyFinishSignal {
        call_id: tool_call_id.map(str::to_owned),
        observation_id,
        executed_steps: receipt.items.len(),
        screen_change: screen_change.to_owned(),
        evidence: verified_effect_evidence.to_vec(),
        summary: format!(
            "已完成操作（{} 步已执行，独立后置观察已证实变化：{}）。",
            receipt.items.len(),
            screen_change
        ),
    })
}

/// Extract optional top-level `finish_on_success` / `finishOnSuccess` boolean from
/// `desktop_act` arguments while returning a stripped copy for `codec::decode_native_desktop_act`.
fn extract_finish_on_success(args: &Value) -> Result<(bool, Value), String> {
    let Some(obj) = args.as_object() else {
        return Ok((false, args.clone()));
    };
    let read_bool = |key: &str| -> Result<Option<bool>, String> {
        match obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(v)) => Ok(Some(*v)),
            Some(_) => Err(format!("desktop_act 字段 '{key}' 必须是布尔值 (true/false)。")),
        }
    };
    let snake = read_bool("finish_on_success")?;
    let camel = read_bool("finishOnSuccess")?;
    if let (Some(a), Some(b)) = (snake, camel)
        && a != b
    {
        return Err(
            "desktop_act 字段 'finish_on_success' 与 'finishOnSuccess' 冲突，请只保留一个。".into(),
        );
    }
    let requested = snake.or(camel).unwrap_or(false);
    if !obj.contains_key("finish_on_success") && !obj.contains_key("finishOnSuccess") {
        return Ok((requested, args.clone()));
    }
    let mut stripped = obj.clone();
    stripped.remove("finish_on_success");
    stripped.remove("finishOnSuccess");
    Ok((requested, Value::Object(stripped)))
}

enum TargetTextSnap {
    Exact(String),
    Ambiguous {
        target_text: String,
        candidates: Vec<Value>,
    },
    None,
}

/// Local UIA `target_text` snap (63a §3.3, D11): ONLY allow exact case-insensitive
/// match within ±120 thousandths (never substring-snap "保存" to "不保存"). Multiple
/// matching controls return `Ambiguous` with candidate coordinates instead of blindly clicking.
fn snap_click_to_ax_target(step: &mut DecodedActStep, view: &ObservationMeta) -> TargetTextSnap {
    let Some(needle) = step.target_text.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return TargetTextSnap::None;
    };
    let Some(ax) = view.accessibility.as_ref() else {
        return TargetTextSnap::None;
    };
    let Some([tx, ty]) = step.resolved_norm1000 else {
        return TargetTextSnap::None;
    };
    if !matches!(step.action, CoreAction::Click { .. }) {
        return TargetTextSnap::None;
    }
    let needle_lower = needle.to_ascii_lowercase();
    let mut exact = Vec::new();
    for node in &ax.nodes {
        let Some(label) = node.label.as_deref().map(str::trim) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let Some(bounds) = node.bounds else {
            continue;
        };
        let Some([cx, cy]) = physical_rect_center_norm1000(bounds, view.geometry.source_bounds)
        else {
            continue;
        };
        if cx.abs_diff(tx) > 120 || cy.abs_diff(ty) > 120 {
            continue;
        }
        if label.to_ascii_lowercase() == needle_lower {
            exact.push((node.node_ref.clone(), label.to_owned(), [cx, cy], bounds));
        }
    }
    if exact.len() > 1 {
        let candidates = exact
            .into_iter()
            .map(|(node_ref, label, [cx, cy], _)| {
                json!({
                    "ref": node_ref,
                    "label": label,
                    "center": [cx, cy],
                })
            })
            .collect();
        return TargetTextSnap::Ambiguous {
            target_text: needle.to_owned(),
            candidates,
        };
    }
    let Some((node_ref, _label, [cx, cy], bounds)) = exact.into_iter().next() else {
        return TargetTextSnap::None;
    };
    let phys_x = bounds.x + (bounds.width / 2) as i32;
    let phys_y = bounds.y + (bounds.height / 2) as i32;
    let Ok(norm) = NormPoint::from_pixel(view.geometry.source_bounds, phys_x, phys_y) else {
        return TargetTextSnap::None;
    };
    if let CoreAction::Click { target, .. } = &mut step.action {
        *target = Target::Point(norm);
        step.resolved_norm1000 = Some([cx, cy]);
        step.resolved_physical = Some((phys_x, phys_y));
        step.resolved_end_norm1000 = Some([cx, cy]);
        step.resolved_end_physical = Some((phys_x, phys_y));
        return TargetTextSnap::Exact(node_ref);
    }
    TargetTextSnap::None
}

fn raw_act_args_require_observation(args: &Value) -> bool {
    let Some(steps) = args.get("steps").and_then(Value::as_array) else {
        return true;
    };
    steps.iter().any(|step| {
        let Some(obj) = step.as_object() else {
            return true;
        };
        if obj.contains_key("x")
            || obj.contains_key("y")
            || obj.contains_key("target")
            || obj.contains_key("from")
            || obj.contains_key("to")
            || obj.contains_key("from_x")
            || obj.contains_key("to_x")
            || obj.contains_key("points")
            || obj.contains_key("zoom_relative")
        {
            return true;
        }
        let op = obj
            .get("op")
            .or_else(|| obj.get("action"))
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        !matches!(
            op.as_str(),
            "wait" | "wait_ms" | "sleep" | "type_text" | "text" | "type" | "key" | "hotkey"
                | "press_key" | "key_down" | "key_up" | "release_all"
        )
    })
}

/// Builds a physical verification ROI covering every executed target point /
/// drag segment / stroke polyline in the batch, expanded by `±120×90` physical
/// pixels and clamped to `source_bounds`. A single point yields the exact
/// 240×180 local box; drags and strokes cover their full path bounding box.
fn target_roi_covering_physical_points(
    points: &[(i32, i32)],
    source_bounds: Rect,
) -> Option<Rect> {
    if points.is_empty() || source_bounds.width == 0 || source_bounds.height == 0 {
        return None;
    }
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for &(px, py) in points {
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let half_w = 120i32;
    let half_h = 90i32;
    let sb_max_x = source_bounds.x + source_bounds.width as i32;
    let sb_max_y = source_bounds.y + source_bounds.height as i32;
    let left = min_x
        .saturating_sub(half_w)
        .clamp(source_bounds.x, sb_max_x.saturating_sub(1));
    let top = min_y
        .saturating_sub(half_h)
        .clamp(source_bounds.y, sb_max_y.saturating_sub(1));
    let right = max_x.saturating_add(half_w).clamp(left + 1, sb_max_x);
    let bottom = max_y.saturating_add(half_h).clamp(top + 1, sb_max_y);
    Some(Rect {
        x: left,
        y: top,
        width: (right - left) as u32,
        height: (bottom - top) as u32,
    })
}

fn collect_remaining_dodge_geometry(
    steps: &[DecodedActStep],
    stroke_spans: &[DecodedStrokeSpan],
    start_idx: usize,
) -> (Vec<(i32, i32)>, Vec<((i32, i32), (i32, i32))>) {
    let mut points = Vec::new();
    let mut segments = Vec::new();
    for step in steps.iter().skip(start_idx) {
        if let Some(start) = step.resolved_physical {
            points.push(start);
        }
        if let Some(end) = step.resolved_end_physical
            && step.resolved_physical != Some(end)
        {
            points.push(end);
        }
        if matches!(step.action, CoreAction::Drag { .. })
            && let (Some(a), Some(b)) = (step.resolved_physical, step.resolved_end_physical)
        {
            segments.push((a, b));
        }
    }
    for span in stroke_spans {
        if span.expanded_end <= start_idx {
            continue;
        }
        let Some(slice) = steps.get(span.expanded_start..span.expanded_end) else {
            continue;
        };
        // Include the immediately preceding vertex when `start_idx` lands mid-stroke
        // so the segment connecting `steps[start_idx - 1]` -> `steps[start_idx]`
        // is still guarded across 64-step chunk boundaries.
        let mut prev: Option<(i32, i32)> = None;
        for (rel_idx, step) in slice.iter().enumerate() {
            let abs_idx = span.expanded_start + rel_idx;
            if matches!(step.action, CoreAction::MouseUp { target: None, .. }) {
                break;
            }
            if let Some(pt) = step.resolved_physical {
                if abs_idx >= start_idx
                    && let Some(a) = prev
                {
                    segments.push((a, pt));
                }
                prev = Some(pt);
            }
        }
    }
    (points, segments)
}

fn monitor_bounds_for_card(meta: &ObservationMeta, card: Rect) -> Rect {
    let mut best: Option<(Rect, u64)> = None;
    for monitor in &meta.monitors {
        let area = rect_intersection_area(monitor.bounds, card);
        if area > 0 && best.is_none_or(|(_, best_area)| area > best_area) {
            best = Some((monitor.bounds, area));
        }
    }
    best.map(|(bounds, _)| bounds)
        .unwrap_or(meta.geometry.source_bounds)
}

fn compact_observe_model_text(
    snapshot: &DesktopSnapshot,
    zoom_rect: Option<Norm1000Rect>,
    captured: bool,
    include_ax: bool,
) -> String {
    let meta = &snapshot.meta;
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(true));
    if let Some(z) = zoom_rect {
        let crop = [z.x, z.y, z.x.saturating_add(z.width), z.y.saturating_add(z.height)];
        obj.insert("view_role".into(), json!("Zoom"));
        obj.insert(
            "frame".into(),
            json!(codec::format_vision_frame_id(meta.observation_id, true, Some(crop))),
        );
        obj.insert("coord_scope".into(), json!("zoom_relative"));
        obj.insert("crop_norm1000".into(), json!(crop));
        obj.insert(
            "zoom_image_px".into(),
            json!([meta.geometry.image_width, meta.geometry.image_height]),
        );
        obj.insert(
            "zoom".into(),
            json!({"x": z.x, "y": z.y, "width": z.width, "height": z.height}),
        );
        let (aw, ah) = if meta.geometry.roi.width > 0 && meta.geometry.roi.height > 0 {
            (meta.geometry.roi.width, meta.geometry.roi.height)
        } else {
            (meta.geometry.image_width, meta.geometry.image_height)
        };
        if let Some(equal_len) = format_equal_length_ref(aw, ah) {
            obj.insert("equal_len".into(), json!(equal_len));
        }
    } else {
        obj.insert("view_role".into(), json!("Current"));
        obj.insert(
            "frame".into(),
            json!(codec::format_vision_frame_id(meta.observation_id, false, None)),
        );
        obj.insert("coord_scope".into(), json!("full"));
        obj.insert(
            "image_px".into(),
            json!([meta.geometry.image_width, meta.geometry.image_height]),
        );
        let (aw, ah) = if meta.geometry.source_bounds.width > 0
            && meta.geometry.source_bounds.height > 0
        {
            (
                meta.geometry.source_bounds.width,
                meta.geometry.source_bounds.height,
            )
        } else {
            (meta.geometry.image_width, meta.geometry.image_height)
        };
        if let Some(equal_len) = format_equal_length_ref(aw, ah) {
            obj.insert("equal_len".into(), json!(equal_len));
        }
    }
    if let Some(mid) = &meta.monitor_id {
        obj.insert("monitor_id".into(), json!(mid));
    }
    obj.insert("captured".into(), json!(captured));
    if let Some(active) = &meta.active_window {
        let mut active_json = compact_active_window_json(active, meta.geometry.source_bounds);
        // F6: In Zoom view the image is `zoom_relative`, whereas `active.window_rect`
        // is projected onto full `source_bounds`; mark its scope explicitly.
        if zoom_rect.is_some()
            && active_json.get("window_rect").is_some()
            && let Some(active_obj) = active_json.as_object_mut()
        {
            active_obj.insert("coord_scope".into(), json!("full"));
        }
        obj.insert("active".into(), active_json);
    }
    if include_ax
        && let Some(ax) = &meta.accessibility
    {
        obj.insert("ax".into(), compact_ax_json(ax, meta.geometry.source_bounds, true));
    }
    Value::Object(obj).to_string()
}

fn active_ax(meta: &ObservationMeta) -> Option<&AxSummary> {
    let ax = meta.accessibility.as_ref()?;
    (ax.status == divekit_contract::AxStatus::Ok
        && ax.window_id.as_deref() == Some(meta.active_window.as_ref()?.id.as_str()))
        .then_some(ax)
}

fn scrollbars(meta: &ObservationMeta) -> impl Iterator<Item = (Rect, &str)> {
    active_ax(meta).into_iter().flat_map(|ax| &ax.nodes).filter_map(|node| {
        if node.is_password || node.role != "ScrollBar" {
            return None;
        }
        Some((node.bounds?, node.value.as_deref()?))
    })
}

fn focused_edit(meta: &ObservationMeta) -> Option<&divekit_contract::AxNodeSummary> {
    active_ax(meta)?.nodes.iter().find(|node| {
        !node.is_password
            && node.value.is_some()
            && node.states.iter().any(|s| s == "focused")
            && node.states.iter().any(|s| s == "editable")
    })
}

#[allow(clippy::too_many_arguments)]
fn compact_act_model_text(
    ok: bool,
    state: &str,
    executed: usize,
    effect: &str,
    screen_change: &str,
    change_regions: Option<ChangeRegions>,
    after_snapshot: Option<&DesktopSnapshot>,
    receipt: &BatchReceipt,
    stroke_receipts: &[Value],
    read_edit: bool,
    scroll_readback: Vec<Value>,
    auto_zoom: Option<Norm1000Rect>,
    interruption: Option<&ChunkInterruption>,
    post_observe_error: Option<&str>,
    hint: Option<&str>,
) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("ok".into(), json!(ok));
    obj.insert("route".into(), json!("global_input"));
    obj.insert("state".into(), json!(state));
    obj.insert("executed".into(), json!(executed));
    obj.insert("effect".into(), json!(effect));
    if matches!(
        screen_change,
        "full_only_change" | "window_changed" | "window_title_changed"
    ) {
        obj.insert("screen_change".into(), json!(screen_change));
    }
    if let Some(regions) = change_regions {
        let mut change_obj = serde_json::Map::new();
        if let Some(roi) = regions.roi {
            change_obj.insert("roi".into(), json!(roi));
        }
        if let Some(full) = regions.full {
            change_obj.insert("full".into(), json!(full));
        }
        change_obj.insert("window".into(), json!(regions.window_switched));
        if regions.window_title_changed {
            change_obj.insert("window_title".into(), json!(true));
        }
        if !change_obj.is_empty() {
            obj.insert("change".into(), Value::Object(change_obj));
        }
    }
    if let Some(snap) = after_snapshot {
        obj.insert(
            "after_frame".into(),
            json!(format!("v{}", snap.meta.observation_id)),
        );
        if let Some(active) = &snap.meta.active_window {
            obj.insert(
                "active".into(),
                compact_active_window_json(active, snap.meta.geometry.source_bounds),
            );
            if read_edit && let Some(field) = focused_edit(&snap.meta) {
                obj.insert("focused_edit".into(), json!({
                    "label": field.label,
                    "value_excerpt": field.value,
                }));
            }
        }
    }
    if !stroke_receipts.is_empty() {
        obj.insert("strokes".into(), Value::Array(stroke_receipts.to_vec()));
    }
    if !scroll_readback.is_empty() {
        obj.insert("scrollbars".into(), Value::Array(scroll_readback));
    }
    if !receipt.held.keys.is_empty() || !receipt.held.buttons.is_empty() {
        obj.insert("held".into(), json!(&receipt.held));
    }
    if let Some(intr) = interruption {
        obj.insert("error_code".into(), json!(&intr.code));
        obj.insert("error".into(), json!(&intr.message));
    }
    if !ok {
        if let Some(failed) = receipt.items.iter().find(|item| {
            !matches!(
                item.outcome,
                StepOutcome::Executed | StepOutcome::AppliedUnverified | StepOutcome::Planned
            )
        }) {
            obj.insert(
                "failed_step".into(),
                json!({
                    "index": failed.index,
                    "outcome": failed.outcome,
                    "code": failed.code,
                    "detail": failed.detail,
                }),
            );
        }
        if receipt.cleanup.attempted || receipt.cleanup.error.is_some() {
            obj.insert("cleanup".into(), json!(&receipt.cleanup));
        }
        if let Some(err) = post_observe_error {
            obj.insert("post_observe_error".into(), json!(err));
        }
    }
    if let Some(z) = auto_zoom {
        obj.insert(
            "auto_zoom".into(),
            json!({"x": z.x, "y": z.y, "width": z.width, "height": z.height}),
        );
    }
    if let Some(h) = hint {
        obj.insert("hint".into(), json!(h));
    }
    Value::Object(obj).to_string()
}

async fn invoke_desktop_observe_with_call(
    runtime: &DesktopE1Runtime,
    args: Value,
    tool_call_id: Option<&str>,
) -> Result<Value, CatalogToolError> {
    let parsed = codec::decode_native_desktop_observe(&args)
        .map_err(|error| CatalogToolError::InvalidArguments(error.to_string()))?;
    let include_accessibility = parsed
        .include_accessibility
        .unwrap_or_else(|| runtime.default_include_accessibility());
    let requested = parsed.monitor_id.as_deref().map(parse_monitor_focus);
    let wants_zoom = parsed.zoom.is_some() || parsed.legacy_roi.is_some();

    let (snapshot, zoom_rect, captured) = if !wants_zoom && requested.is_none() {
        runtime.invalidate_zoom();
        let snap = runtime
            .observe_focused_with_context(include_accessibility, "desktop_observe", tool_call_id)
            .await
            .map_err(|error| CatalogToolError::Internal(format!("desktop_observe_failed: {error}")))?;
        (snap, None, true)
    } else if !wants_zoom {
        runtime.invalidate_zoom();
        let monitor_id = match &requested {
            Some(MonitorFocus::Monitor(id)) => Some(id.clone()),
            Some(MonitorFocus::VirtualDesktop) => None,
            _ => runtime.latest_observation().and_then(|m| m.monitor_id),
        };
        let snap = runtime
            .observe_request_with_context(
                ObserveViewRequest {
                    capture: CaptureRequest {
                        monitor_id,
                        max_size: None,
                    },
                    include_accessibility,
                    ..Default::default()
                },
                "desktop_observe",
                tool_call_id,
            )
            .await
            .map_err(|error| CatalogToolError::Internal(format!("desktop_observe_failed: {error}")))?;
        if let Some(focus) = requested {
            runtime.set_monitor_focus(focus);
        }
        (snap, None, true)
    } else {
        let previous = runtime.latest_observation();
        let target_monitor_id = match &requested {
            Some(MonitorFocus::Monitor(id)) => Some(id.clone()),
            Some(MonitorFocus::VirtualDesktop) => None,
            _ => previous.as_ref().and_then(|meta| meta.monitor_id.clone()),
        };
        let switching_monitor = requested.is_some()
            && previous
                .as_ref()
                .map(|m| m.monitor_id != target_monitor_id)
                .unwrap_or(true);

        let (base_meta, switched_captured) = if switching_monitor {
            runtime.invalidate_zoom();
            let fresh_full = runtime
                .observe_request_with_context(
                    ObserveViewRequest {
                        capture: CaptureRequest {
                            monitor_id: target_monitor_id.clone(),
                            max_size: None,
                        },
                        include_accessibility: false,
                        ..Default::default()
                    },
                    "desktop_observe",
                    tool_call_id,
                )
                .await
                .map_err(|error| {
                    CatalogToolError::Internal(format!("desktop_observe_failed: {error}"))
                })?;
            if let Some(focus) = requested {
                runtime.set_monitor_focus(focus);
            }
            (fresh_full.meta, true)
        } else {
            let Some(prev) = previous else {
                return Err(CatalogToolError::InvalidArguments(
                    "No current frame to zoom. Refresh with desktop_observe({}) first.".into(),
                ));
            };
            (prev, false)
        };

        let physical_roi = if let Some(norm_zoom) = parsed.zoom {
            norm_zoom
                .to_physical_rect(base_meta.geometry.source_bounds)
                .map_err(CatalogToolError::InvalidArguments)?
        } else {
            parsed.legacy_roi.expect("wants_zoom checked above")
        };

        let zoom_snap = runtime
            .capture_view(ObserveViewRequest {
                capture: CaptureRequest {
                    monitor_id: base_meta.monitor_id.clone(),
                    max_size: None,
                },
                source_id: Some(base_meta.observation_id),
                roi: Some(physical_roi),
                include_accessibility,
                ..Default::default()
            })
            .await
            .map_err(|error| CatalogToolError::Internal(format!("desktop_observe_failed: {error}")))?;
        let zoom_snap = runtime.set_active_zoom_snapshot(zoom_snap, "roi_zoom", tool_call_id);
        if runtime.is_vision_enabled() && let Some(slot) = &runtime.vision_slot {
            slot.set_tail_next_hint(Some(
                "按 Zoom 点选时，desktop_act 整批写 zoom_relative:true，坐标用裁图 0..1000。".into(),
            ));
        }
        // F6: Derive `norm_zoom` strictly from the ACTUAL delivered physical ROI
        // using the same shared `physical_roi_crop_norm1000` helper used by
        // `cua_brain::turn_engine` so tool receipt and vision tail always share one frame ID.
        let norm_zoom = physical_roi_to_norm1000(
            zoom_snap.meta.geometry.roi,
            zoom_snap.meta.geometry.source_bounds,
        )
        .or(parsed.zoom);
        if let Some(full) = runtime.latest_snapshot() {
            runtime.publish_tail_state(Some(&full.meta), None, None);
        }
        let did_capture = switched_captured || !zoom_snap.meta.derived_from_source;
        (zoom_snap, norm_zoom, did_capture)
    };

    let explicit_ax_requested = parsed.include_accessibility == Some(true);
    let model_text =
        compact_observe_model_text(&snapshot, zoom_rect, captured, explicit_ax_requested);
    // Avoid duplicating the exact same AX node list in both the `desktop_observe` tool
    // receipt and the `<desktop_turn>` tail for the same observation.
    if explicit_ax_requested {
        if let Some(full) = runtime.latest_snapshot() {
            runtime.publish_tail_state_with_ax(Some(&full.meta), None, None, false);
        }
    }
    let mut payload = json!({
        "observation_id": snapshot.meta.observation_id,
        "session_id": snapshot.meta.session_id,
        "monitor_id": snapshot.meta.monitor_id,
        "format": snapshot.meta.format,
        "geometry": snapshot.meta.geometry,
        "monitors": snapshot.meta.monitors,
        "active_window": snapshot.meta.active_window,
        "pointer": snapshot.meta.pointer,
        "captured": captured,
        "same_frame_zoom_available": snapshot.meta.same_frame_zoom_available,
        "_model_text": model_text,
    });
    if let Some(z) = zoom_rect {
        payload["zoom"] = json!({"x": z.x, "y": z.y, "width": z.width, "height": z.height});
    }
    if let Some(accessibility) = &snapshot.meta.accessibility {
        payload["accessibility"] = json!(accessibility);
    }
    if runtime.is_vision_enabled() && !snapshot.raw_image.is_empty() {
        payload["mime_type"] = json!(snapshot.meta.format.mime_type());
        payload["vision_attached"] = json!(runtime.vision_slot.is_some());
    }
    Ok(payload)
}

#[cfg(test)]
async fn invoke_desktop_act(
    runtime: &DesktopE1Runtime,
    args: Value,
) -> Result<Value, CatalogToolError> {
    invoke_desktop_act_with_call(runtime, args, None, None).await
}

async fn invoke_desktop_act_with_call(
    runtime: &DesktopE1Runtime,
    args: Value,
    tool_call_id: Option<&str>,
    cancel: Option<&CancellationToken>,
) -> Result<Value, CatalogToolError> {
    let before = match runtime.latest_snapshot() {
        Some(snapshot) => snapshot,
        None => {
            // D08: NEVER silently capture a brand-new unseen frame behind the model's back
            // to interpret pointer/coordinate actions planned on an invalidated/missing frame.
            if raw_act_args_require_observation(&args) {
                return Err(CatalogToolError::InvalidArguments(
                    "desktop_act_observe_failed: no actionable observation available; call desktop_observe({}) first before sending coordinate actions.".into(),
                ));
            }
            runtime
                .observe_focused(false)
                .await
                .map_err(|error| {
                    CatalogToolError::Internal(format!("desktop_act_observe_failed: {error}"))
                })?
        }
    };
    let (finish_on_success, codec_args) = match extract_finish_on_success(&args) {
        Ok(parsed) => parsed,
        Err(message) => {
            let (held, cleanup) = runtime.release_held_in_place().await;
            let mut err_json = json!({
                "ok": false,
                "route": "global_input",
                "state": "invalid_arguments",
                "executed": 0,
                "effect": "refused",
                "error_code": "invalid_field",
                "error": message,
                "early_finish": false,
            });
            if !held.keys.is_empty() || !held.buttons.is_empty() {
                err_json["held"] = json!(&held);
            }
            if let Some(c) = &cleanup {
                err_json["cleanup"] = json!(c);
            }
            let model_text = err_json.to_string();
            runtime.publish_tail_state(Some(&before.meta), Some(err_json.clone()), Some(&held));
            if let Some(obj) = err_json.as_object_mut() {
                obj.insert("_model_text".into(), json!(model_text));
            }
            return Ok(err_json);
        }
    };
    let active_zoom = runtime.active_zoom_meta();
    let mut decoded_batch =
        match codec::decode_native_desktop_act(&codec_args, &before.meta, active_zoom.as_ref()) {
            Ok(batch) => batch,
            Err(decode_err) => {
                let (held, cleanup) = runtime.release_held_in_place().await;
                let mut err_json =
                    codec::compact_batch_error_json(&decode_err, &held, cleanup.as_ref());
                let model_text = err_json.to_string();
                runtime.publish_tail_state(Some(&before.meta), Some(err_json.clone()), Some(&held));
                if let Some(obj) = err_json.as_object_mut() {
                    obj.insert("_model_text".into(), json!(model_text));
                }
                return Ok(err_json);
            }
        };

    let mut snapped_refs = Vec::new();
    for (step_idx, step) in decoded_batch.steps.iter_mut().enumerate() {
        match snap_click_to_ax_target(step, &before.meta) {
            TargetTextSnap::Exact(node_ref) => snapped_refs.push(node_ref),
            TargetTextSnap::Ambiguous {
                target_text,
                candidates,
            } => {
                let (held, cleanup) = runtime.release_held_in_place().await;
                let mut err_json = json!({
                    "ok": false,
                    "route": "global_input",
                    "state": "ambiguous_target",
                    "executed": 0,
                    "effect": "refused",
                    "step_index": step_idx,
                    "target_text": target_text,
                    "candidates": candidates,
                    "hint": "目标文本在附近匹配到多个同名控件，已拒绝盲点。请按 candidates 坐标或 ui_press(ref) 精确选择。",
                });
                if !held.keys.is_empty() || !held.buttons.is_empty() {
                    err_json["held"] = json!(&held);
                }
                if let Some(c) = &cleanup {
                    err_json["cleanup"] = json!(c);
                }
                let model_text = err_json.to_string();
                runtime.publish_tail_state(Some(&before.meta), Some(err_json.clone()), Some(&held));
                if let Some(obj) = err_json.as_object_mut() {
                    obj.insert("_model_text".into(), json!(model_text));
                }
                return Ok(err_json);
            }
            TargetTextSnap::None => {}
        }
    }

    // P0-1: report the actual endpoint of the last coordinate step (for drag,
    // `resolved_end_*` is the destination, not the start point).
    let last_target_norm = decoded_batch
        .steps
        .iter()
        .rev()
        .find_map(|s| s.resolved_end_norm1000.or(s.resolved_norm1000));
    let actions: Vec<CoreAction> = decoded_batch
        .steps
        .iter()
        .map(|s| s.action.clone())
        .collect();

    let dispatch_wall_ms = crate::replay::wall_clock_ms();
    let chunked = runtime
        .submit_act_chunked(
            &before.meta,
            &decoded_batch.steps,
            &decoded_batch.stroke_spans,
            &actions,
            cancel,
        )
        .await;
    let receipt = chunked.receipt;
    let interruption = chunked.interruption;
    let finished = tokio::time::Instant::now();
    let after_batch_wall_ms = crate::replay::wall_clock_ms();
    runtime
        .telemetry
        .record_batch(&actions, &receipt, dispatch_wall_ms, after_batch_wall_ms);
    if let Some(ref tracker) = runtime.action_delivery_tracker {
        tracker.record_desktop_batch(
            tool_call_id.unwrap_or("desktop_act"),
            "local:desktop",
            &receipt,
        );
    }

    if interruption.as_ref().is_some_and(|i| i.cancelled) {
        if batch_has_side_effect(&actions, &receipt) {
            runtime.invalidate_zoom();
        }
        return Err(CatalogToolError::Closed("desktop_act cancelled".into()));
    }

    let had_side_effect = batch_has_side_effect(&actions, &receipt);
    if had_side_effect {
        runtime.invalidate_zoom();
    }

    let await_paint = had_side_effect
        && interruption.is_none()
        && runtime.is_vision_enabled()
        && !matches!(actions.last(), Some(CoreAction::WaitMs(_) | CoreAction::Move { .. }));

    let mut settle_outcome: Option<SettleOutcome> = None;
    let mut rechecked = false;
    let mut after_result: Result<DesktopSnapshot, E1ClientError>;
    let mut comparison: Option<Value>;
    let mut change_regions: Option<ChangeRegions> = None;
    let mut verify_roi_unchanged_elsewhere = false;
    let mut verify_roi_unchanged_full_unknown = false;

    // P0-1 + F5: build the verification ROI strictly from actually executed steps
    // (never `StepOutcome::Planned` from DryRun).
    let mut executed_physical_points: Vec<(i32, i32)> = Vec::new();
    for (idx, step) in decoded_batch.steps.iter().enumerate() {
        let ran = receipt.items.get(idx).is_some_and(|item| {
            matches!(
                item.outcome,
                StepOutcome::Executed | StepOutcome::AppliedUnverified
            )
        });
        if !ran {
            continue;
        }
        if let Some(pt) = step.resolved_physical {
            executed_physical_points.push(pt);
        }
        if let Some(end_pt) = step.resolved_end_physical
            && step.resolved_physical != Some(end_pt)
        {
            executed_physical_points.push(end_pt);
        }
    }
    let target_roi = target_roi_covering_physical_points(
        &executed_physical_points,
        before.meta.geometry.source_bounds,
    );

    // A click can focus an editor far from the text insertion point. Sample the
    // field in the existing post-action capture rather than infer edits from pixels.
    let controls = active_zoom
        .as_ref()
        .filter(|zoom| active_ax(zoom).is_some())
        .unwrap_or(&before.meta);
    let mut read_edit = false;
    let mut read_scroll = false;
    for item in &receipt.items {
        if !matches!(item.outcome, StepOutcome::Executed | StepOutcome::AppliedUnverified) {
            continue;
        }
        match actions.get(item.index) {
            Some(CoreAction::Text(_)) => read_edit = true,
            Some(CoreAction::Key { .. }) => read_edit |= focused_edit(controls).is_some(),
            Some(CoreAction::Scroll { .. }) => read_scroll = scrollbars(controls).next().is_some(),
            _ => {}
        }
    }
    let include_ax = runtime.default_include_accessibility() || read_edit || read_scroll;
    let adaptive_result = if await_paint {
        runtime
            .wait_settle_after_action(
                before.meta.observation_id,
                target_roi,
                include_ax,
                "post_action",
                tool_call_id,
            )
            .await
    } else {
        Ok(None)
    };

    let mut adaptive_settled_change = false;
    match adaptive_result {
        Ok(Some(settled)) => {
            let AdaptiveSettleSnapshot {
                snapshot: snap,
                settle,
                meaningful_change,
                roi_changed,
                full_changed,
            } = settled;
            adaptive_settled_change =
                settle == SettleOutcome::Stable && (meaningful_change || roi_changed);
            settle_outcome = Some(settle);
            let final_snap = if runtime.current_monitor_focus() == MonitorFocus::Automatic
                && snap.meta.monitors.len() > 1
                && let Some(id) = select_monitor_for_window(
                    &snap.meta.monitors,
                    snap.meta.active_window.as_ref(),
                )
                && Some(&id) != snap.meta.monitor_id.as_ref()
            {
                runtime
                    .observe_request_with_context(
                        ObserveViewRequest {
                            capture: CaptureRequest {
                                monitor_id: Some(id),
                                max_size: None,
                            },
                            include_accessibility: include_ax,
                            ..Default::default()
                        },
                        "post_action",
                        tool_call_id,
                    )
                    .await
                    .unwrap_or(snap)
            } else {
                snap
            };
            let resolved = resolve_adaptive_settle_verdict(
                &before,
                &final_snap,
                runtime.verify_roi,
                target_roi,
                settle,
                meaningful_change,
                roi_changed,
                full_changed,
            );
            change_regions = Some(resolved.regions);
            comparison = Some(resolved.comparison);
            verify_roi_unchanged_elsewhere = resolved.verify_roi_unchanged_elsewhere;
            verify_roi_unchanged_full_unknown = resolved.verify_roi_unchanged_full_unknown;
            after_result = Ok(final_snap);
        }
        Ok(None) => {
            if await_paint && runtime.post_action.settle_ms != 0 {
                tokio::time::sleep(Duration::from_millis(runtime.post_action.settle_ms)).await;
            }
            after_result = runtime
                .observe_focused_with_context(
                    include_ax,
                    "post_action",
                    tool_call_id,
                )
                .await;
            let compare = |after: &DesktopSnapshot| -> Option<SettledVerdictResolution> {
                let win_delta = classify_window_delta(
                    before.meta.active_window.as_ref(),
                    after.meta.active_window.as_ref(),
                );
                let window_switched = win_delta == WindowDelta::Switched;
                let window_title_changed = win_delta == WindowDelta::TitleOrState;
                let cross_monitor = after.meta.monitor_id != before.meta.monitor_id
                    || after.meta.geometry.source_bounds != before.meta.geometry.source_bounds;
                if cross_monitor {
                    let regions = ChangeRegions {
                        roi: None,
                        full: None,
                        window_switched,
                        window_title_changed,
                    };
                    return Some(SettledVerdictResolution {
                        comparison: json!({
                            "verdict": "inconclusive",
                            "cross_monitor": true,
                            "window_changed": window_switched,
                            "window_title_changed": window_title_changed,
                        }),
                        regions,
                        verify_roi_unchanged_elsewhere: false,
                        verify_roi_unchanged_full_unknown: false,
                    });
                }
                // F4a: Full-frame diff MUST compare the entire viewport, never
                // substitute the foreground window rect.
                let full_verdict = roi_verdict_exact(&before, after, before.meta.geometry.roi)?;
                let full_label = full_verdict["verdict"].as_str().unwrap_or("inconclusive");
                let full_measured = full_label != "inconclusive";
                let full_changed = full_measured.then_some(full_label == "meaningful_change");

                if let Some(explicit_roi) = runtime
                    .verify_roi
                    .and_then(|roi| rect_intersection(before.meta.geometry.roi, roi))
                {
                    let chosen = roi_verdict_exact(&before, after, explicit_roi)?;
                    let chosen_label = chosen["verdict"].as_str().unwrap_or("inconclusive");
                    let explicit_changed = chosen_label == "meaningful_change";
                    let explicit_unchanged =
                        matches!(chosen_label, "unchanged" | "cursor_flicker_only");
                    let roi_measured = chosen_label != "inconclusive";
                    let mut explicit_elsewhere = false;
                    let mut explicit_full_unknown = false;
                    let verdict_label = if explicit_changed {
                        "meaningful_change"
                    } else if explicit_unchanged && full_changed == Some(true) {
                        explicit_elsewhere = true;
                        "full_only_change"
                    } else if window_switched {
                        "window_changed"
                    } else if window_title_changed {
                        "window_title_changed"
                    } else if explicit_unchanged && full_changed.is_none() {
                        explicit_full_unknown = true;
                        "inconclusive"
                    } else {
                        chosen_label
                    };
                    let regions = ChangeRegions {
                        roi: roi_measured.then_some(explicit_changed),
                        full: full_changed,
                        window_switched,
                        window_title_changed,
                    };
                    return Some(SettledVerdictResolution {
                        comparison: json!({
                            "verdict": verdict_label,
                            "verify_roi_unchanged": roi_measured && !explicit_changed,
                            "roi_changed": regions.roi,
                            "full_changed": regions.full,
                            "window_changed": window_switched,
                            "window_title_changed": window_title_changed,
                            "roi": chosen["roi"],
                            "source_bounds": chosen["source_bounds"],
                        }),
                        regions,
                        verify_roi_unchanged_elsewhere: explicit_elsewhere,
                        verify_roi_unchanged_full_unknown: explicit_full_unknown,
                    });
                }

                let Some(roi) = target_roi else {
                    let verdict_label = if full_changed == Some(true) {
                        "meaningful_change"
                    } else if window_switched {
                        "window_changed"
                    } else if window_title_changed {
                        "window_title_changed"
                    } else {
                        full_label
                    };
                    let regions = ChangeRegions {
                        roi: None,
                        full: full_changed,
                        window_switched,
                        window_title_changed,
                    };
                    return Some(SettledVerdictResolution {
                        comparison: json!({
                            "verdict": verdict_label,
                            "roi_changed": regions.roi,
                            "full_changed": regions.full,
                            "window_changed": window_switched,
                            "window_title_changed": window_title_changed,
                            "roi": full_verdict["roi"],
                            "source_bounds": full_verdict["source_bounds"],
                        }),
                        regions,
                        verify_roi_unchanged_elsewhere: false,
                        verify_roi_unchanged_full_unknown: false,
                    });
                };
                let local_verdict = roi_verdict_exact(&before, after, roi);
                let local_label = local_verdict
                    .as_ref()
                    .and_then(|v| v["verdict"].as_str())
                    .unwrap_or("inconclusive");
                let local_measured = local_label != "inconclusive";
                let roi_changed = local_measured.then_some(local_label == "meaningful_change");
                let verdict_label = if roi_changed == Some(true) {
                    "meaningful_change"
                } else if full_changed == Some(true) {
                    "full_only_change"
                } else if window_switched {
                    "window_changed"
                } else if window_title_changed {
                    "window_title_changed"
                } else if matches!(local_label, "unchanged" | "cursor_flicker_only")
                    && full_changed.is_none()
                {
                    "inconclusive"
                } else {
                    local_label
                };
                let regions = ChangeRegions {
                    roi: roi_changed,
                    full: full_changed,
                    window_switched,
                    window_title_changed,
                };
                Some(SettledVerdictResolution {
                    comparison: json!({
                        "verdict": verdict_label,
                        "roi_changed": regions.roi,
                        "full_changed": regions.full,
                        "window_changed": window_switched,
                        "window_title_changed": window_title_changed,
                        "roi": local_verdict.as_ref().map(|v| v["roi"].clone()).unwrap_or_else(|| full_verdict["roi"].clone()),
                        "source_bounds": full_verdict["source_bounds"],
                    }),
                    regions,
                    verify_roi_unchanged_elsewhere: false,
                    verify_roi_unchanged_full_unknown: false,
                })
            };
            if let Ok(after) = &after_result
                && let Some(resolved) = compare(after)
            {
                comparison = Some(resolved.comparison);
                change_regions = Some(resolved.regions);
                verify_roi_unchanged_elsewhere = resolved.verify_roi_unchanged_elsewhere;
                verify_roi_unchanged_full_unknown = resolved.verify_roi_unchanged_full_unknown;
            } else {
                comparison = None;
            }
            if await_paint
                && let Ok(after) = &after_result
                && before.meta.active_window == after.meta.active_window
                && matches!(
                    comparison.as_ref().and_then(|v| v["verdict"].as_str()),
                    Some("unchanged" | "cursor_flicker_only")
                )
                && let Some(remaining) =
                    Duration::from_millis(runtime.post_action.recheck_unchanged_ms)
                        .checked_sub(finished.elapsed())
            {
                tokio::time::sleep(remaining).await;
                after_result = runtime
                    .observe_focused_with_context(include_ax, "post_action", tool_call_id)
                    .await;
                if let Ok(after) = &after_result
                    && let Some(resolved) = compare(after)
                {
                    comparison = Some(resolved.comparison);
                    change_regions = Some(resolved.regions);
                    verify_roi_unchanged_elsewhere = resolved.verify_roi_unchanged_elsewhere;
                    verify_roi_unchanged_full_unknown = resolved.verify_roi_unchanged_full_unknown;
                } else {
                    comparison = None;
                    change_regions = None;
                    verify_roi_unchanged_elsewhere = false;
                    verify_roi_unchanged_full_unknown = false;
                }
                rechecked = true;
            }
        }
        Err(error) => {
            after_result = Err(error);
            comparison = None;
        }
    }

    let post_observe_wall_ms = crate::replay::wall_clock_ms();
    if after_result.is_err() {
        runtime.invalidate_actionable_observation();
    }

    let any_planned = receipt
        .items
        .iter()
        .any(|item| matches!(item.outcome, StepOutcome::Planned));
    let any_in_flight_unknown = receipt
        .items
        .iter()
        .any(|item| matches!(item.outcome, StepOutcome::InFlightUnknown));
    let executed_count = receipt
        .items
        .iter()
        .filter(|item| {
            matches!(
                item.outcome,
                StepOutcome::Executed | StepOutcome::AppliedUnverified
            )
        })
        .count();
    let any_injected = executed_count > 0;
    let all_steps_applied = !receipt.items.is_empty() && executed_count == receipt.items.len();
    let all_wait_only = !actions.is_empty()
        && actions
            .iter()
            .all(|action| matches!(action, CoreAction::WaitMs(_)));
    let execution_state = if any_planned {
        "planned_dry_run"
    } else if interruption.is_some() {
        if any_injected {
            "interrupted_partial"
        } else if any_in_flight_unknown {
            "interrupted_unknown"
        } else {
            "not_injected"
        }
    } else if all_steps_applied && !had_side_effect {
        if all_wait_only { "waited" } else { "observed" }
    } else if all_steps_applied {
        "injected"
    } else if any_injected {
        "partial_injected"
    } else {
        "not_injected"
    };

    let (after_observation_id, verification, screen_change, post_observe_error, refresh_hint) =
        match &after_result {
            Ok(after_snapshot) => {
                let verification = comparison;
                let screen_change = verification
                    .as_ref()
                    .and_then(|v| v.get("verdict").and_then(Value::as_str))
                    .unwrap_or("inconclusive")
                    .to_owned();
                (
                    Some(after_snapshot.meta.observation_id),
                    verification,
                    screen_change,
                    None,
                    None,
                )
            }
            Err(error) => {
                let msg = format!("post_action_observe_failed: {error}");
                let hint = "Post-action screenshot failed; do NOT replay already-injected steps blindly. Call desktop_observe({}) to capture a fresh frame before deciding the next action.";
                (
                    None,
                    Some(json!({
                        "verdict": "observe_failed",
                        "error": msg,
                        "refresh_hint": hint,
                    })),
                    "observe_failed".to_owned(),
                    Some(msg),
                    Some(hint.to_owned()),
                )
            }
        };

    let ok = interruption.is_none() && all_steps_applied && after_result.is_ok();
    let any_unverified = receipt
        .items
        .iter()
        .any(|item| matches!(item.outcome, StepOutcome::AppliedUnverified));
    // A pixel change alone never confirms the goal; `full_only_change`,
    // `window_changed`, `window_title_changed`, and `inconclusive` must NEVER
    // be misreported as `suspected_noop`.
    let effect_label = if any_planned {
        "planned"
    } else if !all_steps_applied || interruption.is_some() {
        if any_injected || any_in_flight_unknown {
            "partial"
        } else {
            "refused"
        }
    } else if any_unverified || settle_outcome == Some(SettleOutcome::Animating) {
        "unverifiable"
    } else if matches!(screen_change.as_str(), "unchanged" | "cursor_flicker_only")
        && change_regions.is_some_and(|r| r.full == Some(false))
    {
        "suspected_noop"
    } else {
        "unverifiable"
    };
    let repeated_shortcut = all_steps_applied && actions.windows(2).any(|pair| {
        matches!(&pair[0], CoreAction::Key { chord } if chord.len() > 1) && pair[0] == pair[1]
    });
    let mut auto_zoom_rect: Option<Norm1000Rect> = None;
    let mut miss_hint: Option<String> = None;
    let mut scroll_readback = Vec::new();
    let mut scroll_changed = false;
    let mut focused_edit_changed = false;
    if had_side_effect
        && interruption.is_none()
        && let Ok(after_snap) = &after_result
    {
        let before_edit = focused_edit(&before.meta);
        let after_edit = focused_edit(&after_snap.meta);
        focused_edit_changed = match (before_edit, after_edit) {
            (Some(prev), Some(curr)) => {
                prev.node_ref != curr.node_ref || prev.value != curr.value
            }
            (None, Some(_)) => true,
            _ => false,
        };
        let missed = effect_label == "suspected_noop"
            && before.meta.active_window == after_snap.meta.active_window;
        let window_id = after_snap
            .meta
            .active_window
            .as_ref()
            .map(|w| w.id.as_str());
        let miss_count = runtime
            .shared
            .miss_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(window_id, last_target_norm, missed);
        if miss_count >= 2
            && runtime.is_vision_enabled()
            && let Some(target_pt) = last_target_norm
        {
            let rect = compute_auto_zoom_around(
                target_pt,
                (
                    after_snap.meta.geometry.image_width,
                    after_snap.meta.geometry.image_height,
                ),
            );
            if let Ok(phys_roi) = rect.to_physical_rect(after_snap.meta.geometry.source_bounds)
                && let Ok(zoom_snap) = runtime
                    .capture_view(ObserveViewRequest {
                        capture: CaptureRequest {
                            monitor_id: after_snap.meta.monitor_id.clone(),
                            max_size: None,
                        },
                        source_id: Some(after_snap.meta.observation_id),
                        roi: Some(phys_roi),
                        include_accessibility: false,
                        ..Default::default()
                    })
                    .await
            {
                let delivered_zoom = physical_roi_to_norm1000(
                    zoom_snap.meta.geometry.roi,
                    zoom_snap.meta.geometry.source_bounds,
                )
                .unwrap_or(rect);
                runtime.set_active_zoom_snapshot(zoom_snap, "auto_miss_zoom", tool_call_id);
                auto_zoom_rect = Some(delivered_zoom);
            }
        }
        // Hover tooltips and moving pointers can change pixels without scrolling.
        // Only compare published values at the same physical position and window.
        if read_scroll && window_id == controls.active_window.as_ref().map(|w| w.id.as_str()) {
            for (bounds, value) in scrollbars(&after_snap.meta) {
                if let Some((_, prior)) = scrollbars(controls).find(|(rect, _)| *rect == bounds)
                    && let Some(rect) = codec::physical_rect_intersection_norm1000(
                        bounds, after_snap.meta.geometry.source_bounds,
                    )
                {
                    scroll_changed |= prior != value;
                    scroll_readback.push(json!({"rect_full": rect, "before": prior, "after": value}));
                }
            }
        }
        if missed {
            let single_letter = actions.iter().any(|action| match action {
                CoreAction::Key { chord } => matches!(chord.as_slice(), [key]
                    if matches!(key.as_bytes(), [letter] if letter.is_ascii_alphabetic())),
                _ => false,
            });
            let mut hint = match last_target_norm {
                Some([x, y]) if miss_count > 2 => format!(
                    "连续 {miss_count} 次画面未变，末点全图({x},{y})。停止试点；改用控件、菜单或报告卡点。"
                ),
                Some([x, y]) if auto_zoom_rect.is_some() => format!(
                    "疑似连续两次未命中，末点全图({x},{y})。按 Zoom 核对标签和数值框，整批用 zoom_relative:true；仍无进展就换方法或报告卡点。"
                ),
                Some([x, y]) if runtime.is_vision_enabled() => format!(
                    "末点全图({x},{y})后画面未变。先核焦点和字段，紧邻控件用 desktop_observe 的 zoom 放大再点。"
                ),
                Some(_) => "画面未变，先用控件信息核对目标和焦点。".to_owned(),
                None => "画面未变，先核对焦点和读回值。".to_owned(),
            };
            if single_letter {
                hint.push_str("单字母快捷键可能被输入法接收，改点控件或切英文。");
            }
            miss_hint = Some(hint);
        } else if !scroll_readback.is_empty() && !scroll_changed && runtime.verify_roi.is_none() {
            miss_hint = Some("可比滚动条读数未变。核对内容；若没滚动，可用滚动条或翻页键。".to_owned());
        } else if read_edit && runtime.verify_roi.is_none() && focused_edit(&after_snap.meta).is_some() {
            miss_hint = Some("focused_edit 是当前内容节选，不代表已选中的文字。".to_owned());
        } else if screen_change == "full_only_change" {
            let win_switched = change_regions.is_some_and(|r| r.window_switched);
            miss_hint = Some(if verify_roi_unchanged_elsewhere {
                "指定验证区域未变，但屏幕别处已变；核查验证区域或当前操作。".to_owned()
            } else if win_switched {
                "窗口已切换，末点附近未变但别处已变；先核对焦点。".to_owned()
            } else {
                "末点附近未变，别处已变；核查当前工具或区域。".to_owned()
            });
        } else if screen_change == "window_changed" {
            miss_hint = Some("前景窗口已切换，末点附近未见像素变化；确认焦点后再操作。".to_owned());
        } else if screen_change == "window_title_changed" {
            miss_hint = Some("当前窗口标题已变化，末点附近像素未变；核查状态后再操作。".to_owned());
        } else if verify_roi_unchanged_full_unknown {
            miss_hint = Some(
                "指定验证区域未变，但全图状态未测/不可判定；核查验证区域或重新观察全图。".to_owned(),
            );
        } else if repeated_shortcut {
            miss_hint = Some("同一组合键已连续执行。先比对操作前后的目标内容，再决定是否继续。".to_owned());
        }
    } else if had_side_effect {
        runtime.shared.miss_tracker.lock().unwrap_or_else(|e| e.into_inner()).reset();
    }
    if let Some(slot) = &runtime.vision_slot {
        slot.set_tail_next_hint(miss_hint.clone().or_else(|| refresh_hint.clone()));
    }

    if had_side_effect && runtime.is_vision_enabled() && let Some(slot) = &runtime.vision_slot {
        if screen_change == "meaningful_change" && !repeated_shortcut && !runtime.post_action.always_compare_images {
            slot.clear_pre_action_baseline();
        } else if let Some(baseline) = prepare_vision_frame(
            &before,
            &runtime.media,
            format!("Pre-action observation {}", before.meta.observation_id),
            "pre_action_baseline",
            tool_call_id,
        ) {
            slot.advance_pre_action_baseline(baseline);
        }
    }

    // F3 + F5: Strictly count actually executed steps (never `Planned` or
    // `InFlightUnknown`) and preserve per-stroke breakdown on partial interruption.
    let stroke_receipts: Vec<Value> = decoded_batch
        .stroke_spans
        .iter()
        .map(|span| {
            let span_len = span.expanded_end.saturating_sub(span.expanded_start);
            let mut span_executed = 0usize;
            let mut span_planned = 0usize;
            let mut span_in_flight = 0usize;
            let mut span_skipped = 0usize;
            for idx in span.expanded_start..span.expanded_end {
                if let Some(item) = receipt.items.get(idx) {
                    match item.outcome {
                        StepOutcome::Executed | StepOutcome::AppliedUnverified => {
                            span_executed += 1;
                        }
                        StepOutcome::Planned => span_planned += 1,
                        StepOutcome::InFlightUnknown => span_in_flight += 1,
                        StepOutcome::Skipped => span_skipped += 1,
                        StepOutcome::Failed | StepOutcome::Interrupted => {}
                    }
                }
            }
            let mut obj = serde_json::Map::new();
            obj.insert("input_step".into(), json!(span.input_step_index));
            obj.insert(
                "expanded_range".into(),
                json!([span.expanded_start, span.expanded_end]),
            );
            obj.insert("points".into(), json!(span.point_count));
            obj.insert("start".into(), json!(span.start_norm1000));
            obj.insert("end".into(), json!(span.end_norm1000));
            obj.insert("executed_steps".into(), json!(span_executed));
            if span_planned > 0 {
                obj.insert("planned_steps".into(), json!(span_planned));
            }
            if span_in_flight > 0 {
                obj.insert("in_flight_unknown_steps".into(), json!(span_in_flight));
            }
            if span_skipped > 0 {
                obj.insert("skipped_steps".into(), json!(span_skipped));
            }
            obj.insert("completed".into(), json!(span_executed == span_len));
            if span_executed == span_len {
                let mut lo = span.start_norm1000;
                let mut hi = lo;
                let mut xy = decoded_batch.steps[span.expanded_start..span.expanded_end]
                    .iter()
                    .filter_map(|step| step.resolved_norm1000.zip(step.resolved_physical));
                if let Some((_, first)) = xy.next() {
                    let (mut left, mut top) = first;
                    let (mut right, mut bottom) = first;
                    for ([x, y], (px, py)) in xy {
                        lo = [lo[0].min(x), lo[1].min(y)];
                        hi = [hi[0].max(x), hi[1].max(y)];
                        left = left.min(px);
                        top = top.min(py);
                        right = right.max(px);
                        bottom = bottom.max(py);
                    }
                    obj.insert("path_rect_1000".into(), json!([lo[0], lo[1], hi[0], hi[1]]));
                    obj.insert("span_px".into(), json!([right.abs_diff(left), bottom.abs_diff(top)]));
                }
            }
            Value::Object(obj)
        })
        .collect();

    let effective_hint = miss_hint.as_deref().or(refresh_hint.as_deref());
    let model_state = if any_planned {
        "planned_dry_run"
    } else if interruption.is_some() {
        execution_state
    } else if all_steps_applied {
        "executed"
    } else if any_injected {
        "partial"
    } else {
        "not_executed"
    };
    let roi_explicitly_unchanged = change_regions.is_some_and(|r| r.roi == Some(false));
    let window_changed =
        change_regions.is_some_and(|r| r.window_switched || r.window_title_changed);
    let only_unrelated_full_change =
        roi_explicitly_unchanged && !window_changed && !focused_edit_changed && !scroll_changed;
    let mut verified_effect_evidence: Vec<String> = Vec::new();
    if had_side_effect
        && interruption.is_none()
        && !any_planned
        && !any_unverified
        && after_result.is_ok()
        && effect_label != "suspected_noop"
        && settle_outcome != Some(SettleOutcome::Animating)
        && !verify_roi_unchanged_elsewhere
        && !verify_roi_unchanged_full_unknown
        && !only_unrelated_full_change
    {
        if adaptive_settled_change && (!roi_explicitly_unchanged || window_changed) {
            verified_effect_evidence.push("adaptive_settle".to_owned());
        }
        if screen_change == "meaningful_change"
            || change_regions.is_some_and(|r| {
                r.roi == Some(true) || (r.roi.is_none() && r.full == Some(true))
            })
        {
            verified_effect_evidence.push("screen_or_roi_change".to_owned());
        }
        if window_changed {
            verified_effect_evidence.push("window_change".to_owned());
        }
        if focused_edit_changed {
            verified_effect_evidence.push("focused_edit_change".to_owned());
        }
        if scroll_changed {
            verified_effect_evidence.push("scroll_change".to_owned());
        }
    }

    if !verified_effect_evidence.is_empty()
        && receipt
            .items
            .iter()
            .any(|item| item.outcome == StepOutcome::Executed)
    {
        runtime
            .telemetry
            .record_verified_effect(post_observe_wall_ms);
    }

    let early_finish_signal = if runtime.is_early_finish_call_eligible(tool_call_id) {
        evaluate_early_finish_signal(
            finish_on_success,
            runtime.is_operator_mode(),
            had_side_effect,
            interruption.is_none(),
            ok,
            actions.len(),
            &receipt,
            effect_label,
            settle_outcome,
            &verified_effect_evidence,
            after_result.as_ref().ok().map(|s| s.meta.observation_id),
            &screen_change,
            tool_call_id,
        )
    } else {
        None
    };
    if let Some(ref sig) = early_finish_signal {
        runtime.record_early_finish(sig.clone());
    } else {
        runtime.clear_early_finish();
    }

    let mut model_text = compact_act_model_text(
        ok,
        model_state,
        executed_count,
        effect_label,
        &screen_change,
        change_regions,
        after_result.as_ref().ok(),
        &receipt,
        &stroke_receipts,
        read_edit,
        scroll_readback,
        auto_zoom_rect,
        interruption.as_ref(),
        post_observe_error.as_deref(),
        effective_hint,
    );
    if finish_on_success
        && let Ok(mut parsed_text) = serde_json::from_str::<Value>(&model_text)
        && let Some(obj) = parsed_text.as_object_mut()
    {
        obj.insert("early_finish".into(), json!(early_finish_signal.is_some()));
        model_text = parsed_text.to_string();
    }
    let last_tail = json!({
        "tool": "desktop_act",
        "ok": ok,
        "effect": effect_label,
        "executed": executed_count,
        "early_finish": early_finish_signal.is_some(),
    });
    runtime.publish_tail_state(
        after_result.as_ref().ok().map(|s| &s.meta),
        Some(last_tail),
        Some(&receipt.held),
    );

    let mut response = json!({
        "ok": ok,
        "execution_state": execution_state,
        "dry_run": any_planned,
        "screen_change": screen_change,
        "rechecked": rechecked,
        "goal_verified": false,
        "early_finish": early_finish_signal.is_some(),
        "observation_id": before.meta.observation_id,
        "after_observation_id": after_observation_id,
        "monitor_id": after_result
            .as_ref()
            .ok()
            .and_then(|snap| snap.meta.monitor_id.clone())
            .or_else(|| before.meta.monitor_id.clone()),
        "receipt": receipt,
        "verification": verification,
        "_model_text": model_text,
    });
    if finish_on_success {
        response["finish_on_success"] = json!(true);
    }
    if let Some(ref sig) = early_finish_signal {
        response["early_finish_evidence"] = json!(&sig.evidence);
        response["early_finish_summary"] = json!(&sig.summary);
    }
    if let Some(intr) = &interruption {
        response["error_code"] = json!(&intr.code);
        response["error"] = json!(&intr.message);
    }
    if !stroke_receipts.is_empty() {
        response["strokes"] = Value::Array(stroke_receipts);
    }
    if let Some(settle) = settle_outcome {
        response["settle"] = json!(settle);
    }
    if let Some(z) = auto_zoom_rect {
        response["auto_zoom"] = json!({"x": z.x, "y": z.y, "width": z.width, "height": z.height});
    }
    if !snapped_refs.is_empty() {
        response["snapped_elements"] = json!(snapped_refs);
    }
    if let Some(error) = post_observe_error {
        response["post_observe_error"] = json!(error);
    }
    if let Some(hint) = refresh_hint {
        response["refresh_hint"] = json!(hint);
    }
    Ok(response)
}

fn direct_outcome_records_verified_effect(outcome: &DesktopDirectOutcome) -> bool {
    outcome.ok
        && outcome.executed > 0
        && !matches!(
            outcome.effect.as_str(),
            "suspected_noop" | "refused" | "planned" | "unverifiable" | "unknown"
        )
}

async fn invoke_desktop_direct_with_call(
    runtime: &DesktopE1Runtime,
    tool_name: &str,
    args: Value,
    tool_call_id: Option<&str>,
) -> Result<Value, CatalogToolError> {
    let direct_req = match codec::decode_native_direct_call(tool_name, &args) {
        Ok(req) => req,
        Err(decode_err) => {
            let held = HeldInputs::default();
            let mut err_json = codec::compact_batch_error_json(&decode_err, &held, None);
            let model_text = err_json.to_string();
            if let Some(obj) = err_json.as_object_mut() {
                obj.insert("_model_text".into(), json!(model_text));
            }
            return Ok(err_json);
        }
    };
    let mutating = !matches!(direct_req, DesktopDirect::ListWindows { .. });
    let dispatch_wall_ms = crate::replay::wall_clock_ms();
    let outcome = match runtime.execute_direct(mutating, direct_req).await {
        Ok(outcome) => outcome,
        Err(error) => {
            let why = runtime.explain(error).await;
            return Err(CatalogToolError::Internal(format!("{tool_name}_failed: {why}")));
        }
    };
    if mutating && outcome.executed > 0 {
        runtime.telemetry.record_action(dispatch_wall_ms);
    }
    let mut post_observe_error: Option<String> = None;
    let mut refresh_hint: Option<String> = None;
    if mutating {
        runtime.invalidate_zoom();
        runtime
            .shared
            .miss_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();
        if let Some(slot) = &runtime.vision_slot {
            slot.set_tail_next_hint(None);
        }
        // D08: Refresh desktop state (visual OR text/UIA) whenever a mutating direct
        // call actually executed, was interrupted after execution, or left an unknown
        // side effect, and NEVER swallow errors.
        let may_have_mutated = outcome.ok
            || outcome.executed > 0
            || matches!(
                outcome.state.as_str(),
                "executed" | "unknown" | "partial" | "pending"
            )
            || (outcome.state == "interrupted" && outcome.effect != "refused");
        if may_have_mutated {
            let include_a11y = runtime.default_include_accessibility();
            if let Err(err) = runtime
                .observe_focused_with_context(include_a11y, tool_name, tool_call_id)
                .await
            {
                runtime.invalidate_actionable_observation();
                post_observe_error = Some(format!("post_direct_observe_failed: {err}"));
                refresh_hint = Some(
                    "Post-action refresh failed after direct action; call desktop_observe({}) before acting on coordinates.".into(),
                );
            } else if direct_outcome_records_verified_effect(&outcome) {
                runtime
                    .telemetry
                    .record_verified_effect(crate::replay::wall_clock_ms());
            }
        }
    }
    // D08: When post-action observation fails, keep the real `state`/`executed`
    // counts intact but consistently report `ok: false` across full receipt,
    // `_model_text`, and ephemeral tail state (63a §1.5).
    let mut effective_outcome = outcome;
    if post_observe_error.is_some() {
        effective_outcome.ok = false;
    }
    let latest = runtime.latest_observation();
    let mut compact = codec::compact_direct_outcome_json_with_source(
        &effective_outcome,
        latest.as_ref().map(|m| m.geometry.source_bounds),
    );
    if let Some(obj) = compact.as_object_mut() {
        if let Some(err) = &post_observe_error {
            obj.insert("post_observe_error".into(), json!(err));
        }
        if let Some(hint) = &refresh_hint {
            obj.insert("refresh_hint".into(), json!(hint));
        }
    }
    let model_text = compact.to_string();
    if mutating || !runtime.defers_readonly_tail_publish() {
        runtime.publish_tail_state(
            latest.as_ref(),
            Some(json!({
                "tool": tool_name,
                "ok": effective_outcome.ok,
                "effect": effective_outcome.effect,
            })),
            effective_outcome.held.as_ref(),
        );
    }
    let mut full = serde_json::to_value(&effective_outcome).unwrap_or_else(|_| compact.clone());
    if let Some(obj) = full.as_object_mut() {
        if let Some(err) = &post_observe_error {
            obj.insert("post_observe_error".into(), json!(err));
        }
        if let Some(hint) = &refresh_hint {
            obj.insert("refresh_hint".into(), json!(hint));
        }
        obj.insert("_model_text".into(), json!(model_text));
    }
    Ok(full)
}

struct DesktopActTool {
    runtime: Arc<DesktopE1Runtime>,
    declaration: Value,
}

impl DiveTool for DesktopActTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        let call_id = (!scope.call_key.trim().is_empty()).then(|| scope.call_key.clone());
        let cancel = scope.cancellation.clone();
        Box::pin(async move {
            invoke_desktop_act_with_call(&self.runtime, args, call_id.as_deref(), Some(&cancel))
                .await
        })
    }
}

struct DesktopObserveTool {
    runtime: Arc<DesktopE1Runtime>,
    declaration: Value,
}

impl DiveTool for DesktopObserveTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        let call_id = (!scope.call_key.trim().is_empty()).then(|| scope.call_key.clone());
        Box::pin(async move {
            invoke_desktop_observe_with_call(&self.runtime, args, call_id.as_deref()).await
        })
    }
}

struct DirectDesktopTool {
    tool_name: String,
    runtime: Arc<DesktopE1Runtime>,
    declaration: Value,
}

impl DiveTool for DirectDesktopTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        let call_id = (!scope.call_key.trim().is_empty()).then(|| scope.call_key.clone());
        let name = self.tool_name.clone();
        Box::pin(async move {
            invoke_desktop_direct_with_call(&self.runtime, &name, args, call_id.as_deref()).await
        })
    }
}

/// Direct desktop functions left after the `desktop_input` and `window_list` switches.
/// Listing windows is its own switch and works without permission to control the desktop.
#[must_use]
pub fn permitted_direct_capabilities(
    offered: DesktopDirectCapabilities,
    desktop_input: bool,
    window_list: bool,
) -> DesktopDirectCapabilities {
    let list_windows = offered.list_windows && window_list;
    if desktop_input {
        DesktopDirectCapabilities {
            list_windows,
            ..offered
        }
    } else {
        DesktopDirectCapabilities {
            list_windows,
            ..DesktopDirectCapabilities::default()
        }
    }
}

/// Register native BYOK desktop functions (up to 11 tools: `launch_app`, `open_url`,
/// `list_windows`, `focus_window`, `set_window_state`, `set_window_bounds`, `ui_press`,
/// `ui_set`, `ui_focus`, `desktop_observe`, `desktop_act`) on `ToolChannel::Zenpi` only,
/// filtered strictly by negotiated `ServiceCapabilities` + `DesktopDirectCapabilities`.
pub fn register_native_desktop_tools_with_direct(
    catalog: &mut DiveToolCatalog,
    runtime: Arc<DesktopE1Runtime>,
    capabilities: ServiceCapabilities,
    direct_capabilities: DesktopDirectCapabilities,
) -> Result<(), CatalogToolError> {
    let observe_only = runtime.is_observe_only();
    let declarations = codec::native_desktop_declarations(capabilities, direct_capabilities);
    let channels = BTreeSet::from([ToolChannel::Zenpi]);
    let mut entries = Vec::with_capacity(declarations.len());
    for mut declaration in declarations {
        let name = declaration
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if observe_only && !matches!(name.as_str(), "desktop_observe" | "list_windows") {
            continue;
        }
        let entry = match name.as_str() {
            "desktop_act" => {
                if let Some(props) = declaration
                    .get_mut("parameters")
                    .and_then(|p| p.get_mut("properties"))
                    .and_then(Value::as_object_mut)
                {
                    props.insert(
                        "finish_on_success".into(),
                        json!({
                            "type": "boolean",
                            "description": "可选，默认 false。仅当本批动作就是最终目标且无需继续观察时设为 true；只有全部步骤 Executed 且独立后置观察证实有效变化才提前收尾。"
                        }),
                    );
                }
                ToolEntry {
                    tool: Arc::new(DesktopActTool {
                        runtime: Arc::clone(&runtime),
                        declaration,
                    }),
                    required_capabilities: BTreeSet::new(),
                    supported_channels: channels.clone(),
                    root_session_only: false,
                    concurrency: ToolConcurrency::Sequential,
                }
            }
            "desktop_observe" => ToolEntry {
                tool: Arc::new(DesktopObserveTool {
                    runtime: Arc::clone(&runtime),
                    declaration,
                }),
                required_capabilities: BTreeSet::new(),
                supported_channels: channels.clone(),
                root_session_only: false,
                concurrency: ToolConcurrency::Sequential,
            },
            "list_windows" => ToolEntry {
                tool: Arc::new(DirectDesktopTool {
                    tool_name: name,
                    runtime: Arc::clone(&runtime),
                    declaration,
                }),
                required_capabilities: BTreeSet::new(),
                supported_channels: channels.clone(),
                root_session_only: false,
                concurrency: ToolConcurrency::ParallelReadOnly,
            },
            "launch_app" | "open_url" | "focus_window" | "set_window_state"
            | "set_window_bounds" | "ui_press" | "ui_set" | "ui_focus" => ToolEntry {
                tool: Arc::new(DirectDesktopTool {
                    tool_name: name,
                    runtime: Arc::clone(&runtime),
                    declaration,
                }),
                required_capabilities: BTreeSet::new(),
                supported_channels: channels.clone(),
                root_session_only: false,
                concurrency: ToolConcurrency::Sequential,
            },
            _ => continue,
        };
        entries.push(entry);
    }
    if entries.is_empty() {
        return Ok(());
    }
    catalog.register_all(entries)
}

/// Backward-compatible wrapper registering native desktop tools using the
/// `DesktopDirectCapabilities` currently configured on `runtime`.
pub fn register_native_desktop_tools(
    catalog: &mut DiveToolCatalog,
    runtime: Arc<DesktopE1Runtime>,
    capabilities: ServiceCapabilities,
) -> Result<(), CatalogToolError> {
    let direct_caps = runtime.direct_capabilities();
    register_native_desktop_tools_with_direct(catalog, runtime, capabilities, direct_caps)
}

// ---------------------------------------------------------------------------
// zenpi projection
// ---------------------------------------------------------------------------

fn map_catalog_error_to_engine(
    error: CatalogToolError,
    tool: &str,
    side_effect: ToolSideEffect,
) -> EngineToolError {
    match error {
        CatalogToolError::InvalidArguments(message) => EngineToolError::InvalidArguments(message),
        CatalogToolError::NotAuthorized(_) => EngineToolError::PolicyDenied {
            tool: tool.to_owned(),
            side_effect,
        },
        CatalogToolError::Closed(message) => {
            EngineToolError::Unsupported(format!("host tool closed: {message}"))
        }
        CatalogToolError::QueueFull(message) => EngineToolError::LimitExceeded(message),
        CatalogToolError::StoreUnavailable(message) => {
            EngineToolError::Io(io::Error::other(message))
        }
        CatalogToolError::IdConflict(message) => EngineToolError::InvalidCall(message),
        CatalogToolError::UnknownOutcome(message) => EngineToolError::CommandFailed(message),
        CatalogToolError::NotDeclared(message) => EngineToolError::UnknownTool(message),
        CatalogToolError::RegistrationConflict(message) => {
            EngineToolError::InvalidDefinition(message)
        }
        CatalogToolError::Internal(message) => EngineToolError::CommandFailed(message),
    }
}

fn catalog_side_effect(name: &str, concurrency: Option<ToolConcurrency>) -> ToolSideEffect {
    if name == TOOL_SEND_USER_MESSAGE || name == TOOL_SEND_ARTIFACT {
        ToolSideEffect::HostDelivery
    } else if concurrency == Some(ToolConcurrency::ParallelReadOnly) {
        ToolSideEffect::ReadOnly
    } else {
        ToolSideEffect::WorkspaceWrite
    }
}

/// `ZenpiToolCatalog` projection over one frozen host catalog view.
pub struct FrozenViewZenpiCatalog {
    view: Arc<FrozenToolView>,
    invocation: HostInvocationConfig,
    is_root_session: bool,
    authorization: Option<SharedToolAuthorization>,
    cancellation: CancellationToken,
    invocation_count: Arc<AtomicUsize>,
    vision_slot: Option<VisionFrameSlot>,
    vision_enabled: bool,
}

impl FrozenViewZenpiCatalog {
    #[must_use]
    pub fn new(view: Arc<FrozenToolView>, invocation: HostInvocationConfig) -> Self {
        Self {
            view,
            invocation,
            is_root_session: true,
            authorization: None,
            cancellation: CancellationToken::new(),
            invocation_count: Arc::new(AtomicUsize::new(0)),
            vision_slot: None,
            vision_enabled: false,
        }
    }

    /// Attach the shared [`VisionFrameSlot`] so image-returning tools such as
    /// `phone_screenshot` inject multimodal image blocks for vision-capable models
    /// and strip bulky base64 payloads from tool JSON text.
    #[must_use]
    pub fn with_vision_slot(mut self, slot: VisionFrameSlot, vision_enabled: bool) -> Self {
        self.vision_slot = Some(slot);
        self.vision_enabled = vision_enabled;
        self
    }

    /// Attach the live session [`SharedToolAuthorization`]; revoked tools are
    /// denied before execution and checked again right before host dispatch.
    #[must_use]
    pub fn with_authorization(mut self, authorization: SharedToolAuthorization) -> Self {
        self.authorization = Some(authorization);
        self
    }

    /// Attach the run cancellation token forwarded to every tool invocation.
    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Share the invocation counter with the caller (used to gate route
    /// fallbacks on whether any tool was actually invoked).
    #[must_use]
    pub fn with_invocation_count(mut self, count: Arc<AtomicUsize>) -> Self {
        self.invocation_count = count;
        self
    }

    #[must_use]
    pub fn invocation_count(&self) -> usize {
        self.invocation_count.load(Ordering::SeqCst)
    }
}

impl ToolHost for FrozenViewZenpiCatalog {
    fn tools(&self) -> Vec<CatalogToolSpec> {
        let mut specs = Vec::new();
        for declaration in self.view.declarations() {
            let name = declaration
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let concurrency = self.view.concurrency_of(&name);
            let side_effect = catalog_side_effect(&name, concurrency);
            let execution_mode = if side_effect == ToolSideEffect::ReadOnly
                && concurrency == Some(ToolConcurrency::ParallelReadOnly)
            {
                ToolExecutionMode::Parallel
            } else {
                ToolExecutionMode::Sequential
            };
            match CatalogToolSpec::from_catalog_declaration(
                &declaration,
                side_effect,
                execution_mode,
            ) {
                Ok(spec) => specs.push(spec),
                Err(error) => {
                    tracing::warn!(%error, tool = %name, "skipping invalid catalog tool declaration");
                }
            }
        }
        specs
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        meta: Option<CallInvocationMeta>,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CatalogToolOutput, EngineToolError>> {
        Box::pin(async move {
            let Some(meta) = meta else {
                return Err(EngineToolError::InvalidCall(
                    "missing call invocation metadata".into(),
                ));
            };
            let side_effect = catalog_side_effect(name, self.view.concurrency_of(name));
            if let Some(authorization) = &self.authorization
                && !authorization.is_authorized(name)
            {
                return Err(EngineToolError::PolicyDenied {
                    tool: name.to_owned(),
                    side_effect,
                });
            }
            self.invocation_count.fetch_add(1, Ordering::SeqCst);
            let mut scope = self.invocation.scope(
                ToolChannel::Zenpi,
                &meta.input_segment.to_string(),
                meta.call_id.clone(),
                self.is_root_session,
                self.cancellation.clone(),
            );
            if let Some(authorization) = &self.authorization {
                let auth_check = authorization.clone();
                let tool_name = name.to_owned();
                scope = scope.with_live_revocation_check(Arc::new(move || {
                    !auth_check.is_authorized(&tool_name)
                }));
            }
            match self.view.invoke(name, &scope, arguments).await {
                Ok(mut output) => {
                    if self.vision_enabled
                        && let Some(ref slot) = self.vision_slot
                    {
                        let _ = cua_brain::turn_engine::attach_tool_result_image_to_vision_slot(
                            name,
                            &meta.call_id,
                            &mut output,
                            slot,
                        );
                    }
                    let delivery_ticket =
                        scope
                            .take_delivery_receipt()
                            .map(|receipt| HostDeliveryTicket {
                                accepted_id: receipt.id,
                                wants_stop: receipt.wants_stop,
                            });
                    Ok(CatalogToolOutput {
                        output,
                        delivery_ticket,
                    })
                }
                Err(error) => Err(map_catalog_error_to_engine(error, name, side_effect)),
            }
        })
    }
}

/// `ZenpiFallbackPort` delivering weak-model fallback finals through the real
/// delivery port (same session/task authority as catalog tool invocations).
pub struct DeliveryFallbackPort {
    delivery: Arc<dyn DeliveryPort>,
    service: Option<Arc<UserMessageDeliveryService>>,
    final_check: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    invocation: HostInvocationConfig,
    /// Per-turn `(parent_turn_id, input_segment)` dedup set so a prior turn's
    /// final delivery never swallows a follow-up turn's plain-text response.
    delivered_turns: std::sync::Mutex<std::collections::HashSet<(String, u64)>>,
}

impl DeliveryFallbackPort {
    #[must_use]
    pub fn new(
        service: Arc<UserMessageDeliveryService>,
        invocation: HostInvocationConfig,
    ) -> Self {
        let delivery: Arc<dyn DeliveryPort> = Arc::new(ArcDeliveryPort(Arc::clone(&service)));
        Self {
            delivery,
            service: Some(service),
            final_check: None,
            invocation,
            delivered_turns: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Deliver through an arbitrary [`DeliveryPort`] (e.g. the resident daemon
    /// [`IpcDeliveryPort`]) and consult `has_accepted_final` for the accepted
    /// final check.
    #[must_use]
    pub fn from_port(
        port: Arc<dyn DeliveryPort>,
        has_accepted_final: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        invocation: HostInvocationConfig,
    ) -> Self {
        Self {
            delivery: port,
            service: None,
            final_check: Some(has_accepted_final),
            invocation,
            delivered_turns: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn submission_scope(&self, input_segment: u64, call_key: String) -> InvocationScope {
        self.invocation.scope(
            ToolChannel::Zenpi,
            &input_segment.to_string(),
            call_key,
            true,
            self.invocation.cancellation.clone(),
        )
    }
}

impl FallbackPort for DeliveryFallbackPort {
    fn has_accepted_final(
        &self,
        session_id: &str,
        parent_turn_id: &str,
        input_segment: u64,
    ) -> bool {
        if self
            .delivered_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&(parent_turn_id.to_owned(), input_segment))
        {
            return true;
        }
        // `session_id` is the embedded zenpi journal id; host deliveries are
        // keyed by the bound host session id from `HostInvocationConfig`.
        let host_session_id = self.invocation.session_id.as_str();
        if let Some(check) = &self.final_check {
            return check(host_session_id) || check(session_id);
        }
        self.service.as_ref().is_some_and(|service| {
            service.tracked_snapshots().iter().any(|entry| {
                (entry.session_id == host_session_id || entry.session_id == session_id)
                    && matches!(entry.kind, StoredEntryKind::Final | StoredEntryKind::Alert)
            })
        })
    }

    fn accept_fallback_final<'a>(
        &'a self,
        request: FallbackFinalRequest,
    ) -> BoxFuture<'a, Result<HostDeliveryTicket, String>> {
        Box::pin(async move {
            let FallbackFinalRequest {
                session_id,
                parent_turn_id,
                input_segment,
                assistant_id,
                payload,
            } = request;
            let turn_key = (parent_turn_id.clone(), input_segment);
            let call_key_prefix = format!(
                "fallback:{session_id}:{parent_turn_id}:{input_segment}:{assistant_id}"
            );
            let ticket = match payload {
                FallbackPayload::InlineText { text } => {
                    let scope = self.submission_scope(input_segment, call_key_prefix);
                    let receipt = self
                        .delivery
                        .submit_user_message(
                            &scope,
                            SendUserMessageArgs {
                                text,
                                continue_work: false,
                                severity: DeliverySeverity::Normal,
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    HostDeliveryTicket {
                        accepted_id: receipt.id,
                        wants_stop: receipt.wants_stop,
                    }
                }
                FallbackPayload::SummaryWithMarkdownArtifact {
                    summary_text,
                    artifact_title,
                    full_content,
                } => {
                    let artifact_scope = self.submission_scope(
                        input_segment,
                        format!("{call_key_prefix}:artifact"),
                    );
                    self.delivery
                        .submit_artifact(
                            &artifact_scope,
                            SendArtifactArgs {
                                title: artifact_title,
                                kind: ArtifactKind::Markdown,
                                content: full_content,
                                language: None,
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    let scope = self.submission_scope(input_segment, call_key_prefix);
                    let receipt = self
                        .delivery
                        .submit_user_message(
                            &scope,
                            SendUserMessageArgs {
                                text: summary_text,
                                continue_work: false,
                                severity: DeliverySeverity::Normal,
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    HostDeliveryTicket {
                        accepted_id: receipt.id,
                        wants_stop: receipt.wants_stop,
                    }
                }
                FallbackPayload::SummaryWithLocalTurnRef { summary_text, .. } => {
                    let scope = self.submission_scope(input_segment, call_key_prefix);
                    let receipt = self
                        .delivery
                        .submit_user_message(
                            &scope,
                            SendUserMessageArgs {
                                text: summary_text,
                                continue_work: false,
                                severity: DeliverySeverity::Normal,
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    HostDeliveryTicket {
                        accepted_id: receipt.id,
                        wants_stop: receipt.wants_stop,
                    }
                }
            };
            self.delivered_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(turn_key);
            Ok(ticket)
        })
    }
}

// ---------------------------------------------------------------------------
// Resident daemon delivery port (D03: no per-run delivery sqlite service)
// ---------------------------------------------------------------------------

/// Outcome tracking shared with the brain run so accepted finals and their text
/// can be read without a private per-run delivery store.
#[derive(Default)]
pub struct IpcDeliveryPortState {
    bound_sessions: Mutex<BTreeSet<String>>,
    accepted_final: AtomicBool,
    last_final_text: Mutex<Option<String>>,
}

impl IpcDeliveryPortState {
    #[must_use]
    pub fn has_accepted_final(&self) -> bool {
        self.accepted_final.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn last_final_text(&self) -> Option<String> {
        self.last_final_text
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn mark_accepted_final(&self, text: &str) {
        self.accepted_final.store(true, Ordering::SeqCst);
        *self
            .last_final_text
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(text.to_owned());
    }

    /// Clear per-turn accepted-final state before starting a fresh user turn on
    /// the same bound host session so follow-up plain-text replies are never
    /// swallowed by an earlier turn's delivery (GAP-02).
    pub fn reset_turn_final(&self) {
        self.accepted_final.store(false, Ordering::SeqCst);
        *self
            .last_final_text
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

fn channel_wire_name(channel: ToolChannel) -> &'static str {
    match channel {
        ToolChannel::Zenpi => "zenpi",
        ToolChannel::Skydive => "skydive",
        ToolChannel::GeminiLive => "gemini_live",
        ToolChannel::QwenOmni => "qwen_omni",
    }
}

fn map_ipc_delivery_error(code: &str, message: String) -> CatalogToolError {
    match code {
        "invalid_arguments" | "invalid_request" => CatalogToolError::InvalidArguments(message),
        "not_authorized" | "unauthorized" | "not_declared" => {
            CatalogToolError::NotAuthorized(message)
        }
        "closed" | "cancelled" | "revoked" => CatalogToolError::Closed(message),
        "queue_full" | "busy" => CatalogToolError::QueueFull(message),
        "id_conflict" => CatalogToolError::IdConflict(message),
        "unknown_outcome" => CatalogToolError::UnknownOutcome(message),
        _ => CatalogToolError::StoreUnavailable(message),
    }
}

/// [`DeliveryPort`] backed by the resident Form B daemon over IPC: binds the
/// session grant (`DeliveryBindSession`) and submits user messages/artifacts
/// (`DeliverySubmit` / `DeliverySubmitArtifact`) so deliveries persist in the
/// resident delivery service rather than a per-run sqlite file.
#[derive(Clone)]
pub struct IpcDeliveryPort {
    client: LocalIpcClient,
    state: Arc<IpcDeliveryPortState>,
}

impl IpcDeliveryPort {
    #[must_use]
    pub fn new(ipc_endpoint: impl Into<PathBuf>) -> Self {
        Self {
            client: LocalIpcClient::new(ipc_endpoint),
            state: Arc::new(IpcDeliveryPortState::default()),
        }
    }

    #[must_use]
    pub fn state(&self) -> Arc<IpcDeliveryPortState> {
        Arc::clone(&self.state)
    }

    /// Bind a host-authorized delivery session grant for `session_id`.
    pub async fn bind_session(
        &self,
        session_id: &str,
        channel: ToolChannel,
        is_root_session: bool,
        allow_host_delivery: bool,
    ) -> Result<(), CatalogToolError> {
        let response = self
            .client
            .request(IpcRequest::DeliveryBindSession {
                session_id: session_id.to_owned(),
                channel: Some(channel_wire_name(channel).to_owned()),
                is_root_session,
                allow_host_delivery,
            })
            .await
            .map_err(|error| {
                CatalogToolError::StoreUnavailable(format!("delivery_bind_transport: {error}"))
            })?;
        match response {
            IpcResponse::Accepted => {
                self.state
                    .bound_sessions
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(session_id.to_owned());
                Ok(())
            }
            IpcResponse::Error { code, message } => Err(map_ipc_delivery_error(&code, message)),
            other => Err(CatalogToolError::StoreUnavailable(format!(
                "delivery_bind_unexpected_response: {other:?}"
            ))),
        }
    }

    async fn ensure_bound(&self, scope: &InvocationScope) -> Result<(), CatalogToolError> {
        let already_bound = self
            .state
            .bound_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(&scope.session_id);
        if already_bound {
            return Ok(());
        }
        self.bind_session(
            &scope.session_id,
            scope.channel,
            scope.is_root_session,
            scope.has_capability(ToolCapability::HostDelivery),
        )
        .await
    }

    /// Reset the current turn's `accepted_final` marker before a new turn begins.
    pub fn reset_turn_final(&self) {
        self.state.reset_turn_final();
    }
}

impl DeliveryPort for IpcDeliveryPort {
    fn submit_user_message<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendUserMessageArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, CatalogToolError>> {
        Box::pin(async move {
            self.ensure_bound(scope).await?;
            let text = args.text.clone();
            let response = self
                .client
                .request(IpcRequest::DeliverySubmit {
                    session_id: scope.session_id.clone(),
                    task_id: scope.task_id.clone(),
                    input_segment_id: scope.input_segment_id.clone(),
                    call_key: scope.call_key.clone(),
                    text: args.text,
                    continue_work: args.continue_work,
                    severity: args.severity,
                })
                .await
                .map_err(|error| {
                    CatalogToolError::StoreUnavailable(format!("delivery_submit_transport: {error}"))
                })?;
            match response {
                IpcResponse::DeliveryAccepted { id, wants_stop } => {
                    if wants_stop {
                        self.state.mark_accepted_final(&text);
                    }
                    Ok(AcceptedDelivery { id, wants_stop })
                }
                IpcResponse::Error { code, message } => {
                    Err(map_ipc_delivery_error(&code, message))
                }
                other => Err(CatalogToolError::StoreUnavailable(format!(
                    "delivery_submit_unexpected_response: {other:?}"
                ))),
            }
        })
    }

    fn submit_artifact<'a>(
        &'a self,
        scope: &'a InvocationScope,
        args: SendArtifactArgs,
    ) -> BoxFuture<'a, Result<AcceptedDelivery, CatalogToolError>> {
        Box::pin(async move {
            self.ensure_bound(scope).await?;
            let response = self
                .client
                .request(IpcRequest::DeliverySubmitArtifact {
                    session_id: scope.session_id.clone(),
                    task_id: scope.task_id.clone(),
                    input_segment_id: scope.input_segment_id.clone(),
                    call_key: scope.call_key.clone(),
                    title: args.title,
                    kind: args.kind,
                    content: args.content,
                    language: args.language,
                })
                .await
                .map_err(|error| {
                    CatalogToolError::StoreUnavailable(format!("delivery_artifact_transport: {error}"))
                })?;
            match response {
                IpcResponse::DeliveryAccepted { id, wants_stop } => {
                    Ok(AcceptedDelivery { id, wants_stop })
                }
                IpcResponse::Error { code, message } => {
                    Err(map_ipc_delivery_error(&code, message))
                }
                other => Err(CatalogToolError::StoreUnavailable(format!(
                    "delivery_artifact_unexpected_response: {other:?}"
                ))),
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Configured cross-target mounting (Ego / Android / MCP)
// ---------------------------------------------------------------------------

/// Summary of cross-target runners mounted from configuration into the host
/// tool catalog.
/// Handle to the native `DeviceRuntime` (in-process or external daemon IPC) used by
/// remote desktop tools and BYOK Operator fresh observation (D4).
#[derive(Clone)]
pub enum NativeRemoteHandle {
    InProcess(Arc<divekit_devices::DeviceRuntime>),
    Ipc(Arc<divekit_devices::DeviceIpcClient>),
}

impl NativeRemoteHandle {
    pub(crate) async fn snapshot(
        &self,
    ) -> Result<divekit_devices::SnapshotResponse, divekit_devices::DeviceError> {
        match self {
            Self::InProcess(rt) => Ok(rt.snapshot(&divekit_devices::CatalogScope::default())),
            Self::Ipc(client) => client.snapshot(divekit_devices::CatalogScope::default()).await,
        }
    }

    pub(crate) async fn observe(
        &self,
        target_key: &str,
        options: divekit_devices::ObserveOptions,
        cancel: CancellationToken,
    ) -> Result<divekit_devices::ObservedFrame, divekit_devices::DeviceError> {
        match self {
            Self::InProcess(rt) => rt.observe(target_key, options, cancel).await,
            Self::Ipc(client) => client.observe(target_key, options).await,
        }
    }

    async fn act(
        &self,
        envelope: divekit_devices::ActionEnvelope,
        cancel: CancellationToken,
    ) -> Result<divekit_devices::ActionReceipt, divekit_devices::DeviceError> {
        match self {
            Self::InProcess(rt) => rt.act(envelope, cancel).await,
            Self::Ipc(client) => client.act(envelope).await,
        }
    }

    async fn takeover(
        &self,
        target_key: &str,
        reason: &str,
    ) -> Result<(), divekit_devices::DeviceError> {
        match self {
            Self::InProcess(rt) => rt
                .takeover(
                    target_key,
                    divekit_devices::ActorOrigin::Human,
                    divekit_devices::ControlKind::ManualLock,
                    "remote_takeover",
                    Some(reason.to_owned()),
                )
                .await
                .map(|_| ()),
            Self::Ipc(client) => client
                .takeover(
                    target_key,
                    divekit_devices::ActorOrigin::Human,
                    divekit_devices::ControlKind::ManualLock,
                    "remote_takeover",
                    Some(reason.to_owned()),
                )
                .await
                .map(|_| ()),
        }
    }
}

fn map_device_err_to_target_err(target_id: &str, err: divekit_devices::DeviceError) -> TargetError {
    match err {
        divekit_devices::DeviceError::TargetNotFound { target } => {
            TargetError::NotFound { target_id: target }
        }
        divekit_devices::DeviceError::HumanTakeoverActive { .. }
        | divekit_devices::DeviceError::EmergencyStopLatched { .. } => TargetError::HumanTakeover {
            target_id: target_id.to_owned(),
        },
        divekit_devices::DeviceError::TargetUnavailable { reason, .. } => TargetError::Offline {
            target_id: target_id.to_owned(),
            reason,
        },
        divekit_devices::DeviceError::InvalidRequest { message } => {
            TargetError::InvalidArguments(message)
        }
        other => TargetError::Protocol(other.to_string()),
    }
}

fn remote_action_to_device_step(
    action: cua_targets::RemoteTargetAction,
) -> Result<divekit_devices::ActionStep, TargetError> {
    let parse_btn = |button: &str| match button {
        "right" => Ok(divekit_contract::MouseButton::Right),
        "middle" => Ok(divekit_contract::MouseButton::Middle),
        "left" => Ok(divekit_contract::MouseButton::Left),
        other => Err(TargetError::InvalidArguments(format!(
            "unsupported button '{other}'"
        ))),
    };
    match action {
        cua_targets::RemoteTargetAction::Click {
            x,
            y,
            button,
            count,
        } => Ok(divekit_devices::ActionStep::Click {
            x: f64::from(x),
            y: f64::from(y),
            button: parse_btn(&button)?,
            count: count.max(1),
            modifiers: Vec::new(),
        }),
        cua_targets::RemoteTargetAction::Drag {
            x,
            y,
            to_x,
            to_y,
            button,
        } => Ok(divekit_devices::ActionStep::Drag {
            start_x: f64::from(x),
            start_y: f64::from(y),
            end_x: f64::from(to_x),
            end_y: f64::from(to_y),
            button: parse_btn(&button)?,
            duration_ms: Some(250),
            steps: None,
        }),
        cua_targets::RemoteTargetAction::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => Ok(divekit_devices::ActionStep::Scroll {
            x: Some(f64::from(x)),
            y: Some(f64::from(y)),
            delta_x: f64::from(delta_x),
            delta_y: f64::from(delta_y),
        }),
        cua_targets::RemoteTargetAction::TypeText { text } => Ok(divekit_devices::ActionStep::Type {
            text,
            submit: false,
        }),
        cua_targets::RemoteTargetAction::KeyPress { key } => Ok(divekit_devices::ActionStep::Key {
            keys: key
                .split('+')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        }),
        cua_targets::RemoteTargetAction::Observe | cua_targets::RemoteTargetAction::Custom { .. } => {
            Err(TargetError::InvalidArguments(
                "unsupported remote action for DeviceRuntime step".to_owned(),
            ))
        }
    }
}

fn map_receipt_error_to_target_err(target_id: &str, code: &str, message: &str) -> TargetError {
    match code {
        "human_takeover_active" | "emergency_stop_active" => TargetError::HumanTakeover {
            target_id: target_id.to_owned(),
        },
        "target_offline" | "target_stopped" | "connection_lost" => TargetError::Offline {
            target_id: target_id.to_owned(),
            reason: message.to_owned(),
        },
        "invalid_arguments" => TargetError::InvalidArguments(message.to_owned()),
        _ => TargetError::Protocol(format!("{code}: {message}")),
    }
}

/// Backend selection for [`UnifiedRemoteTargetRunner`].
///
/// Routing invariant:
/// - Native `DeviceRuntime` targets NEVER fall back to legacy `kiki.cua.provider.v1` or local
///   desktop on disconnect, offline, or human takeover.
/// - Transitional `v1`-only targets (not represented in `DeviceRuntime`) are dispatched via
///   [`cua_targets::UuRemoteFleetRunner`] only when explicitly mounted.
#[derive(Clone)]
enum RemoteTargetBackend {
    Native(NativeRemoteHandle),
    LegacyV1(Arc<cua_targets::UuRemoteFleetRunner>),
    Hybrid {
        native: NativeRemoteHandle,
        native_target_ids: BTreeSet<String>,
        legacy_v1: Arc<cua_targets::UuRemoteFleetRunner>,
    },
}

/// Unified remote desktop tool runner consolidating native `DeviceRuntime` / `DeviceIpcClient`
/// and transitional `kiki.cua.provider.v1` routing behind one descriptor set and one parser.
struct UnifiedRemoteTargetRunner {
    backend: RemoteTargetBackend,
    pinned_target_id: Option<String>,
    observe_only: bool,
    expose_takeover: bool,
    lease_owner_id: Option<String>,
}

impl UnifiedRemoteTargetRunner {
    fn native(
        handle: NativeRemoteHandle,
        pinned_target_id: Option<String>,
        observe_only: bool,
        expose_takeover: bool,
        lease_owner_id: Option<String>,
    ) -> Self {
        Self {
            backend: RemoteTargetBackend::Native(handle),
            pinned_target_id,
            observe_only,
            expose_takeover,
            lease_owner_id,
        }
    }

    fn legacy_v1(
        fleet: Arc<cua_targets::UuRemoteFleetRunner>,
        pinned_target_id: Option<String>,
        observe_only: bool,
        expose_takeover: bool,
    ) -> Self {
        Self {
            backend: RemoteTargetBackend::LegacyV1(fleet),
            pinned_target_id,
            observe_only,
            expose_takeover,
            lease_owner_id: None,
        }
    }

    fn hybrid(
        native: NativeRemoteHandle,
        native_target_ids: BTreeSet<String>,
        legacy_v1: Arc<cua_targets::UuRemoteFleetRunner>,
        pinned_target_id: Option<String>,
        observe_only: bool,
        expose_takeover: bool,
        lease_owner_id: Option<String>,
    ) -> Self {
        Self {
            backend: RemoteTargetBackend::Hybrid {
                native,
                native_target_ids,
                legacy_v1,
            },
            pinned_target_id,
            observe_only,
            expose_takeover,
            lease_owner_id,
        }
    }

    fn normalize_target_key(raw: &str) -> &str {
        let trimmed = raw.trim();
        trimmed.strip_prefix("remote:").unwrap_or(trimmed)
    }

    fn matches_known_native(identities: &BTreeSet<String>, requested: &str) -> bool {
        let trimmed = requested.trim();
        let norm = Self::normalize_target_key(trimmed);
        identities.contains(&trimmed.to_ascii_lowercase())
            || identities.contains(&norm.to_ascii_lowercase())
    }

    fn collect_native_identities(records: &[divekit_devices::TargetRecord]) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for rec in records {
            out.insert(rec.key.to_ascii_lowercase());
            out.insert(Self::normalize_target_key(&rec.key).to_ascii_lowercase());
            for alias in &rec.aliases {
                let a = alias.trim();
                if !a.is_empty() {
                    out.insert(a.to_ascii_lowercase());
                    out.insert(Self::normalize_target_key(a).to_ascii_lowercase());
                }
            }
        }
        out
    }

    fn record_matches_target(rec: &divekit_devices::TargetRecord, requested: &str) -> bool {
        let trimmed = requested.trim();
        let norm = Self::normalize_target_key(trimmed);
        rec.key.eq_ignore_ascii_case(trimmed)
            || rec.key.eq_ignore_ascii_case(norm)
            || rec
                .aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(trimmed) || a.eq_ignore_ascii_case(norm))
    }

    async fn list_native_records(
        &self,
        handle: &NativeRemoteHandle,
    ) -> Result<Vec<divekit_devices::TargetRecord>, TargetError> {
        let snap = handle
            .snapshot()
            .await
            .map_err(|err| map_device_err_to_target_err("remote", err))?;
        Ok(snap
            .records
            .into_iter()
            .filter(|r| crate::surfaces::remote::is_remote_desktop_kind(r.kind))
            .filter(|r| {
                self.pinned_target_id.as_deref().is_none_or(|pin| {
                    r.key.eq_ignore_ascii_case(pin)
                        || r.aliases.iter().any(|a| a.eq_ignore_ascii_case(pin))
                })
            })
            .collect())
    }

    async fn list_records(&self) -> Result<Vec<divekit_devices::TargetRecord>, TargetError> {
        match &self.backend {
            RemoteTargetBackend::Native(handle)
            | RemoteTargetBackend::Hybrid { native: handle, .. } => {
                self.list_native_records(handle).await
            }
            RemoteTargetBackend::LegacyV1(_) => Ok(Vec::new()),
        }
    }

    async fn resolve_native_record(
        &self,
        handle: &NativeRemoteHandle,
        requested_id: Option<&str>,
    ) -> Result<(Uuid, divekit_devices::TargetRecord), TargetError> {
        let effective_req = if let Some(pinned) = &self.pinned_target_id {
            if let Some(req) = requested_id.map(str::trim).filter(|s| !s.is_empty()) {
                let norm = Self::normalize_target_key(req);
                if !norm.eq_ignore_ascii_case(pinned) {
                    return Err(TargetError::Unauthorized {
                        target_id: req.to_owned(),
                        reason: format!(
                            "remote target '{req}' is outside this task's pinned target '{pinned}'"
                        ),
                    });
                }
            }
            Some(pinned.as_str())
        } else {
            requested_id.map(str::trim).filter(|s| !s.is_empty())
        };
        let snap = handle
            .snapshot()
            .await
            .map_err(|err| map_device_err_to_target_err("remote", err))?;
        let remotes: Vec<divekit_devices::TargetRecord> = snap
            .records
            .into_iter()
            .filter(|r| crate::surfaces::remote::is_remote_desktop_kind(r.kind))
            .collect();
        if let Some(req) = effective_req {
            let norm = Self::normalize_target_key(req);
            return remotes
                .into_iter()
                .find(|r| {
                    r.key.eq_ignore_ascii_case(req)
                        || r.key.eq_ignore_ascii_case(norm)
                        || r.aliases
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(req) || a.eq_ignore_ascii_case(norm))
                })
                .map(|r| (snap.runtime_instance, r))
                .ok_or_else(|| TargetError::NotFound {
                    target_id: req.to_owned(),
                });
        }
        remotes
            .iter()
            .find(|r| r.connection.phase == divekit_devices::ConnectionPhase::Ready)
            .cloned()
            .or_else(|| {
                remotes
                    .iter()
                    .find(|r| r.presence == divekit_devices::TargetPresence::Online)
                    .cloned()
            })
            .or_else(|| remotes.into_iter().next())
            .map(|r| (snap.runtime_instance, r))
            .ok_or_else(|| TargetError::NotFound {
                target_id: "remote:default".to_owned(),
            })
    }

    async fn invoke_native_action(
        &self,
        handle: &NativeRemoteHandle,
        target_id: Option<&str>,
        parsed_action: cua_targets::RemoteTargetAction,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        if self.observe_only {
            return Err(TargetError::Unauthorized {
                target_id: self
                    .pinned_target_id
                    .clone()
                    .unwrap_or_else(|| "remote".to_owned()),
                reason: "remote_action is disabled in observe-only mode".to_owned(),
            });
        }
        let step = remote_action_to_device_step(parsed_action)?;
        let (runtime_instance, rec) = self.resolve_native_record(handle, target_id).await?;
        if rec.control.holder == divekit_devices::ControlHolder::Human {
            return Err(TargetError::HumanTakeover {
                target_id: rec.key.clone(),
            });
        }
        if rec.presence == divekit_devices::TargetPresence::Offline
            || matches!(
                rec.connection.phase,
                divekit_devices::ConnectionPhase::Lost | divekit_devices::ConnectionPhase::Stopped
            )
        {
            return Err(TargetError::Offline {
                target_id: rec.key.clone(),
                reason: rec
                    .connection
                    .reason
                    .clone()
                    .unwrap_or_else(|| "native remote target is offline".to_owned()),
            });
        }
        let owner_id = self
            .lease_owner_id
            .clone()
            .unwrap_or_else(|| format!("remote-tool-{}", Uuid::new_v4().simple()));
        let binding = divekit_devices::Binding {
            runtime_instance,
            key: rec.key.clone(),
            connection_generation: rec.connection.generation,
            geometry_rev: rec.geometry.as_ref().map_or(1, |g| g.rev.max(1)),
        };
        let lease_epoch = if self.lease_owner_id.is_some() {
            0
        } else {
            rec.control.epoch
        };
        let envelope = crate::surfaces::action_envelope_for_binding(
            binding,
            lease_epoch,
            owner_id,
            "remote-tool",
            vec![step],
        );
        let receipt = handle
            .act(envelope, cancel)
            .await
            .map_err(|err| map_device_err_to_target_err(&rec.key, err))?;
        if let Some(detail) = receipt
            .cleanup_unconfirmed
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(TargetError::Protocol(format!(
                "cleanup_unconfirmed: executed {} step(s), release unconfirmed: {detail}",
                receipt.completed_steps,
            )));
        }
        if let Some(code) = receipt.error_code.as_deref() {
            return Err(map_receipt_error_to_target_err(
                &rec.key,
                code,
                receipt.error_message.as_deref().unwrap_or(&receipt.outcome),
            ));
        }
        Ok(json!({
            "ok": true,
            "target_id": rec.key,
            "delivery_status": format!("{:?}", receipt.delivery_status),
            "outcome": receipt.outcome,
        }))
    }

    async fn invoke_native(
        &self,
        handle: &NativeRemoteHandle,
        name: &str,
        obj: &serde_json::Map<String, Value>,
        cancel: CancellationToken,
    ) -> Result<Value, TargetError> {
        match name {
            cua_targets::REMOTE_TARGETS_TOOL => {
                if !obj.is_empty() {
                    return Err(TargetError::InvalidArguments(
                        "remote_targets does not accept arguments".to_owned(),
                    ));
                }
                let records = self.list_native_records(handle).await?;
                let targets: Vec<Value> = records
                    .into_iter()
                    .map(|r| {
                        json!({
                            "id": r.key,
                            "title": r.label,
                            "kind": format!("{:?}", r.kind),
                            "online": r.presence != divekit_devices::TargetPresence::Offline,
                            "phase": format!("{:?}", r.connection.phase),
                            "human_takeover": r.control.holder == divekit_devices::ControlHolder::Human,
                        })
                    })
                    .collect();
                Ok(json!({ "ok": true, "targets": targets }))
            }
            cua_targets::REMOTE_INSPECT_TOOL => {
                if let Some(field) = obj.keys().find(|k| k.as_str() != "target_id") {
                    return Err(TargetError::InvalidArguments(format!(
                        "unsupported field '{field}' for remote_inspect"
                    )));
                }
                let target_id = obj.get("target_id").and_then(Value::as_str);
                let (_, rec) = self.resolve_native_record(handle, target_id).await?;
                let human_takeover = rec.control.holder == divekit_devices::ControlHolder::Human;
                Ok(json!({
                    "id": rec.key,
                    "display_name": rec.label,
                    "kind": format!("{:?}", rec.kind),
                    "presence": format!("{:?}", rec.presence),
                    "phase": format!("{:?}", rec.connection.phase),
                    "human_takeover": human_takeover,
                    "geometry": rec.geometry.as_ref().map(|g| json!({
                        "width": g.source_px.0,
                        "height": g.source_px.1,
                        "rev": g.rev
                    })),
                }))
            }
            cua_targets::REMOTE_OBSERVE_TOOL => {
                if let Some(field) = obj.keys().find(|k| k.as_str() != "target_id") {
                    return Err(TargetError::InvalidArguments(format!(
                        "unsupported field '{field}' for remote_observe"
                    )));
                }
                let target_id = obj.get("target_id").and_then(Value::as_str);
                let (_, rec) = self.resolve_native_record(handle, target_id).await?;
                let obs = handle
                    .observe(&rec.key, divekit_devices::ObserveOptions::default(), cancel)
                    .await
                    .map_err(|err| map_device_err_to_target_err(&rec.key, err))?;
                use base64::Engine as _;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&obs.bytes);
                Ok(json!({
                    "ok": true,
                    "target_id": rec.key,
                    "screenshot_id": obs.frame_ref.observation_id.to_string(),
                    "captured_at_ms": obs.frame_ref.captured_at_ms,
                    "width": obs.width,
                    "height": obs.height,
                    "image_base64": b64,
                }))
            }
            cua_targets::REMOTE_ACTION_TOOL => {
                let (target_id, parsed_action) =
                    cua_targets::parse_remote_action_with_target(obj)?;
                self.invoke_native_action(handle, target_id.as_deref(), parsed_action, cancel)
                    .await
            }
            cua_targets::REMOTE_TAKEOVER_TOOL => {
                if !self.expose_takeover {
                    return Err(TargetError::Unauthorized {
                        target_id: self
                            .pinned_target_id
                            .clone()
                            .unwrap_or_else(|| "remote".to_owned()),
                        reason: "remote_takeover is not exposed in Operator mode".to_owned(),
                    });
                }
                let target_id = obj
                    .get("target_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        TargetError::InvalidArguments(
                            "remote_takeover requires non-empty string 'target_id'".to_owned(),
                        )
                    })?;
                let reason = obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("remote_takeover");
                handle
                    .takeover(target_id, reason)
                    .await
                    .map_err(|err| map_device_err_to_target_err(target_id, err))?;
                Ok(json!({ "ok": true, "target_id": target_id, "active": true }))
            }
            _ => Err(TargetError::NotFound {
                target_id: name.to_owned(),
            }),
        }
    }

    async fn route_hybrid_to_native(
        &self,
        native: &NativeRemoteHandle,
        native_identities: &BTreeSet<String>,
        requested_id: Option<&str>,
    ) -> Result<bool, TargetError> {
        match requested_id {
            Some(req) => {
                if Self::matches_known_native(native_identities, req) {
                    return Ok(true);
                }
                // Live native check fails closed on snapshot error so a shadow v1 provider
                // can never hijack a native target while DeviceRuntime is unhealthy.
                let recs = self.list_native_records(native).await?;
                Ok(recs.iter().any(|r| Self::record_matches_target(r, req)))
            }
            None => {
                if !native_identities.is_empty() {
                    return Ok(true);
                }
                let recs = self.list_native_records(native).await?;
                Ok(!recs.is_empty())
            }
        }
    }
}

impl TargetToolRunner for UnifiedRemoteTargetRunner {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        cua_targets::remote_tool_descriptors(self.observe_only, self.expose_takeover)
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let obj = args.as_object().ok_or_else(|| {
                TargetError::InvalidArguments("tool arguments must be a JSON object".to_owned())
            })?;
            // Single-pass parse for remote_action so all backends enforce identical schema
            // validation once and never reparse the JSON payload downstream.
            if name == cua_targets::REMOTE_ACTION_TOOL {
                let (target_id, parsed_action) =
                    cua_targets::parse_remote_action_with_target(obj)?;
                let effective_id = target_id.as_deref().or(self.pinned_target_id.as_deref());
                return match &self.backend {
                    RemoteTargetBackend::Native(handle) => {
                        self.invoke_native_action(handle, target_id.as_deref(), parsed_action, cancel)
                            .await
                    }
                    RemoteTargetBackend::LegacyV1(fleet) => {
                        fleet
                            .execute_parsed_action(target_id.as_deref(), parsed_action, cancel)
                            .await
                    }
                    RemoteTargetBackend::Hybrid {
                        native,
                        native_target_ids,
                        legacy_v1,
                    } => {
                        if self
                            .route_hybrid_to_native(native, native_target_ids, effective_id)
                            .await?
                        {
                            self.invoke_native_action(
                                native,
                                target_id.as_deref(),
                                parsed_action,
                                cancel,
                            )
                            .await
                        } else {
                            legacy_v1
                                .execute_parsed_action(target_id.as_deref(), parsed_action, cancel)
                                .await
                        }
                    }
                };
            }

            match &self.backend {
                RemoteTargetBackend::Native(handle) => {
                    self.invoke_native(handle, name, obj, cancel).await
                }
                RemoteTargetBackend::LegacyV1(fleet) => fleet.invoke(name, args, cancel).await,
                RemoteTargetBackend::Hybrid {
                    native,
                    native_target_ids,
                    legacy_v1,
                } => {
                    if name == cua_targets::REMOTE_TARGETS_TOOL {
                        if !obj.is_empty() {
                            return Err(TargetError::InvalidArguments(
                                "remote_targets does not accept arguments".to_owned(),
                            ));
                        }
                        let mut targets: Vec<Value> = Vec::new();
                        let mut seen = native_target_ids.clone();
                        if let Ok(native_val) =
                            self.invoke_native(native, name, obj, cancel.clone()).await
                            && let Some(arr) = native_val.get("targets").and_then(Value::as_array)
                        {
                            for item in arr {
                                if let Some(id) = item.get("id").and_then(Value::as_str) {
                                    seen.insert(id.to_ascii_lowercase());
                                }
                                targets.push(item.clone());
                            }
                        }
                        if let Ok(v1_val) = legacy_v1.invoke(name, args, cancel).await
                            && let Some(arr) = v1_val.get("targets").and_then(Value::as_array)
                        {
                            for item in arr {
                                let id_lc = item
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .map(str::to_ascii_lowercase);
                                if id_lc.as_ref().is_none_or(|id| !seen.contains(id)) {
                                    targets.push(item.clone());
                                }
                            }
                        }
                        return Ok(json!({ "ok": true, "targets": targets }));
                    }

                    let requested_id = obj
                        .get("target_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .or(self.pinned_target_id.as_deref());

                    if self
                        .route_hybrid_to_native(native, native_target_ids, requested_id)
                        .await?
                    {
                        self.invoke_native(native, name, obj, cancel).await
                    } else {
                        legacy_v1.invoke(name, args, cancel).await
                    }
                }
            }
        })
    }
}

#[derive(Clone, Default)]
pub struct MountedTargets {
    pub ego: bool,
    /// `adb` is installed; the phone tools look up devices when they are called.
    pub android: bool,
    pub uu_remote_targets: Vec<String>,
    pub mcp_servers: Vec<String>,
    /// Shared Android ADB adapter already mounted into the catalog (reused by
    /// SkyDive Mosaic `phone:*` surfaces so config/allowlists stay single-source).
    pub android_adapter: Option<Arc<cua_targets::AndroidPhoneAdapter>>,
    /// Authoritative phone runtime attached for the resolved `config_path` during this mount
    /// pass (shared by SkyDive Mosaic `phone:*` tiles so `--config <other>/config.toml` stays
    /// single-source across tools and surfaces).
    pub android_runtime: Option<crate::surfaces::phone::PhoneRuntimeHandle>,
    /// Native `DeviceRuntime` / `DeviceIpcClient` handle discovered during this mount pass (D4).
    pub native_remote_handle: Option<NativeRemoteHandle>,
    /// Healthy `kiki.cua.provider.v1` remote bus clients discovered only when explicit
    /// `remote_bus_dir_override` legacy compatibility is requested.
    pub remote_providers: Vec<Arc<cua_targets::UuRemoteBusClient>>,
    /// True only when remote provider discovery actually ran during this mount pass.
    pub remote_providers_discovered: bool,
}

impl std::fmt::Debug for MountedTargets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountedTargets")
            .field("ego", &self.ego)
            .field("android", &self.android)
            .field("uu_remote_targets", &self.uu_remote_targets)
            .field("mcp_servers", &self.mcp_servers)
            .field("android_adapter_mounted", &self.android_adapter.is_some())
            .field("remote_providers_count", &self.remote_providers.len())
            .finish()
    }
}

/// Discovers active `kiki.cua.provider.v1` providers in `bus_dir`, enumerates
/// their live remote computer sessions (`uu:*`, `pve:*`, `vnc:*`), and mounts
/// [`cua_targets::UuRemoteFleetRunner`] into `catalog`.
///
/// Missing bus directories, offline leases, or zero online targets are
/// non-fatal and return an empty target list without disturbing the run.
pub async fn mount_uu_remote_from_bus_dir(
    catalog: &mut DiveToolCatalog,
    bus_dir: &std::path::Path,
    channels: BTreeSet<ToolChannel>,
) -> Result<Vec<String>, CatalogToolError> {
    let (ids, _) =
        mount_uu_remote_from_bus_dir_with_clients(catalog, bus_dir, channels, None).await?;
    Ok(ids)
}

async fn probe_uu_remote_from_bus_dir(
    bus_dir: &std::path::Path,
    scope: Option<&MountTargetScope>,
) -> (
    Vec<String>,
    Vec<Arc<cua_targets::UuRemoteBusClient>>,
    Option<cua_targets::UuRemoteFleetRunner>,
) {
    let cancel = CancellationToken::new();
    let probe_timeout = Duration::from_millis(cua_targets::DEFAULT_BUS_HEALTH_TIMEOUT_MS);
    let providers =
        cua_targets::discover_healthy_providers(bus_dir, probe_timeout, cancel.clone()).await;
    if providers.is_empty() {
        return (Vec::new(), Vec::new(), None);
    }

    let pinned_target = scope.and_then(|s| s.pinned_remote_target.as_deref());
    let listed = futures::future::join_all(providers.into_iter().map(|client| {
        let cancel = cancel.clone();
        async move {
            let res = tokio::time::timeout(probe_timeout, client.list_targets(cancel)).await;
            (client, res)
        }
    }))
    .await;

    let mut active_providers = Vec::new();
    let mut target_ids = Vec::new();
    for (client, res) in listed {
        match res {
            Ok(Ok(targets)) => {
                let matching: Vec<String> = targets
                    .into_iter()
                    .map(|t| t.id)
                    .filter(|id| {
                        pinned_target.is_none_or(|pin| id.eq_ignore_ascii_case(pin))
                    })
                    .collect();
                if !matching.is_empty() {
                    target_ids.extend(matching);
                    active_providers.push(client);
                }
            }
            Ok(Err(error)) => {
                tracing::debug!(
                    provider = %client.lease().provider_id,
                    %error,
                    "kiki.cua.provider.v1 /v1/targets probe failed while mounting remote targets"
                );
            }
            Err(_) => {
                tracing::debug!(
                    provider = %client.lease().provider_id,
                    "kiki.cua.provider.v1 /v1/targets probe timed out while mounting remote targets"
                );
            }
        }
    }

    if active_providers.is_empty() {
        return (Vec::new(), Vec::new(), None);
    }
    let mut fleet = cua_targets::UuRemoteFleetRunner::new(active_providers.clone());
    if let Some(s) = scope {
        fleet = fleet
            .with_expose_takeover(s.expose_remote_takeover)
            .with_observe_only(s.observe_only);
        if let Some(ref pin) = s.pinned_remote_target {
            fleet = fleet.with_pinned_target(pin.clone());
        }
    }
    (target_ids, active_providers, Some(fleet))
}

async fn mount_uu_remote_from_bus_dir_with_clients(
    catalog: &mut DiveToolCatalog,
    bus_dir: &std::path::Path,
    channels: BTreeSet<ToolChannel>,
    scope: Option<&MountTargetScope>,
) -> Result<(Vec<String>, Vec<Arc<cua_targets::UuRemoteBusClient>>), CatalogToolError> {
    let (target_ids, active_providers, Some(fleet)) =
        probe_uu_remote_from_bus_dir(bus_dir, scope).await
    else {
        return Ok((Vec::new(), Vec::new()));
    };
    let raw_runner: Arc<dyn TargetToolRunner> = Arc::new(UnifiedRemoteTargetRunner::legacy_v1(
        Arc::new(fleet),
        scope.and_then(|s| s.pinned_remote_target.clone()),
        scope.is_some_and(|s| s.observe_only),
        scope.map_or(true, |s| s.expose_remote_takeover),
    ));
    let runner = wrap_runner_with_scope(raw_runner, "remote", scope);
    register_target_runner(catalog, runner, channels)?;
    Ok((target_ids, active_providers))
}

fn fully_quoted_command(input: &str) -> Option<&str> {
    let bytes = input.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let quote = bytes[0];
    if quote != b'"' && quote != b'\'' {
        return None;
    }
    if bytes[bytes.len() - 1] != quote {
        return None;
    }
    let inner = &input[1..input.len() - 1];
    if inner.contains(quote as char) {
        return None;
    }
    Some(inner)
}

/// Splits a command line via the Windows platform `CommandLineToArgvW` primitive.
/// When `args_only` is true, prefixes a placeholder argv[0] so every token is
/// parsed with standard argument escaping rules.
#[cfg(windows)]
fn tokenize_mcp_command_line(input: &str, args_only: bool) -> Vec<String> {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn CommandLineToArgvW(lp_cmd_line: *const u16, p_num_args: *mut i32) -> *mut *mut u16;
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let wide: Vec<u16> = if args_only {
        format!("cmd {trimmed}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect()
    } else {
        trimmed.encode_utf16().chain(std::iter::once(0)).collect()
    };
    let mut argc: i32 = 0;
    // SAFETY: `wide` is NUL-terminated UTF-16; returned buffer is freed with `LocalFree`.
    let argv = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut argc) };
    if argv.is_null() || argc <= 0 {
        return trimmed.split_whitespace().map(str::to_owned).collect();
    }
    let mut tokens = Vec::with_capacity(argc as usize);
    let start_idx = usize::from(args_only);
    for i in start_idx..(argc as usize) {
        // SAFETY: `i < argc` and each `argv[i]` is a NUL-terminated UTF-16 string.
        unsafe {
            let ptr = *argv.add(i);
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                tokens.push(String::from_utf16_lossy(slice));
            }
        }
    }
    // SAFETY: `argv` was allocated by `CommandLineToArgvW` and must be released via `LocalFree`.
    unsafe {
        let _ = windows_sys::Win32::Foundation::LocalFree(argv.cast());
    }
    tokens
}

/// Splits a command line with shell quoting rules, without expanding anything.
#[cfg(not(windows))]
fn tokenize_mcp_command_line(input: &str, _args_only: bool) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut token: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (None, '"' | '\'') => {
                quote = Some(ch);
                token.get_or_insert_default();
            }
            (Some('"') | None, '\\')
                if chars.peek().is_some_and(|next| match quote {
                    Some(_) => matches!(next, '"' | '\\'),
                    None => next.is_whitespace() || matches!(next, '"' | '\'' | '\\'),
                }) =>
            {
                token.get_or_insert_default().extend(chars.next());
            }
            (None, _) if ch.is_whitespace() => tokens.extend(token.take()),
            _ => token.get_or_insert_default().push(ch),
        }
    }
    tokens.extend(token);
    tokens
}

/// Recognizes an unquoted Windows executable path with spaces
/// (`C:\Program Files\nodejs\npx.cmd -y foo`) and splits only after the
/// executable suffix so the path remains intact.
fn split_unquoted_windows_executable(input: &str) -> Option<(String, Vec<String>)> {
    let bytes = input.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return None;
    }
    let lower = input.to_ascii_lowercase();
    let mut best_end: Option<usize> = None;
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(ext) {
            let end = search_from + pos + ext.len();
            let at_boundary = end == input.len()
                || input[end..].chars().next().is_some_and(char::is_whitespace);
            if at_boundary {
                best_end = Some(best_end.map_or(end, |current| current.min(end)));
                break;
            }
            search_from = end;
        }
    }
    let end = best_end?;
    let command = input[..end].to_owned();
    let rest = input[end..].trim();
    let args = if rest.is_empty() {
        Vec::new()
    } else {
        tokenize_mcp_command_line(rest, true)
    };
    Some((command, args))
}

/// Resolves an MCP stdio entry whose `command` may embed its arguments
/// (`"npx -y @modelcontextprotocol/server-filesystem"`), be an already quoted
/// path with spaces, or carry arguments separately in `args`.
fn resolve_mcp_stdio_command(command: &str, explicit_args: &[String]) -> (String, Vec<String>) {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return (String::new(), explicit_args.to_vec());
    }
    if let Some(inner) = fully_quoted_command(trimmed) {
        return (inner.to_owned(), explicit_args.to_vec());
    }
    if std::path::Path::new(trimmed).is_file() {
        return (trimmed.to_owned(), explicit_args.to_vec());
    }
    if !trimmed.chars().any(char::is_whitespace) {
        return (trimmed.to_owned(), explicit_args.to_vec());
    }
    if let Some((command, mut args)) = split_unquoted_windows_executable(trimmed) {
        args.extend(explicit_args.iter().cloned());
        return (command, args);
    }
    let mut tokens = tokenize_mcp_command_line(trimmed, false);
    match tokens.len() {
        0 => (trimmed.to_owned(), explicit_args.to_vec()),
        1 => (tokens.remove(0), explicit_args.to_vec()),
        _ => {
            let command = tokens.remove(0);
            tokens.extend(explicit_args.iter().cloned());
            (command, tokens)
        }
    }
}

pub(crate) fn mcp_key_ref(name: &str) -> Result<KeyRef, String> {
    KeyRef::new(name).map_err(|_| "密钥的名称不能用，请在这台 MCP 服务里重新填写密钥。".to_owned())
}

pub(crate) fn mcp_server_config_from_entry(
    id: &str,
    entry: &McpServerEntryConfig,
) -> Result<cua_targets::McpServerConfig, String> {
    let transport = match entry.transport {
        McpTransportKind::Stdio => {
            let raw_command = entry
                .command
                .clone()
                .filter(|command| !command.trim().is_empty())
                .ok_or("还没有填启动命令。")?;
            let (command, args) = resolve_mcp_stdio_command(&raw_command, &entry.args);
            let mut env_refs = BTreeMap::new();
            for (env_name, key_ref) in &entry.env_refs {
                env_refs.insert(env_name.clone(), mcp_key_ref(key_ref)?);
            }
            cua_targets::McpTransportConfig::Stdio {
                command,
                args,
                env_refs,
            }
        }
        McpTransportKind::Http => {
            let url = entry
                .url
                .clone()
                .filter(|url| !url.trim().is_empty())
                .ok_or("还没有填服务地址。")?;
            let credential_ref = entry.credential_ref.as_deref().map(mcp_key_ref).transpose()?;
            cua_targets::McpTransportConfig::Http {
                url,
                credential_ref,
                header_refs: BTreeMap::new(),
            }
        }
    };
    Ok(cua_targets::McpServerConfig {
        id: id.to_owned(),
        name: if entry.name.trim().is_empty() {
            id.to_owned()
        } else {
            entry.name.clone()
        },
        transport,
        enabled: entry.enabled,
        allowed_tools: entry.allowed_tools.clone(),
        request_timeout_ms: 30_000,
    })
}

/// Maps a configured Ego default timeout onto the contract bounds accepted by
/// `EgoTargetAdapter::with_default_timeout_ms`. `0` (no hard cap) and in-range
/// values pass through unchanged; other values are clamped to the nearest bound
/// instead of making `mount_configured_targets` drop the Ego target entirely.
fn effective_ego_timeout_ms(configured_ms: u64) -> (u64, bool) {
    if configured_ms == 0
        || (divekit_contract::BROWSER_MIN_TIMEOUT_MS..=divekit_contract::BROWSER_MAX_TIMEOUT_MS)
            .contains(&configured_ms)
    {
        (configured_ms, false)
    } else {
        (
            configured_ms.clamp(
                divekit_contract::BROWSER_MIN_TIMEOUT_MS,
                divekit_contract::BROWSER_MAX_TIMEOUT_MS,
            ),
            true,
        )
    }
}

/// Has the service at `service` show each browser script while it runs here.
struct ShownBrowserRuns<R> {
    runner: R,
    service: LocalIpcClient,
}

impl<R: TargetToolRunner> TargetToolRunner for ShownBrowserRuns<R> {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        self.runner.descriptors()
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let runs = matches!(
                cua_brain::browser_tools::parse_ego_tool_call(name, &args),
                Ok(divekit_contract::BrowserRequest::Run { .. })
            );
            // A script runs just the same without a service to show it.
            let _shown = if runs {
                let shown = tokio::time::timeout(Duration::from_millis(500), self.service.show_browser_run());
                shown.await.ok().and_then(Result::ok)
            } else {
                None
            };
            self.runner.invoke(name, args, cancel).await
        })
    }
}

/// Host-owned per-action 5-state delivery tracker shared by desktop batches
/// and non-local cross-target runners (Operator v2 blueprint §六).
#[derive(Default)]
pub struct OperatorActionDeliveryTracker {
    next_call_seq: AtomicU64,
    records: Mutex<Vec<kiki_dive_runtime::daemon::ActionDeliveryRecord>>,
}

impl OperatorActionDeliveryTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_desktop_batch(
        &self,
        call_id: &str,
        target: &str,
        receipt: &divekit_contract::BatchReceipt,
    ) {
        use kiki_dive_runtime::daemon::{ActionDeliveryRecord, ActionDeliveryStatus, ActionRetrySafety};
        let mut guard = self
            .records
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for item in &receipt.items {
            let (delivery, retry, next) = match item.outcome {
                StepOutcome::Executed => (
                    ActionDeliveryStatus::DeliveredVerified,
                    ActionRetrySafety::Unsafe,
                    None,
                ),
                StepOutcome::AppliedUnverified => (
                    ActionDeliveryStatus::DeliveredUnverified,
                    ActionRetrySafety::Unsafe,
                    Some("read_only_verify".to_owned()),
                ),
                StepOutcome::InFlightUnknown => (
                    ActionDeliveryStatus::DeliveryUncertain,
                    ActionRetrySafety::Unsafe,
                    Some("read_only_verify_before_retry".to_owned()),
                ),
                StepOutcome::Planned
                | StepOutcome::Skipped
                | StepOutcome::Failed
                | StepOutcome::Interrupted => (
                    ActionDeliveryStatus::NotDelivered,
                    ActionRetrySafety::Safe,
                    None,
                ),
            };
            guard.push(ActionDeliveryRecord {
                call_id: call_id.to_owned(),
                action_index: item.index,
                target: target.to_owned(),
                delivery,
                retry,
                next,
                detail: item.detail.clone(),
            });
        }
    }

    pub(crate) fn record_device_delivery(
        &self,
        call_id: &str,
        target: &str,
        status: divekit_devices::DeliveryStatus,
        detail: Option<String>,
    ) {
        use divekit_devices::DeliveryStatus;
        use kiki_dive_runtime::daemon::{ActionDeliveryRecord, ActionDeliveryStatus, ActionRetrySafety};
        let (delivery, retry, next) = match status {
            DeliveryStatus::NotDispatched => (ActionDeliveryStatus::NotDelivered, ActionRetrySafety::Safe, None),
            DeliveryStatus::Accepted => (
                ActionDeliveryStatus::DeliveredUnverified,
                ActionRetrySafety::Unsafe,
                Some("read_only_verify"),
            ),
            DeliveryStatus::ExecutedWithEvidence => {
                (ActionDeliveryStatus::DeliveredVerified, ActionRetrySafety::Unsafe, None)
            }
            DeliveryStatus::Unknown => (
                ActionDeliveryStatus::DeliveryUncertain,
                ActionRetrySafety::Unsafe,
                Some("read_only_verify_before_retry"),
            ),
        };
        self.push_record(ActionDeliveryRecord {
            call_id: call_id.to_owned(),
            action_index: 0,
            target: target.to_owned(),
            delivery,
            retry,
            next: next.map(str::to_owned),
            detail,
        });
    }

    pub fn record_target_call(
        &self,
        tool_name: &str,
        target: &str,
        read_only: bool,
        outcome: &Result<Value, cua_targets::TargetError>,
    ) {
        use kiki_dive_runtime::daemon::{ActionDeliveryRecord, ActionDeliveryStatus, ActionRetrySafety};
        if read_only {
            return;
        }
        let call_seq = self.next_call_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let call_id = format!("{tool_name}#{call_seq}");
        let (delivery, retry, next, detail) = match outcome {
            Ok(val) if val.get("ok") == Some(&Value::Bool(false)) => {
                let status = match val.get("delivery_status").and_then(Value::as_str) {
                    Some("accepted") => divekit_devices::DeliveryStatus::Accepted,
                    Some("executed_with_evidence") => divekit_devices::DeliveryStatus::ExecutedWithEvidence,
                    Some("not_dispatched") => divekit_devices::DeliveryStatus::NotDispatched,
                    _ => divekit_devices::DeliveryStatus::Unknown,
                };
                return self.record_device_delivery(
                    &call_id,
                    target,
                    status,
                    val.get("error_message").and_then(Value::as_str).map(str::to_owned),
                );
            }
            Ok(val) => {
                let verified = val
                    .get("verified")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                (
                    if verified {
                        ActionDeliveryStatus::DeliveredVerified
                    } else {
                        ActionDeliveryStatus::DeliveredUnverified
                    },
                    ActionRetrySafety::Unsafe,
                    (!verified).then(|| "read_only_verify".to_owned()),
                    None,
                )
            }
            Err(err) => match err {
                cua_targets::TargetError::InvalidArguments(_)
                | cua_targets::TargetError::UnsupportedUnicodeText(_)
                | cua_targets::TargetError::NotFound { .. }
                | cua_targets::TargetError::ServerDisabled { .. }
                | cua_targets::TargetError::Disconnected { .. }
                | cua_targets::TargetError::ToolNotAllowed { .. } => (
                    ActionDeliveryStatus::NotDelivered,
                    ActionRetrySafety::Safe,
                    None,
                    Some(err.to_string()),
                ),
                cua_targets::TargetError::HumanTakeover { .. }
                | cua_targets::TargetError::Unauthorized { .. }
                | cua_targets::TargetError::Offline { .. }
                | cua_targets::TargetError::ViewOnly { .. } => (
                    ActionDeliveryStatus::NotDelivered,
                    ActionRetrySafety::Unsafe,
                    Some("stop_and_inspect".to_owned()),
                    Some(err.to_string()),
                ),
                cua_targets::TargetError::Timeout { .. }
                | cua_targets::TargetError::Cancelled { .. }
                | cua_targets::TargetError::Protocol(_)
                | cua_targets::TargetError::Transport(_)
                | _ => (
                    ActionDeliveryStatus::DeliveryUncertain,
                    ActionRetrySafety::Unsafe,
                    Some("read_only_verify_before_retry".to_owned()),
                    Some(err.to_string()),
                ),
            },
        };
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(ActionDeliveryRecord {
                call_id,
                action_index: 0,
                target: target.to_owned(),
                delivery,
                retry,
                next,
                detail,
            });
    }

    #[must_use]
    pub fn allocate_call_id(&self, tool_name: &str) -> String {
        let call_seq = self.next_call_seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{tool_name}#{call_seq}")
    }

    pub fn record_surface_input_result(
        &self,
        call_id: &str,
        target: &str,
        outcome: &Result<Value, (String, String)>,
    ) {
        use kiki_dive_runtime::daemon::{ActionDeliveryRecord, ActionDeliveryStatus, ActionRetrySafety};
        let (delivery, retry, next, detail) = match outcome {
            Ok(val) => {
                let accepted = val
                    .get("accepted")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let detail = val
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                if !accepted {
                    (
                        ActionDeliveryStatus::NotDelivered,
                        ActionRetrySafety::Safe,
                        None,
                        detail,
                    )
                } else {
                    let verified = val
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || val
                            .get("effect")
                            .and_then(Value::as_str)
                            .is_some_and(|e| e.eq_ignore_ascii_case("verified"));
                    (
                        if verified {
                            ActionDeliveryStatus::DeliveredVerified
                        } else {
                            ActionDeliveryStatus::DeliveredUnverified
                        },
                        ActionRetrySafety::Unsafe,
                        (!verified).then(|| "read_only_verify".to_owned()),
                        detail,
                    )
                }
            }
            Err((code, msg)) => {
                let detail = if msg.trim().is_empty() {
                    Some(code.clone())
                } else {
                    Some(format!("{code}: {msg}"))
                };
                match code.as_str() {
                    "delivered_cleanup_unconfirmed" => (
                        ActionDeliveryStatus::DeliveredUnverified,
                        ActionRetrySafety::Unsafe,
                        Some("read_only_verify".to_owned()),
                        detail,
                    ),
                    "unknown_delivery"
                    | "delivery_unknown"
                    | "clipboard_ack_unconfirmed"
                    | "clipboard_paste_unacked"
                    | "release_unconfirmed" => (
                        ActionDeliveryStatus::DeliveryUncertain,
                        ActionRetrySafety::Unsafe,
                        Some("read_only_verify_before_retry".to_owned()),
                        detail,
                    ),
                    "observe_only"
                    | "read_only_surface"
                    | "target_view_only"
                    | "view_only"
                    | "human_takeover"
                    | "human_takeover_active"
                    | "resource_busy"
                    | "emergency_stop_latched"
                    | "epoch_revoked"
                    | "surface_revoked"
                    | "target_unauthorized"
                    | "unauthorized"
                    | "surface_offline"
                    | "target_offline" => (
                        ActionDeliveryStatus::NotDelivered,
                        ActionRetrySafety::Unsafe,
                        Some("stop_and_inspect".to_owned()),
                        detail,
                    ),
                    _ => (
                        ActionDeliveryStatus::NotDelivered,
                        ActionRetrySafety::Safe,
                        None,
                        detail,
                    ),
                }
            }
        };
        self.push_record(ActionDeliveryRecord {
            call_id: call_id.to_owned(),
            action_index: 0,
            target: target.to_owned(),
            delivery,
            retry,
            next,
            detail,
        });
    }

    pub fn push_record(&self, record: kiki_dive_runtime::daemon::ActionDeliveryRecord) {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(record);
    }

    #[must_use]
    pub fn records(&self) -> Vec<kiki_dive_runtime::daemon::ActionDeliveryRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn has_unknown_delivery(&self) -> bool {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|r| r.delivery.is_uncertain_or_unknown())
    }

    #[must_use]
    pub fn planned_count(&self) -> u64 {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len() as u64
    }

    #[must_use]
    pub fn executed_count(&self) -> u64 {
        use kiki_dive_runtime::daemon::ActionDeliveryStatus;
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|r| {
                matches!(
                    r.delivery,
                    ActionDeliveryStatus::DeliveredVerified
                        | ActionDeliveryStatus::DeliveredUnverified
                )
            })
            .count() as u64
    }
}

/// Optional per-task scoping applied by [`mount_configured_targets_scoped`] for Operator v2.
/// Ordinary Chat and standalone SkyDive pass `None` and retain full legacy behavior.
#[derive(Clone, Default)]
pub struct MountTargetScope {
    pub forbid_standalone_ego: bool,
    pub allow_ego: bool,
    pub allow_android: bool,
    /// When `Some`, strictly pins `AndroidPhoneAdapter` to these exact serials (empty = zero devices).
    pub pinned_android_serials: Option<BTreeSet<String>>,
    pub allow_remote: bool,
    /// When `Some`, strictly pins `UuRemoteFleetRunner` to this exact remote target id.
    pub pinned_remote_target: Option<String>,
    /// Whether `remote_takeover` may be exposed (always `false` in Operator mode).
    pub expose_remote_takeover: bool,
    pub allow_mcp: bool,
    /// When `Some`, borrows ONLY these enabled MCP server IDs without calling `POOL.retain`.
    pub selected_mcp_servers: Option<BTreeSet<String>>,
    /// Optional explicit allowlist intersection of tool descriptor names.
    pub allowed_tool_names: Option<BTreeSet<String>>,
    /// Enforces passive read-only descriptors and blocks mutating calls at invoke time.
    pub observe_only: bool,
    /// R4-07: Strips mutating MCP tools (`read_only_hint == false`) even when desktop
    /// navigation remains permitted (e.g. `OperatorMode::ReadOnly`).
    pub mcp_read_only: bool,
    /// Optional human/protocol target label used when recording per-action deliveries.
    pub target_label: Option<String>,
    /// Optional host-owned action delivery tracker for Operator v2.
    pub action_delivery_tracker: Option<Arc<OperatorActionDeliveryTracker>>,
    /// Optional override for `kiki.cua.provider.v1` bus directory (for isolated tests).
    pub remote_bus_dir_override: Option<std::path::PathBuf>,
    /// Optional outer lease owner ID (e.g. `operator:<task_id>`) held by Operator v2 so
    /// sub-executors borrow the active write grant instead of re-claiming and self-locking.
    pub lease_owner_id: Option<String>,
}

impl std::fmt::Debug for MountTargetScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MountTargetScope")
            .field("allow_ego", &self.allow_ego)
            .field("allow_android", &self.allow_android)
            .field("pinned_android_serials", &self.pinned_android_serials)
            .field("allow_remote", &self.allow_remote)
            .field("pinned_remote_target", &self.pinned_remote_target)
            .field("expose_remote_takeover", &self.expose_remote_takeover)
            .field("allow_mcp", &self.allow_mcp)
            .field("selected_mcp_servers", &self.selected_mcp_servers)
            .field("allowed_tool_names", &self.allowed_tool_names)
            .field("observe_only", &self.observe_only)
            .field("mcp_read_only", &self.mcp_read_only)
            .field("target_label", &self.target_label)
            .field(
                "has_action_delivery_tracker",
                &self.action_delivery_tracker.is_some(),
            )
            .field("lease_owner_id", &self.lease_owner_id)
            .finish()
    }
}

struct ScopedTargetRunner {
    inner: Arc<dyn TargetToolRunner>,
    target_label: String,
    observe_only: bool,
    allowed_tool_names: Option<BTreeSet<String>>,
    tracker: Option<Arc<OperatorActionDeliveryTracker>>,
}

impl ScopedTargetRunner {
    fn descriptor_allowed(&self, d: &cua_targets::TargetToolDescriptor) -> bool {
        if self.observe_only && !d.read_only {
            return false;
        }
        if let Some(ref allowed) = self.allowed_tool_names
            && !allowed.contains(&d.name)
        {
            return false;
        }
        true
    }
}

impl TargetToolRunner for ScopedTargetRunner {
    fn descriptors(&self) -> Vec<cua_targets::TargetToolDescriptor> {
        self.inner
            .descriptors()
            .into_iter()
            .filter(|d| self.descriptor_allowed(d))
            .collect()
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, cua_targets::TargetError>> {
        let descriptors = self.inner.descriptors();
        let desc = descriptors.into_iter().find(|d| d.name == name);
        let read_only = desc.as_ref().is_some_and(|d| d.read_only);
        let permitted = desc.as_ref().is_some_and(|d| self.descriptor_allowed(d));
        let target_label = self.target_label.clone();
        let tracker = self.tracker.clone();
        Box::pin(async move {
            if !permitted {
                let err = cua_targets::TargetError::ViewOnly {
                    target_id: target_label.clone(),
                };
                if let Some(ref t) = tracker {
                    t.record_target_call(name, &target_label, read_only, &Err(err.clone()));
                }
                return Err(err);
            }
            let res = self.inner.invoke(name, args, cancel).await;
            if let Some(ref t) = tracker {
                t.record_target_call(name, &target_label, read_only, &res);
            }
            res
        })
    }
}

fn wrap_runner_with_scope(
    inner: Arc<dyn TargetToolRunner>,
    default_label: &str,
    scope: Option<&MountTargetScope>,
) -> Arc<dyn TargetToolRunner> {
    let Some(s) = scope else {
        return inner;
    };
    if !s.observe_only && s.allowed_tool_names.is_none() && s.action_delivery_tracker.is_none() {
        return inner;
    }
    Arc::new(ScopedTargetRunner {
        inner,
        target_label: s
            .target_label
            .clone()
            .unwrap_or_else(|| default_label.to_owned()),
        observe_only: s.observe_only,
        allowed_tool_names: s.allowed_tool_names.clone(),
        tracker: s.action_delivery_tracker.clone(),
    })
}

/// Production MCP target mounting helper shared by `mount_configured_targets_scoped`
/// and regression tests: enforces `mcp_read_only` (`OperatorMode::ReadOnly`) so
/// mutating MCP tools (`read_only_hint == false`) are stripped & blocked without
/// downgrading desktop navigation (R4-07).
pub(crate) fn mount_mcp_runner_with_scope(
    catalog: &mut DiveToolCatalog,
    runner: Arc<dyn TargetToolRunner>,
    scope: Option<&MountTargetScope>,
    channels: BTreeSet<ToolChannel>,
) -> Result<Arc<dyn TargetToolRunner>, CatalogToolError> {
    let mcp_scope = scope.map(|s| {
        let mut cloned = s.clone();
        cloned.observe_only = s.observe_only || s.mcp_read_only;
        cloned
    });
    let wrapped = wrap_runner_with_scope(runner, "mcp", mcp_scope.as_ref());
    register_target_runner(catalog, Arc::clone(&wrapped), channels)?;
    Ok(wrapped)
}

/// Mount configured Ego / Android / MCP cross-target runners into the single
/// host catalog. Ordinary Chat and standalone SkyDive pass `None` to
/// [`mount_configured_targets_scoped`].
pub async fn mount_configured_targets(
    catalog: &mut DiveToolCatalog,
    targets: &TargetsSettings,
    tools: &ToolsSettings,
    engine: &str,
    key_store: &EnvAndFileKeyStore,
    service: &Path,
) -> Result<MountedTargets, CatalogToolError> {
    mount_configured_targets_scoped(catalog, targets, tools, engine, key_store, service, None).await
}

/// Scoped variant of [`mount_configured_targets`] shared by Operator v2 (BYOK & SkyDive).
/// When `scope` is `Some`, enforces target pinning, `observe_only`, `remote_takeover` removal,
/// non-destructive MCP pool borrowing (zero `POOL.retain`), and per-action delivery tracking.
pub async fn mount_configured_targets_scoped(
    catalog: &mut DiveToolCatalog,
    targets: &TargetsSettings,
    tools: &ToolsSettings,
    engine: &str,
    key_store: &EnvAndFileKeyStore,
    service: &Path,
    scope: Option<&MountTargetScope>,
) -> Result<MountedTargets, CatalogToolError> {
    mount_configured_targets_with_config(
        catalog, targets, tools, engine, key_store, service, None, scope,
    )
    .await
}

/// Same as [`mount_configured_targets_scoped`], forwarding an explicit `config_path`
/// (e.g. from `--config <path>`) so Android `PhoneRuntimeHandle` resolves the matching
/// configuration directory and `run/device-ipc.runtime.json` rather than guessing the default dir.
#[allow(clippy::too_many_arguments)]
pub async fn mount_configured_targets_with_config(
    catalog: &mut DiveToolCatalog,
    targets: &TargetsSettings,
    tools: &ToolsSettings,
    engine: &str,
    key_store: &EnvAndFileKeyStore,
    service: &Path,
    config_path: Option<&Path>,
    scope: Option<&MountTargetScope>,
) -> Result<MountedTargets, CatalogToolError> {
    let mut mounted = MountedTargets::default();
    if let Err(error) = mount_targets_into(
        &mut mounted, catalog, targets, tools, engine, key_store, service, config_path, scope,
    )
    .await
    {
        if let Some(crate::surfaces::phone::PhoneRuntimeHandle::Host(host)) = mounted.android_runtime {
            let _ = crate::resident_daemon::dispose_host(&host).await;
        }
        return Err(error);
    }
    Ok(mounted)
}

#[allow(clippy::too_many_arguments)]
async fn mount_targets_into(
    mounted: &mut MountedTargets,
    catalog: &mut DiveToolCatalog,
    targets: &TargetsSettings,
    tools: &ToolsSettings,
    engine: &str,
    key_store: &EnvAndFileKeyStore,
    service: &Path,
    config_path: Option<&Path>,
    scope: Option<&MountTargetScope>,
) -> Result<(), CatalogToolError> {
    let channels = host_target_channels();
    let forbid_standalone_ego = scope.is_some_and(|s| s.forbid_standalone_ego)
        || kiki_dive_runtime::daemon::operator::kiki_managed_caller();
    let allow_ego = scope.map_or(true, |s| s.allow_ego);
    let allow_android = scope.map_or(true, |s| s.allow_android);
    let allow_mcp = scope.map_or(true, |s| s.allow_mcp);
    let allow_remote = scope.map_or(true, |s| s.allow_remote);

    if allow_ego
        && (forbid_standalone_ego || engine_permission(tools, engine, "ego_browser"))
        && let Some(ego) = cua_targets::EgoTargetAdapter::discover_for_host(forbid_standalone_ego)
            .map_err(|err| CatalogToolError::Internal(err.to_string()))?
    {
        let (effective_timeout, clamped) = effective_ego_timeout_ms(tools.ego.timeout_ms);
        if clamped {
            tracing::warn!(
                configured_timeout_ms = tools.ego.timeout_ms,
                effective_timeout_ms = effective_timeout,
                "Clamped configured Ego default timeout into contract bounds"
            );
        }
        match ego.with_default_timeout_ms(effective_timeout) {
            Ok(ego) => {
                let shown: Arc<dyn TargetToolRunner> = Arc::new(ShownBrowserRuns {
                    runner: ego,
                    service: LocalIpcClient::new(service),
                });
                let runner = wrap_runner_with_scope(shown, "ego", scope);
                register_target_runner(catalog, runner, channels.clone())?;
                mounted.ego = true;
            }
            Err(error) => {
                tracing::warn!(%error, "Skipping Ego target tools: invalid configured timeout");
            }
        }
    }
    // Respect explicit user disable of `android_device` while staying enabled by default
    // without requiring a manual serial allowlist. Mount via the unified `DeviceRuntime` /
    // `AndroidDeviceAdapter` bridge so BYOK phone tools share the single scrcpy v4 + L1–L4 session.
    if allow_android && engine_permission(tools, engine, "android_device") {
        match crate::surfaces::phone::PhoneRuntimeHandle::open_or_attach_for_config(config_path)
            .await
        {
            Ok(runtime) => {
                mounted.android_runtime = Some(runtime.clone());
                let wireless = crate::capability_report::saved_wireless_phones(targets);
                let lease_owner_id = scope.and_then(|s| s.lease_owner_id.clone());
                match crate::surfaces::phone::build_unified_phone_adapter_with_owner_if_available(
                    runtime,
                    wireless,
                    lease_owner_id,
                ) {
                    Some(mut adapter) => {
                        if let Some(s) = scope {
                            if let Some(ref serials) = s.pinned_android_serials {
                                adapter = adapter
                                    .with_pinned_serials(serials.clone())
                                    .map_err(|err| {
                                        CatalogToolError::InvalidArguments(err.to_string())
                                    })?;
                            }
                            if s.observe_only {
                                adapter = adapter.with_observe_only(true);
                            }
                        }
                        let adapter = Arc::new(adapter);
                        let runner = wrap_runner_with_scope(
                            Arc::clone(&adapter) as Arc<dyn TargetToolRunner>,
                            "phone",
                            scope,
                        );
                        register_target_runner(catalog, runner, channels.clone())?;
                        mounted.android = true;
                        mounted.android_adapter = Some(adapter);
                    }
                    None => {
                        tracing::info!("adb was not found; Android target tools are not mounted");
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    "Android target tools could not attach to or own DeviceHost; refusing silent private runtime"
                );
            }
        }
    }
    if allow_mcp && engine_permission(tools, engine, "mcp_external_tools") {
        let registry = Arc::new(cua_targets::McpClientRegistry::new());
        let clients = if let Some(selected) = scope.and_then(|s| s.selected_mcp_servers.as_ref()) {
            crate::mcp_runtime::borrow_selected_servers(
                tools,
                key_store,
                selected,
                crate::mcp_runtime::TURN_CONNECT_WAIT,
            )
            .await
        } else {
            crate::mcp_runtime::connect_enabled_servers(
                tools,
                key_store,
                crate::mcp_runtime::TURN_CONNECT_WAIT,
            )
            .await
        };
        let mut scoped_mcp = scope.cloned();
        if let Some(policy) = scoped_mcp.as_mut().filter(|s| s.forbid_standalone_ego) {
            // Use the raw names before MCP qualification/shortening. Never edit
            // the shared client pool's grants for another concurrent task.
            let mut allowed = BTreeSet::new();
            for client in &clients {
                for tool in client.authorized_tools() {
                    let raw = tool.name.rsplit("__").next().unwrap_or(&tool.name);
                    if !kiki_dive_runtime::daemon::OperatorResourceKey::is_browser_declaration(&tool.name)
                        && !matches!(raw, "operator_run" | "dive_run" | "operator_control" | "dive_control" | "prompt")
                    {
                        allowed.insert(client.qualified_tool_name(&tool.name));
                    }
                }
            }
            if let Some(existing) = &policy.allowed_tool_names {
                allowed.retain(|name| existing.contains(name));
            }
            policy.allowed_tool_names = Some(allowed);
        }
        for client in clients {
            let server_id = client.server_id().to_owned();
            match registry.register(client) {
                Ok(()) => mounted.mcp_servers.push(server_id),
                Err(error) => {
                    tracing::warn!(%error, server = %server_id, "Skipping duplicate MCP server");
                }
            }
        }
        if !registry.descriptors().is_empty() {
            mount_mcp_runner_with_scope(
                catalog,
                registry as Arc<dyn cua_targets::TargetToolRunner>,
                scoped_mcp.as_ref(),
                channels.clone(),
            )?;
        }
    }
    if allow_remote && engine_permission(tools, engine, "remote_desktop") {
        let native_handle = crate::resident_daemon::shared_device_runtime_for_config(config_path)
            .map(NativeRemoteHandle::InProcess)
            .or_else(|| {
                crate::surfaces::discover_external_device_ipc(config_path)
                    .map(NativeRemoteHandle::Ipc)
            });
        let pinned = scope.and_then(|s| s.pinned_remote_target.clone());
        let observe_only = scope.is_some_and(|s| s.observe_only);
        let expose_takeover = scope.map_or(true, |s| s.expose_remote_takeover);
        let lease_owner_id = scope.and_then(|s| s.lease_owner_id.clone());

        let bus_dir = scope
            .and_then(|s| s.remote_bus_dir_override.clone())
            .or_else(cua_targets::resolve_cua_provider_bus_dir);

        let (native_records_res, legacy_probe) = tokio::join!(
            async {
                if let Some(ref handle) = native_handle {
                    let probe = UnifiedRemoteTargetRunner::native(
                        handle.clone(),
                        pinned.clone(),
                        observe_only,
                        expose_takeover,
                        lease_owner_id.clone(),
                    );
                    Some(probe.list_records().await)
                } else {
                    None
                }
            },
            async {
                if let Some(ref dir) = bus_dir {
                    Some(probe_uu_remote_from_bus_dir(dir, scope).await)
                } else {
                    None
                }
            },
        );

        let (native_ids, native_identities, native_snapshot_failed) = match native_records_res {
            Some(Ok(recs)) => {
                let ids: Vec<String> = recs.iter().map(|r| r.key.clone()).collect();
                let identities = UnifiedRemoteTargetRunner::collect_native_identities(&recs);
                (ids, identities, false)
            }
            Some(Err(err)) => {
                tracing::warn!(
                    %err,
                    "DeviceRuntime remote snapshot failed during mount; keeping native ownership fail-closed"
                );
                (Vec::new(), BTreeSet::new(), true)
            }
            None => (Vec::new(), BTreeSet::new(), false),
        };

        // Only mark discovered when a bus directory was actually probed.
        mounted.remote_providers_discovered = bus_dir.is_some();

        match (native_handle, legacy_probe) {
            (Some(handle), Some((v1_ids, v1_providers, Some(fleet)))) => {
                // Keep Hybrid whenever DeviceRuntime is present alongside a v1 bus:
                // - Known native targets (keys + aliases) always stay on native and never fall back.
                // - If the native snapshot failed, Hybrid fails closed rather than letting shadow v1 hijack.
                // - Genuine v1-only targets (not represented in DeviceRuntime) remain reachable.
                let mut all_ids = native_ids.clone();
                if !native_snapshot_failed {
                    for id in v1_ids {
                        if !UnifiedRemoteTargetRunner::matches_known_native(&native_identities, &id)
                            && !all_ids.iter().any(|existing| existing.eq_ignore_ascii_case(&id))
                        {
                            all_ids.push(id);
                        }
                    }
                }
                let runner_inner = UnifiedRemoteTargetRunner::hybrid(
                    handle.clone(),
                    native_identities,
                    Arc::new(fleet),
                    pinned,
                    observe_only,
                    expose_takeover,
                    lease_owner_id,
                );
                let runner = wrap_runner_with_scope(
                    Arc::new(runner_inner) as Arc<dyn TargetToolRunner>,
                    "remote",
                    scope,
                );
                register_target_runner(catalog, runner, channels.clone())?;
                mounted.uu_remote_targets = all_ids;
                mounted.remote_providers = v1_providers;
                mounted.native_remote_handle = Some(handle);
            }
            (None, Some((v1_ids, v1_providers, Some(fleet)))) => {
                let runner_inner = UnifiedRemoteTargetRunner::legacy_v1(
                    Arc::new(fleet),
                    pinned,
                    observe_only,
                    expose_takeover,
                );
                let runner = wrap_runner_with_scope(
                    Arc::new(runner_inner) as Arc<dyn TargetToolRunner>,
                    "remote",
                    scope,
                );
                match register_target_runner(catalog, runner, channels.clone()) {
                    Ok(()) => {
                        if !v1_ids.is_empty() {
                            tracing::info!(
                                count = v1_ids.len(),
                                "Mounted transitional kiki.cua.provider.v1 remote computer targets"
                            );
                        }
                        mounted.uu_remote_targets = v1_ids;
                        mounted.remote_providers = v1_providers;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Skipping legacy remote bus targets due to catalog registration error");
                    }
                }
            }
            (Some(handle), _) => {
                if !native_ids.is_empty() {
                    let runner_inner = UnifiedRemoteTargetRunner::native(
                        handle.clone(),
                        pinned,
                        observe_only,
                        expose_takeover,
                        lease_owner_id,
                    );
                    let runner = wrap_runner_with_scope(
                        Arc::new(runner_inner) as Arc<dyn TargetToolRunner>,
                        "remote",
                        scope,
                    );
                    register_target_runner(catalog, runner, channels.clone())?;
                    mounted.uu_remote_targets = native_ids;
                }
                mounted.native_remote_handle = Some(handle);
            }
            (None, _) => {}
        }
    }
    if mounted.uu_remote_targets.is_empty()
        && allow_remote
        && targets
            .devices
            .values()
            .any(|device| matches!(device.kind, TargetDeviceKind::Remote | TargetDeviceKind::Isolated))
    {
        tracing::debug!(
            "Configured remote/isolated targets have no active DeviceRuntime session yet"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Skydive projection
// ---------------------------------------------------------------------------

/// `SkydiveToolExecutor` projection over one frozen host catalog view, backed by
/// the same [`HostInvocationConfig`] and live [`SharedToolAuthorization`].
pub struct FrozenViewSkydiveExecutor {
    view: Arc<FrozenToolView>,
    projection: cua_brain::catalog::SkydiveToolProjection,
    authorization: Option<SharedToolAuthorization>,
    invocation: Mutex<HostInvocationConfig>,
    cancellation: CancellationToken,
}

impl FrozenViewSkydiveExecutor {
    #[must_use]
    pub fn new(
        view: Arc<FrozenToolView>,
        authorization: Option<SharedToolAuthorization>,
        invocation: HostInvocationConfig,
    ) -> Self {
        Self::new_with_profile(
            view,
            authorization,
            invocation,
            cua_brain::catalog::SkydiveToolProfile::DesktopDefault,
        )
    }

    #[must_use]
    pub fn new_with_profile(
        view: Arc<FrozenToolView>,
        authorization: Option<SharedToolAuthorization>,
        invocation: HostInvocationConfig,
        profile: cua_brain::catalog::SkydiveToolProfile,
    ) -> Self {
        let projection = view.project_for_skydive_with_profile(false, profile);
        Self {
            view,
            projection,
            authorization,
            invocation: Mutex::new(invocation),
            cancellation: CancellationToken::new(),
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    /// Bind the negotiated Skydive session id observed after `session.created`.
    pub fn set_session_id(&self, session_id: impl Into<String>) {
        self.invocation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .session_id = session_id.into();
    }

    /// Bind the Skydive task id used for delivery receipts.
    pub fn set_task_id(&self, task_id: impl Into<String>) {
        self.invocation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .task_id = task_id.into();
    }

    #[must_use]
    pub fn view(&self) -> &Arc<FrozenToolView> {
        &self.view
    }

    #[must_use]
    pub fn hidden_tools(&self) -> &[(String, String)] {
        &self.projection.hidden
    }
}

impl SkydiveToolExecutor for FrozenViewSkydiveExecutor {
    fn wire_tools(&self) -> Vec<Value> {
        self.projection.tools.clone()
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        Box::pin(async move {
            if let Some(authorization) = &self.authorization
                && !authorization.is_authorized(&call.name)
            {
                return SkydiveToolExecOutcome::failed(
                    "tool_revoked",
                    format!("tool '{}' is not authorized in this session", call.name),
                    false,
                );
            }
            let invocation = self
                .invocation
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            let call_key = if call.call_id.trim().is_empty() {
                format!("skydive-{}", Uuid::new_v4().simple())
            } else {
                call.call_id.clone()
            };
            let mut scope = invocation.scope(
                ToolChannel::Skydive,
                "0",
                call_key,
                true,
                self.cancellation.clone(),
            );
            if let Some(authorization) = &self.authorization {
                let auth_check = authorization.clone();
                let tool_name = call.name.clone();
                scope = scope.with_live_revocation_check(Arc::new(move || {
                    !auth_check.is_authorized(&tool_name)
                }));
            }
            match self.view.invoke(&call.name, &scope, call.arguments).await {
                Ok(value) => SkydiveToolExecOutcome::succeeded_json(&value, true),
                Err(error) => SkydiveToolExecOutcome::failed(error.code(), error.to_string(), false),
            }
        })
    }
}

#[cfg(all(test, feature = "engine-zenpi"))]
mod r2_turn_delivery_tests {
    use super::*;
    use cua_brain::turn_engine::{
        ScriptedTurnBackend, ScriptedTurnCompletion, ScriptedTurnRequest, TurnEngineConfig,
        TurnRequest, open_scripted_turn_session,
    };
    use kiki_dive_contract::DeliveryMode;
    use kiki_dive_runtime::audio::AudioDuplexGate;
    use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
    use kiki_dive_runtime::control::{ControlConfig, ControlHandle, ControlRuntime};
    use kiki_dive_runtime::daemon::{DaemonServer, spawn_ipc_server};
    use kiki_dive_runtime::delivery::{DeliveryStore, RuntimeEventHub};
    use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
    use kiki_dive_runtime::telemetry::JsonlLedger;
    use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
    use kiki_dive_runtime::overlay::NoopOverlay;

    struct TwoTurnPlainTextBackend(AtomicUsize);
    impl ScriptedTurnBackend for TwoTurnPlainTextBackend {
        fn complete(
            &self,
            _request: ScriptedTurnRequest,
            _is_cancelled: &dyn Fn() -> bool,
        ) -> Result<ScriptedTurnCompletion, String> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            let reply = if n == 0 {
                "第一轮纯文本回复"
            } else {
                "第二轮续发纯文本回复"
            };
            Ok(ScriptedTurnCompletion {
                content: reply.to_owned(),
                ..Default::default()
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_two_consecutive_plain_text_turns_both_deliver_to_same_host_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-r2-gap02-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FakeDesktop::new());
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());

        let mut cfg = EffectiveDelivery::default();
        cfg.mode = DeliveryMode::TextOnly;
        let delivery = UserMessageDeliveryService::new(
            DeliveryStore::open_in_memory().expect("store"),
            RuntimeEventHub::default(),
            None,
            AudioDuplexGate::new(),
            None,
            None,
            cfg.clone(),
            TtsSynthesisRequest::default(),
        );
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server")
        .with_delivery(Arc::clone(&delivery));
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let session_id = format!("chat-r2-{}", Uuid::new_v4().simple());
        let ipc_delivery = Arc::new(IpcDeliveryPort::new(pipe.clone()));
        ipc_delivery
            .bind_session(&session_id, ToolChannel::Zenpi, true, true)
            .await
            .expect("bind delivery session");
        let delivery_port: Arc<dyn DeliveryPort> =
            Arc::clone(&ipc_delivery) as Arc<dyn DeliveryPort>;
        let invocation = HostInvocationConfig::new(
            session_id.clone(),
            "task-r2".to_owned(),
            ExecutionEpoch(1),
        )
        .with_granted_capabilities(all_tool_capabilities())
        .with_delivery_config(cfg)
        .with_delivery_port(Arc::clone(&delivery_port));
        let delivery_state = ipc_delivery.state();
        let fallback_port: Arc<dyn FallbackPort> = Arc::new(DeliveryFallbackPort::from_port(
            delivery_port,
            Arc::new(move |_sid: &str| delivery_state.has_accepted_final()),
            invocation,
        ));
        let mut engine_config = TurnEngineConfig::new(tmp.path().to_path_buf());
        engine_config.enable_host_delivery = true;
        engine_config.disable_dag_spawn = true;

        let handle = tokio::runtime::Handle::current();
        let session_path = tmp.path().join("zenpi-r2.jsonl");
        let fallback_clone = Arc::clone(&fallback_port);
        let ipc_clone = Arc::clone(&ipc_delivery);
        let cfg_clone = engine_config.clone();

        tokio::task::spawn_blocking(move || {
            let mut session = open_scripted_turn_session(
                session_path,
                &cfg_clone,
                handle,
                None,
                None,
                Some(fallback_clone),
                Arc::new(TwoTurnPlainTextBackend(AtomicUsize::new(0))),
            )
            .expect("open scripted session");
            let cancel = CancellationToken::new();

            // Turn 1
            ipc_clone.reset_turn_final();
            session
                .run_turn(TurnRequest::new("第一问", true), None, &cancel, &mut |_| {})
                .expect("turn 1 ok");

            // Turn 2 on the SAME session + host_session_id
            ipc_clone.reset_turn_final();
            session
                .run_turn(TurnRequest::new("第二问", true), None, &cancel, &mut |_| {})
                .expect("turn 2 ok");
        })
        .await
        .expect("blocking join");

        let window = delivery.visible_window(&session_id);
        let texts: Vec<&str> = window
            .items
            .iter()
            .filter_map(|item| match item {
                kiki_dive_contract::UserMessageItem::Final { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec!["第一轮纯文本回复", "第二轮续发纯文本回复"],
            "second plain-text follow-up turn must NOT be swallowed by stale accepted_final"
        );
        ipc_handle.abort();
    }
}

#[cfg(test)]
mod hot_path_tests {
    use super::*;
    use divekit_contract::GrantOwner;
    use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
    use kiki_dive_runtime::control::{ControlConfig, ControlHandle, ControlRuntime};
    use kiki_dive_runtime::daemon::{DaemonServer, spawn_ipc_server};
    use divekit_desktop::desktop::{Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, Primitive, Receipt};
    use kiki_dive_runtime::overlay::NoopOverlay;
    use kiki_dive_runtime::telemetry::JsonlLedger;
    use futures::stream::BoxStream;

    fn sample_meta(id: u64, source: Rect, roi: Rect, img: (u32, u32), format: ImageFormat) -> ObservationMeta {
        ObservationMeta {
            observation_id: id,
            session_id: "sess-1".into(),
            generation_id: 1,
            execution_epoch: ExecutionEpoch(1),
            scene_revision: 1,
            monitor_id: None,
            topology_hash: 0,
            geometry: ViewGeometry {
                source_bounds: source,
                roi,
                image_width: img.0,
                image_height: img.1,
                content_rect: None,
            },
            format,
            monitors: Vec::new(),
            active_window: None,
            pointer: None,
            source_digest: None,
            same_frame_zoom_available: true,
            derived_from_source: roi != source,
            accessibility: None,
            sampled_pixel_hash: None,
        }
    }

    #[test]
    fn hot_path_e1_bytes_passthrough_zero_reencode() {
        let bounds = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        let meta = sample_meta(42, bounds, bounds, (1600, 900), ImageFormat::Jpeg);
        // Distinctive bytes that cannot be produced by decoding + re-encoding.
        let sentinel_e1_bytes = b"\xFF\xD8\xFF\xE0SENTINEL-E1-RAW-BYTES\xFF\xD9".to_vec();
        let snapshot = DesktopSnapshot::from_raw(meta, sentinel_e1_bytes.clone());
        let mut media = EffectiveMediaConfig::default();
        media.format = ImageFormat::Jpeg;
        media.max_width = Some(1600);
        media.max_height = Some(1600);

        let prepared = prepare_vision_frame(
            &snapshot,
            &media,
            "Desktop observation 42".into(),
            "desktop_observe",
            None,
        )
            .expect("passthrough frame");
        assert_eq!(prepared.observation_id, 42);
        assert_eq!(prepared.mime_type, "image/jpeg");
        assert_eq!(
            prepared.bytes, sentinel_e1_bytes,
            "E1 bytes must pass through byte-for-byte with zero re-encoding"
        );
        assert!(
            snapshot.frame.get().is_none(),
            "passthrough hot path must NOT decode RGBA"
        );
    }

    #[test]
    fn hot_path_wait_ms_and_dry_run_do_not_displace_pre_action_baseline() {
        let click = CoreAction::Click {
            target: divekit_contract::Target::Point(NormPoint { x: 0.5, y: 0.5 }),
            button: divekit_contract::MouseButton::Left,
            count: 1,
        };
        let wait = CoreAction::WaitMs(200);
        let mk_receipt = |outcome: StepOutcome| BatchReceipt {
            source_observation_id: 1,
            items: vec![StepReceipt {
                index: 0,
                outcome,
                code: None,
                detail: None,
                receipt: None,
            }],
            cleanup: Default::default(),
            held: Default::default(),
        };

        assert!(batch_has_side_effect(
            std::slice::from_ref(&click),
            &mk_receipt(StepOutcome::Executed)
        ));
        assert!(
            !batch_has_side_effect(std::slice::from_ref(&wait), &mk_receipt(StepOutcome::Executed)),
            "pure wait_ms must NOT count as side-effectful"
        );
        assert!(
            !batch_has_side_effect(std::slice::from_ref(&click), &mk_receipt(StepOutcome::Planned)),
            "DryRun Planned must NOT displace pre-action baseline"
        );
        assert!(
            !batch_has_side_effect(std::slice::from_ref(&click), &mk_receipt(StepOutcome::Failed)),
            "failed step must NOT displace pre-action baseline"
        );
    }

    #[test]
    fn hot_path_roi_verdict_uses_real_roi_not_source_bounds() {
        let source = Rect { x: 0, y: 0, width: 1920, height: 1080 };
        let roi_a = Rect { x: 1440, y: 0, width: 480, height: 270 };
        let roi_b = Rect { x: 0, y: 0, width: 480, height: 270 };

        let mut img_a = image::RgbaImage::from_pixel(32, 32, image::Rgba([10, 20, 30, 255]));
        let mut png_a = Vec::new();
        image::DynamicImage::ImageRgba8(img_a.clone())
            .write_to(&mut std::io::Cursor::new(&mut png_a), image::ImageFormat::Png)
            .unwrap();
        let snap_a = DesktopSnapshot::from_raw(
            sample_meta(1, source, roi_a, (32, 32), ImageFormat::Png),
            png_a.clone(),
        );
        let same = DesktopSnapshot::from_raw(
            sample_meta(2, source, roi_a, (32, 32), ImageFormat::Png),
            png_a.clone(),
        );
        assert_eq!(roi_verdict(&snap_a, &same, None).unwrap()["verdict"], "unchanged");
        assert!(snap_a.frame.get().is_none() && same.frame.get().is_none());
        let snap_b_different_roi = DesktopSnapshot::from_raw(
            sample_meta(2, source, roi_b, (32, 32), ImageFormat::Png),
            png_a,
        );
        // Same image dimensions (32x32) but DIFFERENT physical ROIs -> MUST be inconclusive,
        // and reported roi MUST be roi_a (not source_bounds 1920x1080).
        let mismatch = roi_verdict(&snap_a, &snap_b_different_roi, None).expect("verdict");
        assert_eq!(mismatch["verdict"], "inconclusive");
        assert_eq!(mismatch["roi"]["x"], 1440);
        assert_eq!(mismatch["roi"]["width"], 480);

        // Matching physical ROI with pixel change -> meaningful_change.
        for p in img_a.pixels_mut() {
            *p = image::Rgba([240, 240, 240, 255]);
        }
        let mut png_changed = Vec::new();
        image::DynamicImage::ImageRgba8(img_a)
            .write_to(&mut std::io::Cursor::new(&mut png_changed), image::ImageFormat::Png)
            .unwrap();
        let snap_a_after = DesktopSnapshot::from_raw(
            sample_meta(3, source, roi_a, (32, 32), ImageFormat::Png),
            png_changed,
        );
        let changed = roi_verdict(&snap_a, &snap_a_after, None).expect("verdict");
        assert_eq!(changed["verdict"], "meaningful_change");
        assert_eq!(changed["roi"]["x"], 1440);
        assert_eq!(changed["roi"]["width"], 480);

        // The user's own region narrows the judgement; one on another screen does not apply.
        let region = |x| Some(Rect { x, y: roi_a.y, width: 200, height: roi_a.height });
        let narrowed = roi_verdict(&snap_a, &snap_a_after, region(1340)).expect("verdict");
        assert_eq!(narrowed["roi"]["x"], 1440);
        assert_eq!(narrowed["roi"]["width"], 100);
        let elsewhere = roi_verdict(&snap_a, &snap_a_after, region(-4000)).expect("verdict");
        assert_eq!(elsewhere["roi"], changed["roi"]);
    }

    struct FailOnNthObserveDesktop {
        inner: FakeDesktop,
        fail_after: usize,
        observe_calls: AtomicUsize,
    }

    impl DesktopBackend for FailOnNthObserveDesktop {
        fn observe(
            &self,
            request: divekit_contract::CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            let call_num = self.observe_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call_num >= self.fail_after {
                return Box::pin(async {
                    Err(DesktopError::Unavailable("simulated post-action capture failure".into()))
                });
            }
            self.inner.observe(request)
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.inner.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.inner.events()
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }

        fn display_topology(
            &self,
        ) -> BoxFuture<'_, Result<divekit_contract::DisplayTopology, DesktopError>> {
            self.inner.display_topology()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_path_post_observe_failure_returns_explicit_error_and_clears_stale_slot() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-hotpath-postobs-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon-postobs.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        // 1st observe = observe_initial succeeds; 2nd observe = post-action observe fails.
        let desktop: Arc<dyn DesktopBackend> = Arc::new(FailOnNthObserveDesktop {
            inner: FakeDesktop::new(),
            fail_after: 2,
            observe_calls: AtomicUsize::new(0),
        });
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let client = E1Client::new(pipe);
        let holder = ClientIdentity::new("test-hotpath", GrantOwner::Cli, Some(std::process::id()));
        let snap = client.status_full().await.expect("status");
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let vision_slot = VisionFrameSlot::new();
        let runtime = DesktopE1Runtime::new(
            client,
            holder,
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease),
        )
        .with_vision_slot(vision_slot.clone());

        runtime.observe_initial().await.expect("initial observe succeeds");
        let init = runtime
            .initial_vision_frame("Initial")
            .expect("initial vision frame");
        assert_eq!(init.observation_id, 1);
        assert!(
            vision_slot.take().is_none(),
            "initial_vision_frame must consume slot so initial frame is never double-sent"
        );

        let result = invoke_desktop_act(
            &runtime,
            json!({
                "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
            }),
        )
        .await
        .expect("desktop_act returns structured error payload rather than swallowing");

        assert_eq!(result["ok"], false, "post-observe failure must NOT report ok=true");
        assert_eq!(result["execution_state"], "injected");
        assert_eq!(result["screen_change"], "observe_failed");
        assert_eq!(result["goal_verified"], false);
        assert!(result["after_observation_id"].is_null());
        assert!(
            result["post_observe_error"]
                .as_str()
                .is_some_and(|s| s.contains("post_action_observe_failed")),
            "must include explicit post_observe_error: {result}"
        );
        assert!(
            result["refresh_hint"]
                .as_str()
                .is_some_and(|s| s.contains("desktop_observe")),
            "must include explicit refresh_hint: {result}"
        );
        assert!(
            runtime.latest_observation().is_none(),
            "actionable snapshot must be invalidated on post-observe failure"
        );
        assert!(
            vision_slot.take().is_none(),
            "stale pre-action frame must be cleared on post-observe failure"
        );
        assert_eq!(
            vision_slot.pre_action_baseline().map(|f| f.observation_id),
            Some(1),
            "side-effectful click must still record pre-action baseline for comparison only"
        );
        let second_err = invoke_desktop_act(
            &runtime,
            json!({
                "steps": [{"op": "click", "target": {"x": 0.6, "y": 0.5}}]
            }),
        )
        .await
        .expect_err("follow-up click on invalidated frame must fail refresh before injection");
        assert!(
            second_err.to_string().contains("desktop_act_observe_failed"),
            "unexpected error on invalidated follow-up click: {second_err}"
        );
        assert_eq!(
            runtime.telemetry().actions().len(),
            1,
            "second click must NOT have been injected while observe still fails"
        );

        ipc_handle.abort();
    }

    struct RecordingMultiMonitorDesktop {
        inner: FakeDesktop,
        observed_monitor_ids: Arc<Mutex<Vec<Option<String>>>>,
        a11y_calls: Arc<AtomicUsize>,
        a11y_configs: Arc<Mutex<Vec<EffectiveA11yConfig>>>,
    }

    impl RecordingMultiMonitorDesktop {
        fn three_monitor_6400x3200(active_window: Option<WindowInfo>) -> Arc<Self> {
            let monitors = vec![
                MonitorInfo {
                    id: "display_primary".into(),
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: 3840,
                        height: 2160,
                    },
                    scale_factor: 1.5,
                    primary: true,
                    work_area: None,
                },
                MonitorInfo {
                    id: "display_left".into(),
                    bounds: Rect {
                        x: -1280,
                        y: -709,
                        width: 1280,
                        height: 2560,
                    },
                    scale_factor: 1.0,
                    primary: false,
                    work_area: None,
                },
                MonitorInfo {
                    id: "display_right".into(),
                    bounds: Rect {
                        x: 3840,
                        y: -709,
                        width: 1280,
                        height: 3200,
                    },
                    scale_factor: 1.0,
                    primary: false,
                    work_area: None,
                },
            ];
            let inner = FakeDesktop::with_monitors(monitors).expect("3-monitor FakeDesktop");
            inner.set_active_window(active_window);
            Arc::new(Self {
                inner,
                observed_monitor_ids: Arc::new(Mutex::new(Vec::new())),
                a11y_calls: Arc::new(AtomicUsize::new(0)),
                a11y_configs: Arc::new(Mutex::new(Vec::new())),
            })
        }
    }

    impl DesktopBackend for RecordingMultiMonitorDesktop {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.observed_monitor_ids
                .lock()
                .unwrap()
                .push(request.monitor_id.clone());
            self.inner.observe(request)
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            self.inner.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.inner.events()
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }

        fn display_topology(
            &self,
        ) -> BoxFuture<'_, Result<divekit_contract::DisplayTopology, DesktopError>> {
            self.inner.display_topology()
        }

        fn accessibility_summary_with_config(
            &self,
            window_id: Option<&str>,
            config: EffectiveA11yConfig,
        ) -> BoxFuture<'_, divekit_contract::AxSummary> {
            self.a11y_calls.fetch_add(1, Ordering::SeqCst);
            self.a11y_configs.lock().unwrap().push(config);
            let win_id = window_id.map(str::to_owned);
            Box::pin(async move {
                divekit_contract::AxSummary {
                    status: divekit_contract::AxStatus::Ok,
                    window_id: win_id,
                    window_title: Some("Form Window".into()),
                    sampled_at_ms: 1,
                    detail: None,
                    nodes: vec![divekit_contract::AxNodeSummary {
                        node_ref: "n1".into(),
                        role: "checkbox".into(),
                        label: Some("Extra Cheese".into()),
                        value: None,
                        states: vec!["unchecked".into()],
                        bounds: None,
                        is_password: false,
                    }],
                }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multimon_default_focus_switch_a11y_and_media_budget_contract() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-multimon-focus-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon-multimon.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let right_window = WindowInfo {
            id: "0x2002".into(),
            title: "Secondary Editor".into(),
            app: Some("editor.exe".into()),
            editable: Some(true),
            bounds: Some(Rect {
                x: 3940,
                y: 120,
                width: 960,
                height: 800,
            }),
        };
        let recording = RecordingMultiMonitorDesktop::three_monitor_6400x3200(Some(right_window));
        let desktop: Arc<dyn DesktopBackend> = Arc::clone(&recording) as Arc<dyn DesktopBackend>;
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let client = E1Client::new(pipe);
        let holder = ClientIdentity::new("test-multimon", GrantOwner::Cli, Some(std::process::id()));
        let snap = client.status_full().await.expect("status");
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let vision_slot = VisionFrameSlot::new();
        let runtime = DesktopE1Runtime::new(
            client.clone(),
            holder.clone(),
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_vision_slot(vision_slot.clone());

        // 1. Default observe_initial with foreground window on display_right focuses display_right,
        // NEVER captures the 6400x3200 virtual desktop (monitor_id == None), lists all 3 monitors,
        // downscales to max_edge 1280, and requests compact vision UIA (40 nodes / depth 4 / 180ms).
        let init_meta = runtime.observe_initial().await.expect("observe_initial");
        assert_eq!(init_meta.monitor_id.as_deref(), Some("display_right"));
        assert_eq!(runtime.focused_monitor_id().as_deref(), Some("display_right"));
        assert_eq!(
            init_meta.geometry.source_bounds,
            Rect {
                x: 3840,
                y: -709,
                width: 1280,
                height: 3200
            }
        );
        assert_eq!(init_meta.geometry.image_width, 512);
        assert_eq!(init_meta.geometry.image_height, 1280);
        let monitor_ids: Vec<&str> = init_meta.monitors.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(monitor_ids, vec!["display_primary", "display_left", "display_right"]);
        assert!(init_meta.accessibility.is_some());
        assert!(recording.a11y_calls.load(Ordering::SeqCst) >= 1);
        {
            let last_a11y = recording.a11y_configs.lock().unwrap().last().copied().expect("a11y config");
            assert_eq!(last_a11y.max_nodes, 40);
            assert_eq!(last_a11y.max_depth, 4);
            assert_eq!(last_a11y.timeout_ms, 180);
        }
        assert!(
            recording
                .observed_monitor_ids
                .lock()
                .unwrap()
                .iter()
                .all(Option::is_some),
            "default observe_initial must NEVER request virtual desktop (monitor_id: None)"
        );

        // 2. desktop_act post-action observe stays on focused monitor (display_right) and uses
        // compact vision UIA by default.
        let act_res = invoke_desktop_act(
            &runtime,
            json!({"steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]}),
        )
        .await
        .expect("desktop_act");
        assert_eq!(act_res["ok"], true);
        assert_eq!(act_res["monitor_id"], "display_right");
        assert_eq!(
            recording.observed_monitor_ids.lock().unwrap().last().cloned(),
            Some(Some("display_right".to_owned()))
        );

        let count = recording.observed_monitor_ids.lock().unwrap().len();
        invoke_desktop_observe(&runtime, json!({})).await.unwrap();
        assert_eq!(recording.observed_monitor_ids.lock().unwrap().len(), count + 1);
        let mut moved = init_meta.active_window.unwrap();
        moved.bounds.as_mut().unwrap().x = 400;
        recording.inner.set_active_window(Some(moved));
        let after_switch = invoke_desktop_act(
            &runtime,
            json!({"steps":[{"op":"key","chord":["Alt","Tab"]}]}),
        ).await.unwrap();
        assert_eq!(after_switch["monitor_id"], "display_primary");
        assert_eq!(runtime.latest_observation().unwrap().geometry.source_bounds.x, 0);

        // 3. Explicit desktop_observe({ monitor_id: "display_left", include_accessibility: false })
        // switches & remembers active screen and skips UIA when explicitly opted out.
        let a11y_before_opt_out = recording.a11y_calls.load(Ordering::SeqCst);
        let left_obs = invoke_desktop_observe(
            &runtime,
            json!({"monitor_id": "display_left", "include_accessibility": false}),
        )
            .await
            .expect("switch to display_left");
        assert_eq!(left_obs["monitor_id"], "display_left");
        assert_eq!(runtime.focused_monitor_id().as_deref(), Some("display_left"));
        assert_eq!(left_obs["monitors"].as_array().map(Vec::len), Some(3));
        assert_eq!(left_obs["geometry"]["source_bounds"]["x"], -1280);
        assert_eq!(left_obs["geometry"]["source_bounds"]["y"], -709);
        assert!(left_obs.get("accessibility").is_none());
        assert_eq!(recording.a11y_calls.load(Ordering::SeqCst), a11y_before_opt_out);

        let follow_obs = invoke_desktop_observe(&runtime, json!({}))
            .await
            .expect("follow-up observe stays on remembered monitor");
        assert_eq!(follow_obs["monitor_id"], "display_left");
        assert_eq!(follow_obs["accessibility"]["status"], "ok");
        assert_eq!(recording.a11y_calls.load(Ordering::SeqCst), a11y_before_opt_out + 1);

        runtime.invalidate_actionable_observation();
        let count = recording.observed_monitor_ids.lock().unwrap().len();
        let no_source = invoke_desktop_observe(
            &runtime, json!({"roi":{"x":-1200,"y":0,"width":100,"height":80}}),
        ).await.unwrap_err();
        assert!(no_source.to_string().contains("Refresh"));
        assert_eq!(recording.observed_monitor_ids.lock().unwrap().len(), count);
        let recovered = invoke_desktop_observe(&runtime, json!({})).await.unwrap();
        assert_eq!(recovered["monitor_id"], "display_left");
        assert_eq!(recovered["captured"], true);

        // Invalid monitor_id fails without clobbering the remembered valid display_left focus.
        assert!(
            invoke_desktop_observe(&runtime, json!({"monitor_id": "nonexistent_display"}))
                .await
                .is_err()
        );
        assert_eq!(runtime.focused_monitor_id().as_deref(), Some("display_left"));

        // 4. Explicit include_accessibility: true returns the UIA tree.
        let a11y_before_explicit = recording.a11y_calls.load(Ordering::SeqCst);
        let a11y_obs = invoke_desktop_observe(&runtime, json!({"include_accessibility": true}))
            .await
            .expect("explicit a11y observe");
        assert_eq!(a11y_obs["monitor_id"], "display_left");
        assert_eq!(a11y_obs["accessibility"]["status"], "ok");
        assert_eq!(a11y_obs["accessibility"]["nodes"][0]["label"], "Extra Cheese");
        assert_eq!(recording.a11y_calls.load(Ordering::SeqCst), a11y_before_explicit + 1);

        // 5. Explicit monitor_id: "all" switches to virtual desktop (6400x3200 -> 1280x640).
        let all_obs = invoke_desktop_observe(&runtime, json!({"monitor_id": "all"}))
            .await
            .expect("explicit virtual desktop observe");
        assert!(all_obs["monitor_id"].is_null());
        assert_eq!(all_obs["geometry"]["source_bounds"]["width"], 6400);
        assert_eq!(all_obs["geometry"]["source_bounds"]["height"], 3200);
        assert_eq!(all_obs["geometry"]["image_width"], 1280);
        assert_eq!(all_obs["geometry"]["image_height"], 640);

        // 6. No active window -> default observe_initial falls back to display_primary (3840x2160 -> 1280x720).
        recording.inner.set_active_window(None);
        recording.observed_monitor_ids.lock().unwrap().clear();
        let primary_runtime = DesktopE1Runtime::new(
            client.clone(),
            holder.clone(),
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease.clone()),
        );
        let primary_meta = primary_runtime
            .observe_initial()
            .await
            .expect("primary fallback observe");
        assert_eq!(primary_meta.monitor_id.as_deref(), Some("display_primary"));
        assert_eq!(primary_meta.geometry.image_width, 1280);
        assert_eq!(primary_meta.geometry.image_height, 720);
        assert_eq!(
            recording.observed_monitor_ids.lock().unwrap().as_slice(),
            &[Some("display_primary".to_owned())]
        );

        // 7. Explicit max_edge = 0 (unbounded) leaves request.capture.max_size as None and delivers
        // native 3840x2160 without downscaling.
        let unbounded_app = DeskAppConfig::from_toml_str(
            r#"
            version = 1
            [media]
            max_edge = 0
            "#,
        )
        .expect("parse unbounded config");
        use kiki_dive_contract::ByokVisionDefaults;
        let unbounded_media = unbounded_app
            .config_resolver()
            .resolve_media_with_sources(Some("byok"), None, None)
            .expect("resolve unbounded media")
            .with_byok_vision_defaults()
            .effective;
        assert_eq!(unbounded_media.max_size(), None);
        let unbounded_runtime = DesktopE1Runtime::new(
            client,
            holder,
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease),
        )
        .with_media(unbounded_media);
        let native_req = unbounded_runtime.apply_observation_budget(ObserveViewRequest::default());
        assert_eq!(native_req.capture.max_size, None);
        let native_meta = unbounded_runtime
            .observe_initial()
            .await
            .expect("unbounded native observe");
        assert_eq!(native_meta.monitor_id.as_deref(), Some("display_primary"));
        assert_eq!(native_meta.geometry.image_width, 3840);
        assert_eq!(native_meta.geometry.image_height, 2160);

        ipc_handle.abort();
    }
}

#[cfg(test)]
mod r1_d11_target_snap_tests {
    use super::*;
    use divekit_contract::{AxNodeSummary, AxStatus};

    fn meta_with_ax(nodes: Vec<AxNodeSummary>) -> ObservationMeta {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
        };
        ObservationMeta {
            observation_id: 7,
            session_id: "s".into(),
            generation_id: 1,
            execution_epoch: ExecutionEpoch(1),
            scene_revision: 1,
            monitor_id: Some("display_1".into()),
            format: ImageFormat::Png,
            geometry: ViewGeometry {
                source_bounds: bounds,
                roi: bounds,
                image_width: 1000,
                image_height: 1000,
                content_rect: None,
            },
            monitors: Vec::new(),
            active_window: None,
            pointer: None,
            source_digest: None,
            same_frame_zoom_available: true,
            derived_from_source: false,
            topology_hash: 0,
            sampled_pixel_hash: None,
            accessibility: Some(AxSummary {
                status: AxStatus::Ok,
                window_id: Some("w1".into()),
                window_title: Some("Dialog".into()),
                nodes,
                sampled_at_ms: 1,
                detail: None,
            }),
        }
    }

    fn make_click_step(meta: &ObservationMeta, x: u16, y: u16, target_text: &str) -> DecodedActStep {
        codec::decode_native_desktop_act(
            &json!({"steps": [{"op": "click", "x": x, "y": y, "target_text": target_text}]}),
            meta,
            None,
        )
        .expect("decode click step")
        .steps
        .into_iter()
        .next()
        .expect("one decoded step")
    }

    #[test]
    fn d11_target_text_never_substring_snaps_save_to_dont_save_and_refuses_ambiguity() {
        let meta_dont_save = meta_with_ax(vec![AxNodeSummary {
            node_ref: "s1:0".into(),
            role: "button".into(),
            label: Some("不保存".into()),
            value: None,
            bounds: Some(Rect {
                x: 410,
                y: 290,
                width: 60,
                height: 24,
            }),
            states: Vec::new(),
            is_password: false,
        }]);
        let mut step = make_click_step(&meta_dont_save, 400, 300, "保存");
        assert!(
            matches!(
                snap_click_to_ax_target(&mut step, &meta_dont_save),
                TargetTextSnap::None
            ),
            "D11: '保存' must NEVER substring-snap to '不保存'"
        );
        assert_eq!(step.resolved_norm1000, Some([400, 300]));

        let meta_dup = meta_with_ax(vec![
            AxNodeSummary {
                node_ref: "s1:0".into(),
                role: "button".into(),
                label: Some("保存".into()),
                value: None,
                bounds: Some(Rect {
                    x: 380,
                    y: 290,
                    width: 40,
                    height: 20,
                }),
                states: Vec::new(),
                is_password: false,
            },
            AxNodeSummary {
                node_ref: "s1:1".into(),
                role: "button".into(),
                label: Some("保存".into()),
                value: None,
                bounds: Some(Rect {
                    x: 450,
                    y: 290,
                    width: 40,
                    height: 20,
                }),
                states: Vec::new(),
                is_password: false,
            },
        ]);
        let mut step_dup = make_click_step(&meta_dup, 400, 300, "保存");
        match snap_click_to_ax_target(&mut step_dup, &meta_dup) {
            TargetTextSnap::Ambiguous { candidates, .. } => {
                assert_eq!(candidates.len(), 2);
            }
            _ => panic!("D11: duplicate exact '保存' buttons must return Ambiguous"),
        }

        let meta_unique = meta_with_ax(vec![AxNodeSummary {
            node_ref: "s1:2".into(),
            role: "button".into(),
            label: Some("保存".into()),
            value: None,
            bounds: Some(Rect {
                x: 420,
                y: 290,
                width: 40,
                height: 20,
            }),
            states: Vec::new(),
            is_password: false,
        }]);
        let mut step_ok = make_click_step(&meta_unique, 400, 300, "保存");
        assert!(matches!(
            snap_click_to_ax_target(&mut step_ok, &meta_unique),
            TargetTextSnap::Exact(ref r) if r == "s1:2"
        ));
        assert_eq!(step_ok.resolved_norm1000, Some([440, 300]));
    }
}

#[cfg(test)]
mod wave2_mcp_ego_tests {
    use super::*;

    fn stdio_entry(command: &str, args: &[&str]) -> McpServerEntryConfig {
        McpServerEntryConfig {
            name: "test".to_owned(),
            command: Some(command.to_owned()),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            ..McpServerEntryConfig::default()
        }
    }

    fn stdio_parts(entry: &McpServerEntryConfig) -> (String, Vec<String>) {
        match mcp_server_config_from_entry("test", entry).expect("valid stdio entry").transport {
            cua_targets::McpTransportConfig::Stdio { command, args, .. } => (command, args),
            other => panic!("expected stdio transport, got {other:?}"),
        }
    }

    #[test]
    fn mcp_stdio_splits_embedded_command_line_into_program_and_args() {
        let entry = stdio_entry("npx -y @modelcontextprotocol/server-filesystem", &[]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, "npx");
        assert_eq!(args, ["-y", "@modelcontextprotocol/server-filesystem"]);
    }

    #[test]
    fn mcp_stdio_quoted_windows_path_with_args_keeps_path_intact() {
        let entry = stdio_entry(
            r#""C:\Program Files\nodejs\npx.cmd" -y foo "C:\My Docs\root""#,
            &[],
        );
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, r"C:\Program Files\nodejs\npx.cmd");
        assert_eq!(args, ["-y", "foo", r"C:\My Docs\root"]);
    }

    #[test]
    fn mcp_stdio_unquoted_windows_exe_with_spaces_splits_after_suffix() {
        let entry = stdio_entry(r"C:\Program Files\nodejs\npx.cmd -y foo", &[]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, r"C:\Program Files\nodejs\npx.cmd");
        assert_eq!(args, ["-y", "foo"]);
    }

    #[test]
    fn mcp_stdio_quoted_single_path_stays_single_command() {
        let entry = stdio_entry(r#""C:\Program Files\nodejs\npx.cmd""#, &[]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, r"C:\Program Files\nodejs\npx.cmd");
        assert!(args.is_empty());
    }

    #[test]
    fn mcp_stdio_explicit_args_are_preserved_and_command_unquoted() {
        let entry = stdio_entry(r#""C:\Program Files\nodejs\npx.cmd""#, &["-y", "pkg"]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, r"C:\Program Files\nodejs\npx.cmd");
        assert_eq!(args, ["-y", "pkg"]);

        let plain = stdio_entry("npx", &["-y", "@scope/server"]);
        let (command, args) = stdio_parts(&plain);
        assert_eq!(command, "npx");
        assert_eq!(args, ["-y", "@scope/server"]);
    }

    #[test]
    fn mcp_stdio_embedded_command_merges_stale_explicit_args() {
        let entry = stdio_entry("npx -y @modelcontextprotocol/server-filesystem", &["--old"]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, "npx");
        assert_eq!(
            args,
            ["-y", "@modelcontextprotocol/server-filesystem", "--old"]
        );

        let quoted = stdio_entry(r#""C:\Program Files\nodejs\npx.cmd""#, &["-y", "pkg"]);
        let (command, args) = stdio_parts(&quoted);
        assert_eq!(command, r"C:\Program Files\nodejs\npx.cmd");
        assert_eq!(args, ["-y", "pkg"]);
    }

    #[test]
    fn window_list_switch_controls_the_chat_tool_on_its_own() {
        let offered = DesktopDirectCapabilities {
            launch_app: true,
            list_windows: true,
            focus_window: true,
            adaptive_settle: true,
            ..DesktopDirectCapabilities::default()
        };
        let denied = permitted_direct_capabilities(offered, true, false);
        assert!(!denied.list_windows && denied.launch_app && denied.adaptive_settle);
        let only_listing = permitted_direct_capabilities(offered, false, true);
        assert_eq!(
            codec::native_desktop_declarations(ServiceCapabilities::default(), only_listing)
                .iter()
                .map(|tool| tool["name"].clone())
                .collect::<Vec<_>>(),
            [json!("list_windows")]
        );
        assert!(!permitted_direct_capabilities(offered, false, false).any());
    }

    #[test]
    fn mcp_stdio_quoted_arguments_stay_whole() {
        let entry = stdio_entry(r#"npx -y server "/Users/me/My Files" --title='' "a \"b\"""#, &[]);
        let (command, args) = stdio_parts(&entry);
        assert_eq!(command, "npx");
        assert_eq!(args[..3], ["-y", "server", "/Users/me/My Files"]);
        assert_eq!(args[4], r#"a "b""#);
    }

    #[test]
    fn mcp_stdio_missing_command_is_reported() {
        let entry = McpServerEntryConfig {
            command: Some("   ".to_owned()),
            ..McpServerEntryConfig::default()
        };
        let error = mcp_server_config_from_entry("broken", &entry)
            .err()
            .expect("blank command must fail");
        // Whoever tells it names the server.
        assert_eq!(error, "还没有填启动命令。");
    }

    #[test]
    fn mcp_http_entry_is_untouched() {
        let entry = McpServerEntryConfig {
            transport: McpTransportKind::Http,
            url: Some("https://example.invalid/mcp".to_owned()),
            ..McpServerEntryConfig::default()
        };
        match mcp_server_config_from_entry("web", &entry).expect("valid http").transport {
            cua_targets::McpTransportConfig::Http { url, .. } => {
                assert_eq!(url, "https://example.invalid/mcp");
            }
            other => panic!("expected http transport, got {other:?}"),
        }
    }

    /// A browser that notes what was shown when it was asked.
    struct PretendBrowser {
        events: Mutex<tokio::sync::broadcast::Receiver<kiki_dive_contract::RuntimeEvent>>,
    }

    impl TargetToolRunner for PretendBrowser {
        fn descriptors(&self) -> Vec<TargetToolDescriptor> {
            Vec::new()
        }

        fn invoke<'a>(
            &'a self,
            _name: &'a str,
            _args: Value,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<Value, TargetError>> {
            Box::pin(async move {
                // The event comes from the service's own loop, right after its answer.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let mut events = self.events.lock().unwrap();
                let mut steps = Vec::new();
                while let Ok(event) = events.try_recv() {
                    if let kiki_dive_contract::RuntimeEventPayload::BrowserStep { op, summary } = event.payload {
                        steps.push(json!([op, summary]));
                    }
                }
                Ok(Value::Array(steps))
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_script_the_engine_runs_is_shown_by_the_service() {
        let home = tempfile::tempdir().expect("home");
        let endpoint = if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\deskdive-ego-shown-{}", Uuid::new_v4().simple()))
        } else {
            home.path().join("daemon.sock")
        };
        let server = crate::resident_daemon::launch_resident_daemon_with_backends(
            kiki_dive_runtime::config::AppConfig::default(),
            kiki_dive_runtime::overlay::HudOptions::default(),
            Some(home.path().to_path_buf()),
            home.path().join("deskdive.toml"),
            true,
            true,
            crate::resident_daemon::Backends {
                desktop: Some(Arc::new(divekit_desktop::desktop::FakeDesktop::new())),
                ..Default::default()
            },
        )
        .await
        .expect("service");
        let serving = kiki_dive_runtime::daemon::spawn_ipc_server(endpoint.clone(), server.clone()).expect("ipc");
        let browser = ShownBrowserRuns {
            runner: PretendBrowser {
                events: Mutex::new(server.control().event_hub().expect("events").subscribe()),
            },
            service: LocalIpcClient::new(&endpoint),
        };
        let run = |name: &'static str, args: Value| browser.invoke(name, args, CancellationToken::new());

        let script = json!({ "script": "fill('#password', 'hunter2')" });
        let shown = run(cua_targets::EGO_RUN_TOOL, script.clone()).await.expect("ran");
        assert_eq!(shown, json!([["运行脚本", ""]]), "what the script holds stays here");
        assert_eq!(run(cua_targets::EGO_STATUS_TOOL, json!({})).await.expect("status"), json!([]));

        server.cancellation_token().cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), serving).await;
        let alone = run(cua_targets::EGO_RUN_TOOL, script).await;
        assert_eq!(alone.expect("ran without a service"), json!([]));
    }

    #[test]
    fn ego_timeout_maps_to_contract_bounds_without_dropping_adapter() {
        assert_eq!(effective_ego_timeout_ms(0), (0, false));
        assert_eq!(effective_ego_timeout_ms(1_000), (1_000, false));
        assert_eq!(effective_ego_timeout_ms(120_000), (120_000, false));
        assert_eq!(effective_ego_timeout_ms(600_000), (600_000, false));
        assert_eq!(effective_ego_timeout_ms(1), (1_000, true));
        assert_eq!(effective_ego_timeout_ms(999), (1_000, true));
        assert_eq!(effective_ego_timeout_ms(600_001), (600_000, true));
        assert_eq!(effective_ego_timeout_ms(u64::MAX), (600_000, true));
        for configured in [0, 1, 999, 1_000, 120_000, 600_000, 600_001, u64::MAX] {
            let (effective, _) = effective_ego_timeout_ms(configured);
            assert!(
                cua_targets::EgoTargetAdapter::discover()
                    .map(|adapter| adapter.with_default_timeout_ms(effective).is_ok())
                    .unwrap_or(true),
                "clamped timeout {effective} must be accepted by EgoTargetAdapter"
            );
        }
    }
}

#[cfg(test)]
mod r2_verdict_and_chunk_tests {
    use super::*;

    fn encode_png(img: &image::RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        use image::ImageEncoder as _;
        encoder
            .write_image(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgba8)
            .expect("encode png");
        out
    }

    fn make_snapshot(
        obs_id: u64,
        source_bounds: Rect,
        roi: Rect,
        title: &str,
        png_bytes: Vec<u8>,
    ) -> DesktopSnapshot {
        DesktopSnapshot::from_raw(
            ObservationMeta {
                observation_id: obs_id,
                session_id: "sess-r2".into(),
                generation_id: 1,
                execution_epoch: ExecutionEpoch(1),
                scene_revision: 1,
                monitor_id: Some("DISPLAY1".into()),
                topology_hash: 0,
                geometry: ViewGeometry {
                    source_bounds,
                    roi,
                    image_width: roi.width,
                    image_height: roi.height,
                    content_rect: None,
                },
                format: ImageFormat::Png,
                monitors: vec![MonitorInfo {
                    id: "DISPLAY1".into(),
                    bounds: source_bounds,
                    work_area: Some(source_bounds),
                    scale_factor: 1.0,
                    primary: true,
                }],
                active_window: Some(WindowInfo {
                    id: "same".into(),
                    title: title.into(),
                    app: Some("paint.exe".into()),
                    bounds: Some(Rect {
                        x: 50,
                        y: 50,
                        width: 500,
                        height: 600,
                    }),
                    editable: Some(false),
                }),
                pointer: None,
                source_digest: None,
                same_frame_zoom_available: true,
                derived_from_source: roi != source_bounds,
                accessibility: None,
                sampled_pixel_hash: None,
            },
            png_bytes,
        )
    }

    #[test]
    fn r2_f4d_adaptive_verdict_legacy_none_and_verify_roi_boundaries() {
        let full = Rect {
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
        };
        let target_roi = Some(Rect {
            x: 85,
            y: 210,
            width: 240,
            height: 180,
        });
        let base_img = image::RgbaImage::from_pixel(1280, 720, image::Rgba([25, 25, 25, 255]));
        let mut outside_img = base_img.clone();
        for y in 210..250 {
            for x in 1000..1050 {
                outside_img.put_pixel(x, y, image::Rgba([220, 40, 40, 255]));
            }
        }
        let base_png = encode_png(&base_img);
        let outside_png = encode_png(&outside_img);

        // 1a. Legacy v2 (`full_changed: None`, `meaningful_change: true`, `roi_changed: false`)
        // with ONLY window title change (`a` -> `a*`) and identical pixels (with images).
        let before_full = make_snapshot(1, full, full, "a", base_png.clone());
        let after_title_full = make_snapshot(2, full, full, "a*", base_png.clone());
        let res_title_img = resolve_adaptive_settle_verdict(
            &before_full,
            &after_title_full,
            None,
            target_roi,
            SettleOutcome::Stable,
            true,
            false,
            None,
        );
        assert_eq!(res_title_img.comparison["verdict"], "window_title_changed");
        assert_eq!(res_title_img.regions.full, Some(false));
        assert!(res_title_img.regions.window_title_changed);

        // 1b. Same title-only legacy payload WITHOUT comparable images (empty raw_image):
        // must NEVER fabricate `full: true` or `full_only_change`.
        let before_no_img = make_snapshot(1, full, full, "a", Vec::new());
        let after_title_no_img = make_snapshot(2, full, full, "a*", Vec::new());
        let res_title_no_img = resolve_adaptive_settle_verdict(
            &before_no_img,
            &after_title_no_img,
            None,
            target_roi,
            SettleOutcome::Stable,
            true,
            false,
            None,
        );
        assert_eq!(res_title_no_img.comparison["verdict"], "window_title_changed");
        assert_eq!(res_title_no_img.regions.full, None);
        assert!(res_title_no_img.regions.window_title_changed);

        // 2a. Legacy v2 (`full_changed: None`, `settle: NoChange`, `roi_changed: false`,
        // `target_roi: Some`) with pixel change OUTSIDE ROI and comparable full images:
        // client fallback detects `full_only_change` instead of false `unchanged`.
        let after_outside_full = make_snapshot(3, full, full, "a", outside_png.clone());
        let res_outside_img = resolve_adaptive_settle_verdict(
            &before_full,
            &after_outside_full,
            None,
            target_roi,
            SettleOutcome::NoChange,
            false,
            false,
            None,
        );
        assert_eq!(res_outside_img.comparison["verdict"], "full_only_change");
        assert_eq!(res_outside_img.regions.roi, Some(false));
        assert_eq!(res_outside_img.regions.full, Some(true));

        // 2b. Same legacy `NoChange` with ROI WITHOUT comparable images: must report
        // `inconclusive` (`full: None`), NEVER elevate local-only `NoChange` to `unchanged`.
        let after_no_img = make_snapshot(3, full, full, "a", Vec::new());
        let res_outside_no_img = resolve_adaptive_settle_verdict(
            &before_no_img,
            &after_no_img,
            None,
            target_roi,
            SettleOutcome::NoChange,
            false,
            false,
            None,
        );
        assert_eq!(res_outside_no_img.comparison["verdict"], "inconclusive");
        assert_eq!(res_outside_no_img.regions.roi, Some(false));
        assert_eq!(res_outside_no_img.regions.full, None);

        // 3. Legacy v2 WITHOUT ROI (`target_roi: None`) and window unchanged reporting
        // `meaningful_change: true` (e.g. Enter key): must stay `meaningful_change`
        // both with and without comparable images.
        let res_legacy_key_no_img = resolve_adaptive_settle_verdict(
            &before_no_img,
            &after_no_img,
            None,
            None,
            SettleOutcome::Stable,
            true,
            false,
            None,
        );
        assert_eq!(res_legacy_key_no_img.comparison["verdict"], "meaningful_change");
        assert_eq!(res_legacy_key_no_img.regions.full, Some(true));

        // Equal delivered pixels (e.g. a compressed-away thin line) are weaker
        // evidence than a legacy daemon's raw no-ROI measurement.
        let same_pixels = make_snapshot(4, full, full, "a", base_png.clone());
        for (signal, expected) in [(true, "meaningful_change"), (false, "unchanged")] {
            let result = resolve_adaptive_settle_verdict(
                &before_full,
                &same_pixels,
                None,
                None,
                if signal { SettleOutcome::Stable } else { SettleOutcome::NoChange },
                signal,
                false,
                None,
            );
            assert_eq!(result.comparison["verdict"], expected);
            assert_eq!(result.regions.full, Some(signal));
        }

        // 4a. Evicted baseline (`full_changed: None`, `settle: Unknown`) with explicit
        // `verify_roi` unchanged while outside pixels changed (comparable full images):
        let verify_roi = Some(Rect {
            x: 50,
            y: 50,
            width: 200,
            height: 200,
        });
        let res_verify_full = resolve_adaptive_settle_verdict(
            &before_full,
            &after_outside_full,
            verify_roi,
            target_roi,
            SettleOutcome::Unknown,
            false,
            false,
            None,
        );
        assert_eq!(res_verify_full.comparison["verdict"], "full_only_change");
        assert_eq!(res_verify_full.comparison["verify_roi_unchanged"], true);
        assert_eq!(res_verify_full.regions.roi, Some(false));
        assert_eq!(res_verify_full.regions.full, Some(true));
        assert!(res_verify_full.verify_roi_unchanged_elsewhere);

        // 4b. Evicted baseline (`full_changed: None`, `settle: Unknown`) with explicit
        // `verify_roi` unchanged AND NO full-viewport baseline (zoomed crop matching
        // `verify_roi` so full screen is genuinely unknown): must report `inconclusive`
        // (`verify_roi_unchanged: true`, `full: None`), NEVER global `unchanged`/`suspected_noop`.
        let zoom_roi = Rect {
            x: 50,
            y: 50,
            width: 200,
            height: 200,
        };
        let zoom_img = image::RgbaImage::from_pixel(200, 200, image::Rgba([25, 25, 25, 255]));
        let zoom_png = encode_png(&zoom_img);
        let before_zoom = make_snapshot(10, full, zoom_roi, "a", zoom_png.clone());
        let after_zoom = make_snapshot(11, full, zoom_roi, "a", zoom_png);
        let res_verify_unknown = resolve_adaptive_settle_verdict(
            &before_zoom,
            &after_zoom,
            Some(zoom_roi),
            target_roi,
            SettleOutcome::Unknown,
            false,
            false,
            None,
        );
        assert_eq!(res_verify_unknown.comparison["verdict"], "inconclusive");
        assert_eq!(res_verify_unknown.comparison["verify_roi_unchanged"], true);
        assert_eq!(res_verify_unknown.regions.roi, Some(false));
        assert_eq!(res_verify_unknown.regions.full, None);
        assert!(res_verify_unknown.verify_roi_unchanged_full_unknown);
    }

    #[test]
    fn r2_f5_plan_act_chunks_keeps_ordinary_clicks_single_batch() {
        let click = CoreAction::Click {
            target: Target::Point(NormPoint { x: 0.2, y: 0.2 }),
            button: divekit_contract::MouseButton::Left,
            count: 1,
        };
        let clicks_5 = vec![click.clone(); 5];
        assert_eq!(
            plan_act_chunks(&clicks_5, true),
            vec![(0, 5)],
            "visible floating card must NOT split ordinary continuous clicks into 1-step chunks"
        );
        let clicks_64 = vec![click.clone(); MAX_BATCH_STEPS];
        assert_eq!(plan_act_chunks(&clicks_64, true), vec![(0, MAX_BATCH_STEPS)]);

        let pause_then_stroke = vec![
            click.clone(),
            CoreAction::WaitMs(30),
            CoreAction::MouseDown {
                target: Some(Target::Point(NormPoint { x: 0.45, y: 0.6 })),
                button: divekit_contract::MouseButton::Left,
            },
            CoreAction::Move {
                target: Target::Point(NormPoint { x: 0.55, y: 0.6 }),
            },
            CoreAction::MouseUp {
                target: Some(Target::Point(NormPoint { x: 0.55, y: 0.6 })),
                button: divekit_contract::MouseButton::Left,
            },
        ];
        assert_eq!(
            plan_act_chunks(&pause_then_stroke, false),
            vec![(0, 5)],
            "hidden card must stay in a single batch"
        );
        assert_eq!(
            plan_act_chunks(&pause_then_stroke, true),
            vec![(0, 2), (2, 5)],
            "visible card splits at WaitMs -> MouseDown so external mid-batch growth is re-checked"
        );
    }
}

#[cfg(test)]
mod byok_harness_policy_tests {
    use super::*;
    use cua_brain::tool_catalog::ViewFilter;
    use divekit_contract::{AxNodeSummary, AxStatus, GrantOwner};
    use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
    use kiki_dive_runtime::control::{ControlConfig, ControlHandle, ControlRuntime};
    use kiki_dive_runtime::daemon::{DaemonServer, spawn_ipc_server};
    use divekit_desktop::desktop::{
        Capabilities, DesktopBackend, DesktopError, FakeDesktop, InputEvent, Primitive, Receipt,
    };
    use kiki_dive_runtime::overlay::NoopOverlay;
    use kiki_dive_runtime::telemetry::JsonlLedger;
    use futures::stream::BoxStream;

    struct HarnessPolicyMockDesktop {
        inner: FakeDesktop,
        a11y_calls: Arc<AtomicUsize>,
        a11y_configs: Arc<Mutex<Vec<EffectiveA11yConfig>>>,
        a11y_response: Arc<Mutex<AxSummary>>,
        mutate_frame_on_apply: Arc<AtomicBool>,
        apply_counter: Arc<AtomicUsize>,
    }

    impl HarnessPolicyMockDesktop {
        fn new(initial_ax: AxSummary) -> Arc<Self> {
            let inner = FakeDesktop::new();
            let base = image::RgbaImage::from_fn(1280, 720, |x, y| {
                image::Rgba([(x % 256) as u8, (y % 256) as u8, 96, 255])
            });
            inner.set_frame(base).expect("set base frame");
            inner.set_active_window(Some(WindowInfo {
                id: "0x5555".into(),
                title: "Harness Policy App".into(),
                app: Some("policy.exe".into()),
                editable: Some(true),
                bounds: Some(Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                }),
            }));
            Arc::new(Self {
                inner,
                a11y_calls: Arc::new(AtomicUsize::new(0)),
                a11y_configs: Arc::new(Mutex::new(Vec::new())),
                a11y_response: Arc::new(Mutex::new(initial_ax)),
                mutate_frame_on_apply: Arc::new(AtomicBool::new(false)),
                apply_counter: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    impl DesktopBackend for HarnessPolicyMockDesktop {
        fn observe(
            &self,
            request: CaptureRequest,
        ) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            self.inner.observe(request)
        }

        fn apply(
            &self,
            id: u64,
            primitive: Primitive,
            token: CancellationToken,
        ) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            let n = self.apply_counter.fetch_add(1, Ordering::SeqCst) + 1;
            if self.mutate_frame_on_apply.load(Ordering::SeqCst) {
                let shade = ((n * 60) % 200 + 40) as u8;
                let next = image::RgbaImage::from_fn(1280, 720, |x, y| {
                    image::Rgba([
                        shade.wrapping_add((x % 64) as u8),
                        220u8.saturating_sub(shade).wrapping_add((y % 32) as u8),
                        210,
                        255,
                    ])
                });
                let _ = self.inner.set_frame(next);
            }
            self.inner.apply(id, primitive, token)
        }

        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            self.inner.events()
        }

        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            self.inner.release_all_inputs()
        }

        fn capabilities(&self) -> Capabilities {
            self.inner.capabilities()
        }

        fn display_topology(
            &self,
        ) -> BoxFuture<'_, Result<divekit_contract::DisplayTopology, DesktopError>> {
            self.inner.display_topology()
        }

        fn list_windows(
            &self,
        ) -> BoxFuture<'_, Result<Option<Vec<divekit_desktop::desktop::FocusCandidate>>, DesktopError>> {
            Box::pin(async {
                Ok(Some(vec![
                    divekit_desktop::desktop::FocusCandidate {
                        id: "0x5555".into(),
                        title: "Harness Policy App".into(),
                        app: Some("policy.exe".into()),
                        class: None,
                    },
                    divekit_desktop::desktop::FocusCandidate {
                        id: "0x6666".into(),
                        title: "Unconfirmed Target App".into(),
                        app: Some("target.exe".into()),
                        class: None,
                    },
                    divekit_desktop::desktop::FocusCandidate {
                        id: "0x7777".into(),
                        title: "Confirmed Target App".into(),
                        app: Some("confirmed.exe".into()),
                        class: None,
                    },
                ]))
            })
        }

        fn focus_window_by_id(&self, id: &str) -> BoxFuture<'_, Result<bool, DesktopError>> {
            if id == "0x7777" {
                self.inner.set_active_window(Some(WindowInfo {
                    id: "0x7777".into(),
                    title: "Confirmed Target App".into(),
                    app: Some("confirmed.exe".into()),
                    editable: Some(true),
                    bounds: Some(Rect {
                        x: 0,
                        y: 0,
                        width: 1280,
                        height: 720,
                    }),
                }));
            }
            let ok = matches!(id, "0x5555" | "0x6666" | "0x7777");
            Box::pin(async move { Ok(ok) })
        }

        fn accessibility_summary_with_config(
            &self,
            _window_id: Option<&str>,
            config: EffectiveA11yConfig,
        ) -> BoxFuture<'_, AxSummary> {
            self.a11y_calls.fetch_add(1, Ordering::SeqCst);
            self.a11y_configs.lock().unwrap().push(config);
            let ax = self.a11y_response.lock().unwrap().clone();
            Box::pin(async move { ax })
        }
    }

    fn oversized_ax_summary(node_count: usize) -> AxSummary {
        let long_label = "L".repeat(200);
        let nodes = (0..node_count)
            .map(|i| AxNodeSummary {
                node_ref: format!("n{i}"),
                role: if i % 2 == 0 { "Button" } else { "Pane" }.into(),
                label: Some(format!("Control-{i}-{long_label}")),
                value: None,
                states: vec!["enabled".into()],
                bounds: Some(Rect {
                    x: (i as i32 * 4) % 300,
                    y: 20,
                    width: 24,
                    height: 20,
                }),
                is_password: false,
            })
            .collect();
        AxSummary {
            status: AxStatus::Ok,
            window_id: Some("0x5555".into()),
            window_title: Some("Harness Policy App".into()),
            sampled_at_ms: 1,
            detail: None,
            nodes,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn vision_mode_compact_uia_budget_truncation_disable_and_timeout_fallback() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-vision-a11y-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon-vision-a11y.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let mock = HarnessPolicyMockDesktop::new(oversized_ax_summary(85));
        let desktop: Arc<dyn DesktopBackend> = Arc::clone(&mock) as Arc<dyn DesktopBackend>;
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let client = E1Client::new(pipe);
        let holder = ClientIdentity::new("test-vision-a11y", GrantOwner::Cli, None);
        let snap = client.status_full().await.expect("status");
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let vision_slot = VisionFrameSlot::new();
        let runtime = DesktopE1Runtime::new(
            client.clone(),
            holder.clone(),
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_vision_slot(vision_slot.clone());

        // 1. Vision observe_initial requests compact UIA (40/4/80/180) and truncates 85 nodes -> 40.
        let init_meta = runtime.observe_initial().await.expect("observe_initial");
        let init_ax = init_meta.accessibility.as_ref().expect("compact vision ax");
        assert_eq!(init_ax.nodes.len(), 40);
        assert!(init_ax.nodes.iter().all(|n| {
            n.label
                .as_deref()
                .is_none_or(|label| label.chars().count() <= 80)
        }));
        {
            let recorded = mock.a11y_configs.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].max_nodes, 40);
            assert_eq!(recorded[0].max_depth, 4);
            assert_eq!(recorded[0].text_cap_chars, 80);
            assert_eq!(recorded[0].timeout_ms, 180);
        }
        runtime.publish_tail_state(Some(&init_meta), None, None);
        let tail = vision_slot.tail_state().expect("tail state");
        let tail_ax_nodes = tail["ax"]["nodes"].as_array().expect("tail ax nodes");
        assert_eq!(tail_ax_nodes.len(), 40);
        assert!(tail_ax_nodes[0].get("center").is_some());
        assert!(tail_ax_nodes[0].get("rect").is_none(), "vision tail omits verbose rect");

        // 2. Default desktop_observe({}) sends include_accessibility == true with compact budget.
        let default_obs = invoke_desktop_observe(&runtime, json!({}))
            .await
            .expect("default desktop_observe");
        assert_eq!(default_obs["accessibility"]["nodes"].as_array().map(Vec::len), Some(40));
        assert_eq!(mock.a11y_calls.load(Ordering::SeqCst), 2);

        // 3. Explicit include_accessibility: false skips UIA completely.
        let opt_out = invoke_desktop_observe(&runtime, json!({"include_accessibility": false}))
            .await
            .expect("opt-out observe");
        assert!(opt_out.get("accessibility").is_none());
        assert_eq!(mock.a11y_calls.load(Ordering::SeqCst), 2);

        // 4. Config-disabled vision_a11y (enabled=false or max_nodes=0) skips UIA on observe_initial & default observe.
        let disabled_runtime = DesktopE1Runtime::new(
            client.clone(),
            holder.clone(),
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease.clone()),
        )
        .with_vision_a11y(VisionA11ySettings {
            max_nodes: 0,
            ..VisionA11ySettings::default()
        });
        let disabled_meta = disabled_runtime
            .observe_initial()
            .await
            .expect("disabled vision a11y observe_initial");
        assert!(disabled_meta.accessibility.is_none());
        let disabled_obs = invoke_desktop_observe(&disabled_runtime, json!({}))
            .await
            .expect("disabled default observe");
        assert!(disabled_obs.get("accessibility").is_none());
        assert_eq!(mock.a11y_calls.load(Ordering::SeqCst), 2);

        // 5. Timeout / empty UIA tree degrades smoothly to pure vision (no error, no empty tail noise).
        *mock.a11y_response.lock().unwrap() = AxSummary {
            status: AxStatus::TimedOut,
            window_id: Some("0x5555".into()),
            window_title: Some("Harness Policy App".into()),
            sampled_at_ms: 2,
            detail: Some("timed out".into()),
            nodes: Vec::new(),
        };
        let timeout_meta = runtime
            .observe_initial()
            .await
            .expect("timeout must gracefully fall back to pure vision");
        runtime.publish_tail_state(Some(&timeout_meta), None, None);
        let timeout_tail = vision_slot.tail_state().expect("timeout tail");
        assert!(
            timeout_tail.get("ax").is_none(),
            "timeout UIA must be omitted from vision tail: {timeout_tail:?}"
        );

        // 6. Non-vision mode keeps full EffectiveA11yConfig (64 / 5 / 160 / 1500).
        let text_runtime = DesktopE1Runtime::new(
            client,
            holder,
            Uuid::new_v4(),
            snap.capabilities,
            false,
            Some(lease),
        );
        let _ = text_runtime
            .observe_initial()
            .await
            .expect("non-vision observe_initial");
        let text_cfg = mock.a11y_configs.lock().unwrap().last().copied().expect("text cfg");
        assert_eq!(text_cfg.max_nodes, 64);
        assert_eq!(text_cfg.max_depth, 5);
        assert_eq!(text_cfg.text_cap_chars, 160);
        assert_eq!(text_cfg.timeout_ms, 1500);

        ipc_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finish_on_success_early_finish_positive_and_negative_gates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-early-finish-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon-early-finish.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let mock = HarnessPolicyMockDesktop::new(oversized_ax_summary(4));
        let desktop: Arc<dyn DesktopBackend> = Arc::clone(&mock) as Arc<dyn DesktopBackend>;
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let client = E1Client::new(pipe);
        let holder = ClientIdentity::new("test-early-finish", GrantOwner::Cli, None);
        let snap = client.status_full().await.expect("status");
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let started_ms = crate::replay::wall_clock_ms();
        let runtime = Arc::new(
            DesktopE1Runtime::new(
                client.clone(),
                holder.clone(),
                Uuid::new_v4(),
                snap.capabilities,
                true,
                Some(lease.clone()),
            )
            .with_post_action_policy(kiki_dive_runtime::config::PostActionSettings {
                mode: kiki_dive_runtime::config::PostActionMode::Fixed,
                settle_ms: 0,
                recheck_unchanged_ms: 0,
                ..Default::default()
            }),
        );

        // Schema check: `desktop_act` declares optional boolean `finish_on_success`.
        let mut catalog = DiveToolCatalog::new();
        register_native_desktop_tools_with_direct(
            &mut catalog,
            Arc::clone(&runtime),
            snap.capabilities,
            DesktopDirectCapabilities::default(),
        )
        .expect("register desktop tools");
        let view = catalog.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: all_tool_capabilities(),
            user_grants: all_tool_capabilities(),
            is_root_session: true,
        });
        let act_decl = view
            .declarations()
            .into_iter()
            .find(|decl| decl["name"] == "desktop_act")
            .expect("desktop_act decl");
        assert_eq!(
            act_decl["parameters"]["properties"]["finish_on_success"]["type"],
            "boolean"
        );

        runtime.observe_initial().await.expect("initial observe");

        // 0. Non-boolean `finish_on_success` is rejected cleanly with 0 executed steps.
        let bad_type = invoke_desktop_act(
            &runtime,
            json!({
                "finish_on_success": "yes",
                "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
            }),
        )
        .await
        .expect("structured invalid_field");
        assert_eq!(bad_type["ok"], false);
        assert_eq!(bad_type["error_code"], "invalid_field");
        assert_eq!(bad_type["executed"], 0);
        assert_eq!(bad_type["early_finish"], false);

        // 1. Negative (`suspected_noop`): frame unchanged -> MUST NOT trigger early finish.
        mock.mutate_frame_on_apply.store(false, Ordering::SeqCst);
        let noop_res = invoke_desktop_act_with_call(
            &runtime,
            json!({
                "finish_on_success": true,
                "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
            }),
            Some("call-noop"),
            None,
        )
        .await
        .expect("noop act");
        assert_eq!(noop_res["ok"], true);
        assert_eq!(noop_res["early_finish"], false);
        assert!(runtime.peek_early_finish().is_none());
        assert!(
            runtime
                .telemetry()
                .first_verified_effect_ms_since(started_ms)
                .is_none(),
            "unchanged suspected_noop must not anchor first_verified_effect_ms"
        );

        // 2. Positive: `finish_on_success: true` + `StepOutcome::Executed` + real screen change
        // -> triggers early finish AND anchors `first_verified_effect_ms`.
        mock.mutate_frame_on_apply.store(true, Ordering::SeqCst);
        let ok_res = invoke_desktop_act_with_call(
            &runtime,
            json!({
                "finish_on_success": true,
                "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
            }),
            Some("call-ok"),
            None,
        )
        .await
        .expect("verified act");
        assert_eq!(ok_res["ok"], true);
        assert_eq!(ok_res["early_finish"], true);
        let sig = runtime.take_early_finish().expect("early finish signal");
        assert_eq!(sig.call_id.as_deref(), Some("call-ok"));
        assert_eq!(sig.executed_steps, 1);
        assert!(!sig.evidence.is_empty());
        assert!(
            runtime
                .telemetry()
                .first_verified_effect_ms_since(started_ms)
                .is_some(),
            "verified screen change must anchor first_verified_effect_ms"
        );

        // 3. Negative: Operator mode MUST NEVER trigger early finish even on Executed + screen change.
        let op_runtime = DesktopE1Runtime::new(
            client,
            holder,
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease),
        )
        .with_operator_mode(true)
        .with_post_action_policy(kiki_dive_runtime::config::PostActionSettings {
            mode: kiki_dive_runtime::config::PostActionMode::Fixed,
            settle_ms: 0,
            recheck_unchanged_ms: 0,
            ..Default::default()
        });
        op_runtime.observe_initial().await.expect("op observe");
        let op_res = invoke_desktop_act_with_call(
            &op_runtime,
            json!({
                "finish_on_success": true,
                "steps": [{"op": "click", "target": {"x": 0.5, "y": 0.5}}]
            }),
            Some("call-op"),
            None,
        )
        .await
        .expect("op act");
        assert_eq!(op_res["ok"], true);
        assert_eq!(op_res["early_finish"], false);
        assert!(op_runtime.peek_early_finish().is_none());

        // 4. Exhaustive negative gate checks on `StepOutcome::{AppliedUnverified, Failed, Interrupted, Planned}`
        // and `SettleOutcome::Animating` and `suspected_noop`.
        let evidence = vec!["screen_or_roi_change".to_owned()];
        let make_receipt = |outcomes: &[StepOutcome]| BatchReceipt {
            source_observation_id: 1,
            items: outcomes
                .iter()
                .enumerate()
                .map(|(index, &outcome)| StepReceipt {
                    index,
                    outcome,
                    receipt: None,
                    code: None,
                    detail: None,
                })
                .collect(),
            held: HeldInputs::default(),
            cleanup: BatchCleanup::default(),
        };
        for forbidden in [
            StepOutcome::AppliedUnverified,
            StepOutcome::Failed,
            StepOutcome::Interrupted,
            StepOutcome::Skipped,
            StepOutcome::Planned,
            StepOutcome::InFlightUnknown,
        ] {
            assert!(
                evaluate_early_finish_signal(
                    true,
                    false,
                    true,
                    true,
                    true,
                    1,
                    &make_receipt(&[forbidden]),
                    "unverifiable",
                    Some(SettleOutcome::Stable),
                    &evidence,
                    Some(9),
                    "meaningful_change",
                    Some("c1"),
                )
                .is_none(),
                "must reject non-Executed outcome {forbidden:?}"
            );
        }
        // Partial batch (1 Executed + 1 AppliedUnverified) must be rejected.
        assert!(
            evaluate_early_finish_signal(
                true,
                false,
                true,
                true,
                true,
                2,
                &make_receipt(&[StepOutcome::Executed, StepOutcome::AppliedUnverified]),
                "unverifiable",
                Some(SettleOutcome::Stable),
                &evidence,
                Some(9),
                "meaningful_change",
                Some("c2"),
            )
            .is_none()
        );
        // Animating settle or suspected_noop must be rejected.
        assert!(
            evaluate_early_finish_signal(
                true,
                false,
                true,
                true,
                true,
                1,
                &make_receipt(&[StepOutcome::Executed]),
                "unverifiable",
                Some(SettleOutcome::Animating),
                &evidence,
                Some(9),
                "meaningful_change",
                Some("c3"),
            )
            .is_none()
        );
        assert!(
            evaluate_early_finish_signal(
                true,
                false,
                true,
                true,
                true,
                1,
                &make_receipt(&[StepOutcome::Executed]),
                "suspected_noop",
                Some(SettleOutcome::NoChange),
                &evidence,
                Some(9),
                "unchanged",
                Some("c4"),
            )
            .is_none()
        );
        // All-Executed + Stable + evidence -> accepted.
        let accepted = evaluate_early_finish_signal(
            true,
            false,
            true,
            true,
            true,
            2,
            &make_receipt(&[StepOutcome::Executed, StepOutcome::Executed]),
            "unverifiable",
            Some(SettleOutcome::Stable),
            &evidence,
            Some(9),
            "meaningful_change",
            Some("c5"),
        )
        .expect("strict all-Executed + verified change must trigger early finish");
        assert_eq!(accepted.executed_steps, 2);
        assert_eq!(accepted.observation_id, 9);

        ipc_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_f6_direct_action_telemetry_records_first_action_and_rejects_unverifiable_effect() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pipe = if cfg!(windows) {
            PathBuf::from(format!(
                r"\\.\pipe\deskdive-direct-tel-{}",
                Uuid::new_v4().simple()
            ))
        } else {
            tmp.path().join("daemon-direct-tel.sock")
        };

        let app = DeskAppConfig::default();
        let env_store = kiki_dive_runtime::config::EnvFileStore::new(tmp.path());
        let models = kiki_dive_runtime::models::routing::build_models_for_app(&app, &env_store).unwrap();
        let mock = HarnessPolicyMockDesktop::new(oversized_ax_summary(4));
        let desktop: Arc<dyn DesktopBackend> = Arc::clone(&mock) as Arc<dyn DesktopBackend>;
        let overlay: Arc<dyn kiki_dive_runtime::overlay::Overlay> = Arc::new(NoopOverlay::new());
        let default_exec_mode = ControlConfig::from(&app).execution_mode;
        let control = ControlHandle::start_with_runtime(
            ControlConfig::from(&app),
            Arc::clone(&desktop),
            Arc::clone(&overlay),
            None,
            models,
            ControlRuntime::default(),
        )
        .await
        .expect("control");
        let control_for_mode = control.clone();
        let config_path = tmp.path().join("deskdive.toml");
        std::fs::write(&config_path, "").unwrap();
        let ledger = Arc::new(JsonlLedger::new(tmp.path().join("ledger")).unwrap());
        let server = DaemonServer::new_with_options(
            control,
            overlay,
            config_path,
            &app,
            ledger,
            None,
            None,
            None,
            Some(desktop),
        )
        .expect("daemon server");
        let ipc_handle = spawn_ipc_server(pipe.clone(), server).expect("spawn ipc");

        let client = E1Client::new(pipe);
        let holder = ClientIdentity::new("test-direct-tel", GrantOwner::Cli, None);
        let snap = client.status_full().await.expect("status");
        let lease = client
            .acquire_lease(holder.clone(), InputDomain::local_desktop(), None)
            .await
            .expect("lease");
        let started_ms = crate::replay::wall_clock_ms();
        let runtime = DesktopE1Runtime::new(
            client,
            holder,
            Uuid::new_v4(),
            snap.capabilities,
            true,
            Some(lease),
        );
        runtime.observe_initial().await.expect("initial observe");

        // 1. Password-box Direct outcome (`ok=true, executed=1, effect="unverifiable"`) must NOT
        // record `first_verified_effect_ms`, whereas `effect="confirmed"` does.
        let password_unverifiable = DesktopDirectOutcome {
            ok: true,
            route: "accessibility".into(),
            state: "executed".into(),
            executed: 1,
            effect: "unverifiable".into(),
            ..DesktopDirectOutcome::default()
        };
        assert!(!direct_outcome_records_verified_effect(&password_unverifiable));
        let mut confirmed_direct = password_unverifiable.clone();
        confirmed_direct.effect = "confirmed".into();
        assert!(direct_outcome_records_verified_effect(&confirmed_direct));

        // 2. Read-only `list_windows` anchors neither first_action_ms nor first_verified_effect_ms.
        let _ = invoke_desktop_direct_with_call(&runtime, "list_windows", json!({}), Some("c-ro"))
            .await
            .expect("list_windows");
        assert!(runtime.telemetry().first_action_ms_since(started_ms).is_none());
        assert!(runtime.telemetry().first_verified_effect_ms_since(started_ms).is_none());

        // 2b. Zero-execution `ok=true, executed=0` Direct calls (already foreground & dry_run)
        // MUST NOT anchor `first_action_ms` or `first_verified_effect_ms`.
        let already_fg = invoke_desktop_direct_with_call(
            &runtime,
            "focus_window",
            json!({"window_id": "0x5555"}),
            Some("c-fw-already-fg"),
        )
        .await
        .expect("focus_window already foreground");
        assert_eq!(already_fg["ok"], true, "{already_fg}");
        assert_eq!(already_fg["executed"], 0, "{already_fg}");
        assert!(
            runtime.telemetry().first_action_ms_since(started_ms).is_none(),
            "already-foreground ok=true executed=0 must NOT anchor first_action_ms"
        );
        assert!(runtime.telemetry().first_verified_effect_ms_since(started_ms).is_none());

        control_for_mode
            .set_execution_mode(kiki_dive_runtime::control::ExecutionMode::DryRun)
            .await
            .expect("set dry_run mode");
        let dry_run_fw = invoke_desktop_direct_with_call(
            &runtime,
            "focus_window",
            json!({"window_id": "0x7777"}),
            Some("c-fw-dry-run"),
        )
        .await
        .expect("focus_window dry_run");
        assert_eq!(dry_run_fw["ok"], true, "{dry_run_fw}");
        assert_eq!(dry_run_fw["executed"], 0, "{dry_run_fw}");
        assert_eq!(dry_run_fw["state"], "planned", "{dry_run_fw}");
        assert!(
            runtime.telemetry().first_action_ms_since(started_ms).is_none(),
            "dry_run ok=true executed=0 must NOT anchor first_action_ms"
        );
        assert!(runtime.telemetry().first_verified_effect_ms_since(started_ms).is_none());
        control_for_mode
            .set_execution_mode(default_exec_mode)
            .await
            .expect("restore execution mode");

        // 3. Real IPC `focus_window` on `"0x6666"` executes (`executed=1`) with `effect="unverifiable"`
        // because foreground remains `"0x5555"`: MUST record `first_action_ms` and leave
        // `first_verified_effect_ms` None.
        let unconfirmed = invoke_desktop_direct_with_call(
            &runtime,
            "focus_window",
            json!({"window_id": "0x6666"}),
            Some("c-fw-unconf"),
        )
        .await
        .expect("focus_window unconfirmed");
        assert_eq!(unconfirmed["executed"], 1, "{unconfirmed}");
        assert_eq!(unconfirmed["effect"], "unverifiable", "{unconfirmed}");
        let action_ms = runtime
            .telemetry()
            .first_action_ms_since(started_ms)
            .expect("mutating Direct action must anchor first_action_ms");
        assert!(
            runtime.telemetry().first_verified_effect_ms_since(started_ms).is_none(),
            "unverifiable Direct action must NOT anchor first_verified_effect_ms"
        );

        // 4. Real IPC `focus_window` switching to `"0x7777"` executes (`executed=1`) and confirms
        // foreground match (`effect="confirmed"`) -> anchors verified >= action.
        let confirmed = invoke_desktop_direct_with_call(
            &runtime,
            "focus_window",
            json!({"window_id": "0x7777"}),
            Some("c-fw-conf"),
        )
        .await
        .expect("focus_window confirmed");
        assert_eq!(confirmed["ok"], true, "{confirmed}");
        assert_eq!(confirmed["executed"], 1, "{confirmed}");
        assert_eq!(confirmed["effect"], "confirmed", "{confirmed}");
        let verified_ms = runtime
            .telemetry()
            .first_verified_effect_ms_since(started_ms)
            .expect("confirmed Direct action must anchor first_verified_effect_ms");
        assert!(verified_ms >= action_ms);

        ipc_handle.abort();
    }

    #[tokio::test]
    async fn wave_a_r2_a08_real_script_and_layout_entrypoints_classify_side_effects_honestly() {
        use cua_brain::skydive::{
            HitRole, SurfaceLayoutKind, SurfaceManageRequest, SurfaceRotation,
            SurfaceToolController as _, TileId,
        };
        use kiki_dive_runtime::daemon::{ActionDeliveryStatus, ActionRetrySafety};
        use crate::surfaces::plan::{LayoutScriptConfig, ScriptSourceConfig};
        use crate::surfaces::router::{RegisteredSurface, SurfaceRouter, SurfaceRouterConfig};
        use crate::surfaces::script::ScriptSource;
        use crate::surfaces::{ControlSurface as _, SurfaceAction, TileSource as _};

        let tmp = tempfile::tempdir().expect("tempdir");
        let tracker = OperatorActionDeliveryTracker::new();

        // 1. Non-existent `action_cmd` binary -> real `ScriptSource` returns
        //    `script_spawn_failed`, marker counter == 0, classified NotDelivered + Safe!
        let missing_bin = tmp.path().join("definitely_nonexistent_kiki_script_bin_9999");
        let marker_spawn = tmp.path().join("spawn_side_effect.txt");
        let src_spawn = ScriptSource::spawn(
            "S1",
            "script:spawn_test",
            Some("SpawnTest".to_owned()),
            SurfaceRotation::Deg0,
            ScriptSourceConfig {
                capture_cmd: missing_bin.to_string_lossy().to_string(),
                capture_args: Vec::new(),
                action_cmd: Some(missing_bin.to_string_lossy().to_string()),
                action_args: Vec::new(),
                interval_ms: Some(60_000),
                timeout_ms: Some(1_000),
            },
            Some(60_000),
            false,
        )
        .expect("spawn script source");
        let spawn_err = src_spawn
            .control()
            .expect("writable script control")
            .execute(
                SurfaceAction::Tap {
                    x: 10,
                    y: 10,
                    button: "left".to_owned(),
                    count: 1,
                },
                None,
                (100, 100),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect_err("nonexistent binary must fail with script_spawn_failed");
        assert_eq!(spawn_err.code, "script_spawn_failed");
        assert!(
            !marker_spawn.exists(),
            "nonexistent binary must produce 0 side effects"
        );
        tracker.record_surface_input_result(
            "call-real-spawn",
            "script:spawn_test",
            &Err((spawn_err.code.clone(), spawn_err.message.clone())),
        );
        src_spawn.shutdown().await;

        // 2. Real `action_cmd` writes side-effect marker file THEN outputs invalid JSON ->
        //    `script_invalid_json`, marker count == 1, classified DeliveryUncertain + Unsafe!
        let marker_bad_json = tmp.path().join("bad_json_side_effect.txt");
        let py_bad_json = format!(
            "import pathlib; p=pathlib.Path(r'{}'); p.write_text('ran'); print('NOT_JSON{{')",
            marker_bad_json.display()
        );
        let src_bad_json = ScriptSource::spawn(
            "S2",
            "script:bad_json",
            Some("BadJson".to_owned()),
            SurfaceRotation::Deg0,
            ScriptSourceConfig {
                capture_cmd: "python".to_owned(),
                capture_args: vec!["-c".to_owned(), "pass".to_owned()],
                action_cmd: Some("python".to_owned()),
                action_args: vec!["-c".to_owned(), py_bad_json],
                interval_ms: Some(60_000),
                timeout_ms: Some(5_000),
            },
            Some(60_000),
            false,
        )
        .expect("spawn bad_json source");
        let bad_json_err = src_bad_json
            .control()
            .expect("writable control")
            .execute(
                SurfaceAction::Tap {
                    x: 10,
                    y: 10,
                    button: "left".to_owned(),
                    count: 1,
                },
                None,
                (100, 100),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .expect_err("bad JSON stdout after side effect must fail with script_invalid_json");
        assert_eq!(bad_json_err.code, "script_invalid_json");
        assert_eq!(
            std::fs::read_to_string(&marker_bad_json).expect("read bad_json marker"),
            "ran",
            "side effect genuinely happened before invalid JSON failure"
        );
        tracker.record_surface_input_result(
            "call-real-bad-json",
            "script:bad_json",
            &Err((bad_json_err.code.clone(), bad_json_err.message.clone())),
        );
        src_bad_json.shutdown().await;

        // 3. Real `layout_script` writes side-effect marker file THEN outputs invalid custom rect ->
        //    `SurfaceRouter::manage("layout")` returns `layout_script_invalid_layout` (NOT
        //    pre-dispatch `invalid_layout`), marker count == 1, classified DeliveryUncertain + Unsafe!
        let marker_layout = tmp.path().join("layout_side_effect.txt");
        let init_flag = tmp.path().join("layout_init_done.txt");
        let py_bad_layout = format!(
            "import json, pathlib; f=pathlib.Path(r'{}'); m=pathlib.Path(r'{}'); \
             (f.write_text('1'), print(json.dumps({{'tiles':[{{'id':'T1','rect_px':{{'x':0,'y':0,'w':640,'h':720}}}}]}}))) if not f.exists() \
             else (m.write_text('ran'), print(json.dumps({{'tiles':[{{'id':'T1','rect_px':{{'x':0,'y':0,'w':1281,'h':721}}}}]}})))",
            init_flag.display(),
            marker_layout.display()
        );
        let tile_src = Arc::new(
            ScriptSource::spawn(
                "T1",
                "script:layout_tile",
                Some("T1".to_owned()),
                SurfaceRotation::Deg0,
                ScriptSourceConfig {
                    capture_cmd: missing_bin.to_string_lossy().to_string(),
                    capture_args: Vec::new(),
                    action_cmd: None,
                    action_args: Vec::new(),
                    interval_ms: Some(60_000),
                    timeout_ms: Some(1_000),
                },
                Some(60_000),
                true,
            )
            .expect("spawn tile source"),
        );
        let rx = tile_src.latest();
        let router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (1281, 721),
                layout: SurfaceLayoutKind::Single,
                main_tile: Some(TileId::new("T1")),
                split_ratio: None,
                border_px: 2,
                header_px: 24,
                layout_script: Some(LayoutScriptConfig {
                    command: "python".to_owned(),
                    args: vec!["-c".to_owned(), py_bad_layout],
                    timeout_ms: Some(5_000),
                }),
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("T1"),
                label: "T1".to_owned(),
                role: HitRole::ReadOnly,
                rotation: SurfaceRotation::Deg0,
                stale_after: Some(std::time::Duration::from_secs(10)),
                custom_rect: None,
                z: 0,
                header_px: None,
                surface: Arc::clone(&tile_src) as Arc<dyn crate::surfaces::ControlSurface>,
                rx,
            }],
            None,
            tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("build SurfaceRouter");
        let status = router
            .manage(SurfaceManageRequest {
                op: "status".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("status");
        let rev = status["rev"].as_u64().expect("rev");
        let layout_err = router
            .manage(SurfaceManageRequest {
                op: "layout".to_owned(),
                tile: None,
                layout: Some("custom".to_owned()),
                region: None,
                rev: Some(rev),
                page: None,
            })
            .await
            .expect_err("post-script invalid rect must fail with layout_script_invalid_layout");
        assert_eq!(layout_err.0, "layout_script_invalid_layout");
        assert_eq!(
            std::fs::read_to_string(&marker_layout).expect("read layout marker"),
            "ran",
            "layout_script side effect genuinely ran before layout validation failed"
        );
        tracker.record_surface_input_result(
            "call-real-layout-script-invalid",
            "mosaic",
            &Err(layout_err),
        );
        tile_src.shutdown().await;

        let records = tracker.records();
        assert_eq!(records.len(), 3);
        // 1: spawn failed -> NotDelivered + Safe
        assert_eq!(records[0].delivery, ActionDeliveryStatus::NotDelivered);
        assert_eq!(records[0].retry, ActionRetrySafety::Safe);
        // 2: deterministic bad JSON failure -> NotDelivered + Safe (only genuine unknown delivery is DeliveryUncertain)
        assert_eq!(records[1].delivery, ActionDeliveryStatus::NotDelivered);
        assert_eq!(records[1].retry, ActionRetrySafety::Safe);
        // 3: deterministic layout_script_invalid_layout -> NotDelivered + Safe
        assert_eq!(records[2].delivery, ActionDeliveryStatus::NotDelivered);
        assert_eq!(records[2].retry, ActionRetrySafety::Safe);
    }

    #[test]
    fn wave_a_surface_input_error_codes_classify_pre_vs_post_dispatch_honestly() {
        use kiki_dive_runtime::daemon::{ActionDeliveryStatus, ActionRetrySafety};

        let tracker = OperatorActionDeliveryTracker::new();
        for code in [
            "invalid_layout",
            "spawn_failed",
            "script_spawn_failed",
            "execution_failed",
            "stdin_failed",
            "io_failed",
            "script_stdin_failed",
            "script_io_failed",
            "script_cancelled",
            "script_timeout",
            "layout_script_failed",
            "layout_script_invalid_layout",
            "script_action_failed",
            "script_invalid_json",
            "release_failed",
            "timeout",
            "cancelled",
            "unrecognized_deterministic_failure",
        ] {
            tracker.record_surface_input_result(
                &format!("call-{code}"),
                "phone:demo",
                &Err((code.to_owned(), "deterministic failure".to_owned())),
            );
        }
        for code in [
            "unknown_delivery",
            "delivery_unknown",
            "clipboard_paste_unacked",
            "clipboard_ack_unconfirmed",
            "release_unconfirmed",
        ] {
            tracker.record_surface_input_result(
                &format!("call-{code}"),
                "phone:demo",
                &Err((code.to_owned(), "genuinely unknown delivery".to_owned())),
            );
        }

        for code in [
            "resource_busy",
            "emergency_stop_latched",
            "epoch_revoked",
            "human_takeover_active",
        ] {
            tracker.record_surface_input_result(
                &format!("call-{code}"),
                "phone:demo",
                &Err((code.to_owned(), "pre-dispatch stop error".to_owned())),
            );
        }

        let records = tracker.records();
        assert_eq!(records.len(), 27);
        for rec in &records[0..18] {
            assert_eq!(
                rec.delivery,
                ActionDeliveryStatus::NotDelivered,
                "deterministic error {} must be NotDelivered",
                rec.call_id
            );
            assert_eq!(
                rec.retry,
                ActionRetrySafety::Safe,
                "deterministic error {} must be Safe to retry",
                rec.call_id
            );
            assert_eq!(rec.next, None);
        }
        for rec in &records[18..23] {
            assert_eq!(
                rec.delivery,
                ActionDeliveryStatus::DeliveryUncertain,
                "unknown-delivery error {} must be DeliveryUncertain",
                rec.call_id
            );
            assert_eq!(
                rec.retry,
                ActionRetrySafety::Unsafe,
                "unknown-delivery error {} must be Unsafe",
                rec.call_id
            );
            assert_eq!(rec.next.as_deref(), Some("read_only_verify_before_retry"));
        }
        for rec in &records[23..27] {
            assert_eq!(
                rec.delivery,
                ActionDeliveryStatus::NotDelivered,
                "pre-dispatch stop error {} must be NotDelivered",
                rec.call_id
            );
            assert_eq!(
                rec.retry,
                ActionRetrySafety::Unsafe,
                "pre-dispatch stop error {} must be Unsafe",
                rec.call_id
            );
            assert_eq!(rec.next.as_deref(), Some("stop_and_inspect"));
        }

        // Verify record_desktop_batch: Interrupted -> NotDelivered, InFlightUnknown -> DeliveryUncertain.
        let batch_tracker = OperatorActionDeliveryTracker::new();
        let receipt = divekit_contract::BatchReceipt {
            source_observation_id: 1,
            items: vec![
                divekit_contract::StepReceipt {
                    index: 0,
                    outcome: StepOutcome::Interrupted,
                    receipt: None,
                    code: None,
                    detail: Some("interrupted".to_owned()),
                },
                divekit_contract::StepReceipt {
                    index: 1,
                    outcome: StepOutcome::InFlightUnknown,
                    receipt: None,
                    code: None,
                    detail: Some("in_flight_unknown".to_owned()),
                },
            ],
            held: Default::default(),
            cleanup: Default::default(),
        };
        batch_tracker.record_desktop_batch("call-batch", "local:desktop", &receipt);
        let brecs = batch_tracker.records();
        assert_eq!(brecs[0].delivery, ActionDeliveryStatus::NotDelivered);
        assert_eq!(brecs[1].delivery, ActionDeliveryStatus::DeliveryUncertain);
    }

    #[tokio::test]
    async fn r4_07_mcp_read_only_scope_strips_and_rejects_mutating_mcp_tools() {
        use cua_targets::{TargetError, TargetToolDescriptor, TargetToolRunner};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DummyMcpRunner {
            read_calls: Arc<AtomicUsize>,
            write_calls: Arc<AtomicUsize>,
        }

        impl TargetToolRunner for DummyMcpRunner {
            fn descriptors(&self) -> Vec<TargetToolDescriptor> {
                vec![
                    TargetToolDescriptor {
                        name: "mcp__demo__read_item".to_owned(),
                        description: "Read-only MCP query".to_owned(),
                        parameters: json!({"type": "object", "properties": {}}),
                        read_only: true,
                        target_kind: cua_targets::TargetKind::ExternalMcp,
                    },
                    TargetToolDescriptor {
                        name: "mcp__demo__delete_item".to_owned(),
                        description: "Mutating MCP delete".to_owned(),
                        parameters: json!({"type": "object", "properties": {}}),
                        read_only: false,
                        target_kind: cua_targets::TargetKind::ExternalMcp,
                    },
                ]
            }

            fn invoke<'a>(
                &'a self,
                name: &'a str,
                _args: Value,
                _cancel: CancellationToken,
            ) -> BoxFuture<'a, Result<Value, TargetError>> {
                let read_calls = Arc::clone(&self.read_calls);
                let write_calls = Arc::clone(&self.write_calls);
                let name = name.to_owned();
                Box::pin(async move {
                    if name == "mcp__demo__read_item" {
                        read_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"ok": true, "mode": "read"}))
                    } else {
                        write_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(json!({"ok": true, "mode": "write"}))
                    }
                })
            }
        }

        let read_calls = Arc::new(AtomicUsize::new(0));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let raw_runner: Arc<dyn TargetToolRunner> = Arc::new(DummyMcpRunner {
            read_calls: Arc::clone(&read_calls),
            write_calls: Arc::clone(&write_calls),
        });

        // 1. With `mcp_read_only: true` (as set by OperatorMode::ReadOnly), pass the raw
        //    `MountTargetScope` straight into the real production `mount_mcp_runner_with_scope`
        //    entrypoint (NEVER hand-computing `observe_only || mcp_read_only` in the test!):
        //    mutating MCP tool MUST be stripped from the frozen catalog AND rejected if invoked.
        let ro_scope = MountTargetScope {
            observe_only: false,
            mcp_read_only: true,
            ..MountTargetScope::default()
        };
        let mut cat_ro = DiveToolCatalog::new();
        let wrapped_ro = mount_mcp_runner_with_scope(
            &mut cat_ro,
            Arc::clone(&raw_runner),
            Some(&ro_scope),
            host_target_channels(),
        )
        .expect("mount read-only MCP runner via production entrypoint");
        let view_ro = cat_ro.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: BTreeSet::new(),
            user_grants: BTreeSet::new(),
            is_root_session: true,
        });
        let visible_ro = view_ro.names();
        assert!(visible_ro.contains(&"mcp__demo__read_item".to_owned()));
        assert!(
            !visible_ro.contains(&"mcp__demo__delete_item".to_owned()),
            "mutating MCP tool must be stripped under mcp_read_only: {visible_ro:?}"
        );

        let inv_ro = HostInvocationConfig::new("s-ro", "t-ro", ExecutionEpoch(1)).scope(
            ToolChannel::Zenpi,
            "seg-1",
            "call-ro-1",
            true,
            CancellationToken::new(),
        );
        view_ro
            .invoke("mcp__demo__read_item", &inv_ro, json!({}))
            .await
            .expect("read-only MCP tool must remain callable");
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        let direct_err = wrapped_ro
            .invoke("mcp__demo__delete_item", json!({}), CancellationToken::new())
            .await
            .expect_err("mutating MCP tool must be rejected even on direct runner call");
        assert!(matches!(direct_err, TargetError::ViewOnly { .. }));
        assert_eq!(
            write_calls.load(Ordering::SeqCst),
            0,
            "mutating MCP handler must receive 0 calls under mcp_read_only"
        );

        // 2. Symmetric positive case through the same production entrypoint with `mcp_read_only: false`.
        let rw_scope = MountTargetScope {
            observe_only: false,
            mcp_read_only: false,
            ..MountTargetScope::default()
        };
        let mut cat_rw = DiveToolCatalog::new();
        let _wrapped_rw = mount_mcp_runner_with_scope(
            &mut cat_rw,
            raw_runner,
            Some(&rw_scope),
            host_target_channels(),
        )
        .expect("mount read-write MCP runner via production entrypoint");
        let view_rw = cat_rw.freeze_view(&ViewFilter {
            channel: ToolChannel::Zenpi,
            device_capabilities: BTreeSet::new(),
            user_grants: BTreeSet::new(),
            is_root_session: true,
        });
        let inv_rw = HostInvocationConfig::new("s-rw", "t-rw", ExecutionEpoch(1)).scope(
            ToolChannel::Zenpi,
            "seg-1",
            "call-rw-1",
            true,
            CancellationToken::new(),
        );
        view_rw
            .invoke("mcp__demo__delete_item", &inv_rw, json!({}))
            .await
            .expect("mutating MCP tool must succeed when mcp_read_only=false");
        assert_eq!(write_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn x01_bound_ax_summary_truncation_marks_ax_complete_false_for_absent_check() {
        use crate::operator::evidence::{evaluate_check_on_sample, HostObservationSample};
        use kiki_dive_runtime::daemon::{CriterionCheck, VerificationResult};

        let make_ax = |include_danger: bool| {
            let mut nodes = vec![AxNodeSummary {
                node_ref: "btn-save".to_owned(),
                role: "Button".to_owned(),
                label: Some("Save".to_owned()),
                value: None,
                bounds: None,
                states: vec!["enabled".to_owned()],
                is_password: false,
            }];
            if include_danger {
                nodes.push(AxNodeSummary {
                    node_ref: "btn-danger".to_owned(),
                    role: "Button".to_owned(),
                    label: Some("DangerModal".to_owned()),
                    value: None,
                    bounds: None,
                    states: vec!["enabled".to_owned()],
                    is_password: false,
                });
            }
            AxSummary {
                status: AxStatus::Ok,
                window_id: Some("0x5555".to_owned()),
                window_title: Some("App".to_owned()),
                sampled_at_ms: 1_700_000_000_000,
                detail: None,
                nodes,
            }
        };

        let check_absent = CriterionCheck::AxPresent {
            window_title: "App".to_owned(),
            role: "Button".to_owned(),
            label: "DangerModal".to_owned(),
            exists: false,
        };

        let make_meta = |ax: AxSummary| {
            let bounds = Rect {
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
            };
            ObservationMeta {
                observation_id: 42,
                session_id: "sess-x01".into(),
                generation_id: 1,
                execution_epoch: ExecutionEpoch(1),
                scene_revision: 1,
                monitor_id: None,
                topology_hash: 0,
                geometry: ViewGeometry {
                    source_bounds: bounds,
                    roi: bounds,
                    image_width: 1280,
                    image_height: 720,
                    content_rect: None,
                },
                format: ImageFormat::Png,
                monitors: Vec::new(),
                active_window: Some(divekit_contract::WindowInfo {
                    id: "0x5555".to_owned(),
                    title: "App".to_owned(),
                    app: Some("app.exe".to_owned()),
                    editable: Some(false),
                    bounds: Some(bounds),
                }),
                pointer: None,
                source_digest: None,
                same_frame_zoom_available: true,
                derived_from_source: false,
                accessibility: Some(ax),
                sampled_pixel_hash: None,
            }
        };

        // 1. Truncated by max_nodes=1 -> `DangerModal` dropped, `ax.detail` marks truncation,
        //    `ax_complete` becomes false, and `ax_present(exists:false)` MUST return Unknown (not Matched!).
        let mut ax_trunc = make_ax(true);
        bound_ax_summary_for_budget(
            &mut ax_trunc,
            EffectiveA11yConfig {
                max_nodes: 1,
                max_depth: 4,
                text_cap_chars: 120,
                timeout_ms: 200,
            },
        );
        assert_eq!(ax_trunc.nodes.len(), 1);
        assert!(
            ax_trunc
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("truncated_by_budget")),
            "X-01: client-side truncation must annotate ax.detail, got {:?}",
            ax_trunc.detail
        );
        let sample_trunc = HostObservationSample::from_observation_meta(
            &make_meta(ax_trunc),
            "local:desktop".to_owned(),
            None,
            None,
            Some(120),
            None,
            None,
        );
        assert!(!sample_trunc.ax_complete);
        let (verdict_trunc, detail_trunc) = evaluate_check_on_sample(&check_absent, &sample_trunc);
        assert_eq!(
            verdict_trunc,
            VerificationResult::Unknown,
            "truncated AX tree must never fabricate Matched for exists=false"
        );
        assert!(
            detail_trunc.contains("ax_tree_incomplete"),
            "expected incomplete AX tree reason, got {detail_trunc}"
        );

        // 2. Untruncated with DangerModal still present -> Mismatch.
        let mut ax_full = make_ax(true);
        bound_ax_summary_for_budget(
            &mut ax_full,
            EffectiveA11yConfig {
                max_nodes: 8,
                max_depth: 4,
                text_cap_chars: 120,
                timeout_ms: 200,
            },
        );
        let sample_full = HostObservationSample::from_observation_meta(
            &make_meta(ax_full),
            "local:desktop".to_owned(),
            None,
            None,
            Some(120),
            None,
            None,
        );
        assert!(sample_full.ax_complete);
        let (verdict_full, _) = evaluate_check_on_sample(&check_absent, &sample_full);
        assert_eq!(verdict_full, VerificationResult::Mismatch);

        // 3. Untruncated with DangerModal genuinely gone -> Matched.
        let mut ax_gone = make_ax(false);
        bound_ax_summary_for_budget(
            &mut ax_gone,
            EffectiveA11yConfig {
                max_nodes: 8,
                max_depth: 4,
                text_cap_chars: 120,
                timeout_ms: 200,
            },
        );
        let sample_gone = HostObservationSample::from_observation_meta(
            &make_meta(ax_gone),
            "local:desktop".to_owned(),
            None,
            None,
            Some(120),
            None,
            None,
        );
        assert!(sample_gone.ax_complete);
        let (verdict_gone, _) = evaluate_check_on_sample(&check_absent, &sample_gone);
        assert_eq!(verdict_gone, VerificationResult::Matched);
    }

    #[test]
    fn split_catalog_device_runtime_snapshot_projects_consistently_across_device_report_and_capability_report() {
        use divekit_devices::{
            CapabilityState, ConnectionPhase, ConnectionState, ControlHolder, ControlState,
            DeviceKind, SnapshotFreshness, SnapshotResponse, TargetEndpoint, TargetOrigin,
            TargetPresence, TargetRecord,
        };
        use cua_targets::{DeviceReadiness, SavedDevice, TargetKind};
        use kiki_dive_runtime::config::{TargetDeviceConfig, TargetDeviceKind, TargetsSettings};

        let make_rec = |key: &str,
                        kind: DeviceKind,
                        presence: TargetPresence,
                        phase: ConnectionPhase,
                        usable: &[&str],
                        holder: ControlHolder,
                        endpoint: Option<(&str, &str)>| TargetRecord {
            key: key.to_owned(),
            aliases: Vec::new(),
            kind,
            label: format!("Label {key}"),
            origin: TargetOrigin::Saved,
            saved: true,
            endpoints: endpoint
                .map(|(ek, addr)| TargetEndpoint {
                    kind: ek.to_owned(),
                    address: addr.to_owned(),
                    ssh_host: None,
                    route_id: None,
                })
                .into_iter()
                .collect(),
            presence,
            connection: ConnectionState {
                phase,
                generation: 1,
                live_ref: None,
                transport: Some("native".to_owned()),
                reason: None,
            },
            caps: CapabilityState {
                supported: usable.iter().map(|s| (*s).to_owned()).collect(),
                usable: usable.iter().map(|s| (*s).to_owned()).collect(),
                blocked_by: Default::default(),
            },
            last_verified_at_ms: Some(1),
            stale_since_ms: None,
            geometry: None,
            input_domains: Vec::new(),
            control: ControlState {
                holder,
                ..ControlState::default()
            },
            revision: 1,
        };

        let snap = SnapshotResponse {
            runtime_instance: Uuid::new_v4(),
            rev: 7,
            selected: None,
            records: vec![
                make_rec(
                    "phone:192.168.1.50:5555",
                    DeviceKind::AndroidPhone,
                    TargetPresence::Online,
                    ConnectionPhase::Ready,
                    &["observe", "act"],
                    ControlHolder::default(),
                    Some(("adb", "192.168.1.50:5555")),
                ),
                make_rec(
                    "uu-device:pc-takeover",
                    DeviceKind::UuRemote,
                    TargetPresence::Online,
                    ConnectionPhase::Ready,
                    &["observe", "act"],
                    ControlHolder::Human,
                    Some(("uuyc", "pc-takeover")),
                ),
                make_rec(
                    "pve:lab:103",
                    DeviceKind::PveVm,
                    TargetPresence::Offline,
                    ConnectionPhase::Stopped,
                    &[],
                    ControlHolder::default(),
                    Some(("pve", "pve:lab:103")),
                ),
            ],
            freshness: SnapshotFreshness::Fresh,
            emergency_latched: false,
            emergency_epoch: 0,
            adapter_errors: Default::default(),
        };

        let mut settings = TargetsSettings::default();
        settings.devices.insert(
            "my-phone".to_owned(),
            TargetDeviceConfig {
                kind: TargetDeviceKind::Android,
                label: "My Phone".to_owned(),
                serial: Some("192.168.1.50:5555".to_owned()),
                provider: Some("adb".to_owned()),
                resource_id: None,
                credential_ref: None,
            },
        );
        settings.devices.insert(
            "office-pc".to_owned(),
            TargetDeviceConfig {
                kind: TargetDeviceKind::Remote,
                label: "Office PC".to_owned(),
                serial: None,
                provider: Some("uu-remote".to_owned()),
                resource_id: Some("pc-takeover".to_owned()),
                credential_ref: None,
            },
        );
        settings.devices.insert(
            "lab-vm".to_owned(),
            TargetDeviceConfig {
                kind: TargetDeviceKind::Remote,
                label: "Lab VM".to_owned(),
                serial: None,
                provider: Some("pve".to_owned()),
                resource_id: Some("pve:lab:103".to_owned()),
                credential_ref: None,
            },
        );
        settings.devices.insert(
            "seat-1".to_owned(),
            TargetDeviceConfig {
                kind: TargetDeviceKind::Isolated,
                label: "Isolated".to_owned(),
                serial: None,
                provider: None,
                resource_id: None,
                credential_ref: None,
            },
        );

        let saved_list: Vec<SavedDevice> = settings
            .devices
            .iter()
            .map(|(id, dev)| SavedDevice {
                id: id.clone(),
                kind: match dev.kind {
                    TargetDeviceKind::Android => TargetKind::AndroidPhone,
                    TargetDeviceKind::Remote => TargetKind::RemoteDesktop,
                    TargetDeviceKind::Isolated => TargetKind::IsolatedSeat,
                },
                label: dev.label.clone(),
                address: dev
                    .resource_id
                    .clone()
                    .or_else(|| dev.serial.clone())
                    .map(|a| a.trim().to_owned())
                    .filter(|a| !a.is_empty()),
            })
            .collect();

        let direct_reports = cua_targets::device_reports_from_snapshot(&saved_list, &snap, &[]);
        let survey = crate::capability_report::device_reports_from_snapshot(&settings, &snap, &[]);

        // Single source of truth: device_report and capability_report MUST match field-for-field.
        assert_eq!(direct_reports, survey.devices);

        let by_id = |id: &str| {
            survey
                .devices
                .iter()
                .find(|d| d.id == id)
                .unwrap_or_else(|| panic!("missing device report {id}"))
        };
        let phone = by_id("my-phone");
        assert_eq!(phone.readiness, DeviceReadiness::Ready);
        assert!(phone.saved && phone.wireless);
        assert!(phone.capabilities.input && phone.capabilities.observe);

        let office = by_id("office-pc");
        assert_eq!(office.readiness, DeviceReadiness::NeedsPerson);
        assert!(!office.capabilities.input);
        assert!(office.capabilities.observe);

        let lab = by_id("lab-vm");
        assert_eq!(lab.readiness, DeviceReadiness::Offline);
        assert!(!lab.capabilities.input && !lab.capabilities.observe);

        let seat = by_id("seat-1");
        assert_eq!(seat.readiness, DeviceReadiness::Unsupported);
    }

    #[tokio::test]
    async fn split_catalog_phone_adapter_writes_only_through_phone_runtime_bridge_without_direct_adb() {
        use cua_targets::{
            AndroidDeviceRecord, AndroidPhoneAdapter, PHONE_DEVICES_TOOL, PHONE_TAP_TOOL,
            PhoneActionReceipt, PhoneRuntimeBridge, PhoneScreenshot, TargetDeviceState,
            TargetToolRunner,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct RecordingBridge {
            list_calls: AtomicUsize,
            tap_calls: AtomicUsize,
        }

        impl PhoneRuntimeBridge for RecordingBridge {
            fn discover_devices<'a>(
                &'a self,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<Vec<AndroidDeviceRecord>, TargetError>> {
                self.list_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(vec![AndroidDeviceRecord {
                        serial: "SER-BRIDGE-01".to_owned(),
                        raw_state: "device".to_owned(),
                        state: TargetDeviceState::OnlineObserved,
                        product: Some("pixel".to_owned()),
                        model: Some("Pixel_9".to_owned()),
                        device: Some("tokay".to_owned()),
                        transport_id: Some("1".to_owned()),
                        screen_on: Some(true),
                        awake: Some(true),
                    }])
                })
            }

            fn screenshot_png<'a>(
                &'a self,
                _serial: &'a str,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<PhoneScreenshot, TargetError>> {
                Box::pin(async { Err(TargetError::Protocol("unused".to_owned())) })
            }

            fn tap<'a>(
                &'a self,
                _serial: &'a str,
                _x: u32,
                _y: u32,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                self.tap_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(PhoneActionReceipt::confirmed()) })
            }

            fn swipe<'a>(
                &'a self,
                _serial: &'a str,
                _x1: u32,
                _y1: u32,
                _x2: u32,
                _y2: u32,
                _duration_ms: u32,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                Box::pin(async { Err(TargetError::Protocol("unused".to_owned())) })
            }

            fn text<'a>(
                &'a self,
                _serial: &'a str,
                _text: &'a str,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                Box::pin(async { Err(TargetError::Protocol("unused".to_owned())) })
            }

            fn keyevent<'a>(
                &'a self,
                _serial: &'a str,
                _keycode: &'a str,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, Result<PhoneActionReceipt, TargetError>> {
                Box::pin(async { Err(TargetError::Protocol("unused".to_owned())) })
            }
        }

        let bridge = Arc::new(RecordingBridge {
            list_calls: AtomicUsize::new(0),
            tap_calls: AtomicUsize::new(0),
        });
        let adapter = AndroidPhoneAdapter::from_runtime_bridge(bridge.clone());

        let devs = adapter
            .invoke(PHONE_DEVICES_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("list via bridge");
        assert_eq!(devs["devices"][0]["id"], "android:SER-BRIDGE-01");
        assert_eq!(devs["devices"][0]["resource_id"], "SER-BRIDGE-01");
        assert_eq!(bridge.list_calls.load(Ordering::SeqCst), 1);

        let tap = adapter
            .invoke(
                PHONE_TAP_TOOL,
                json!({ "serial": "SER-BRIDGE-01", "x": 120, "y": 240 }),
                CancellationToken::new(),
            )
            .await
            .expect("tap via bridge");
        assert_eq!(tap["ok"], true);
        assert_eq!(bridge.tap_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn split_catalog_remote_native_disconnect_and_takeover_fail_closed_without_v1_or_local_fallback() {
        use axum::{Json, Router, routing::{get, post}};
        use divekit_devices::{
            AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome, CapabilityState,
            ConnectionPhase, ConnectionState, ControlHolder, ControlState, CoordinateMode,
            DeviceAdapter, DeviceError, DeviceKind, DeviceRuntime, FrameEncoding, FrameTransform,
            ObserveOptions, TargetGeometry, TargetOrigin, TargetPresence, TargetRecord, WriteFence,
            canonical_domains_for_target,
        };
        use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

        // 0 = online, 1 = human takeover, 2 = offline
        let native_mode = Arc::new(AtomicU8::new(0));
        let native_hits = Arc::new(AtomicUsize::new(0));
        let native_steps: Arc<std::sync::Mutex<Vec<divekit_devices::ActionStep>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        struct SwitchableNativeRemote {
            key: String,
            mode: Arc<AtomicU8>,
            hits: Arc<AtomicUsize>,
            recorded_steps: Arc<std::sync::Mutex<Vec<divekit_devices::ActionStep>>>,
        }

        impl DeviceAdapter for SwitchableNativeRemote {
            fn adapter_id(&self) -> &'static str {
                "split_catalog_native_remote"
            }

            fn owns_target(&self, target_key: &str) -> bool {
                target_key == self.key
            }

            fn discover_targets(
                &self,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
                let key = self.key.clone();
                let mode = self.mode.load(Ordering::SeqCst);
                Box::pin(async move {
                    let (presence, phase, holder, usable) = match mode {
                        1 => (
                            TargetPresence::Online,
                            ConnectionPhase::Ready,
                            ControlHolder::Human,
                            vec!["observe".to_owned()],
                        ),
                        2 => (
                            TargetPresence::Offline,
                            ConnectionPhase::Lost,
                            ControlHolder::default(),
                            Vec::new(),
                        ),
                        _ => (
                            TargetPresence::Online,
                            ConnectionPhase::Ready,
                            ControlHolder::default(),
                            vec!["observe".to_owned(), "act".to_owned()],
                        ),
                    };
                    Ok(vec![TargetRecord {
                        input_domains: canonical_domains_for_target(&key),
                        key,
                        aliases: vec!["lab-alias-103".to_owned()],
                        kind: DeviceKind::PveVm,
                        label: "Native Lab VM".to_owned(),
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence,
                        connection: ConnectionState {
                            phase,
                            generation: 1,
                            live_ref: Some("native-live".to_owned()),
                            transport: Some("rfb".to_owned()),
                            reason: (mode == 2).then(|| "connection dropped".to_owned()),
                        },
                        caps: CapabilityState {
                            supported: vec!["observe".into(), "act".into()],
                            usable,
                            blocked_by: Default::default(),
                        },
                        last_verified_at_ms: Some(divekit_contract::now_unix_ms()),
                        stale_since_ms: None,
                        geometry: Some(TargetGeometry {
                            rev: 1,
                            source_px: (1280, 720),
                            logical_px: (1280, 720),
                            origin_px: (0, 0),
                            crop: None,
                            content_rect: divekit_contract::Rect {
                                x: 0,
                                y: 0,
                                width: 1280,
                                height: 720,
                            },
                            rotation: 0,
                            dpi: 96.0,
                            display_id: None,
                        }),
                        control: ControlState {
                            holder,
                            ..ControlState::default()
                        },
                        revision: 1,
                    }])
                })
            }

            fn connect(
                &self,
                _target_key: &str,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
                Box::pin(async {
                    Err(DeviceError::UnsupportedCapability {
                        capability: "connect".to_owned(),
                    })
                })
            }

            fn disconnect(
                &self,
                _target_key: &str,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }

            fn observe(
                &self,
                _target_key: &str,
                _options: &ObserveOptions,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
                Box::pin(async {
                    Ok(AdapterObserveOutput {
                        observation_id: 1,
                        source_seq: 1,
                        captured_at_ms: divekit_contract::now_unix_ms(),
                        encoding: FrameEncoding::RgbaRaw,
                        width: 4,
                        height: 4,
                        geometry: TargetGeometry {
                            rev: 1,
                            source_px: (4, 4),
                            logical_px: (4, 4),
                            origin_px: (0, 0),
                            crop: None,
                            content_rect: divekit_contract::Rect {
                                x: 0,
                                y: 0,
                                width: 4,
                                height: 4,
                            },
                            rotation: 0,
                            dpi: 96.0,
                            display_id: None,
                        },
                        bytes: Arc::from(vec![0u8; 4 * 4 * 4].into_boxed_slice()),
                        pointer: None,
                        active_window_title: None,
                        accessibility: Default::default(),
                        crop_applied: None,
                        remote: None,
                    })
                })
            }

            fn execute_steps(
                &self,
                _target_key: &str,
                _geometry: &TargetGeometry,
                _observation_id: u64,
                _frame_transform: Option<&FrameTransform>,
                _write_fence: Option<&WriteFence>,
                _coordinate_mode: CoordinateMode,
                steps: &[divekit_devices::ActionStep],
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'_, AdapterStepOutcome> {
                self.hits.fetch_add(1, Ordering::SeqCst);
                self.recorded_steps
                    .lock()
                    .unwrap()
                    .extend(steps.iter().cloned());
                let n = steps.len();
                Box::pin(async move {
                    AdapterStepOutcome::Executed {
                        completed_steps: n,
                    }
                })
            }

            fn release_all_inputs(&self) -> futures::future::BoxFuture<'_, Result<(), DeviceError>> {
                Box::pin(async { Ok(()) })
            }
        }

        let runtime = DeviceRuntime::new_in_memory();
        runtime.register_adapter(Arc::new(SwitchableNativeRemote {
            key: "pve:lab:103".to_owned(),
            mode: Arc::clone(&native_mode),
            hits: Arc::clone(&native_hits),
            recorded_steps: Arc::clone(&native_steps),
        }));
        runtime.refresh_all(CancellationToken::new()).await;

        // Spin up a real local loopback v1 provider bus server serving a shadow duplicate
        // (both key and alias) AND a genuine v1-only target.
        let v1_act_hits = Arc::new(AtomicUsize::new(0));
        let v1_act_hits_srv = Arc::clone(&v1_act_hits);
        let v1_bodies: Arc<std::sync::Mutex<Vec<Value>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let v1_bodies_srv = Arc::clone(&v1_bodies);
        let app = Router::new()
            .route(
                "/v1/health",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "providerId": "uu-remote-v1",
                        "updatedAtMs": cua_targets::now_unix_ms()
                    }))
                }),
            )
            .route(
                "/v1/targets",
                get(|| async {
                    Json(json!({
                        "ok": true,
                        "targets": [
                            {
                                "id": "pve:lab:103",
                                "label": "Shadow v1 duplicate that must NEVER be hit",
                                "online": true,
                                "state": "active",
                                "capabilities": ["screenshot", "click", "type", "key"]
                            },
                            {
                                "id": "lab-alias-103",
                                "label": "Shadow v1 alias duplicate that must NEVER be hit",
                                "online": true,
                                "state": "active",
                                "capabilities": ["screenshot", "click", "type", "key"]
                            },
                            {
                                "id": "uu:legacy-only-7",
                                "label": "Legacy v1-only Workstation",
                                "online": true,
                                "state": "active",
                                "capabilities": ["screenshot", "click", "type", "key"]
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/v1/act",
                post(move |Json(body): Json<Value>| {
                    let hits = Arc::clone(&v1_act_hits_srv);
                    let bodies = Arc::clone(&v1_bodies_srv);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        bodies.lock().unwrap().push(body.clone());
                        Json(json!({ "ok": true, "targetId": body["targetId"], "executed": 1 }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback v1");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let bus_dir = tempfile::tempdir().expect("v1 bus tempdir");
        let now = cua_targets::now_unix_ms();
        std::fs::write(
            bus_dir.path().join("uu-remote-v1.json"),
            serde_json::to_vec(&json!({
                "protocol": cua_targets::CUA_PROVIDER_PROTOCOL,
                "providerId": "uu-remote-v1",
                "displayName": "Legacy v1",
                "pid": std::process::id(),
                "endpoint": format!("http://{addr}"),
                "authToken": "test-loopback-auth-token-0123456789",
                "startedAtMs": now,
                "updatedAtMs": now,
                "ttlMs": 60_000,
                "capabilities": ["screenshot", "click"],
            }))
            .expect("serialize lease"),
        )
        .expect("write lease");
        let v1_providers = cua_targets::discover_healthy_providers(
            bus_dir.path(),
            Duration::from_secs(2),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(v1_providers.len(), 1, "loopback v1 lease must be discovered healthy");
        let v1_fleet = Arc::new(cua_targets::UuRemoteFleetRunner::new(v1_providers));

        let snap_recs = runtime
            .snapshot(&divekit_devices::CatalogScope::default())
            .records;
        let native_identities = UnifiedRemoteTargetRunner::collect_native_identities(&snap_recs);
        let runner = UnifiedRemoteTargetRunner::hybrid(
            NativeRemoteHandle::InProcess(Arc::clone(&runtime)),
            native_identities,
            v1_fleet,
            None,
            false,
            true,
            None,
        );

        // 1. Native target online -> hits DeviceRuntime with exact click payload, 0 hits on v1.
        let ok = runner
            .invoke(
                cua_targets::REMOTE_ACTION_TOOL,
                json!({ "target_id": "pve:lab:103", "action": "click", "x": 100, "y": 120 }),
                CancellationToken::new(),
            )
            .await
            .expect("native click succeeds");
        assert_eq!(ok["ok"], true);
        assert_eq!(native_hits.load(Ordering::SeqCst), 1);
        assert_eq!(v1_act_hits.load(Ordering::SeqCst), 0);
        assert!(matches!(
            native_steps.lock().unwrap().as_slice(),
            [divekit_devices::ActionStep::Click { x, y, .. }] if (*x - 100.0).abs() < 0.01 && (*y - 120.0).abs() < 0.01
        ));

        // 1b. Misspelled field on the same mounted hybrid runner -> invalid_arguments, 0 extra hits on BOTH receivers.
        let bad_err = runner
            .invoke(
                cua_targets::REMOTE_ACTION_TOOL,
                json!({ "targetId": "uu:legacy-only-7", "action": "click", "x": 50, "y": 60 }),
                CancellationToken::new(),
            )
            .await
            .expect_err("misspelled targetId must fail closed before dispatch");
        assert_eq!(bad_err.code(), "invalid_arguments");
        assert_eq!(native_hits.load(Ordering::SeqCst), 1);
        assert_eq!(v1_act_hits.load(Ordering::SeqCst), 0);

        // 2. Engage real HumanTakeover via REMOTE_TAKEOVER_TOOL -> returns HumanTakeover
        //    (human_takeover_active / 409 semantics), 0 v1 fallback on BOTH key and alias!
        let takeover_res = runner
            .invoke(
                cua_targets::REMOTE_TAKEOVER_TOOL,
                json!({ "target_id": "pve:lab:103", "active": true, "reason": "human_check" }),
                CancellationToken::new(),
            )
            .await
            .expect("remote_takeover must succeed on native target");
        assert_eq!(takeover_res["ok"], true);
        for target_ref in ["pve:lab:103", "lab-alias-103"] {
            let takeover_err = runner
                .invoke(
                    cua_targets::REMOTE_ACTION_TOOL,
                    json!({ "target_id": target_ref, "action": "click", "x": 100, "y": 120 }),
                    CancellationToken::new(),
                )
                .await
                .expect_err("human takeover must fail closed");
            assert_eq!(takeover_err.code(), "human_takeover_active");
            assert!(!takeover_err.allows_local_fallback());
        }
        assert_eq!(v1_act_hits.load(Ordering::SeqCst), 0);

        // 3. Release takeover, then drop native target Offline / Lost -> returns target_offline
        //    on BOTH key and alias, 0 v1 fallback!
        runtime
            .release_takeover("pve:lab:103", divekit_devices::ActorOrigin::Human, None)
            .await
            .expect("release takeover");
        native_mode.store(2, Ordering::SeqCst);
        runtime.refresh_all(CancellationToken::new()).await;
        for target_ref in ["pve:lab:103", "lab-alias-103"] {
            let offline_err = runner
                .invoke(
                    cua_targets::REMOTE_ACTION_TOOL,
                    json!({ "target_id": target_ref, "action": "click", "x": 100, "y": 120 }),
                    CancellationToken::new(),
                )
                .await
                .expect_err("offline native target must fail closed");
            assert_eq!(offline_err.code(), "target_offline");
            assert!(!offline_err.allows_local_fallback());
        }
        assert_eq!(v1_act_hits.load(Ordering::SeqCst), 0);

        // 4. Transitional v1-only target STILL delivers exact payload via v1 bus!
        let v1_ok = runner
            .invoke(
                cua_targets::REMOTE_ACTION_TOOL,
                json!({ "target_id": "uu:legacy-only-7", "action": "click", "x": 50, "y": 60 }),
                CancellationToken::new(),
            )
            .await
            .expect("v1-only target must stay usable");
        assert_eq!(v1_ok["ok"], true);
        assert_eq!(v1_act_hits.load(Ordering::SeqCst), 1);
        let bodies = v1_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["targetId"], "uu:legacy-only-7");
        assert_eq!(bodies[0]["actions"][0]["kind"], "click");
        assert_eq!(bodies[0]["actions"][0]["x"], 50);
        assert_eq!(bodies[0]["actions"][0]["y"], 60);

        server_task.abort();
    }

    #[tokio::test]
    async fn split_catalog_remote_action_rejects_misspelled_fields_on_both_native_and_v1() {
        let runtime = divekit_devices::DeviceRuntime::new_in_memory();
        let native_runner = UnifiedRemoteTargetRunner::native(
            NativeRemoteHandle::InProcess(runtime),
            None,
            false,
            true,
            None,
        );
        let v1_runner = UnifiedRemoteTargetRunner::legacy_v1(
            Arc::new(cua_targets::UuRemoteFleetRunner::new(Vec::new())),
            None,
            false,
            true,
        );

        let bad_payloads = [
            json!({ "action": "click", "x": 10, "y": 20, "targetId": "pve:lab:103" }),
            json!({ "action": "drag", "x": 1, "y": 2, "toX": 30, "to_y": 40 }),
            json!({ "action": "scroll", "x": 1, "y": 2, "deltaY": 120 }),
            json!({ "action": "click", "x": 10, "y": 20, "speed": 5 }),
        ];

        for bad in bad_payloads {
            let err_native = native_runner
                .invoke(
                    cua_targets::REMOTE_ACTION_TOOL,
                    bad.clone(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("native must reject misspelled field");
            assert_eq!(
                err_native.code(),
                "invalid_arguments",
                "native payload {bad} should be invalid_arguments, got {err_native:?}"
            );

            let err_v1 = v1_runner
                .invoke(
                    cua_targets::REMOTE_ACTION_TOOL,
                    bad.clone(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("v1 must reject misspelled field");
            assert_eq!(
                err_v1.code(),
                "invalid_arguments",
                "v1 payload {bad} should be invalid_arguments, got {err_v1:?}"
            );
        }
    }

    #[test]
    fn split_catalog_action_envelope_factories_apply_shared_defaults_and_unique_call_ids() {
        let rt_id = Uuid::new_v4();
        let binding = divekit_devices::Binding {
            runtime_instance: rt_id,
            key: "phone:SER-1".to_owned(),
            connection_generation: 3,
            geometry_rev: 5,
        };
        let frame_ref = divekit_devices::FrameRef {
            remote: None,
            binding: binding.clone(),
            observation_id: 99,
            source_seq: 4,
            captured_at_ms: 1_700_000_000_000,
            passive: false,
            transform: divekit_devices::FrameTransform {
                delivered_px: (1080, 2400),
                source_px: (1080, 2400),
                content_rect: divekit_contract::Rect {
                    x: 0,
                    y: 0,
                    width: 1080,
                    height: 2400,
                },
                crop_bounds: None,
                rotation: 0,
            },
        };
        let env_frame = crate::surfaces::action_envelope_for_frame(
            frame_ref.clone(),
            11,
            "operator:task-1",
            vec![divekit_devices::ActionStep::Wait { duration_ms: 50 }],
        );
        assert_eq!(env_frame.binding, binding);
        assert_eq!(env_frame.frame_ref, Some(frame_ref));
        assert_eq!(env_frame.lease_epoch, 11);
        assert_eq!(env_frame.lease_id, None);
        assert_eq!(env_frame.owner_id, "operator:task-1");
        assert_eq!(env_frame.coordinate_mode, divekit_devices::CoordinateMode::TargetPixels);
        assert!(!env_frame.observe_after);
        assert_eq!(env_frame.override_human_takeover, None);

        let env_a = crate::surfaces::action_envelope_for_binding(
            binding.clone(),
            7,
            "phone-owner",
            "phone-act",
            vec![divekit_devices::ActionStep::Wait { duration_ms: 10 }],
        );
        let env_b = crate::surfaces::action_envelope_for_binding(
            binding,
            7,
            "phone-owner",
            "phone-act",
            vec![divekit_devices::ActionStep::Wait { duration_ms: 10 }],
        );
        assert_eq!(env_a.frame_ref, None);
        assert!(env_a.call_id.starts_with("phone-act-"));
        assert_ne!(env_a.call_id, env_b.call_id, "each action call must get a unique call_id");
    }
}
