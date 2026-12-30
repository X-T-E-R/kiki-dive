//! Embedded `zenpi` agent loop bridge for Form B (`#[cfg(feature = "zenpi")]`).
//!
//! Strictly excluded from Form A (`kiki-dive-runtime --no-default-features` and
//! `divekit-bridge --no-default-features`).
//!
//! Architecture invariants (63a §5):
//! - Reuses `zenpi::tools::ToolRegistry::with_builtin_selection` and native
//!   `RunCommandTool` without renaming/wrapping away output capture, budgets, or recovery.
//! - Owns ZERO tool schemas, argument structs, or duplicate delivery handlers:
//!   all custom tools (including `HostDelivery` tools) are projected directly from
//!   the host's single-source-of-truth tool catalog (`ZenpiToolCatalog`, backed by
//!   B1's `FrozenToolView` + `InvocationScope`).
//! - Configures tools and `HostContextHook` once while `Agent` is `Idle` (never per turn),
//!   preserving parallel `ReadOnly` tool batches.
//! - Runs synchronous `zenpi::Tool` adapters on a dedicated blocking thread, bridging to
//!   async host ports via `Handle::spawn` + bounded `mpsc::sync_channel` with 20 ms cancel
//!   polling (never calling `Handle::block_on` on a Tokio core worker thread).
//! - Routes user-delivery stop authority exclusively through `ToolContext::record_host_delivery_ticket`
//!   (`ToolSideEffect::HostDelivery`) using the authoritative `HostDeliveryTicket` returned by
//!   the injected catalog (e.g. `InvocationScope::take_delivery_receipt()`), never through
//!   tool JSON outputs or `AfterTool` hooks.
//! - Enforces `dag_spawn` hard isolation (`DagSpawnPolicy::Disabled` by default in embedded hosts)
//!   and executes weak-model fallback strictly from committed `Ok(Some(assistant))` returns.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

pub use crate::thinking::{
    AdaptiveThinkingConfig, AdaptiveThinkingController, ThinkingDecision, ThinkingPolicyMode,
    ThinkingStepFeedback, resolve_adaptive_nonzero_wire_effort,
};
pub use crate::turn_engine::{
    BackendRequestOverrides, CatalogToolOutput, DEFAULT_MAX_ARTIFACT_BYTES,
    DEFAULT_MAX_FALLBACK_TEXT_BYTES, FallbackFinalRequest, FallbackPayload, HelperImageRequest,
    HostDeliveryTicket, MAX_EPHEMERAL_IMAGE_TOKENS, PendingVisionFrame, RetainedHistoryFrame,
    SESSION_BUDGET_EXCEEDED, TurnTimingSummary, VisionFrameSlot, VisionHistoryHysteresisPolicy,
    attach_tool_result_image_to_vision_slot, estimate_ephemeral_image_tokens,
    format_equal_length_ref,
};

use crate::turn_engine::{
    self, CommittedToolResult, ContextProvider, EphemeralImageDescriptor, FallbackPort,
    LoadedSkillSet, ScriptedTurnBackend, ScriptedTurnRequest, SkillLoadError, SkillMeta, ToolHost,
    TurnEngine, TurnEngineConfig, TurnEngineError, TurnExecutionHooks, TurnModelCompletion,
    TurnOutcome, TurnRequest, TurnSession, TurnSessionJournal, TurnSessionOpenRequest,
    TurnSteerHandle, TurnSteerStatus, TurnSteerTicket, TurnStreamEvent, TurnToolCall,
    TurnUsageDelta, build_ephemeral_tail_text, ephemeral_frame_tokens,
    safe_invalid_response_detail,
};

use zenpi::approval::{ApprovalMode, ApprovalPolicy};
use zenpi::backend::{
    AttachmentKind, Backend, BackendError, Completion, CompletionRequest, InputAttachment,
    OpenAiCompatibleBackend, OpenAiWireApi, PromptCacheOptions, ProviderEvent, RequestAttachment,
    RequestControl, RequestPurpose,
};
use zenpi::core::{
    Agent, AgentError, HostContextHook, PromptProfile, Turn, TurnInputRequest, TurnRole,
    TurnSubmission,
};
use zenpi::dag::{self, DagSpawnPolicy};
use zenpi::tools::{
    BuiltinSelection, CallInvocationMeta, SideEffectPolicy, Tool, ToolContext, ToolDefinition,
    ToolError, ToolExecutionMode, ToolRegistry, ToolSideEffect,
};
use zenpi::trajectory::RequestRecord;

use crate::catalog::{ResolvedRoute, SessionMeter, Usage as BrainUsage, WireProtocol};
use crate::key_ref::KeyRefStore;
use crate::local_guard::{self, LocalModePolicy};
use crate::routing::BrainError;

const BRIDGE_CANCEL_POLL: Duration = Duration::from_millis(20);

/// One tool entry projected from the host's single-source-of-truth catalog
/// (`FrozenToolView`) into zenpi's `ToolDefinition` and concurrency mode.
#[derive(Debug, Clone)]
pub struct CatalogToolSpec {
    pub definition: ToolDefinition,
    pub execution_mode: ToolExecutionMode,
}

impl CatalogToolSpec {
    /// Project a canonical catalog declaration `{ name, description, parameters }`
    /// into a validated zenpi `CatalogToolSpec`.
    pub fn from_catalog_declaration(
        declaration: &Value,
        side_effect: ToolSideEffect,
        execution_mode: ToolExecutionMode,
    ) -> Result<Self, ToolError> {
        let obj = declaration.as_object().ok_or_else(|| {
            ToolError::InvalidDefinition("catalog tool declaration must be a JSON object".into())
        })?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidDefinition("catalog tool missing string `name`".into()))?
            .to_owned();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::InvalidDefinition(format!(
                    "catalog tool `{name}` missing string `description`"
                ))
            })?
            .to_owned();
        let input_schema = obj
            .get("parameters")
            .cloned()
            .ok_or_else(|| {
                ToolError::InvalidDefinition(format!(
                    "catalog tool `{name}` missing `parameters` schema"
                ))
            })?;
        if execution_mode == ToolExecutionMode::Parallel && side_effect != ToolSideEffect::ReadOnly
        {
            return Err(ToolError::InvalidDefinition(format!(
                "catalog tool `{name}` cannot use Parallel mode with side effect `{side_effect:?}`"
            )));
        }
        let definition = ToolDefinition {
            name,
            description,
            input_schema,
            side_effect,
        };
        definition.validate()?;
        Ok(Self {
            definition,
            execution_mode,
        })
    }
}

/// Thin injection boundary for the host's single-source-of-truth tool catalog
/// (B1 `FrozenToolView` + `InvocationScope`).
pub trait ZenpiToolCatalog: Send + Sync {
    /// Frozen tool declarations, side-effect classes, and concurrency modes
    /// projected from the host catalog.
    fn tools(&self) -> Vec<CatalogToolSpec>;

    /// Execute a declared tool by exact name through the trusted catalog using
    /// host invocation metadata. For `HostDelivery` tools, populate
    /// `CatalogToolOutput::delivery_ticket` from the real admission receipt.
    fn invoke<'a>(
        &'a self,
        name: &'a str,
        meta: Option<CallInvocationMeta>,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CatalogToolOutput, ToolError>>;
}

/// Thin host-only port for weak-model fallback delivery after a root turn commits.
pub trait ZenpiFallbackPort: Send + Sync {
    /// True when the root session already accepted a final delivery (even if
    /// still `held` awaiting playback) for `(session_id, parent_turn_id, input_segment)`.
    fn has_accepted_final(
        &self,
        session_id: &str,
        parent_turn_id: &str,
        input_segment: u64,
    ) -> bool;

    /// Deliver one weak-model fallback final message for a committed assistant turn.
    fn accept_fallback_final<'a>(
        &'a self,
        request: FallbackFinalRequest,
    ) -> BoxFuture<'a, Result<HostDeliveryTicket, String>>;
}

/// Thin in-process context provider injected into `zenpi`'s Context stage.
pub trait ZenpiContextProvider: Send + Sync {
    fn render_host_context(
        &self,
        turn_id: &str,
        visible_tools: &[ToolDefinition],
    ) -> Result<String, String>;
}

/// Configuration for mounting a root Form B session onto an embedded `zenpi::core::Agent`.
#[derive(Debug, Clone)]
pub struct ZenpiBridgeConfig {
    pub workspace_root: PathBuf,
    /// Enable read-only workspace builtins (`read_file`, `list_directory`,
    /// `search_text`, `find`, `read_tool_output`).
    pub enable_read_builtins: bool,
    /// Enable workspace write builtins (`write_file`, `edit_file`).
    pub enable_write_builtins: bool,
    /// Enable native `run_command` directly via `ToolRegistry::with_builtin_selection`.
    /// Default is `false` (63a §5).
    pub enable_run_command: bool,
    /// Permit `HostDelivery` tools projected from the injected `ZenpiToolCatalog`
    /// on the root session. Automatically forced off in DAG child workers.
    pub enable_host_delivery: bool,
    /// When set, advertise desktop and delivery tools plus these names immediately.
    pub desktop_inline_tools: Option<Vec<String>>,
    /// Process-wide `dag_spawn` policy. Defaults to `DagSpawnPolicy::Disabled` so
    /// embedded hosts never spawn `current_exe()` as a headless worker.
    pub dag_spawn_policy: DagSpawnPolicy,
    /// Inline byte limit before weak-model fallback switches to artifact + summary.
    pub max_fallback_text_bytes: usize,
    /// Artifact byte limit before weak-model fallback references committed `assistant.id`.
    pub max_artifact_bytes: usize,
    /// Approval policy installed after tool setup.
    pub approval_policy: ApprovalPolicy,
    /// Optional host-owned prompt profile (63a §2.1). When `Some(PromptProfile::HostOwned { .. })`,
    /// completely bypasses zenpi's coding template, cwd `AGENTS.md` scanning, and hook mutations.
    pub prompt_profile: Option<PromptProfile>,
    /// Optional proactive auto-compaction trigger threshold in input tokens (`Some(0)` disables).
    pub auto_compact_tokens: Option<u64>,
    /// Optional live auto-compaction threshold shared with host settings. When
    /// present it is read on every provider request (including `0` to disable)
    /// and takes precedence over the launch-time `auto_compact_tokens` snapshot.
    pub auto_compact_threshold_live: Option<Arc<AtomicU64>>,
    /// Optional shared vision slot whose pending images/tail are projected into
    /// the next-request compaction check when installed on the agent.
    pub vision_slot: Option<VisionFrameSlot>,
    /// Register `load_skill`/`read_skill_resource` only when explicit skill resources are enabled.
    pub enable_skill_resources: bool,
    /// Optional explicit loaded `SkillSet` installed onto the idle agent via `Agent::set_skills`.
    pub skill_set: Option<zenpi::skills::SkillSet>,
}

impl ZenpiBridgeConfig {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            enable_read_builtins: true,
            enable_write_builtins: false,
            enable_run_command: false,
            enable_host_delivery: true,
            desktop_inline_tools: None,
            dag_spawn_policy: DagSpawnPolicy::Disabled,
            max_fallback_text_bytes: DEFAULT_MAX_FALLBACK_TEXT_BYTES,
            max_artifact_bytes: DEFAULT_MAX_ARTIFACT_BYTES,
            approval_policy: ApprovalPolicy {
                mode: ApprovalMode::Never,
                ..ApprovalPolicy::default()
            },
            prompt_profile: None,
            auto_compact_tokens: None,
            auto_compact_threshold_live: None,
            vision_slot: None,
            enable_skill_resources: false,
            skill_set: None,
        }
    }
}

/// Bridge synchronous `zenpi::Tool` execution onto a Tokio `Handle` without ever
/// calling `Handle::block_on` on a Tokio runtime worker thread.
pub fn block_on_cancellable<T, F>(
    handle: &Handle,
    cancelled: &dyn Fn() -> bool,
    future: F,
) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, ToolError>> + Send + 'static,
{
    // Never block a `current_thread` Tokio worker (which would deadlock the
    // spawned future). Multi-threaded `spawn_blocking` and dedicated OS threads
    // safely drive `handle.spawn` + `sync_channel` without nested `block_on`.
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|current| current.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread)
    {
        return Err(ToolError::Unsupported(
            "zenpi synchronous tool bridge cannot block a current_thread Tokio worker; run on a dedicated blocking thread"
                .into(),
        ));
    }
    if cancelled() {
        return Err(ToolError::Cancelled);
    }
    let (tx, rx) = mpsc::sync_channel::<Result<T, ToolError>>(1);
    let join = handle.spawn(async move {
        let outcome = future.await;
        let _ = tx.send(outcome);
    });
    let mut cancel_started: Option<std::time::Instant> = None;
    let cancel_grace = Duration::from_millis(1500);
    loop {
        if cancelled() {
            let started = *cancel_started.get_or_insert_with(std::time::Instant::now);
            if started.elapsed() >= cancel_grace {
                join.abort();
                return Err(ToolError::Cancelled);
            }
        }
        match rx.recv_timeout(BRIDGE_CANCEL_POLL) {
            Ok(outcome) => {
                if cancelled() {
                    return Err(ToolError::Cancelled);
                }
                return outcome;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if cancelled() {
                    return Err(ToolError::Cancelled);
                }
                return Err(ToolError::Io(std::io::Error::other(
                    "async host tool task terminated before sending a result",
                )));
            }
        }
    }
}

/// Build the delivery guidance injected during `zenpi`'s Context stage when
/// `HostDelivery` tools are visible on this turn.
pub fn default_delivery_guidance(visible_tools: &[ToolDefinition]) -> String {
    let has_message = visible_tools
        .iter()
        .any(|tool| tool.side_effect == ToolSideEffect::HostDelivery && tool.name == "send_user_message");
    let has_artifact = visible_tools
        .iter()
        .any(|tool| tool.side_effect == ToolSideEffect::HostDelivery && tool.name == "send_artifact");
    if !has_message && !has_artifact {
        return String::new();
    }
    let mut lines = vec![
        "User delivery rules:".to_owned(),
        "- Call `send_user_message` with `continue_work: true` for intermediate progress updates while you keep working.".to_owned(),
        "- Call `send_user_message` with `continue_work: false` (or omitted) ONLY in its own final delivery batch after all non-delivery tools have finished; do not mix a final user message with non-delivery tools.".to_owned(),
        "- Do not repeat or paraphrase an already-sent final user message in plain assistant text.".to_owned(),
    ];
    if has_artifact {
        lines.push(
            "- When delivering a long card/artifact together with a final message, call `send_artifact` before the final `send_user_message`."
                .to_owned(),
        );
    }
    lines.join("\n")
}

struct BridgeContextHook {
    provider: Option<Arc<dyn ZenpiContextProvider>>,
}

impl HostContextHook for BridgeContextHook {
    fn transform_context(
        &self,
        turn_id: &str,
        definitions: &[ToolDefinition],
        instructions: &str,
    ) -> Result<String, String> {
        let mut sections = Vec::new();
        if !instructions.trim().is_empty() {
            sections.push(instructions.trim_end().to_owned());
        }
        let delivery_guidance = default_delivery_guidance(definitions);
        if !delivery_guidance.is_empty() {
            sections.push(delivery_guidance);
        }
        if let Some(provider) = &self.provider {
            let extra = provider.render_host_context(turn_id, definitions)?;
            if !extra.trim().is_empty() {
                sections.push(extra.trim().to_owned());
            }
        }
        Ok(sections.join("\n\n"))
    }
}

struct CatalogToolAdapter {
    handle: Handle,
    spec: CatalogToolSpec,
    catalog: Arc<dyn ZenpiToolCatalog>,
}

impl Tool for CatalogToolAdapter {
    fn definition(&self) -> ToolDefinition {
        self.spec.definition.clone()
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        self.spec.execution_mode
    }

    fn invoke(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
    ) -> Result<Value, ToolError> {
        self.invoke_cancellable(context, arguments, &|| false)
    }

    fn invoke_cancellable(
        &self,
        context: &ToolContext,
        arguments: &Map<String, Value>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Value, ToolError> {
        let is_host_delivery = self.spec.definition.side_effect == ToolSideEffect::HostDelivery;
        let meta = context.call_meta().cloned();
        if is_host_delivery && meta.is_none() {
            return Err(ToolError::PolicyDenied {
                tool: self.spec.definition.name.clone(),
                side_effect: ToolSideEffect::HostDelivery,
            });
        }
        let conclude_eligible = meta
            .as_ref()
            .is_some_and(|m| m.delivery_conclude_eligible);
        let args = Value::Object(arguments.clone());
        let name = self.spec.definition.name.clone();
        let catalog = self.catalog.clone();
        let outcome = block_on_cancellable(&self.handle, cancelled, async move {
            catalog.invoke(&name, meta, args).await
        })?;
        if is_host_delivery
            && let Some(ticket) = outcome.delivery_ticket
        {
            if ticket.wants_stop && !conclude_eligible {
                return Err(ToolError::InvalidCall(
                    "final user message is not eligible to conclude in this batch".into(),
                ));
            }
            context.record_host_delivery_ticket(&ticket.accepted_id, ticket.wants_stop)?;
        }
        Ok(outcome.output)
    }
}

/// Build the configured `ToolRegistry`, `ToolContext`, and `SideEffectPolicy`
/// from `ZenpiBridgeConfig` and the host's injected single-source-of-truth catalog.
pub fn build_root_tool_runtime(
    config: &ZenpiBridgeConfig,
    handle: Handle,
    catalog: Option<Arc<dyn ZenpiToolCatalog>>,
) -> Result<(ToolRegistry, ToolContext, SideEffectPolicy), ToolError> {
    dag::set_embedded_spawn_policy(config.dag_spawn_policy.clone());

    let mut only = Vec::new();
    if config.enable_read_builtins {
        only.extend(
            [
                "read_file",
                "list_directory",
                "search_text",
                "find",
                "read_tool_output",
            ]
            .into_iter()
            .map(str::to_owned),
        );
    }
    if config.enable_write_builtins {
        only.extend(["write_file", "edit_file"].into_iter().map(str::to_owned));
    }
    if config.enable_run_command {
        // Directly reuse zenpi's native `RunCommandTool` without renaming or
        // wrapping so output capture, disk budgets, and recovery stay intact.
        only.push("run_command".to_owned());
    }

    let mut registry = ToolRegistry::with_builtin_selection(&BuiltinSelection {
        dag: false,
        websearch: false,
        only: Some(only),
    })?;
    let mut allow_host_delivery = false;
    let mut allow_workspace_writes = config.enable_write_builtins;
    let host_delivery_permitted = config.enable_host_delivery && !dag::host_delivery_disabled();

    if let Some(catalog) = catalog {
        for spec in catalog.tools() {
            spec.definition.validate()?;
            if spec.definition.side_effect == ToolSideEffect::HostDelivery {
                if !host_delivery_permitted {
                    continue;
                }
                allow_host_delivery = true;
            } else if spec.definition.side_effect == ToolSideEffect::WorkspaceWrite {
                allow_workspace_writes = true;
            }
            registry.register(CatalogToolAdapter {
                handle: handle.clone(),
                spec,
                catalog: catalog.clone(),
            })?;
        }
    }

    if let Some(inline) = &config.desktop_inline_tools
        && registry
            .definitions()
            .iter()
            .any(|tool| crate::codec::is_native_desktop_tool(&tool.name))
    {
        registry.defer_matching(|tool| {
            !crate::codec::is_native_desktop_tool(&tool.name)
                && tool.side_effect != ToolSideEffect::HostDelivery
                && !inline.contains(&tool.name)
        })?;
    }
    let context = ToolContext::new(&config.workspace_root)?;
    let policy = SideEffectPolicy::read_only()
        .with_workspace_writes(allow_workspace_writes)
        .with_command_execution(config.enable_run_command)
        .with_host_delivery(allow_host_delivery);

    Ok((registry, context, policy))
}

/// Mount the Form B tool runtime, prompt profile, compaction threshold, and
/// optional in-process `HostContextHook` onto an idle `zenpi::core::Agent`
/// exactly once before turns begin.
pub fn install_on_idle_agent(
    agent: &mut Agent,
    config: &ZenpiBridgeConfig,
    handle: Handle,
    catalog: Option<Arc<dyn ZenpiToolCatalog>>,
    context_provider: Option<Arc<dyn ZenpiContextProvider>>,
) -> Result<(), AgentError> {
    let (registry, context, policy) = build_root_tool_runtime(config, handle, catalog)?;
    if config.enable_skill_resources {
        agent.set_tools_with_resources(registry, context, policy)?;
    } else {
        agent.set_tools(registry, context, policy);
    }
    if let Some(skills) = config.skill_set.clone() {
        agent.set_skills(skills);
    }
    agent.set_approval_policy(config.approval_policy.clone());
    if let Some(profile) = &config.prompt_profile {
        agent.set_prompt_profile(profile.clone())?;
    }
    if let Some(threshold) = config.auto_compact_tokens {
        agent.set_auto_compact_threshold(Some(threshold));
    }
    if let Some(live) = &config.auto_compact_threshold_live {
        let live = Arc::clone(live);
        agent.set_auto_compact_threshold_provider(Arc::new(move || {
            Some(live.load(Ordering::Relaxed))
        }));
    }
    if let Some(slot) = &config.vision_slot {
        agent.set_next_request_ephemeral_tokens(slot.ephemeral_tokens_estimator());
    }
    let host_owned = matches!(config.prompt_profile, Some(PromptProfile::HostOwned { .. }));
    if !host_owned {
        agent.set_host_context_hook(Some(Arc::new(BridgeContextHook {
            provider: context_provider,
        })))?;
    }
    Ok(())
}

/// Result of executing one root-session turn through the embedded `zenpi` agent.
#[derive(Debug, Clone)]
pub struct RootTurnOutcome {
    pub assistant: Option<Turn>,
    pub fallback_ticket: Option<HostDeliveryTicket>,
    /// Why the committed answer could not be handed to the delivery port. The answer
    /// itself is still in `assistant`.
    pub delivery_warning: Option<String>,
}

/// Execute one root-session turn on a dedicated blocking thread and apply the
/// 63a §5 weak-model fallback strictly on committed `Ok(Some(assistant))`.
///
/// Fallback never fires from `AgentEnd`, errors, cancellations, empty/host-concluded
/// completions, DAG children, or segments that already accepted a final delivery.
pub fn run_root_turn_with_fallback<F, E>(
    agent: &mut Agent,
    config: &ZenpiBridgeConfig,
    handle: &Handle,
    fallback_port: Option<&Arc<dyn ZenpiFallbackPort>>,
    request: TurnInputRequest,
    is_cancelled: F,
    provider_sink: E,
) -> Result<RootTurnOutcome, AgentError>
where
    F: Fn() -> bool,
    E: FnMut(ProviderEvent) -> Result<(), zenpi::backend::BackendError>,
{
    let mut submitted_turn_id = None;
    run_root_turn_with_fallback_tracked(
        agent,
        config,
        handle,
        fallback_port,
        request,
        &mut submitted_turn_id,
        is_cancelled,
        provider_sink,
    )
}

/// Like `run_root_turn_with_fallback`, but tracks the submitted user `turn_id`
/// so a subsequent fallback route opening the same persisted journal reuses
/// that pending user turn instead of appending a duplicate copy.
#[allow(clippy::too_many_arguments)]
pub fn run_root_turn_with_fallback_tracked<F, E>(
    agent: &mut Agent,
    config: &ZenpiBridgeConfig,
    handle: &Handle,
    fallback_port: Option<&Arc<dyn ZenpiFallbackPort>>,
    request: TurnInputRequest,
    submitted_turn_id: &mut Option<String>,
    is_cancelled: F,
    mut provider_sink: E,
) -> Result<RootTurnOutcome, AgentError>
where
    F: Fn() -> bool,
    E: FnMut(ProviderEvent) -> Result<(), zenpi::backend::BackendError>,
{
    if let Some(existing_turn_id) = submitted_turn_id.as_deref() {
        agent.resume_pending_user_turn(existing_turn_id)?;
    } else {
        let submission = agent.submit_with_cancel(request, &is_cancelled)?;
        if let TurnSubmission::Started { turn_id } = submission {
            *submitted_turn_id = Some(turn_id);
        }
    }
    let assistant =
        agent.run_active_turn_cancelable_with_events(&is_cancelled, &mut provider_sink)?;
    let Some(assistant) = assistant else {
        return Ok(RootTurnOutcome {
            assistant: None,
            fallback_ticket: None,
            delivery_warning: None,
        });
    };

    let (fallback_ticket, delivery_warning) = match maybe_deliver_weak_model_fallback(
        agent.session().session_id(),
        &assistant,
        config,
        handle,
        fallback_port,
    ) {
        Ok(ticket) => (ticket, None),
        Err(error) => {
            tracing::warn!(%error, "Answer committed but its fallback delivery failed");
            (None, Some(error.to_string()))
        }
    };

    Ok(RootTurnOutcome {
        assistant: Some(assistant),
        fallback_ticket,
        delivery_warning,
    })
}

/// Evaluate whether a committed root-session `assistant` turn needs a single
/// weak-model fallback delivery keyed by `(session_id, parent_turn_id, segment, assistant.id)`.
pub fn maybe_deliver_weak_model_fallback(
    session_id: &str,
    assistant: &Turn,
    config: &ZenpiBridgeConfig,
    handle: &Handle,
    fallback_port: Option<&Arc<dyn ZenpiFallbackPort>>,
) -> Result<Option<HostDeliveryTicket>, AgentError> {
    if !config.enable_host_delivery || dag::host_delivery_disabled() {
        return Ok(None);
    }
    let Some(delivery) = fallback_port else {
        return Ok(None);
    };
    let host_concluded = assistant
        .metadata
        .as_ref()
        .and_then(|m| m.get("host_concluded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if host_concluded || assistant.content.trim().is_empty() {
        return Ok(None);
    }
    let input_segment = assistant
        .metadata
        .as_ref()
        .and_then(|m| m.get("input_segment"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let parent_turn_id = assistant
        .parent_id
        .as_deref()
        .unwrap_or(&assistant.id)
        .to_owned();
    if delivery.has_accepted_final(session_id, &parent_turn_id, input_segment) {
        return Ok(None);
    }

    let payload = if assistant.content.len() <= config.max_fallback_text_bytes {
        FallbackPayload::InlineText {
            text: assistant.content.clone(),
        }
    } else if assistant.content.len() <= config.max_artifact_bytes {
        FallbackPayload::SummaryWithMarkdownArtifact {
            summary_text: truncate_utf8_summary(&assistant.content, config.max_fallback_text_bytes),
            artifact_title: "Full response".into(),
            full_content: assistant.content.clone(),
        }
    } else {
        let summary_text = format!(
            "{}\n\n[Full response stored in local turn `{}` ({} bytes)]",
            truncate_utf8_summary(
                &assistant.content,
                config.max_fallback_text_bytes.saturating_sub(128).max(256)
            ),
            assistant.id,
            assistant.content.len()
        );
        FallbackPayload::SummaryWithLocalTurnRef {
            summary_text,
            full_bytes: assistant.content.len(),
        }
    };

    let req = FallbackFinalRequest {
        session_id: session_id.to_owned(),
        parent_turn_id,
        input_segment,
        assistant_id: assistant.id.clone(),
        payload,
    };
    let port = delivery.clone();
    let ticket = block_on_cancellable(handle, &|| false, async move {
        port.accept_fallback_final(req)
            .await
            .map_err(|err| ToolError::Io(std::io::Error::other(err)))
    })?;
    Ok(Some(ticket))
}

fn truncate_utf8_summary(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Extract a persisted [`RequestRecord`] from a turn's metadata JSON object.
#[must_use]
pub fn extract_request_record(turn_metadata: &Value) -> Option<RequestRecord> {
    RequestRecord::from_turn_metadata(turn_metadata)
}

/// Convert a [`RequestRecord`] into a flat four-stage [`TurnTimingSummary`].
#[must_use]
pub fn summarize_request_timing(record: &RequestRecord) -> TurnTimingSummary {
    TurnTimingSummary {
        duration_ms: record.duration_ms(),
        ttft_ms: record.ttft_ms(),
        reasoning_ttft_ms: record.reasoning_ttft_ms(),
        visible_ttft_ms: record.visible_ttft_ms(),
        first_complete_tool_call_ms: record.first_complete_tool_call_ms(),
        thinking_to_visible_ms: record.thinking_to_visible_ms(),
    }
}

/// Return the newest assistant [`RequestRecord`] present in `turns`, if any.
#[must_use]
pub fn latest_request_record_from_turns(turns: &[Turn]) -> Option<RequestRecord> {
    turns
        .iter()
        .rev()
        .filter(|turn| turn.role == TurnRole::Assistant)
        .find_map(|turn| turn.metadata.as_ref().and_then(extract_request_record))
}

/// Convert `cua-brain`'s [`crate::routing::ProviderCacheConfig`] into
/// `zenpi`'s [`PromptCacheOptions`] with zero implicit field fabrication.
#[must_use]
pub fn provider_cache_options_from_route(route: &ResolvedRoute) -> PromptCacheOptions {
    PromptCacheOptions {
        prompt_cache_key: route.cache.prompt_cache_key.clone(),
        anthropic_breakpoint: route.cache.anthropic_breakpoint,
        gemini_prefix: route.cache.gemini_prefix,
        cache_prompt: route.cache.cache_prompt,
        id_slot: route.cache.id_slot,
        keep_alive: route.cache.keep_alive.clone(),
    }
}

/// Same as [`build_zenpi_openai_backend_with_overrides`], additionally wiring an
/// [`AdaptiveThinkingController`] so per-step effort escalations take effect on
/// the very next HTTP request without recreating the connection pool.
pub fn build_zenpi_openai_backend_with_thinking(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    overrides: BackendRequestOverrides,
    thinking_controller: Option<AdaptiveThinkingController>,
) -> Result<OpenAiCompatibleBackend, BrainError> {
    let mut backend =
        build_zenpi_openai_backend_with_overrides(route, store, policy, overrides)?;
    if let Some(controller) = thinking_controller {
        backend = backend.with_dynamic_reasoning_effort(controller.effort_resolver());
    }
    Ok(backend)
}

/// Boxed [`Backend`] variant of [`build_zenpi_openai_backend_with_thinking`].
pub fn build_zenpi_backend_with_thinking(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    overrides: BackendRequestOverrides,
    thinking_controller: Option<AdaptiveThinkingController>,
) -> Result<Box<dyn Backend>, BrainError> {
    let backend = build_zenpi_openai_backend_with_thinking(
        route,
        store,
        policy,
        overrides,
        thinking_controller,
    )?;
    Ok(Box::new(backend))
}

/// Map a resolved `cua-brain` route to an embedded `zenpi` HTTP [`Backend`],
/// enforcing egress policy (`local_only`) and resolving credentials exclusively
/// via [`KeyRefStore`].
pub fn build_zenpi_backend(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
) -> Result<Box<dyn Backend>, BrainError> {
    build_zenpi_backend_with_overrides(route, store, policy, BackendRequestOverrides::default())
}

/// Same as [`build_zenpi_backend`], also applying explicit per-run request
/// overrides (`temperature`, `max_output_tokens`).
pub fn build_zenpi_backend_with_overrides(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    overrides: BackendRequestOverrides,
) -> Result<Box<dyn Backend>, BrainError> {
    let backend = build_zenpi_openai_backend_with_overrides(route, store, policy, overrides)?;
    Ok(Box::new(backend))
}

/// Build the concrete [`OpenAiCompatibleBackend`] for a resolved `cua-brain`
/// route, wiring DeepSeek's registry + dialect projection, `vision_detail`, and
/// strict vision capability gating directly into the production request encoder.
pub fn build_zenpi_openai_backend(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
) -> Result<OpenAiCompatibleBackend, BrainError> {
    build_zenpi_openai_backend_with_overrides(
        route,
        store,
        policy,
        BackendRequestOverrides::default(),
    )
}

/// Same as [`build_zenpi_openai_backend`], applying explicit per-run
/// [`BackendRequestOverrides`] on the production backend instance.
pub fn build_zenpi_openai_backend_with_overrides(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    overrides: BackendRequestOverrides,
) -> Result<OpenAiCompatibleBackend, BrainError> {
    local_guard::check_endpoint_str(policy, route.endpoint.as_str())?;
    let wire_api = match route.protocol {
        WireProtocol::OpenAiChat | WireProtocol::OllamaChat => OpenAiWireApi::ChatCompletions,
        WireProtocol::OpenAiResponses => OpenAiWireApi::Responses,
        WireProtocol::AnthropicMessages => OpenAiWireApi::AnthropicMessages,
        WireProtocol::GeminiHttp => OpenAiWireApi::GoogleGenerativeAi,
        other => {
            return Err(BrainError::Config(format!(
                "protocol '{other:?}' is not supported by the embedded zenpi turn engine"
            )));
        }
    };
    let model = route
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .ok_or_else(|| {
            BrainError::Config(format!(
                "provider '{}' requires a model id for zenpi backend execution",
                route.provider_name
            ))
        })?;
    let api_key = route.credential.resolve(store)?.map(|(key, _)| key.expose().to_owned());
    let mut endpoint = route.endpoint.as_str().trim_end_matches('/').to_owned();
    if route.protocol == WireProtocol::OllamaChat {
        if let Some(stripped) = endpoint.strip_suffix("/api/chat") {
            endpoint = format!("{}/v1", stripped.trim_end_matches('/'));
        } else if !endpoint.ends_with("/v1")
            && !endpoint.ends_with("/chat/completions")
            && endpoint
                .strip_prefix("http://")
                .or_else(|| endpoint.strip_prefix("https://"))
                .is_some_and(|rest| !rest.contains('/'))
        {
            endpoint.push_str("/v1");
        }
    }
    let effective_reasoning_effort = resolve_zenpi_reasoning_effort(route, wire_api, model);
    // Preserve `timeout_secs == 0` as unlimited (`Duration::ZERO` -> no HTTP deadline, GAP-14).
    let timeout = Duration::from_secs(route.timeout_secs);
    let mut backend = OpenAiCompatibleBackend::new_with_settings_and_timeout(
        endpoint,
        api_key,
        model.to_owned(),
        wire_api,
        effective_reasoning_effort,
        None,
        timeout,
    )
    .map_err(|err| BrainError::Config(format!("zenpi backend configuration error: {err}")))?;
    let is_deepseek = crate::catalog::is_official_deepseek_chat_route(route);
    if is_deepseek {
        let registry = zenpi::providers::registry::ModelRegistry::default();
        // Attach the builtin DeepSeek registry only for catalogued official
        // models so custom or future aliases are not rejected by an empty
        // static reasoning_levels set, while still projecting the DeepSeek
        // Chat dialect fields (`thinking.type`, `reasoning_effort`, `max_tokens`).
        if registry.list("deepseek").iter().any(|entry| entry.id == model) {
            backend = backend
                .with_model_registry("deepseek".to_owned(), registry)
                .map_err(|err| {
                    BrainError::Config(format!(
                        "zenpi DeepSeek registry configuration error: {err}"
                    ))
                })?;
        }
        backend = backend.with_deepseek_dialect();
    }
    let cache_options = provider_cache_options_from_route(route);
    backend = backend
        .with_temperature(overrides.temperature)
        .map_err(|err| BrainError::Config(format!("zenpi temperature error: {err}")))?
        .with_max_output_tokens(overrides.max_output_tokens)
        .map_err(|err| BrainError::Config(format!("zenpi max_output_tokens error: {err}")))?
        .with_vision_detail(route.vision_detail.clone())
        .map_err(|err| BrainError::Config(format!("zenpi vision_detail error: {err}")))?
        .with_vision_override(Some(route.supports_vision()))
        .with_prompt_cache_options(cache_options)
        .map_err(|err| BrainError::Config(format!("zenpi prompt cache config error: {err}")))?;
    Ok(backend)
}

/// Resolves `route.reasoning_effort` + `route.thinking` into a wire-safe effort string
/// for the target `zenpi` protocol without letting extended 9-level slider values
/// (`xlow` / `xhigh` / `2xhigh` / `3xhigh` / `max`) spuriously fail protocol validation.
///
/// Priority: explicit `thinking == Some(false)` always disables thinking (`none`)
/// even if a stale `reasoning_effort` (e.g. `"high"`) is also present; literal
/// `"off"` normalizes to `"none"`.
pub fn resolve_zenpi_reasoning_effort(
    route: &ResolvedRoute,
    wire_api: OpenAiWireApi,
    model: &str,
) -> Option<String> {
    let is_deepseek = crate::catalog::is_official_deepseek_chat_route(route);
    let raw = if route.thinking == Some(false) {
        "none".to_owned()
    } else if let Some(effort) = route
        .reasoning_effort
        .as_deref()
        .map(crate::routing::normalize_reasoning_effort)
        .filter(|value| !value.is_empty())
    {
        effort
    } else if route.thinking == Some(true) && is_deepseek {
        "high".to_owned()
    } else {
        return None;
    };

    match wire_api {
        OpenAiWireApi::ChatCompletions | OpenAiWireApi::Responses => {
            if is_deepseek {
                let mapped = match raw.as_str() {
                    "off" | "none" => "none",
                    "minimal" | "xlow" | "low" => "low",
                    "medium" | "high" | "xhigh" => "high",
                    "2xhigh" | "3xhigh" | "max" => "max",
                    other => other,
                };
                Some(mapped.to_owned())
            } else {
                let mapped = match raw.as_str() {
                    "off" => "none",
                    "minimal" => "xlow",
                    other => other,
                };
                Some(mapped.to_owned())
            }
        }
        OpenAiWireApi::GoogleGenerativeAi => {
            let candidates: &[&str] = if model.starts_with("gemini-3") {
                match raw.as_str() {
                    "none" | "minimal" | "xlow" => &["minimal", "low"],
                    "low" => &["low"],
                    "medium" => &["medium", "low"],
                    "high" | "xhigh" | "2xhigh" | "3xhigh" | "max" => &["high"],
                    other => &[other],
                }
            } else {
                match raw.as_str() {
                    "none" => &["none", "minimal", "low"],
                    "minimal" | "xlow" => &["minimal", "low"],
                    "low" => &["low"],
                    "medium" => &["medium", "low"],
                    "high" | "xhigh" | "2xhigh" | "3xhigh" | "max" => &["high"],
                    other => &[other],
                }
            };
            pick_supported_catalog_effort("google", model, candidates)
        }
        OpenAiWireApi::AnthropicMessages => {
            let candidates: &[&str] = match raw.as_str() {
                "none" => &["none"],
                "minimal" | "xlow" | "low" => &["low"],
                "medium" => &["medium", "low"],
                "high" => &["high"],
                "xhigh" => &["xhigh", "high", "max"],
                "2xhigh" | "3xhigh" | "max" => &["max", "xhigh", "high"],
                other => &[other],
            };
            pick_supported_catalog_effort("anthropic", model, candidates)
        }
    }
}

fn pick_supported_catalog_effort(
    provider: &str,
    model: &str,
    candidates: &[&str],
) -> Option<String> {
    let registry = zenpi::providers::registry::ModelRegistry::default();
    let descriptor = registry.resolve(provider, model).ok()?;
    if descriptor.reasoning_levels.is_empty() {
        return None;
    }
    for candidate in candidates {
        if let Ok(level) = zenpi::providers::registry::ReasoningLevel::parse(candidate)
            && descriptor.reasoning_levels.contains(&level)
        {
            return Some((*candidate).to_owned());
        }
    }
    None
}

/// Stable turn id for a full-screen vision frame when hysteresis retains it
/// in-place across requests.
fn vision_frame_turn_id(frame: &PendingVisionFrame) -> String {
    format!("obs-frame-{}", frame.observation_id)
}

/// Single stable full-screen vision frame turn formatter shared by the first
/// send and every later in-place re-emission so adjacent requests keep a
/// byte-identical message prefix.
fn vision_frame_turn(frame: &PendingVisionFrame) -> Turn {
    Turn::new(
        vision_frame_turn_id(frame),
        TurnRole::User,
        format!(
            "[观察帧 obs={} {}x{}]",
            frame.observation_id, frame.width, frame.height
        ),
    )
}

/// Wraps a `zenpi` [`Backend`] to enforce:
/// 1. Pre-request `SessionMeter::reserve` and post-response `SessionMeter::settle`
///    (blocking further HTTP requests before dispatch when the session budget
///    would be exceeded);
/// 2. Native multimodal image delivery for both initial frames and subsequent
///    tool-observed frames across Chat Completions, Responses, Anthropic, and
///    Google protocols;
/// 3. Output/tool-call observation tracking so host `brain_fallbacks` only retry
///    when the primary route failed before emitting output or invoking tools.
pub struct MeteredVisionBackend {
    inner: Box<dyn Backend>,
    route: ResolvedRoute,
    meter: Option<SessionMeter>,
    vision_slot: Option<VisionFrameSlot>,
    initial_frame: Mutex<Option<PendingVisionFrame>>,
    observed_output_or_tool: Arc<AtomicBool>,
    media_root: Option<PathBuf>,
    session_id: Option<String>,
    pending_trace_events: Mutex<Vec<Value>>,
}

impl MeteredVisionBackend {
    #[must_use]
    pub fn new(
        inner: Box<dyn Backend>,
        route: ResolvedRoute,
        meter: Option<SessionMeter>,
        vision_slot: Option<VisionFrameSlot>,
        initial_frame: Option<PendingVisionFrame>,
        observed_output_or_tool: Arc<AtomicBool>,
    ) -> Self {
        if let (Some(slot), Some(frame)) = (&vision_slot, &initial_frame) {
            slot.note_initial_frame(frame.clone());
        }
        Self {
            inner,
            route,
            meter,
            vision_slot,
            initial_frame: Mutex::new(initial_frame),
            observed_output_or_tool,
            media_root: None,
            session_id: None,
            pending_trace_events: Mutex::new(Vec::new()),
        }
    }

    /// Enable zero-reencode disk persistence of every vision frame attached to a
    /// model request under `<media_root>/<session_id>/<media_id>.<ext>`, emitting
    /// lightweight `vision_frame_attached` trace events for the session journal.
    #[must_use]
    pub fn with_media_root(
        mut self,
        media_root: PathBuf,
        session_id: impl Into<String>,
    ) -> Self {
        self.media_root = Some(media_root);
        self.session_id = Some(session_id.into());
        self
    }

    fn persist_and_record_vision_frame(
        &self,
        session_id: &str,
        turn_id: &str,
        frame: &PendingVisionFrame,
    ) {
        use sha2::{Digest, Sha256};
        if frame.bytes.is_empty() {
            return;
        }
        let digest = Sha256::digest(&frame.bytes);
        let media_id: String = digest[..12].iter().map(|b| format!("{b:02x}")).collect();
        let ext = if frame.mime_type.contains("png") {
            "png"
        } else if frame.mime_type.contains("webp") {
            "webp"
        } else {
            "jpg"
        };
        let safe_session: String = session_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let safe_session = if safe_session.is_empty() {
            "session".to_owned()
        } else {
            safe_session
        };
        let rel_path = format!("media/{safe_session}/{media_id}.{ext}");
        let mut persisted = false;
        let mut persist_error: Option<String> = None;
        if let Some(media_root) = &self.media_root {
            let session_dir = media_root.join(&safe_session);
            let file_path = session_dir.join(format!("{media_id}.{ext}"));
            if file_path.is_file() {
                persisted = true;
            } else {
                match std::fs::create_dir_all(&session_dir)
                    .and_then(|_| std::fs::write(&file_path, &frame.bytes))
                {
                    Ok(()) => persisted = true,
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            path = %file_path.display(),
                            "Failed to persist vision frame media to disk; continuing without blocking"
                        );
                        persist_error = Some(err.to_string());
                    }
                }
            }
        }
        let source = if frame.source.is_empty() {
            "desktop_observe"
        } else {
            frame.source.as_str()
        };
        let mut event = serde_json::json!({
            "type": "vision_frame_attached",
            "media_id": media_id,
            "rel_path": rel_path,
            "mime_type": frame.mime_type,
            "width": frame.width,
            "height": frame.height,
            "bytes": frame.bytes.len(),
            "observation_id": frame.observation_id,
            "monitor_id": frame.monitor_id,
            "source": source,
            "roi": frame.roi,
            "source_bounds": frame.source_bounds,
            "turn_id": turn_id,
            "tool_call_id": frame.tool_call_id,
            "label": frame.caption,
            "persisted": persisted,
        });
        if let Some(err) = persist_error {
            event["persist_error"] = serde_json::json!(err);
        }
        if let Some(roi_label) = &frame.roi_label {
            event["roi_label"] = serde_json::json!(roi_label);
        }
        self.pending_trace_events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }

    /// Stop before the next request once the user's own cap is spent. A route without a
    /// tariff never accumulates a known cost, so it is never blocked here.
    fn reserve_budget(&self) -> Result<(), BackendError> {
        let Some(meter) = &self.meter else {
            return Ok(());
        };
        let Some(limit) = meter.limit().filter(|limit| *limit > 0) else {
            return Ok(());
        };
        let spent = meter.known_micro_usd();
        if spent < limit {
            return Ok(());
        }
        Err(BackendError::Configuration(format!(
            "{SESSION_BUDGET_EXCEEDED}: 本次任务已花费 ${:.4}，达到设定的上限 ${:.4}，已停在这里。",
            spent as f64 / 1_000_000.0,
            limit as f64 / 1_000_000.0,
        )))
    }

    fn settle_budget(&self, completion: &Completion) {
        let Some(meter) = &self.meter else {
            return;
        };
        let Some(usage) = completion.usage.as_ref() else {
            return;
        };
        let brain_usage = BrainUsage {
            input_tokens: usage.input_tokens,
            text_input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cache_read_tokens,
            cached_text_input_tokens: usage.cache_read_tokens,
            output_tokens: usage.output_tokens,
            text_output_tokens: usage.output_tokens,
            ..BrainUsage::default()
        };
        let _ = meter.settle(&self.route, &brain_usage);
    }

    fn build_request_attachment(turn_id: String, frame: PendingVisionFrame) -> RequestAttachment {
        let ext = if frame.mime_type.contains("png") {
            "png"
        } else {
            "jpg"
        };
        let filename = format!("obs-{}.{ext}", frame.observation_id);
        let size_bytes = u64::try_from(frame.bytes.len()).unwrap_or(u64::MAX);
        RequestAttachment {
            turn_id,
            input: InputAttachment {
                kind: AttachmentKind::Image,
                mime_type: frame.mime_type,
                path: Some(filename.clone()),
                url: None,
                file_id: None,
            },
            filename: Some(filename),
            data: Some(frame.bytes),
            size_bytes: Some(size_bytes),
            sha256: None,
        }
    }

    fn augment_request_with_vision(
        &self,
        request: &CompletionRequest<'_>,
        session_id: &str,
        is_compaction: bool,
    ) -> Option<AugmentedVisionRequest> {
        // 63a §2.3 / §2.5: semantic compaction MUST NEVER consume, clear, or attach live desktop frames.
        if is_compaction {
            return None;
        }
        let last_is_tool = request
            .turns
            .last()
            .is_some_and(|turn| turn.role == TurnRole::Tool);
        let (slot_current, slot_secondary, slot_tail) = self
            .vision_slot
            .as_ref()
            .map(VisionFrameSlot::peek_bundle)
            .unwrap_or((None, None, None));
        let has_secondary = slot_secondary.is_some();
        let tool_frames = self
            .vision_slot
            .as_ref()
            .map(VisionFrameSlot::peek_tool_frames)
            .unwrap_or_default();
        let (history_enabled, history_entries) = self
            .vision_slot
            .as_ref()
            .map(VisionFrameSlot::peek_history_snapshot)
            .unwrap_or((false, Vec::new()));
        let in_place_history = history_enabled && self.route.supports_vision();
        let anchor_turn_id = request.turns.last().map(|turn| turn.id.clone());
        let operator_authority = self
            .vision_slot
            .as_ref()
            .and_then(VisionFrameSlot::operator_authority_text);
        let auth_tokens = operator_authority.as_ref().map_or(0_u64, |text| {
            u64::try_from(text.len())
                .unwrap_or(u64::MAX)
                .div_ceil(4)
        });
        // Build `request.turns` with every retained history frame anchored in
        // place right after the turn it was first sent with. Historical frames
        // whose anchor turn is gone (e.g. compacted away) are skipped so
        // orphaned images never float to the tail and break prefix stability.
        let build_base_turns = |attachments: &mut Vec<RequestAttachment>,
                                ephemeral_tokens: &mut u64,
                                exclude_obs_id: Option<u64>| {
            let mut turns = Vec::with_capacity(request.turns.len() + history_entries.len());
            if !in_place_history {
                turns.extend(request.turns.iter().cloned());
                return turns;
            }
            let emit_history = |turn_list: &mut Vec<Turn>,
                                attachments: &mut Vec<RequestAttachment>,
                                ephemeral_tokens: &mut u64,
                                entry: &RetainedHistoryFrame| {
                if Some(entry.frame.observation_id) == exclude_obs_id {
                    return;
                }
                let frame = entry.frame.clone();
                *ephemeral_tokens =
                    ephemeral_tokens.saturating_add(ephemeral_frame_tokens(&frame));
                turn_list.push(vision_frame_turn(&frame));
                attachments.push(Self::build_request_attachment(
                    vision_frame_turn_id(&frame),
                    frame,
                ));
            };
            if request.turns.is_empty() {
                for entry in &history_entries {
                    if entry.anchor_turn_id.is_none() {
                        emit_history(&mut turns, attachments, ephemeral_tokens, entry);
                    }
                }
                return turns;
            }
            let existing_turn_ids: HashSet<&str> = request
                .turns
                .iter()
                .map(|turn| turn.id.as_str())
                .collect();
            for turn in request.turns {
                turns.push(turn.clone());
                for entry in &history_entries {
                    if let Some(anchor) = entry.anchor_turn_id.as_deref()
                        && existing_turn_ids.contains(anchor)
                        && anchor == turn.id.as_str()
                    {
                        emit_history(&mut turns, attachments, ephemeral_tokens, entry);
                    }
                }
            }
            turns
        };

        // Legacy non-desktop / non-tail mode: preserve original behavior when `tail_state` is absent,
        // while preserving all same-turn tool-result images (M9) alongside any desktop frame
        // and any host-owned Operator authority block.
        if slot_tail.is_none() {
            if !self.route.supports_vision() {
                if let Some(auth_text) = operator_authority {
                    let mut turns = request.turns.to_vec();
                    turns.push(Turn::new(
                        format!("op-auth-{}", request.turn_id),
                        TurnRole::User,
                        auth_text,
                    ));
                    return Some(AugmentedVisionRequest {
                        turns,
                        attachments: request.attachments.to_vec(),
                        sent_current_id: None,
                        sent_current_frame: None,
                        sent_zoom_id: None,
                        sent_tool_frame_ids: Vec::new(),
                        sent_current_anchor_turn_id: None,
                        record_history_frame: false,
                        was_initial: false,
                        ephemeral_tokens: auth_tokens,
                    });
                }
                return None;
            }
            if last_is_tool {
                if slot_current.is_none() && tool_frames.is_empty() && history_entries.is_empty() {
                    if let Some(auth_text) = operator_authority {
                        let mut turns = request.turns.to_vec();
                        turns.push(Turn::new(
                            format!("op-auth-{}", request.turn_id),
                            TurnRole::User,
                            auth_text,
                        ));
                        return Some(AugmentedVisionRequest {
                            turns,
                            attachments: request.attachments.to_vec(),
                            sent_current_id: None,
                            sent_current_frame: None,
                            sent_zoom_id: None,
                            sent_tool_frame_ids: Vec::new(),
                            sent_current_anchor_turn_id: None,
                            record_history_frame: false,
                            was_initial: false,
                            ephemeral_tokens: auth_tokens,
                        });
                    }
                    return None;
                }
                let mut frames_to_send: Vec<(PendingVisionFrame, &'static str)> = Vec::new();
                let mut sent_current_id: Option<u64> = None;
                let mut sent_current_frame: Option<PendingVisionFrame> = None;
                let mut sent_zoom_id: Option<u64> = None;
                let mut sent_tool_frame_ids: Vec<u64> = Vec::with_capacity(tool_frames.len());
                if let Some(current) = slot_current {
                    sent_current_id = Some(current.observation_id);
                    sent_current_frame = Some(current.clone());
                    frames_to_send.push((current, "Current"));
                    if let Some((sec, role)) = slot_secondary {
                        if role == "Zoom" {
                            sent_zoom_id = Some(sec.observation_id);
                        }
                        frames_to_send.push((sec, role));
                    }
                }
                for frame in tool_frames {
                    sent_tool_frame_ids.push(frame.observation_id);
                    let role = if frames_to_send.is_empty() {
                        "Current"
                    } else {
                        "ToolImage"
                    };
                    frames_to_send.push((frame, role));
                }
                let anchored_single_current = in_place_history
                    && sent_current_frame.is_some()
                    && !has_secondary
                    && sent_tool_frame_ids.is_empty();
                let mut attachments = request.attachments.to_vec();
                let mut ephemeral_tokens = auth_tokens;
                let mut turns =
                    build_base_turns(&mut attachments, &mut ephemeral_tokens, sent_current_id);
                let mut sent_current_anchor_turn_id: Option<String> = None;
                let mut record_history_frame = false;
                if anchored_single_current {
                    if let Some(current) = sent_current_frame.as_ref() {
                        let frame = current.clone();
                        self.persist_and_record_vision_frame(session_id, request.turn_id, &frame);
                        ephemeral_tokens =
                            ephemeral_tokens.saturating_add(ephemeral_frame_tokens(&frame));
                        turns.push(vision_frame_turn(&frame));
                        attachments.push(Self::build_request_attachment(
                            vision_frame_turn_id(&frame),
                            frame,
                        ));
                        sent_current_anchor_turn_id = anchor_turn_id.clone();
                        record_history_frame = true;
                    }
                    if let Some(auth_text) = operator_authority {
                        turns.push(Turn::new(
                            format!("op-auth-{}", request.turn_id),
                            TurnRole::User,
                            auth_text,
                        ));
                    }
                    let _ = frames_to_send;
                } else {
                    if let Some(auth_text) = operator_authority {
                        turns.push(Turn::new(
                            format!("op-auth-{}", request.turn_id),
                            TurnRole::User,
                            auth_text,
                        ));
                    }
                    if !frames_to_send.is_empty() {
                        let first_id = frames_to_send[0].0.observation_id;
                        let synth_id = format!("obs-frame-{first_id}");
                        let mut caption_lines = Vec::with_capacity(frames_to_send.len());
                        for (idx, (frame, role)) in frames_to_send.into_iter().enumerate() {
                            self.persist_and_record_vision_frame(
                                session_id,
                                request.turn_id,
                                &frame,
                            );
                            ephemeral_tokens = ephemeral_tokens
                                .saturating_add(ephemeral_frame_tokens(&frame));
                            let image_num = idx + 1;
                            let line = match (role, &frame.roi_label) {
                                ("Zoom", _) => format!(
                                    "Image {image_num} (Zoom, obs={}, zoom_relative=true): {}",
                                    frame.observation_id, frame.caption
                                ),
                                ("Baseline", _) => format!(
                                    "Image {image_num} (Pre-action baseline, obs={}, comparison only): {}",
                                    frame.observation_id, frame.caption
                                ),
                                (r, Some(roi)) => format!(
                                    "Image {image_num} ({r}, obs={}, {roi}): {}",
                                    frame.observation_id, frame.caption
                                ),
                                (r, None) => format!(
                                    "Image {image_num} ({r}, obs={}): {}",
                                    frame.observation_id, frame.caption
                                ),
                            };
                            caption_lines.push(line);
                            attachments.push(Self::build_request_attachment(
                                synth_id.clone(),
                                frame,
                            ));
                        }
                        turns.push(Turn::new(synth_id, TurnRole::User, caption_lines.join("\n")));
                    }
                }
                return Some(AugmentedVisionRequest {
                    turns,
                    attachments,
                    sent_current_id,
                    sent_current_frame,
                    sent_zoom_id,
                    sent_tool_frame_ids,
                    sent_current_anchor_turn_id,
                    record_history_frame,
                    was_initial: false,
                    ephemeral_tokens,
                });
            }
            let Some(initial) = self
                .initial_frame
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            else {
                if history_entries.is_empty() && operator_authority.is_none() {
                    return None;
                }
                let mut attachments = request.attachments.to_vec();
                let mut ephemeral_tokens = auth_tokens;
                let mut turns = build_base_turns(&mut attachments, &mut ephemeral_tokens, None);
                if let Some(auth_text) = operator_authority {
                    turns.push(Turn::new(
                        format!("op-auth-{}", request.turn_id),
                        TurnRole::User,
                        auth_text,
                    ));
                }
                return Some(AugmentedVisionRequest {
                    turns,
                    attachments,
                    sent_current_id: None,
                    sent_current_frame: None,
                    sent_zoom_id: None,
                    sent_tool_frame_ids: Vec::new(),
                    sent_current_anchor_turn_id: None,
                    record_history_frame: false,
                    was_initial: false,
                    ephemeral_tokens,
                });
            };
            let initial_id = initial.observation_id;
            let initial_clone = initial.clone();
            let user_turn_id = request
                .turns
                .iter()
                .rev()
                .find(|turn| turn.role == TurnRole::User)
                .map(|turn| turn.id.clone())?;
            self.persist_and_record_vision_frame(session_id, request.turn_id, &initial);
            let mut attachments = request.attachments.to_vec();
            let mut ephemeral_tokens = auth_tokens;
            let mut turns =
                build_base_turns(&mut attachments, &mut ephemeral_tokens, Some(initial_id));
            ephemeral_tokens =
                ephemeral_tokens.saturating_add(ephemeral_frame_tokens(&initial));
            let mut sent_current_anchor_turn_id: Option<String> = None;
            let mut record_history_frame = false;
            if in_place_history {
                turns.push(vision_frame_turn(&initial_clone));
                attachments.push(Self::build_request_attachment(
                    vision_frame_turn_id(&initial_clone),
                    initial,
                ));
                sent_current_anchor_turn_id = anchor_turn_id.clone();
                record_history_frame = true;
                if let Some(auth_text) = operator_authority {
                    turns.push(Turn::new(
                        format!("op-auth-{}", request.turn_id),
                        TurnRole::User,
                        auth_text,
                    ));
                }
            } else {
                if let Some(auth_text) = operator_authority {
                    turns.push(Turn::new(
                        format!("op-auth-{}", request.turn_id),
                        TurnRole::User,
                        auth_text,
                    ));
                }
                attachments.push(Self::build_request_attachment(user_turn_id, initial));
            }
            return Some(AugmentedVisionRequest {
                turns,
                attachments,
                sent_current_id: Some(initial_id),
                sent_current_frame: Some(initial_clone),
                sent_zoom_id: None,
                sent_tool_frame_ids: Vec::new(),
                sent_current_anchor_turn_id,
                record_history_frame,
                was_initial: true,
                ephemeral_tokens,
            });
        }

        // 63a §2.3 ephemeral user tail package path (new user turn AND tool continuation):
        // attaches desktop Current + (Zoom priority, else Baseline) PLUS every same-turn
        // non-desktop tool image without clobbering (M9).
        let tail_map = slot_tail.unwrap_or_default();
        let mut attached_frames: Vec<(PendingVisionFrame, &'static str)> = Vec::new();
        let mut sent_current_id: Option<u64> = None;
        let mut sent_current_frame: Option<PendingVisionFrame> = None;
        let mut sent_zoom_id: Option<u64> = None;
        let mut sent_tool_frame_ids: Vec<u64> = Vec::new();
        let mut was_initial = false;

        if self.route.supports_vision() {
            if let Some(current) = slot_current {
                sent_current_id = Some(current.observation_id);
                sent_current_frame = Some(current.clone());
                attached_frames.push((current, "Current"));
                if let Some((sec, role)) = slot_secondary {
                    if role == "Zoom" {
                        sent_zoom_id = Some(sec.observation_id);
                    }
                    attached_frames.push((sec, role));
                }
            } else if !last_is_tool
                && tool_frames.is_empty()
                && let Some(initial) = self
                    .initial_frame
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            {
                sent_current_id = Some(initial.observation_id);
                sent_current_frame = Some(initial.clone());
                was_initial = true;
                attached_frames.push((initial, "Current"));
                if let Some((sec, role)) = slot_secondary
                    && role == "Zoom"
                {
                    sent_zoom_id = Some(sec.observation_id);
                    attached_frames.push((sec, role));
                }
            }
            for frame in tool_frames {
                sent_tool_frame_ids.push(frame.observation_id);
                let role = if attached_frames.is_empty() {
                    "Current"
                } else {
                    "ToolImage"
                };
                attached_frames.push((frame, role));
            }
        }

        let anchored_single_current = in_place_history
            && sent_current_frame.is_some()
            && !has_secondary
            && sent_tool_frame_ids.is_empty();

        let mut descriptors: Vec<EphemeralImageDescriptor> =
            Vec::with_capacity(attached_frames.len());
        let mut ephemeral_tokens = auth_tokens;
        for (frame, role) in &attached_frames {
            self.persist_and_record_vision_frame(session_id, request.turn_id, frame);
            ephemeral_tokens = ephemeral_tokens.saturating_add(ephemeral_frame_tokens(frame));
            descriptors.push(EphemeralImageDescriptor::from_frame(frame, *role));
        }
        let tail_text = build_ephemeral_tail_text(&tail_map, &descriptors);
        ephemeral_tokens = ephemeral_tokens.saturating_add(
            u64::try_from(tail_text.len())
                .unwrap_or(u64::MAX)
                .div_ceil(4),
        );
        let synth_id = match sent_current_id
            .or(sent_zoom_id)
            .or_else(|| sent_tool_frame_ids.first().copied())
        {
            Some(id) => format!("obs-tail-{id}-{}", request.turn_id),
            None => format!("obs-tail-{}", request.turn_id),
        };
        let mut attachments = request.attachments.to_vec();
        let mut turns =
            build_base_turns(&mut attachments, &mut ephemeral_tokens, sent_current_id);
        let mut sent_current_anchor_turn_id: Option<String> = None;
        let mut record_history_frame = false;
        if anchored_single_current {
            if let Some(current) = sent_current_frame.as_ref() {
                let frame = current.clone();
                turns.push(vision_frame_turn(&frame));
                attachments.push(Self::build_request_attachment(
                    vision_frame_turn_id(&frame),
                    frame,
                ));
                sent_current_anchor_turn_id = anchor_turn_id.clone();
                record_history_frame = true;
            }
        }
        if let Some(auth_text) = operator_authority {
            turns.push(Turn::new(
                format!("op-auth-{}", request.turn_id),
                TurnRole::User,
                auth_text,
            ));
        }
        turns.push(Turn::new(synth_id.clone(), TurnRole::User, tail_text));
        if !anchored_single_current {
            for (frame, _) in attached_frames {
                attachments.push(Self::build_request_attachment(synth_id.clone(), frame));
            }
        }
        Some(AugmentedVisionRequest {
            turns,
            attachments,
            sent_current_id,
            sent_current_frame,
            sent_zoom_id,
            sent_tool_frame_ids,
            sent_current_anchor_turn_id,
            record_history_frame,
            was_initial,
            ephemeral_tokens,
        })
    }

    fn commit_sent_vision(&self, aug: &AugmentedVisionRequest) {
        if aug.was_initial {
            self.initial_frame
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
        if let Some(slot) = &self.vision_slot {
            if aug.record_history_frame
                && let Some(frame) = &aug.sent_current_frame
            {
                slot.record_sent_history_frame(
                    frame.clone(),
                    aug.sent_current_anchor_turn_id.clone(),
                );
            }
            if let Some(id) = aug.sent_current_id {
                slot.clear_if_id(id);
            }
            if let Some(zid) = aug.sent_zoom_id {
                slot.clear_zoom_if_id(zid);
            }
            slot.clear_tool_frames_by_ids(&aug.sent_tool_frame_ids);
            slot.commit_ephemeral_request(aug.ephemeral_tokens, aug.was_initial);
            slot.set_tail_next_hint(None);
        }
    }

    fn record_completion_activity(&self, completion: &Completion) {
        if !completion.content.trim().is_empty() || !completion.tool_calls.is_empty() {
            self.observed_output_or_tool.store(true, Ordering::SeqCst);
        }
    }
}

struct AugmentedVisionRequest {
    turns: Vec<Turn>,
    attachments: Vec<RequestAttachment>,
    sent_current_id: Option<u64>,
    sent_current_frame: Option<PendingVisionFrame>,
    sent_zoom_id: Option<u64>,
    sent_tool_frame_ids: Vec<u64>,
    sent_current_anchor_turn_id: Option<String>,
    record_history_frame: bool,
    was_initial: bool,
    ephemeral_tokens: u64,
}

impl Backend for MeteredVisionBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn trace_identity(&self) -> (Option<&str>, Option<&str>) {
        (Some("chat"), Some(self.route.provider_name.as_str()))
    }

    fn drain_trace_events(&self) -> Vec<Value> {
        std::mem::take(
            &mut *self
                .pending_trace_events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn model(&self) -> Option<&str> {
        self.inner.model()
    }

    fn model_descriptor(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::providers::registry::ModelDescriptor>, BackendError> {
        self.inner.model_descriptor(model)
    }

    fn model_capabilities(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ProviderCapabilities>, BackendError> {
        self.inner.model_capabilities(model)
    }

    fn connection_snapshot(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ConnectionSnapshot>, BackendError> {
        self.inner.connection_snapshot(model)
    }

    fn request_binding(
        &self,
        model: Option<&str>,
    ) -> Result<zenpi::backend::BackendRequestBinding, BackendError> {
        self.inner.request_binding(model)
    }

    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        self.reserve_budget()?;
        let session_id = self.session_id.as_deref().unwrap_or("session");
        let is_compaction = request.tools.is_empty()
            && request.turns.len() == 1
            && request
                .instructions
                .is_some_and(|i| i.contains("只总结用户任务") || i.contains("summarization assistant"));
        let augmented = self.augment_request_with_vision(&request, session_id, is_compaction);
        let result = if let Some(ref aug) = augmented {
            let forwarded = CompletionRequest {
                turns: aug.turns.as_slice(),
                attachments: aug.attachments.as_slice(),
                ..request
            };
            self.inner.complete(forwarded)
        } else {
            self.inner.complete(request)
        };
        match result {
            Ok(completion) => {
                if let Some(ref aug) = augmented {
                    self.commit_sent_vision(aug);
                }
                self.record_completion_activity(&completion);
                self.settle_budget(&completion);
                Ok(completion)
            }
            Err(err) => Err(err),
        }
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        self.reserve_budget()?;
        let session_id = if !control.scope.session_id.trim().is_empty() {
            control.scope.session_id.as_str()
        } else {
            self.session_id.as_deref().unwrap_or("session")
        };
        let is_compaction = control.scope.purpose == RequestPurpose::SemanticCompaction;
        let augmented = self.augment_request_with_vision(&request, session_id, is_compaction);
        let observed = Arc::clone(&self.observed_output_or_tool);
        let mut wrapped_sink = |event: ProviderEvent| {
            match &event {
                ProviderEvent::TextDelta { delta } | ProviderEvent::ReasoningDelta { delta }
                    if !delta.is_empty() =>
                {
                    observed.store(true, Ordering::SeqCst);
                }
                ProviderEvent::ToolCallDelta { .. } | ProviderEvent::ToolCallReady { .. } => {
                    observed.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
            sink(event)
        };
        let result = if let Some(ref aug) = augmented {
            let forwarded = CompletionRequest {
                turns: aug.turns.as_slice(),
                attachments: aug.attachments.as_slice(),
                ..request
            };
            self.inner
                .complete_with_request_control(forwarded, control, &mut wrapped_sink)
        } else {
            self.inner
                .complete_with_request_control(request, control, &mut wrapped_sink)
        };
        match result {
            Ok(completion) => {
                if let Some(ref aug) = augmented {
                    self.commit_sent_vision(aug);
                }
                self.record_completion_activity(&completion);
                self.settle_budget(&completion);
                Ok(completion)
            }
            Err(err) => Err(err),
        }
    }
}

/// Execute one real multimodal image inference call (e.g. `test_assist` vision /
/// OCR probe) against `route` using `zenpi`'s native image attachment path and
/// `local_guard` egress enforcement. Never falls back to `GET /models`.
pub fn run_vision_assist_turn(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    prompt: &str,
    mime_type: &str,
    image_bytes: Vec<u8>,
) -> Result<String, BrainError> {
    read_image_with_helper(
        route,
        store,
        policy,
        HelperImageRequest {
            prompt,
            mime_type,
            image_bytes,
            max_output_tokens: 256,
            meter: None,
        },
    )
}

/// Ask `route` about an image. The route must support vision.
pub fn read_image_with_helper(
    route: &ResolvedRoute,
    store: &dyn KeyRefStore,
    policy: LocalModePolicy,
    request: HelperImageRequest<'_>,
) -> Result<String, BrainError> {
    let HelperImageRequest {
        prompt,
        mime_type,
        image_bytes,
        max_output_tokens,
        meter,
    } = request;
    if !route.supports_vision() {
        return Err(BrainError::VisionRequired {
            provider: route.provider_name.clone(),
            model: route.model.clone(),
            reason: "selected route does not support vision image attachments".into(),
        });
    }
    let backend = MeteredVisionBackend::new(
        build_zenpi_backend(route, store, policy)?,
        route.clone(),
        meter,
        None,
        None,
        Arc::new(AtomicBool::new(false)),
    );
    let turn_id = "assist-probe-1".to_owned();
    let turns = vec![Turn::new(turn_id.clone(), TurnRole::User, prompt.to_owned())];
    let ext = if mime_type.contains("png") { "png" } else { "jpg" };
    let filename = format!("assist-sample.{ext}");
    let size_bytes = u64::try_from(image_bytes.len()).unwrap_or(u64::MAX);
    let attachments = vec![RequestAttachment {
        turn_id: turn_id.clone(),
        input: InputAttachment {
            kind: AttachmentKind::Image,
            mime_type: mime_type.to_owned(),
            path: Some(filename.clone()),
            url: None,
            file_id: None,
        },
        filename: Some(filename),
        data: Some(image_bytes),
        size_bytes: Some(size_bytes),
        sha256: None,
    }];
    let request = CompletionRequest::new(&turn_id, &turns, route.model.as_deref(), &[])
        .with_attachments(&attachments)
        .with_max_output_tokens(max_output_tokens);
    let completion = backend
        .complete(request)
        .map_err(|err| BrainError::Transport(err.to_string()))?;
    let output = completion.content.trim().to_owned();
    if output.is_empty() {
        return Err(BrainError::Protocol(
            "vision/OCR model returned an empty response".to_owned(),
        ));
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Engine-neutral TurnEngine adapter backed by embedded `zenpi`
// ---------------------------------------------------------------------------

pub(crate) type ZenpiSkillSet = zenpi::skills::SkillSet;

pub(crate) fn zenpi_skill_metadata(skills: &ZenpiSkillSet) -> Vec<SkillMeta> {
    skills
        .metadata()
        .map(|m| SkillMeta {
            name: m.name.clone(),
            source: m.source.clone(),
            disable_model_invocation: m.disable_model_invocation,
        })
        .collect()
}

pub(crate) fn zenpi_discover_skills(user_root: &Path, project_root: &Path) -> ZenpiSkillSet {
    zenpi::skills::SkillSet::load_with_paths(user_root, project_root, &[], || false)
        .unwrap_or_default()
}

pub(crate) fn zenpi_load_selected_skills(
    user_root: &Path,
    project_root: &Path,
    requested: &[String],
) -> Result<(Option<LoadedSkillSet>, Vec<(String, String)>), SkillLoadError> {
    let all_skills = zenpi_discover_skills(user_root, project_root);
    let mut selected_paths = Vec::new();
    let mut bodies = Vec::new();
    let mut seen = BTreeSet::new();
    for raw_name in requested {
        let name = raw_name.trim();
        if name.is_empty() || !seen.insert(name.to_owned()) {
            continue;
        }
        let Some(meta) = all_skills.metadata().find(|m| m.name == name) else {
            return Err(SkillLoadError::NotFound(name.to_owned()));
        };
        selected_paths.push(meta.source.clone());
        match all_skills.load_body(
            name,
            zenpi::skills::SkillInvocation::Model,
            "",
            || false,
        ) {
            Ok(body) => bodies.push((name.to_owned(), body.body)),
            Err(err) => {
                return Err(SkillLoadError::Unavailable(format!(
                    "could not load skill '{name}': {err}"
                )));
            }
        }
    }
    let empty_root = PathBuf::from("__operator_no_implicit_skills__");
    let scoped = zenpi::skills::SkillSet::load_with_paths(
        &empty_root,
        &empty_root,
        &selected_paths,
        || false,
    )
    .map_err(|err| {
        SkillLoadError::Unavailable(format!("failed to assemble selected skills: {err}"))
    })?;
    Ok((Some(LoadedSkillSet { inner: scoped }), bodies))
}

pub(crate) fn zenpi_route_supports_reasoning(route: &ResolvedRoute) -> bool {
    let Some(model) = route
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return true;
    };
    let registry = zenpi::providers::registry::ModelRegistry::default();
    let preferred_provider = match route.protocol {
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses | WireProtocol::OllamaChat => {
            Some("openai")
        }
        WireProtocol::AnthropicMessages => Some("anthropic"),
        WireProtocol::GeminiHttp => Some("google"),
        _ => None,
    };
    let mut descriptor = preferred_provider.and_then(|provider| {
        registry
            .list(provider)
            .into_iter()
            .find(|descriptor| descriptor.id == model)
    });
    if descriptor.is_none() {
        for provider in ["openai", "anthropic", "google", "deepseek", "openai-codex"] {
            if let Some(found) = registry
                .list(provider)
                .into_iter()
                .find(|descriptor| descriptor.id == model)
            {
                descriptor = Some(found);
                break;
            }
        }
    }
    match descriptor {
        Some(descriptor) => {
            descriptor.capabilities.reasoning || !descriptor.reasoning_levels.is_empty()
        }
        None => true,
    }
}

pub(crate) fn resolve_route_reasoning_effort_zenpi(
    route: &ResolvedRoute,
    model: &str,
) -> Option<String> {
    let wire_api = match route.protocol {
        WireProtocol::OpenAiChat | WireProtocol::OllamaChat => OpenAiWireApi::ChatCompletions,
        WireProtocol::OpenAiResponses => OpenAiWireApi::Responses,
        WireProtocol::AnthropicMessages => OpenAiWireApi::AnthropicMessages,
        WireProtocol::GeminiHttp => OpenAiWireApi::GoogleGenerativeAi,
        _ => return None,
    };
    resolve_zenpi_reasoning_effort(route, wire_api, model)
}

fn to_zenpi_side_effect(se: turn_engine::ToolSideEffect) -> ToolSideEffect {
    match se {
        turn_engine::ToolSideEffect::ReadOnly => ToolSideEffect::ReadOnly,
        turn_engine::ToolSideEffect::WorkspaceWrite => ToolSideEffect::WorkspaceWrite,
        turn_engine::ToolSideEffect::CommandExecution => ToolSideEffect::CommandExecution,
        turn_engine::ToolSideEffect::HostDelivery => ToolSideEffect::HostDelivery,
    }
}

fn from_zenpi_side_effect(se: ToolSideEffect) -> turn_engine::ToolSideEffect {
    match se {
        ToolSideEffect::ReadOnly => turn_engine::ToolSideEffect::ReadOnly,
        ToolSideEffect::WorkspaceWrite => turn_engine::ToolSideEffect::WorkspaceWrite,
        ToolSideEffect::CommandExecution => turn_engine::ToolSideEffect::CommandExecution,
        ToolSideEffect::HostDelivery => turn_engine::ToolSideEffect::HostDelivery,
    }
}

fn to_zenpi_exec_mode(mode: turn_engine::ToolExecutionMode) -> ToolExecutionMode {
    match mode {
        turn_engine::ToolExecutionMode::Sequential => ToolExecutionMode::Sequential,
        turn_engine::ToolExecutionMode::Parallel => ToolExecutionMode::Parallel,
    }
}

fn to_zenpi_tool_error(err: turn_engine::ToolError) -> ToolError {
    match err {
        turn_engine::ToolError::InvalidDefinition(msg) => ToolError::InvalidDefinition(msg),
        turn_engine::ToolError::InvalidArguments(msg) => ToolError::InvalidArguments(msg),
        turn_engine::ToolError::InvalidCall(msg) => ToolError::InvalidCall(msg),
        turn_engine::ToolError::UnknownTool(msg) => ToolError::UnknownTool(msg),
        turn_engine::ToolError::PolicyDenied { tool, side_effect } => ToolError::PolicyDenied {
            tool,
            side_effect: to_zenpi_side_effect(side_effect),
        },
        turn_engine::ToolError::Unsupported(msg) => ToolError::Unsupported(msg),
        turn_engine::ToolError::LimitExceeded(msg) => ToolError::LimitExceeded(msg),
        turn_engine::ToolError::CommandFailed(msg) => ToolError::CommandFailed(msg),
        turn_engine::ToolError::Cancelled => ToolError::Cancelled,
        turn_engine::ToolError::Io(io_err) => ToolError::Io(io_err),
    }
}

fn to_zenpi_bridge_config(config: &TurnEngineConfig) -> ZenpiBridgeConfig {
    let mut out = ZenpiBridgeConfig::new(config.workspace_root.clone());
    out.enable_read_builtins = config.enable_read_builtins;
    out.enable_write_builtins = config.enable_write_builtins;
    out.enable_run_command = config.enable_run_command;
    out.enable_host_delivery = config.enable_host_delivery;
    out.desktop_inline_tools = config.desktop_inline_tools.clone();
    out.dag_spawn_policy = if config.disable_dag_spawn {
        DagSpawnPolicy::Disabled
    } else {
        DagSpawnPolicy::CurrentExe
    };
    out.max_fallback_text_bytes = config.max_fallback_text_bytes;
    out.max_artifact_bytes = config.max_artifact_bytes;
    out.prompt_profile = config.prompt_profile.as_ref().map(|profile| match profile {
        turn_engine::PromptProfile::Default => PromptProfile::Default,
        turn_engine::PromptProfile::HostOwned {
            instructions,
            summary_instructions,
            summary_format,
        } => PromptProfile::HostOwned {
            instructions: Arc::clone(instructions),
            summary_instructions: Arc::clone(summary_instructions),
            summary_format: Arc::clone(summary_format),
        },
    });
    out.auto_compact_tokens = config.auto_compact_tokens;
    out.auto_compact_threshold_live = config.auto_compact_threshold_live.clone();
    out.vision_slot = config.vision_slot.clone();
    out.enable_skill_resources = config.enable_skill_resources;
    out.skill_set = config.skill_set.as_ref().map(|s| s.inner.clone());
    out
}

struct NeutralToolHostBridge(Arc<dyn ToolHost>);

impl ZenpiToolCatalog for NeutralToolHostBridge {
    fn tools(&self) -> Vec<CatalogToolSpec> {
        self.0
            .tools()
            .into_iter()
            .map(|spec| CatalogToolSpec {
                definition: ToolDefinition {
                    name: spec.definition.name,
                    description: spec.definition.description,
                    input_schema: spec.definition.input_schema,
                    side_effect: to_zenpi_side_effect(spec.definition.side_effect),
                },
                execution_mode: to_zenpi_exec_mode(spec.execution_mode),
            })
            .collect()
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        meta: Option<CallInvocationMeta>,
        arguments: Value,
    ) -> BoxFuture<'a, Result<CatalogToolOutput, ToolError>> {
        let neutral_meta = meta.map(|m| turn_engine::CallInvocationMeta {
            session_id: m.session_id,
            turn_id: m.turn_id,
            call_id: m.call_id,
            input_segment: m.input_segment,
            delivery_conclude_eligible: m.delivery_conclude_eligible,
        });
        Box::pin(async move {
            self.0
                .invoke(name, neutral_meta, arguments)
                .await
                .map_err(to_zenpi_tool_error)
        })
    }
}

struct NeutralFallbackPortBridge(Arc<dyn FallbackPort>);

impl ZenpiFallbackPort for NeutralFallbackPortBridge {
    fn has_accepted_final(
        &self,
        session_id: &str,
        parent_turn_id: &str,
        input_segment: u64,
    ) -> bool {
        self.0
            .has_accepted_final(session_id, parent_turn_id, input_segment)
    }

    fn accept_fallback_final<'a>(
        &'a self,
        request: FallbackFinalRequest,
    ) -> BoxFuture<'a, Result<HostDeliveryTicket, String>> {
        self.0.accept_fallback_final(request)
    }
}

struct NeutralContextProviderBridge(Arc<dyn ContextProvider>);

impl ZenpiContextProvider for NeutralContextProviderBridge {
    fn render_host_context(
        &self,
        turn_id: &str,
        visible_tools: &[ToolDefinition],
    ) -> Result<String, String> {
        let neutral_tools: Vec<turn_engine::ToolDefinition> = visible_tools
            .iter()
            .map(|def| turn_engine::ToolDefinition {
                name: def.name.clone(),
                description: def.description.clone(),
                input_schema: def.input_schema.clone(),
                side_effect: from_zenpi_side_effect(def.side_effect),
            })
            .collect();
        self.0.render_host_context(turn_id, &neutral_tools)
    }
}

struct SharedBackend(Arc<dyn Backend>);

impl Backend for SharedBackend {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        self.0.complete(request)
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        self.0.complete_with_request_control(request, control, sink)
    }

    fn complete_with_control(
        &self,
        request: CompletionRequest<'_>,
        cancelled: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        self.0.complete_with_control(request, cancelled, sink)
    }

    fn connection_snapshot(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ConnectionSnapshot>, BackendError> {
        self.0.connection_snapshot(model)
    }

    fn request_binding(
        &self,
        model: Option<&str>,
    ) -> Result<zenpi::backend::BackendRequestBinding, BackendError> {
        self.0.request_binding(model)
    }

    fn name(&self) -> &str {
        self.0.name()
    }

    fn trace_identity(&self) -> (Option<&str>, Option<&str>) {
        self.0.trace_identity()
    }

    fn drain_trace_events(&self) -> Vec<Value> {
        self.0.drain_trace_events()
    }

    fn model(&self) -> Option<&str> {
        self.0.model()
    }

    fn model_descriptor(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::providers::registry::ModelDescriptor>, BackendError> {
        self.0.model_descriptor(model)
    }

    fn model_catalog(&self) -> Vec<zenpi::providers::registry::ModelDescriptor> {
        self.0.model_catalog()
    }

    fn model_capabilities(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ProviderCapabilities>, BackendError> {
        self.0.model_capabilities(model)
    }

    fn reasoning_effort(&self) -> Option<&str> {
        self.0.reasoning_effort()
    }

    fn validate_reasoning_effort(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), BackendError> {
        self.0.validate_reasoning_effort(model, effort)
    }

    fn validate_history_model(
        &self,
        turns: &[Turn],
        model: Option<&str>,
    ) -> Result<(), BackendError> {
        self.0.validate_history_model(turns, model)
    }

    fn validate_model(&self, model: Option<&str>) -> Result<(), BackendError> {
        self.0.validate_model(model)
    }
}

fn project_committed_tool_results(turns: &[Turn]) -> Vec<CommittedToolResult> {
    turns
        .iter()
        .filter(|turn| turn.role == TurnRole::Tool)
        .filter_map(|turn| {
            let meta = turn.metadata.as_ref()?;
            let call_id = meta
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let tool_name = meta
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let outcome = meta
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let is_error = meta.get("is_error").and_then(Value::as_bool) == Some(true)
                || matches!(outcome.as_deref(), Some("failed" | "cancelled" | "canceled"));
            let model_text = meta
                .get("model_text")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(CommittedToolResult {
                turn_id: turn.id.clone(),
                call_id,
                tool_name,
                is_error,
                outcome,
                content: turn.content.clone(),
                model_text,
            })
        })
        .collect()
}

fn map_provider_event(event: &ProviderEvent) -> Option<TurnStreamEvent> {
    match event {
        ProviderEvent::ReasoningDelta { delta } => Some(TurnStreamEvent::ReasoningDelta {
            delta: delta.clone(),
        }),
        ProviderEvent::TextDelta { delta } => Some(TurnStreamEvent::TextDelta {
            delta: delta.clone(),
        }),
        ProviderEvent::TextDone { text } => Some(TurnStreamEvent::TextDone { text: text.clone() }),
        ProviderEvent::ToolCallReady { .. } => Some(TurnStreamEvent::ToolCallReady),
        ProviderEvent::ToolCallDone { .. } => Some(TurnStreamEvent::ToolCallDone),
        ProviderEvent::Usage { usage } => Some(TurnStreamEvent::Usage(TurnUsageDelta {
            input_tokens: usage.input_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            output_tokens: usage.output_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        })),
        ProviderEvent::Completed { response_id, model } => Some(TurnStreamEvent::Completed {
            response_id: response_id.clone(),
            model: model.clone(),
        }),
        _ => None,
    }
}

struct StreamFinishGuard<'a>(Option<&'a Arc<dyn TurnExecutionHooks>>);

impl Drop for StreamFinishGuard<'_> {
    fn drop(&mut self) {
        if let Some(hooks) = self.0 {
            hooks.on_stream_finished();
        }
    }
}

struct HookedBackend {
    inner: MeteredVisionBackend,
    binding: SharedBackend,
    hooks: Option<Arc<dyn TurnExecutionHooks>>,
}

impl Backend for HookedBackend {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        if let Some(hooks) = &self.hooks {
            hooks.on_non_streaming_request_start();
        }
        let out = self.inner.complete(request);
        if let Ok(completion) = &out
            && let Some(hooks) = &self.hooks
        {
            hooks.on_non_streaming_completion(!completion.tool_calls.is_empty());
        }
        out
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        let for_the_user = control.scope.purpose != RequestPurpose::SemanticCompaction;
        let last_turn_is_tool = request
            .turns
            .last()
            .is_some_and(|turn| turn.role == TurnRole::Tool);
        if let Some(hooks) = &self.hooks {
            let committed = project_committed_tool_results(request.turns);
            if let Some(early) = hooks.on_before_model_request(for_the_user, last_turn_is_tool, &committed) {
                sink(ProviderEvent::TextDelta {
                    delta: early.summary.clone(),
                })?;
                sink(ProviderEvent::TextDone {
                    text: early.summary.clone(),
                })?;
                sink(ProviderEvent::Completed {
                    response_id: Some("early_finish".to_owned()),
                    model: self.binding.0.model().map(str::to_owned),
                })?;
                return Ok(Completion::text(early.summary));
            }
            hooks.on_stream_started();
        }
        let _guard = StreamFinishGuard(self.hooks.as_ref());
        let hooks_ref = self.hooks.as_ref();
        let out = self
            .inner
            .complete_with_request_control(request, control, &mut |event| {
                if let Some(hooks) = hooks_ref
                    && let Some(neutral) = map_provider_event(&event)
                {
                    hooks.on_provider_event(for_the_user, &neutral);
                }
                sink(event)
            });
        drop(_guard);
        if let Ok(completion) = &out
            && let Some(hooks) = &self.hooks
        {
            let neutral = TurnModelCompletion {
                content: completion.content.clone(),
                tool_calls: completion
                    .tool_calls
                    .iter()
                    .map(|c| TurnToolCall {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        arguments: c.arguments.clone(),
                    })
                    .collect(),
                stopped_by_length: completion.stop_reason == zenpi::backend::StopReason::Length,
            };
            hooks.on_model_completion(for_the_user, &neutral);
        }
        out
    }

    fn connection_snapshot(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ConnectionSnapshot>, BackendError> {
        self.binding.0.connection_snapshot(model)
    }

    fn request_binding(
        &self,
        model: Option<&str>,
    ) -> Result<zenpi::backend::BackendRequestBinding, BackendError> {
        self.binding.0.request_binding(model)
    }

    fn name(&self) -> &str {
        self.binding.0.name()
    }

    fn trace_identity(&self) -> (Option<&str>, Option<&str>) {
        self.inner.trace_identity()
    }

    fn drain_trace_events(&self) -> Vec<Value> {
        self.inner.drain_trace_events()
    }

    fn model(&self) -> Option<&str> {
        self.binding.0.model()
    }

    fn model_descriptor(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::providers::registry::ModelDescriptor>, BackendError> {
        self.binding.0.model_descriptor(model)
    }

    fn model_catalog(&self) -> Vec<zenpi::providers::registry::ModelDescriptor> {
        self.binding.0.model_catalog()
    }

    fn model_capabilities(
        &self,
        model: Option<&str>,
    ) -> Result<Option<zenpi::backend::ProviderCapabilities>, BackendError> {
        self.binding.0.model_capabilities(model)
    }

    fn reasoning_effort(&self) -> Option<&str> {
        self.binding.0.reasoning_effort()
    }

    fn validate_reasoning_effort(
        &self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), BackendError> {
        self.binding.0.validate_reasoning_effort(model, effort)
    }

    fn validate_history_model(
        &self,
        turns: &[Turn],
        model: Option<&str>,
    ) -> Result<(), BackendError> {
        self.binding.0.validate_history_model(turns, model)
    }

    fn validate_model(&self, model: Option<&str>) -> Result<(), BackendError> {
        self.binding.0.validate_model(model)
    }
}

fn backend_error_is_retryable(error: &BackendError) -> bool {
    match error {
        BackendError::Transport(_)
        | BackendError::DeadlineExceeded
        | BackendError::CircuitOpen { .. } => true,
        BackendError::HttpStatus { status, .. } => {
            *status == 408 || *status == 429 || (500..=599).contains(status)
        }
        _ => false,
    }
}

fn safe_backend_error_summary(error: &BackendError) -> String {
    match error {
        BackendError::HttpStatus { status, body, .. } => {
            let detail = body
                .as_deref()
                .map(safe_invalid_response_detail)
                .unwrap_or_default();
            if detail.is_empty() {
                format!("backend HTTP status: {status} ({})", error.code())
            } else {
                format!("backend HTTP status: {status} ({}): {detail}", error.code())
            }
        }
        BackendError::InvalidResponse(detail) => {
            let safe_detail = safe_invalid_response_detail(detail);
            if safe_detail.is_empty() {
                format!("backend returned an invalid response ({})", error.code())
            } else {
                format!(
                    "backend returned an invalid response ({}): {safe_detail}",
                    error.code()
                )
            }
        }
        BackendError::ContextOverflow { message } => {
            let detail = safe_invalid_response_detail(message);
            if detail.is_empty() {
                format!("backend context window exceeded ({})", error.code())
            } else {
                format!(
                    "backend context window exceeded ({}): {detail}",
                    error.code()
                )
            }
        }
        BackendError::Authentication { code } => format!("backend authentication: {code}"),
        BackendError::CircuitOpen { retry_after_ms } => {
            format!("backend circuit is open for another {retry_after_ms} ms")
        }
        BackendError::EmptyResponse => "backend returned an empty completion".to_owned(),
        BackendError::Cancelled => "backend request was cancelled".to_owned(),
        BackendError::Steered => "backend request was superseded by a steer".to_owned(),
        BackendError::DeadlineExceeded => "backend request deadline exceeded".to_owned(),
        BackendError::Configuration(message) if message.starts_with(SESSION_BUDGET_EXCEEDED) => {
            message[SESSION_BUDGET_EXCEEDED.len()..]
                .trim_start_matches([':', ' '])
                .to_owned()
        }
        BackendError::Configuration(_)
        | BackendError::Transport(_)
        | BackendError::AdmissionDenied(_) => error.to_string(),
    }
}

fn map_agent_error_to_turn_engine(error: AgentError) -> TurnEngineError {
    match error {
        AgentError::Closed => TurnEngineError::Closed,
        AgentError::NoActiveTurn | AgentError::NotIdle => {
            TurnEngineError::TurnFailed(error.to_string())
        }
        AgentError::InvalidTurn(msg) => TurnEngineError::InvalidTurn(msg),
        AgentError::Session(err) => TurnEngineError::Session(err.to_string()),
        AgentError::B3(msg) => TurnEngineError::Handoff(msg.to_string()),
        AgentError::Tool(err) => TurnEngineError::Tool(err.to_string()),
        AgentError::ToolLoopLimit(limit) => TurnEngineError::ToolLoopLimit(format!(
            "tool loop limit exceeded ({limit})"
        )),
        AgentError::Recovery(msg) => TurnEngineError::Recovery(msg),
        AgentError::Governance(msg) => TurnEngineError::Governance(msg),
        AgentError::Approval(msg) => TurnEngineError::Approval(msg.to_string()),
        AgentError::Backend(ref backend_error) => match backend_error {
            BackendError::Cancelled => TurnEngineError::Cancelled,
            BackendError::ContextOverflow { .. } => {
                TurnEngineError::ContextOverflow(safe_backend_error_summary(backend_error))
            }
            BackendError::Configuration(message) => {
                if message.starts_with(SESSION_BUDGET_EXCEEDED) {
                    TurnEngineError::BudgetExceeded(safe_backend_error_summary(backend_error))
                } else {
                    TurnEngineError::Config(safe_backend_error_summary(backend_error))
                }
            }
            _ => {
                let summary = safe_backend_error_summary(backend_error);
                if backend_error_is_retryable(backend_error) {
                    TurnEngineError::BackendRetryable {
                        summary,
                        code: "model_failed",
                    }
                } else {
                    TurnEngineError::BackendFatal {
                        summary,
                        code: "model_failed",
                    }
                }
            }
        },
    }
}

/// Active turn session delegating directly to embedded `zenpi::core::Agent`.
struct ZenpiTurnSession {
    agent: Agent,
    bridge_config: ZenpiBridgeConfig,
    runtime_handle: Handle,
    fallback_port: Option<Arc<dyn ZenpiFallbackPort>>,
    repaired_interrupted_tools: usize,
}

impl TurnSession for ZenpiTurnSession {
    fn session_id(&self) -> &str {
        self.agent.session().session_id()
    }

    fn repaired_interrupted_tools(&self) -> usize {
        self.repaired_interrupted_tools
    }

    fn steer_handle(&self) -> TurnSteerHandle {
        let port = self.agent.input_port();
        let session_id = self.agent.session().session_id().to_owned();
        TurnSteerHandle::from_submitter(move |text| {
            let unique_id = uuid::Uuid::new_v4().simple();
            let req = zenpi::protocol::InputQueueRequest {
                schema_version: zenpi::protocol::PROTOCOL_VERSION,
                id: format!("steer-req-{unique_id}"),
                kind: "input_queue".to_owned(),
                session_id: session_id.clone(),
                input_queue: zenpi::protocol::InputQueueAction::Enqueue {
                    input_id: format!("steer-{unique_id}"),
                    kind: zenpi::input_queue::InputKind::Steer,
                    text,
                },
            };
            let ticket = port.submit(req).map_err(|err| err.to_string())?;
            Ok(TurnSteerTicket::from_poller(move || {
                match ticket.try_recv() {
                    Ok(Ok(_)) => TurnSteerStatus::Accepted,
                    Ok(Err(err)) => TurnSteerStatus::Rejected(err),
                    Err(mpsc::TryRecvError::Empty) => TurnSteerStatus::Pending,
                    Err(mpsc::TryRecvError::Disconnected) => TurnSteerStatus::Disconnected,
                }
            }))
        })
    }

    fn run_turn(
        &mut self,
        request: TurnRequest,
        tracked_turn_id: Option<&mut Option<String>>,
        cancel: &CancellationToken,
        on_event: &mut dyn FnMut(TurnStreamEvent),
    ) -> Result<TurnOutcome, TurnEngineError> {
        let cancel_waker = zenpi::backend::CancelWaker::new();
        let wake_handle = {
            let waker = cancel_waker.clone();
            let token = cancel.clone();
            self.runtime_handle.spawn(async move {
                token.cancelled().await;
                waker.wake();
            })
        };
        let mut usage = TurnUsageDelta::default();
        let mut model_turns = 0_usize;
        let mut local_turn_id: Option<String> = None;
        let tracked = tracked_turn_id.unwrap_or(&mut local_turn_id);
        let fallback_ref = request
            .use_fallback_delivery
            .then_some(self.fallback_port.as_ref())
            .flatten();
        let attempt = zenpi::backend::with_cancel_waker(&cancel_waker, || {
            run_root_turn_with_fallback_tracked(
                &mut self.agent,
                &self.bridge_config,
                &self.runtime_handle,
                fallback_ref,
                TurnInputRequest::new(request.prompt),
                tracked,
                || cancel.is_cancelled(),
                |event| {
                    if let Some(neutral) = map_provider_event(&event) {
                        match &neutral {
                            TurnStreamEvent::Usage(delta) => usage.add_assign(*delta),
                            TurnStreamEvent::Completed { .. } => {
                                model_turns = model_turns.saturating_add(1);
                            }
                            _ => {}
                        }
                        on_event(neutral);
                    }
                    Ok(())
                },
            )
        });
        wake_handle.abort();
        match attempt {
            Ok(outcome) => Ok(TurnOutcome {
                assistant_text: outcome.assistant.as_ref().map(|t| t.content.clone()),
                assistant_turn_id: outcome.assistant.as_ref().map(|t| t.id.clone()),
                fallback_ticket: outcome.fallback_ticket,
                delivery_warning: outcome.delivery_warning,
                usage,
                model_turns,
            }),
            Err(err) => Err(map_agent_error_to_turn_engine(err)),
        }
    }

    fn committed_tool_results(&self) -> Vec<CommittedToolResult> {
        project_committed_tool_results(self.agent.session().turns())
    }

    fn latest_request_timing(&self) -> Option<TurnTimingSummary> {
        latest_request_record_from_turns(self.agent.session().turns())
            .as_ref()
            .map(summarize_request_timing)
    }
}

/// Default `TurnEngine` adapter delegating directly to embedded `zenpi`.
pub struct ZenpiTurnEngine;

impl TurnEngine for ZenpiTurnEngine {
    fn name(&self) -> &'static str {
        "zenpi-embedded"
    }

    fn open_session(
        &self,
        request: TurnSessionOpenRequest<'_>,
    ) -> Result<Box<dyn TurnSession>, TurnEngineError> {
        let mut raw_backend = build_zenpi_openai_backend_with_thinking(
            request.route,
            request.store,
            request.policy,
            request.request_overrides,
            request.thinking_controller,
        )
        .map_err(|err| {
            if request.atomic_model_switch.is_some() {
                TurnEngineError::ModelSwitch(format!(
                    "target model backend initialization failed: {err}"
                ))
            } else {
                TurnEngineError::Config(err.to_string())
            }
        })?;
        if let Some(hooks) = request.hooks.as_ref() {
            let hooks_obs = Arc::clone(hooks);
            let protocol = request.protocol_wire_label;
            raw_backend = raw_backend.with_inference_observer(move |event| match event {
                zenpi::backend::InferenceEvent::Sent {
                    model,
                    reasoning_effort,
                } => hooks_obs.on_inference_sent(protocol, model, reasoning_effort),
                zenpi::backend::InferenceEvent::ModelEcho(model) => {
                    hooks_obs.on_inference_model_echo(model)
                }
            });
        }
        let base: Arc<dyn Backend> = Arc::new(raw_backend);
        let descriptor_budget = base
            .model_descriptor(request.route.model.as_deref())
            .ok()
            .flatten()
            .map(|desc| zenpi::context::ContextBudget {
                max_tokens: desc.context_window,
                reserved_output_tokens: desc.max_output_tokens.min(16_384),
            });

        let (session_store, resume_info) = match request.journal {
            TurnSessionJournal::CreateNew { path } => {
                let store = zenpi::session::SessionStore::open(&path).map_err(|err| {
                    TurnEngineError::Session(format!("Could not open the zenpi session store: {err}"))
                })?;
                (store, None)
            }
            TurnSessionJournal::ResumeExisting {
                path,
                expected_session_id,
                clear_pending_input_queue,
            } => {
                let store = zenpi::session::SessionStore::open_existing(&path).map_err(|err| {
                    TurnEngineError::Session(format!(
                        "Could not open existing zenpi session journal: {err}"
                    ))
                })?;
                if let Some(expected_id) = expected_session_id.as_deref()
                    && store.session_id() != expected_id
                {
                    return Err(TurnEngineError::Session(format!(
                        "Session journal id mismatch: expected {expected_id}, found {}",
                        store.session_id()
                    )));
                }
                (store, Some((path, expected_session_id, clear_pending_input_queue)))
            }
        };

        let journal_session_id = session_store.session_id().to_owned();
        let build_wrapped = |inner_arc: Arc<dyn Backend>,
                             route: ResolvedRoute,
                             initial_frame: Option<PendingVisionFrame>,
                             hooks: Option<Arc<dyn TurnExecutionHooks>>|
         -> Box<dyn Backend> {
            let binding = SharedBackend(Arc::clone(&inner_arc));
            let mut metered = MeteredVisionBackend::new(
                Box::new(SharedBackend(inner_arc)),
                route,
                request.meter.clone(),
                request.config.vision_slot.clone(),
                initial_frame,
                Arc::clone(&request.observed_output_or_tool),
            );
            if let Some(media_root) = request.media_root.as_ref() {
                metered = metered.with_media_root(media_root.clone(), journal_session_id.clone());
            }
            Box::new(HookedBackend {
                inner: metered,
                binding,
                hooks,
            })
        };

        let target_backend = build_wrapped(
            Arc::clone(&base),
            request.route.clone(),
            request.initial_frame,
            request.hooks.clone(),
        );
        let pending_switch = request.atomic_model_switch.as_ref().filter(|sw| {
            resume_info.is_some()
                && (sw.target_model != sw.previous_model
                    || sw.target_reasoning_effort != sw.previous_reasoning_effort)
        });
        let (initial_backend, switch_pair) = if let Some(sw) = pending_switch {
            let mut prev_route = request.route.clone();
            if !sw.previous_model.is_empty() {
                prev_route.model = Some(sw.previous_model.clone());
            }
            let prev_raw = build_zenpi_openai_backend_with_thinking(
                &prev_route,
                request.store,
                request.policy,
                request.request_overrides,
                None,
            )
            .map_err(|err| {
                TurnEngineError::ModelSwitch(format!(
                    "could not reconstruct previous connection before atomic switch: {err}"
                ))
            })?;
            let prev_arc: Arc<dyn Backend> = Arc::new(prev_raw);
            let prev_wrapped = build_wrapped(prev_arc, prev_route, None, request.hooks.clone());
            (prev_wrapped, Some((sw.clone(), target_backend)))
        } else {
            (target_backend, None)
        };

        let bridge_config = to_zenpi_bridge_config(request.config);
        let catalog = request
            .tool_host
            .map(|h| Arc::new(NeutralToolHostBridge(h)) as Arc<dyn ZenpiToolCatalog>);
        let ctx = request
            .context_provider
            .map(|c| Arc::new(NeutralContextProviderBridge(c)) as Arc<dyn ZenpiContextProvider>);
        let fallback_port = request
            .fallback_port
            .map(|f| Arc::new(NeutralFallbackPortBridge(f)) as Arc<dyn ZenpiFallbackPort>);

        let mut agent = Agent::new(session_store, initial_backend)
            .with_streaming_readonly_tool_prefetch(request.config.streaming_readonly_tool_prefetch);
        if let Some(budget) = descriptor_budget {
            agent.set_context_budget(budget);
        }
        install_on_idle_agent(
            &mut agent,
            &bridge_config,
            request.runtime_handle.clone(),
            catalog,
            ctx,
        )
        .map_err(map_agent_error_to_turn_engine)?;

        let mut repaired_interrupted_tools = 0_usize;
        if let Some((resume_path, expected_id, clear_queue)) = resume_info {
            repaired_interrupted_tools = agent
                .resume_session_host_owned(resume_path, expected_id.as_deref())
                .map_err(map_agent_error_to_turn_engine)?;
            if clear_queue {
                let sid = agent.session().session_id().to_owned();
                let mut after_seq: Option<u64> = None;
                for page_idx in 0..32_usize {
                    let list_req = zenpi::protocol::InputQueueRequest {
                        schema_version: zenpi::protocol::PROTOCOL_VERSION,
                        id: format!("op-clear-list-{page_idx}"),
                        kind: "input_queue".to_owned(),
                        session_id: sid.clone(),
                        input_queue: zenpi::protocol::InputQueueAction::List {
                            after_sequence: after_seq,
                            limit: 32,
                        },
                    };
                    let Ok(zenpi::input_queue::InputQueueReply::Page {
                        inputs,
                        next_sequence,
                    }) = agent.input_queue_request(list_req)
                    else {
                        break;
                    };
                    if inputs.is_empty() {
                        break;
                    }
                    for item in inputs {
                        let cancel_req = zenpi::protocol::InputQueueRequest {
                            schema_version: zenpi::protocol::PROTOCOL_VERSION,
                            id: format!("op-clear-cancel-{}", item.id),
                            kind: "input_queue".to_owned(),
                            session_id: sid.clone(),
                            input_queue: zenpi::protocol::InputQueueAction::Cancel {
                                input_id: item.id,
                            },
                        };
                        let _ = agent.input_queue_request(cancel_req);
                    }
                    match next_sequence {
                        Some(seq) => after_seq = Some(seq),
                        None => break,
                    }
                }
            }
        }

        if let Some((sw, next_backend)) = switch_pair {
            if sw.target_model.trim().is_empty() {
                return Err(TurnEngineError::ModelSwitch(
                    "target model cannot be empty".into(),
                ));
            }
            let selection_req = zenpi::core::ConnectionSelection {
                owner_id: agent.owner_label().to_owned(),
                profile: request.route.provider_name.clone(),
                model: Some(sw.target_model),
                expected_selection_revision: Some(agent.selection_revision()),
                backend: next_backend,
            };
            match agent.select_connection(selection_req) {
                Ok(zenpi::core::ConnectionSelectionOutcome::Applied { .. }) => {}
                Ok(zenpi::core::ConnectionSelectionOutcome::Rejected { code, detail }) => {
                    return Err(TurnEngineError::ModelSwitch(format!(
                        "select_connection rejected ({}): {detail}",
                        code.as_str()
                    )));
                }
                Err(error) => {
                    return Err(TurnEngineError::ModelSwitch(format!(
                        "select_connection failed: {error}"
                    )));
                }
            }
        }

        if let Err(error) = agent.configure_steer_queue_mode(zenpi::input_queue::QueueMode::All) {
            tracing::warn!(%error, "Could not enable QueueMode::All on embedded agent");
        }

        Ok(Box::new(ZenpiTurnSession {
            agent,
            bridge_config,
            runtime_handle: request.runtime_handle,
            fallback_port,
            repaired_interrupted_tools,
        }))
    }
}

struct ScriptedBackendAdapter(Arc<dyn ScriptedTurnBackend>);

impl Backend for ScriptedBackendAdapter {
    fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
        self.complete_with_control(request, &|| false, &mut |_| Ok(()))
    }

    fn complete_with_request_control(
        &self,
        request: CompletionRequest<'_>,
        control: &mut zenpi::backend::RequestControl<'_>,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        control.check_cancelled()?;
        self.complete_with_control(request, &|| control.check_cancelled().is_err(), sink)
    }

    fn complete_with_control(
        &self,
        request: CompletionRequest<'_>,
        cancelled: &dyn Fn() -> bool,
        sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
    ) -> Result<Completion, BackendError> {
        if cancelled() {
            return Err(BackendError::Cancelled);
        }
        let neutral_req = ScriptedTurnRequest {
            turn_id: request.turn_id.to_owned(),
            instructions: request.instructions.map(str::to_owned),
            turn_contents: request.turns.iter().map(|t| t.content.clone()).collect(),
            tool_names: request.tools.iter().map(|t| t.name.clone()).collect(),
        };
        let out = self
            .0
            .complete(neutral_req, cancelled)
            .map_err(|msg| {
                if cancelled() || msg == "cancelled" {
                    BackendError::Cancelled
                } else {
                    BackendError::Transport(msg)
                }
            })?;
        if let Some(usage) = out.usage {
            sink(ProviderEvent::Usage {
                usage: zenpi::backend::Usage {
                    input_tokens: usage.input_tokens,
                    cache_read_tokens: usage.cache_read_tokens,
                    output_tokens: usage.output_tokens,
                    reasoning_tokens: usage.reasoning_tokens,
                    ..Default::default()
                },
            })?;
        }
        if !out.content.is_empty() {
            sink(ProviderEvent::TextDelta {
                delta: out.content.clone(),
            })?;
            sink(ProviderEvent::TextDone {
                text: out.content.clone(),
            })?;
        }
        sink(ProviderEvent::Completed {
            response_id: Some(format!("scripted-{}", request.turn_id)),
            model: Some("scripted".to_owned()),
        })?;
        let mut completion = if out.tool_calls.is_empty() {
            Completion::text(out.content)
        } else {
            let calls = out
                .tool_calls
                .into_iter()
                .map(|c| zenpi::tools::ToolCall {
                    id: c.id,
                    name: c.name,
                    arguments: c.arguments,
                })
                .collect();
            let mut c = Completion::text(out.content);
            c.tool_calls = calls;
            c.stop_reason = zenpi::backend::StopReason::ToolUse;
            c
        };
        if let Some(usage) = out.usage {
            completion.usage = Some(zenpi::backend::Usage {
                input_tokens: usage.input_tokens,
                cache_read_tokens: usage.cache_read_tokens,
                output_tokens: usage.output_tokens,
                reasoning_tokens: usage.reasoning_tokens,
                ..Default::default()
            });
        }
        Ok(completion)
    }
}

pub(crate) fn open_scripted_turn_session_zenpi(
    journal_path: PathBuf,
    config: &TurnEngineConfig,
    runtime_handle: Handle,
    tool_host: Option<Arc<dyn ToolHost>>,
    context_provider: Option<Arc<dyn ContextProvider>>,
    fallback_port: Option<Arc<dyn FallbackPort>>,
    backend: Arc<dyn ScriptedTurnBackend>,
) -> Result<Box<dyn TurnSession>, TurnEngineError> {
    let session_store = zenpi::session::SessionStore::open(&journal_path).map_err(|err| {
        TurnEngineError::Session(format!("Could not open scripted session store: {err}"))
    })?;
    let bridge_config = to_zenpi_bridge_config(config);
    let catalog = tool_host
        .map(|h| Arc::new(NeutralToolHostBridge(h)) as Arc<dyn ZenpiToolCatalog>);
    let ctx = context_provider
        .map(|c| Arc::new(NeutralContextProviderBridge(c)) as Arc<dyn ZenpiContextProvider>);
    let fb = fallback_port
        .map(|f| Arc::new(NeutralFallbackPortBridge(f)) as Arc<dyn ZenpiFallbackPort>);
    let mut agent = Agent::new(session_store, Box::new(ScriptedBackendAdapter(backend)))
        .with_streaming_readonly_tool_prefetch(config.streaming_readonly_tool_prefetch);
    install_on_idle_agent(&mut agent, &bridge_config, runtime_handle.clone(), catalog, ctx)
        .map_err(map_agent_error_to_turn_engine)?;
    let _ = agent.configure_steer_queue_mode(zenpi::input_queue::QueueMode::All);
    Ok(Box::new(ZenpiTurnSession {
        agent,
        bridge_config,
        runtime_handle,
        fallback_port: fb,
        repaired_interrupted_tools: 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use crate::catalog::{
        Capabilities, CapabilityRole, CredentialRef, DisclosureTier, EnginePresetId, Endpoint,
    };
    use crate::routing::{CuaDialect, ProviderCacheConfig};

    fn sample_route(
        engine: EnginePresetId,
        protocol: WireProtocol,
        endpoint: &str,
        model: &str,
        thinking: Option<bool>,
        reasoning_effort: Option<&str>,
    ) -> ResolvedRoute {
        ResolvedRoute {
            provider_name: "test".to_owned(),
            engine,
            protocol,
            dialect: CuaDialect::Tools,
            model: Some(model.to_owned()),
            endpoint: Endpoint(endpoint.to_owned()),
            disclosure: DisclosureTier::Cloud,
            capabilities: Capabilities::default(),
            credential: CredentialRef::Keyless,
            tariff: None,
            role: CapabilityRole::Brain,
            timeout_secs: 60,
            vision_max_edge: None,
            vision_detail: None,
            thinking,
            reasoning_effort: reasoning_effort.map(str::to_owned),
            cache: ProviderCacheConfig::default(),
            egress: LocalModePolicy::AllowCloud,
        }
    }

    #[test]
    fn thinking_false_without_effort_folds_to_none() {
        let route = sample_route(
            EnginePresetId::DeepSeek,
            WireProtocol::OpenAiChat,
            "https://api.deepseek.com/v1",
            "deepseek-flash",
            Some(false),
            None,
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(&route, OpenAiWireApi::ChatCompletions, "deepseek-flash")
                .as_deref(),
            Some("none")
        );
    }

    #[test]
    fn extended_9_level_efforts_pass_or_map_cleanly_across_protocols() {
        let deepseek = sample_route(
            EnginePresetId::DeepSeek,
            WireProtocol::OpenAiChat,
            "https://api.deepseek.com/v1",
            "deepseek-v4-pro",
            Some(true),
            Some("3xhigh"),
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(&deepseek, OpenAiWireApi::ChatCompletions, "deepseek-v4-pro")
                .as_deref(),
            Some("max")
        );

        let openai = sample_route(
            EnginePresetId::OpenAi,
            WireProtocol::OpenAiResponses,
            "https://api.openai.com/v1",
            "gpt-5.2",
            Some(true),
            Some("2xhigh"),
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(&openai, OpenAiWireApi::Responses, "gpt-5.2").as_deref(),
            Some("2xhigh")
        );

        let anthropic = sample_route(
            EnginePresetId::Anthropic,
            WireProtocol::AnthropicMessages,
            "https://api.anthropic.com",
            "claude-sonnet-4-6",
            Some(true),
            Some("3xhigh"),
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(
                &anthropic,
                OpenAiWireApi::AnthropicMessages,
                "claude-sonnet-4-6"
            )
            .as_deref(),
            Some("max")
        );

        let google = sample_route(
            EnginePresetId::Gemini,
            WireProtocol::GeminiHttp,
            "https://generativelanguage.googleapis.com/v1beta",
            "gemini-2.5-flash",
            Some(true),
            Some("xlow"),
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(
                &google,
                OpenAiWireApi::GoogleGenerativeAi,
                "gemini-2.5-flash"
            )
            .as_deref(),
            Some("minimal")
        );
    }

    #[test]
    fn deepseek_thinking_false_overrides_stale_high_reasoning_effort() {
        let route = sample_route(
            EnginePresetId::DeepSeek,
            WireProtocol::OpenAiChat,
            "https://api.deepseek.com",
            "deepseek-flash",
            Some(false),
            Some("high"),
        );
        assert_eq!(
            resolve_zenpi_reasoning_effort(&route, OpenAiWireApi::ChatCompletions, "deepseek-flash")
                .as_deref(),
            Some("none")
        );
    }

    struct StaticKeyStore;
    impl KeyRefStore for StaticKeyStore {
        fn resolve(
            &self,
            _key_ref: &crate::key_ref::KeyRef,
        ) -> Result<(Option<crate::key_ref::SecretValue>, crate::key_ref::SecretSource), BrainError>
        {
            Ok((
                Some(crate::key_ref::SecretValue::new("sk-test-placeholder")),
                crate::key_ref::SecretSource::EnvVar,
            ))
        }

        fn store(
            &self,
            _key_ref: &crate::key_ref::KeyRef,
            _value: &crate::key_ref::SecretValue,
        ) -> Result<(), BrainError> {
            Ok(())
        }

        fn remove(&self, _key_ref: &crate::key_ref::KeyRef) -> Result<(), BrainError> {
            Ok(())
        }
    }

    #[test]
    fn deepseek_six_matrix_production_builder_defaults_and_explicit_overrides() {
        use crate::catalog::{CapabilityRole, Catalog};
        use crate::routing::ProviderConfig;
        use zenpi::backend::{AttachmentKind, CompletionRequest, InputAttachment, RequestAttachment};
        use zenpi::core::{Turn, TurnRole};

        let catalog = Catalog::builtin();
        let store = StaticKeyStore;
        let sample_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let tool = zenpi::tools::ToolDefinition {
            name: "desktop_observe".into(),
            description: "Observe desktop".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            side_effect: zenpi::tools::ToolSideEffect::ReadOnly,
        };

        let cases = [
            ("deepseek-flash", "off", false, None, 512_u64, true),
            ("deepseek-flash", "low", true, Some("low"), 2048_u64, true),
            ("deepseek-flash", "high", true, Some("high"), 8192_u64, true),
            ("deepseek-v4-pro", "off", false, None, 512_u64, false),
            ("deepseek-v4-pro", "low", true, Some("low"), 2048_u64, false),
            ("deepseek-v4-pro", "high", true, Some("high"), 8192_u64, false),
        ];

        for (model, effort, expected_thinking, expected_effort, exp_max_tokens, expects_vision) in
            cases
        {
            let provider = ProviderConfig {
                kind: "deepseek".into(),
                model: Some(model.into()),
                reasoning_effort: Some(effort.into()),
                // Deliberately pass vision=Some(true) even for deepseek-v4-pro to verify
                // the hard contract refuses vision on Pro while honoring Flash vision.
                vision: Some(true),
                vision_detail: Some("original".into()),
                ..Default::default()
            };
            provider.validate().expect("provider config valid");
            let route = catalog
                .resolve_provider("ds", &provider, CapabilityRole::Brain)
                .expect("resolve route");
            assert_eq!(
                route.supports_vision(),
                expects_vision,
                "vision capability mismatch for {model}"
            );

            // 1. Default production builder (no CLI overrides): must NOT lock in an artificial
            // `max_tokens` cap or forced `temperature`, and still encodes real tools on both Flash & Pro.
            let default_backend =
                build_zenpi_openai_backend(&route, &store, LocalModePolicy::AllowCloud)
                    .expect("build default backend");
            let descriptor = default_backend
                .model_descriptor(Some(model))
                .expect("descriptor query")
                .expect("catalogued DeepSeek descriptor");
            assert_eq!(descriptor.context_window, 1_000_000, "{model} must have 1M context");
            assert_eq!(descriptor.max_output_tokens, 384_000, "{model} must have 384K output");

            let turns = [Turn::new("u1", TurnRole::User, "Inspect screen")];
            let attachment = RequestAttachment {
                turn_id: "u1".into(),
                input: InputAttachment {
                    kind: AttachmentKind::Image,
                    mime_type: "image/png".into(),
                    path: Some("obs-1.png".into()),
                    url: None,
                    file_id: None,
                },
                filename: Some("obs-1.png".into()),
                data: Some(sample_png.clone()),
                size_bytes: Some(sample_png.len() as u64),
                sha256: None,
            };

            let default_req = if expects_vision {
                CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool))
                    .with_attachments(std::slice::from_ref(&attachment))
            } else {
                CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool))
            };
            let default_body = default_backend
                .encode_request_preview(&default_req)
                .expect("default request encodes");
            assert_eq!(default_body["model"], model);
            assert_eq!(
                default_body["thinking"]["type"],
                if expected_thinking { "enabled" } else { "disabled" }
            );
            match expected_effort {
                Some(effort) => assert_eq!(default_body["reasoning_effort"], effort),
                None => assert!(
                    default_body.get("reasoning_effort").is_none(),
                    "DeepSeek Chat disables thinking via thinking.type=disabled and omits reasoning_effort: {default_body}"
                ),
            }
            assert!(
                default_body.get("max_tokens").is_none(),
                "ordinary default run must NOT hard-cap max_tokens for {model}/{effort}"
            );
            assert!(
                default_body.get("temperature").is_none(),
                "ordinary default run must NOT force temperature for {model}/{effort}"
            );
            assert_eq!(default_body["tool_choice"], "auto");

            // 2. Explicit CLI overrides wired through production `build_zenpi_openai_backend_with_overrides`:
            // no test-side `.with_temperature()` or `.with_max_output_tokens()` backdoors.
            let exp_backend = build_zenpi_openai_backend_with_overrides(
                &route,
                &store,
                LocalModePolicy::AllowCloud,
                BackendRequestOverrides {
                    temperature: Some(0.0),
                    max_output_tokens: Some(exp_max_tokens),
                },
            )
            .expect("build override backend");

            if expects_vision {
                let req = CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool))
                    .with_attachments(std::slice::from_ref(&attachment));
                let body = exp_backend
                    .encode_request_preview(&req)
                    .expect("flash with image must encode");
                assert_eq!(body["model"], model);
                assert_eq!(
                    body["thinking"]["type"],
                    if expected_thinking { "enabled" } else { "disabled" }
                );
                match expected_effort {
                    Some(effort) => assert_eq!(body["reasoning_effort"], effort),
                    None => assert!(
                        body.get("reasoning_effort").is_none(),
                        "DeepSeek Chat must omit reasoning_effort when thinking is off: {body}"
                    ),
                }
                assert_eq!(body["max_tokens"], exp_max_tokens);
                assert!(body.get("max_completion_tokens").is_none());
                if expected_thinking {
                    assert!(
                        body.get("temperature").is_none(),
                        "thinking enabled must omit temperature for {model}/{effort}"
                    );
                } else {
                    assert_eq!(body["temperature"], 0.0);
                }
                let parts = body["messages"][0]["content"]
                    .as_array()
                    .expect("multimodal content array");
                let img = parts
                    .iter()
                    .find(|p| p["type"] == "image_url")
                    .expect("image_url part present");
                assert_eq!(img["image_url"]["detail"], "original");
            } else {
                // Pro MUST reject image attachments at protocol layer even with tools attached.
                let img_req =
                    CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool))
                        .with_attachments(std::slice::from_ref(&attachment));
                assert!(
                    exp_backend.encode_request_preview(&img_req).is_err(),
                    "{model}/{effort} MUST reject image attachment"
                );
                // Text + tools request encodes cleanly with exact DeepSeek fields & overrides.
                let text_req =
                    CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool));
                let body = exp_backend
                    .encode_request_preview(&text_req)
                    .expect("pro text+tools must encode");
                assert_eq!(body["model"], model);
                assert_eq!(
                    body["thinking"]["type"],
                    if expected_thinking { "enabled" } else { "disabled" }
                );
                match expected_effort {
                    Some(effort) => assert_eq!(body["reasoning_effort"], effort),
                    None => assert!(
                        body.get("reasoning_effort").is_none(),
                        "DeepSeek Chat must omit reasoning_effort when thinking is off: {body}"
                    ),
                }
                assert_eq!(body["max_tokens"], exp_max_tokens);
                assert!(body.get("max_completion_tokens").is_none());
                assert_eq!(body["tool_choice"], "auto");
                if expected_thinking {
                    assert!(body.get("temperature").is_none());
                } else {
                    assert_eq!(body["temperature"], 0.0);
                }
            }
        }
    }

    #[test]
    fn loop02_gateway_path_substring_not_hijacked_and_official_host_stays_consistent() {
        use crate::catalog::{CapabilityRole, Catalog, is_official_deepseek_chat_route};
        use crate::routing::ProviderConfig;
        use zenpi::backend::CompletionRequest;
        use zenpi::core::{Turn, TurnRole};

        let catalog = Catalog::builtin();
        let store = StaticKeyStore;
        let turns = [Turn::new("u1", TurnRole::User, "Hello")];

        // 1. Generic OpenAI-compatible gateway whose URL PATH contains `/deepseek/v1` with
        // an unknown local alias and effort=low MUST NOT be hijacked into DeepSeek registry/dialect.
        let gw_alias = ProviderConfig {
            kind: "openai-compatible".into(),
            endpoint: Some("https://gw.example/deepseek/v1".into()),
            model: Some("local-alias".into()),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let gw_route = catalog
            .resolve_provider("gw", &gw_alias, CapabilityRole::Brain)
            .expect("resolve gateway alias");
        assert!(!is_official_deepseek_chat_route(&gw_route));
        let gw_backend =
            build_zenpi_openai_backend(&gw_route, &store, LocalModePolicy::AllowCloud)
                .expect("gateway with /deepseek/ path and unknown alias must succeed");
        let gw_body = gw_backend
            .encode_request_preview(&CompletionRequest::new("op", &turns, None, &[]))
            .expect("encode gateway request");
        assert!(
            gw_body.get("thinking").is_none(),
            "third-party gateway path must not inject DeepSeek thinking object: {gw_body}"
        );
        assert_eq!(gw_body["reasoning_effort"], "low");

        // 2. Third-party gateway hosting a model named `deepseek-flash` under `/deepseek/v1`
        // must also keep standard OpenAI-compatible encoding without injecting `thinking`.
        let gw_flash = ProviderConfig {
            kind: "openai-compatible".into(),
            endpoint: Some("https://gw.example/deepseek/v1".into()),
            model: Some("deepseek-flash".into()),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let gw_flash_route = catalog
            .resolve_provider("gw_flash", &gw_flash, CapabilityRole::Brain)
            .expect("resolve gateway flash");
        assert!(!is_official_deepseek_chat_route(&gw_flash_route));
        let gw_flash_backend =
            build_zenpi_openai_backend(&gw_flash_route, &store, LocalModePolicy::AllowCloud)
                .expect("build gateway flash backend");
        let gw_flash_body = gw_flash_backend
            .encode_request_preview(&CompletionRequest::new("op", &turns, None, &[]))
            .expect("encode gateway flash");
        assert!(gw_flash_body.get("thinking").is_none());

        // 3. `openai-compatible` pointing directly at official `https://api.deepseek.com/v1`
        // with `deepseek-v4-pro` must agree across catalog (`supports_vision == false`) and backend.
        let official_compat_pro = ProviderConfig {
            kind: "openai-compatible".into(),
            endpoint: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-v4-pro".into()),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let official_route = catalog
            .resolve_provider("official_compat", &official_compat_pro, CapabilityRole::Brain)
            .expect("resolve official compat pro");
        assert!(is_official_deepseek_chat_route(&official_route));
        assert!(
            !official_route.supports_vision(),
            "official api.deepseek.com + deepseek-v4-pro must report supports_vision == false"
        );
        let official_backend =
            build_zenpi_openai_backend(&official_route, &store, LocalModePolicy::AllowCloud)
                .expect("build official compat pro backend");
        assert!(
            !official_backend.capabilities().images,
            "backend capabilities must agree with catalog (images == false)"
        );

        // 4. `kind = "deepseek"` with an uncatalogued future alias + effort=low must NOT fail
        // because of an empty static reasoning_levels set.
        let future_alias = ProviderConfig {
            kind: "deepseek".into(),
            model: Some("deepseek-future-preview".into()),
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        let future_route = catalog
            .resolve_provider("ds_future", &future_alias, CapabilityRole::Brain)
            .expect("resolve future deepseek alias");
        assert!(is_official_deepseek_chat_route(&future_route));
        let future_backend =
            build_zenpi_openai_backend(&future_route, &store, LocalModePolicy::AllowCloud)
                .expect("future deepseek alias with effort=low must not fail static table");
        let future_body = future_backend
            .encode_request_preview(&CompletionRequest::new("op", &turns, None, &[]))
            .expect("encode future alias");
        assert_eq!(future_body["thinking"]["type"], "enabled");
        assert_eq!(future_body["reasoning_effort"], "low");
    }

    #[test]
    fn deepseek_multi_turn_with_tools_replays_all_assistant_reasoning_content() {
        use crate::catalog::{CapabilityRole, Catalog};
        use crate::routing::ProviderConfig;
        use sha2::{Digest, Sha256};
        use zenpi::backend::CompletionRequest;
        use zenpi::core::{Turn, TurnRole};

        let catalog = Catalog::builtin();
        let store = StaticKeyStore;
        let provider = ProviderConfig {
            kind: "deepseek".into(),
            model: Some("deepseek-flash".into()),
            reasoning_effort: Some("high".into()),
            ..Default::default()
        };
        let route = catalog
            .resolve_provider("ds", &provider, CapabilityRole::Brain)
            .expect("resolve flash");
        let backend = build_zenpi_openai_backend(&route, &store, LocalModePolicy::AllowCloud)
            .expect("build flash backend");

        #[derive(serde::Serialize)]
        struct ChatReasoningWire {
            field: Option<String>,
            text: String,
            details: Vec<serde_json::Value>,
        }

        let make_native_annotation = |text: &str| {
            let chat_reasoning = ChatReasoningWire {
                field: Some("reasoning_content".into()),
                text: text.into(),
                details: Vec::new(),
            };
            let digest = format!(
                "{:x}",
                Sha256::digest(
                    serde_json::to_vec(&(
                        "chat_reasoning_v1",
                        "deepseek",
                        "deepseek-flash",
                        &chat_reasoning
                    ))
                    .unwrap()
                )
            );
            serde_json::json!([
                {"type": "reasoning", "text": text},
                {
                    "type": "native_history",
                    "wire": "chat_completions",
                    "provider": "deepseek",
                    "model": "deepseek-flash",
                    "chat_reasoning": chat_reasoning,
                    "signature": digest,
                }
            ])
        };

        let mut a1 = Turn::new("a1", TurnRole::Assistant, "");
        a1.metadata = Some(serde_json::json!({
            "tool_calls": [{"id": "call_1", "name": "desktop_observe", "arguments": {}}],
            "annotations": make_native_annotation("turn 1 private reasoning"),
        }));
        let mut t1 = Turn::new("t1", TurnRole::Tool, "{\"ok\":true}");
        t1.metadata = Some(serde_json::json!({"tool_call_id": "call_1", "outcome": "succeeded"}));

        let mut a2 = Turn::new("a2", TurnRole::Assistant, "Need clarification");
        a2.metadata = Some(serde_json::json!({
            "annotations": make_native_annotation("turn 2 non-tool reasoning"),
        }));

        let mut a3 = Turn::new("a3", TurnRole::Assistant, "");
        a3.metadata = Some(serde_json::json!({
            "tool_calls": [{"id": "call_2", "name": "desktop_act", "arguments": {"steps": []}}],
            "annotations": make_native_annotation("turn 3 follow-up reasoning"),
        }));
        let mut t2 = Turn::new("t2", TurnRole::Tool, "{\"ok\":true}");
        t2.metadata = Some(serde_json::json!({"tool_call_id": "call_2", "outcome": "succeeded"}));

        let turns = [
            Turn::new("u1", TurnRole::User, "Open settings"),
            a1,
            t1,
            a2,
            Turn::new("u2", TurnRole::User, "Click Appearance"),
            a3,
            t2,
        ];
        let tool = zenpi::tools::ToolDefinition {
            name: "desktop_observe".into(),
            description: "Observe".into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            side_effect: zenpi::tools::ToolSideEffect::ReadOnly,
        };
        let req = CompletionRequest::new("op", &turns, None, std::slice::from_ref(&tool));
        let body = backend.encode_request_preview(&req).expect("encode multi-turn");
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages[1]["reasoning_content"], "turn 1 private reasoning");
        assert_eq!(messages[3]["reasoning_content"], "turn 2 non-tool reasoning");
        assert_eq!(messages[5]["reasoning_content"], "turn 3 follow-up reasoning");
    }

    #[test]
    fn metered_vision_backend_respects_pro_no_vision_and_caps_temp_images_to_two() {
        use crate::catalog::{CapabilityRole, Catalog};
        use crate::routing::ProviderConfig;
        use zenpi::backend::{Completion, CompletionRequest};
        use zenpi::core::{Turn, TurnRole};

        struct CaptureAttachmentsBackend(Arc<Mutex<Vec<usize>>>);
        impl Backend for CaptureAttachmentsBackend {
            fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
                self.0.lock().unwrap().push(request.attachments.len());
                Ok(Completion::text("ok"))
            }
        }

        let catalog = Catalog::builtin();
        let make_frame = |id: u64| PendingVisionFrame {
            observation_id: id,
            mime_type: "image/jpeg".into(),
            bytes: vec![0xFF, 0xD8, 0xFF, id as u8],
            caption: format!("frame {id}"),
            roi_label: None,
            width: 1600,
            height: 900,
            monitor_id: Some("DISPLAY1".into()),
            source: "desktop_observe".into(),
            roi: None,
            source_bounds: None,
            tool_call_id: None,
        };

        // 1. Pro route NEVER sends images even if vision_slot and initial_frame are populated.
        let pro_route = catalog
            .resolve_provider(
                "ds",
                &ProviderConfig {
                    kind: "deepseek".into(),
                    model: Some("deepseek-v4-pro".into()),
                    vision: Some(true),
                    ..Default::default()
                },
                CapabilityRole::Brain,
            )
            .unwrap();
        let pro_counts = Arc::new(Mutex::new(Vec::new()));
        let pro_slot = VisionFrameSlot::new();
        pro_slot.set(make_frame(2));
        pro_slot.advance_pre_action_baseline(make_frame(1));
        let pro_backend = MeteredVisionBackend::new(
            Box::new(CaptureAttachmentsBackend(Arc::clone(&pro_counts))),
            pro_route,
            None,
            Some(pro_slot),
            Some(make_frame(1)),
            Arc::new(AtomicBool::new(false)),
        );
        let turns = [
            Turn::new("u1", TurnRole::User, "hi"),
            Turn::new("t1", TurnRole::Tool, "{}"),
        ];
        pro_backend
            .complete(CompletionRequest::new("op", &turns, None, &[]))
            .unwrap();
        assert_eq!(*pro_counts.lock().unwrap(), vec![0]);

        // 2. Flash route sends at most 2 temporary images (current + pre-action baseline)
        //    and consumes pending current only after completion succeeds.
        let flash_route = catalog
            .resolve_provider(
                "ds",
                &ProviderConfig {
                    kind: "deepseek".into(),
                    model: Some("deepseek-flash".into()),
                    ..Default::default()
                },
                CapabilityRole::Brain,
            )
            .unwrap();
        let flash_counts = Arc::new(Mutex::new(Vec::new()));
        let flash_slot = VisionFrameSlot::new();
        flash_slot.advance_pre_action_baseline(make_frame(10));
        flash_slot.set(make_frame(11));
        let flash_backend = MeteredVisionBackend::new(
            Box::new(CaptureAttachmentsBackend(Arc::clone(&flash_counts))),
            flash_route,
            None,
            Some(flash_slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        flash_backend
            .complete(CompletionRequest::new("op", &turns, None, &[]))
            .unwrap();
        assert_eq!(*flash_counts.lock().unwrap(), vec![2]);
        assert!(flash_slot.take().is_none(), "current frame consumed after send");
        assert_eq!(
            flash_slot.pre_action_baseline().map(|f| f.observation_id),
            Some(10),
            "pre-action baseline preserved until next side-effectful action"
        );
    }

    fn vision_test_frame(
        observation_id: u64,
        bytes: &[u8],
        roi: Option<Value>,
        source_bounds: Option<Value>,
        width: u32,
        height: u32,
    ) -> PendingVisionFrame {
        PendingVisionFrame {
            observation_id,
            mime_type: "image/jpeg".into(),
            bytes: bytes.to_vec(),
            caption: format!("frame {observation_id}"),
            roi_label: roi.as_ref().map(|_| "detail".to_owned()),
            width,
            height,
            monitor_id: Some("DISPLAY1".into()),
            source: "desktop_observe".into(),
            roi,
            source_bounds,
            tool_call_id: None,
        }
    }

    #[derive(Debug, Clone)]
    struct CapturedVisionRequest {
        attachment_bytes: Vec<Vec<u8>>,
        last_content: String,
    }

    struct CaptureVisionBackend {
        captured: Arc<Mutex<Vec<CapturedVisionRequest>>>,
    }

    impl Backend for CaptureVisionBackend {
        fn name(&self) -> &str {
            "capture-vision"
        }

        fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
            let last = request.turns.last().expect("at least one turn");
            self.captured.lock().unwrap().push(CapturedVisionRequest {
                attachment_bytes: request
                    .attachments
                    .iter()
                    .map(|attachment| attachment.data.clone().unwrap_or_default())
                    .collect(),
                last_content: last.content.clone(),
            });
            Ok(Completion::text("ok"))
        }
    }

    fn vision_flash_route_for_tests() -> ResolvedRoute {
        use crate::catalog::Catalog;
        use crate::routing::ProviderConfig;
        Catalog::builtin()
            .resolve_provider(
                "ds",
                &ProviderConfig {
                    kind: "deepseek".into(),
                    model: Some("deepseek-flash".into()),
                    ..Default::default()
                },
                CapabilityRole::Brain,
            )
            .unwrap()
    }

    #[test]
    fn d11_same_frame_zoom_retains_full_current_and_drops_orphan_zoom() {
        let captured = Arc::new(Mutex::new(Vec::<CapturedVisionRequest>::new()));
        let slot = VisionFrameSlot::new();
        let bounds = serde_json::json!({"x": 0, "y": 0, "width": 1600, "height": 900});
        let full_bytes = vec![0xFF, 0xD8, 0x01, 0x02];
        let full = vision_test_frame(
            42,
            &full_bytes,
            Some(bounds.clone()),
            Some(bounds.clone()),
            1600,
            900,
        );
        slot.set(full);
        let mut tail42 = Map::new();
        tail42.insert("device".into(), Value::String("local".into()));
        tail42.insert("frame".into(), Value::String("v42".into()));
        slot.set_tail_state(tail42);

        let backend = MeteredVisionBackend::new(
            Box::new(CaptureVisionBackend {
                captured: Arc::clone(&captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );

        // 1. First request delivers the full frame as Current and consumes pending.
        let user_turns = [Turn::new("u1", TurnRole::User, "hi")];
        backend
            .complete(CompletionRequest::new("op-1", &user_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 1);
            assert_eq!(caps[0].attachment_bytes, vec![full_bytes.clone()]);
            let tail_json = caps[0]
                .last_content
                .split_once('\n')
                .expect("tail header + json")
                .1;
            let parsed: Value = serde_json::from_str(tail_json).unwrap();
            assert_eq!(parsed["frame"], "v42");
            assert_eq!(
                parsed["images"],
                serde_json::json!([{
                    "role": "Current",
                    "frame": "v42",
                    "image_px": [1600, 900],
                    "crop_norm1000": [0, 0, 1000, 1000],
                    "coord_scope": "full",
                    "equal_len": "100x≈178y"
                }])
            );
        }
        assert!(slot.take().is_none(), "pending full frame consumed after send");

        // 2. A same-frame zoom crop arrives after the full frame was consumed: the
        //    retained full frame must come back as Current paired with the Zoom crop.
        let crop_bytes = vec![0xFF, 0xD8, 0x09, 0x09];
        let crop_rect = serde_json::json!({"x": 400, "y": 200, "width": 400, "height": 300});
        slot.set_zoom(vision_test_frame(
            42,
            &crop_bytes,
            Some(crop_rect),
            Some(bounds.clone()),
            400,
            300,
        ));
        let tool_turns = [
            Turn::new("u1", TurnRole::User, "hi"),
            Turn::new("a1", TurnRole::Assistant, ""),
            Turn::new("t1", TurnRole::Tool, "{}"),
        ];
        backend
            .complete(CompletionRequest::new("op-2", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 2);
            assert_eq!(
                caps[1].attachment_bytes,
                vec![full_bytes.clone(), crop_bytes.clone()],
                "full Context arrives before the Zoom crop"
            );
            let tail_json = caps[1]
                .last_content
                .split_once('\n')
                .expect("tail header + json")
                .1;
            let parsed: Value = serde_json::from_str(tail_json).unwrap();
            assert_eq!(
                parsed["images"],
                serde_json::json!([
                    {
                        "role": "Current",
                        "frame": "v42",
                        "image_px": [1600, 900],
                        "crop_norm1000": [0, 0, 1000, 1000],
                        "coord_scope": "full",
                        "equal_len": "100x≈178y"
                    },
                    {
                        "role": "Zoom",
                        "frame": "v42:z[250,222,500,556]",
                        "image_px": [400, 300],
                        "crop_norm1000": [250, 222, 500, 556],
                        "coord_scope": "zoom_relative",
                        "equal_len": "100x≈133y",
                        "zoom_relative": true
                    }
                ])
            );
        }

        // 3. After the pair is committed the next tool turn tails with zero images.
        backend
            .complete(CompletionRequest::new("op-3", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 3);
            assert!(caps[2].attachment_bytes.is_empty());
            let tail_json = caps[2]
                .last_content
                .split_once('\n')
                .expect("tail header + json")
                .1;
            let parsed: Value = serde_json::from_str(tail_json).unwrap();
            assert_eq!(parsed["images"], serde_json::json!([]));
        }

        // 4. A stale zoom crop from another frame never travels alone or with an
        //    unrelated full frame.
        slot.set_zoom(vision_test_frame(
            99,
            &[0xFF, 0xD8, 0x63],
            Some(serde_json::json!({"x": 10, "y": 10, "width": 100, "height": 100})),
            Some(bounds.clone()),
            100,
            100,
        ));
        backend
            .complete(CompletionRequest::new("op-4", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 4);
            assert!(
                caps[3].attachment_bytes.is_empty(),
                "orphan zoom crop dropped instead of sent without matching full frame"
            );
            let tail_json = caps[3]
                .last_content
                .split_once('\n')
                .expect("tail header + json")
                .1;
            let parsed: Value = serde_json::from_str(tail_json).unwrap();
            assert_eq!(parsed["images"], serde_json::json!([]));
        }

        let bounds43 = serde_json::json!({"x": 0, "y": 0, "width": 1280, "height": 720});
        let bytes43 = vec![0xFF, 0xD8, 0x2B];
        slot.set(vision_test_frame(
            43,
            &bytes43,
            Some(bounds43.clone()),
            Some(bounds43),
            1280,
            720,
        ));
        slot.set_zoom(vision_test_frame(
            42,
            &crop_bytes,
            Some(serde_json::json!({"x": 1, "y": 1, "width": 50, "height": 50})),
            Some(bounds.clone()),
            50,
            50,
        ));
        backend
            .complete(CompletionRequest::new("op-5", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 5);
            assert_eq!(
                caps[4].attachment_bytes,
                vec![bytes43],
                "mismatched zoom not sent with a newer full frame"
            );
        }
    }

    #[test]
    fn p0_2_per_image_geometry_distinct_same_source_zooms_and_dynamic_aspect_ratio() {
        // Dynamic aspect ratio calculation (never hardcoded to 16:9).
        assert_eq!(format_equal_length_ref(3840, 2160).as_deref(), Some("100x≈178y"));
        assert_eq!(format_equal_length_ref(1920, 1080).as_deref(), Some("100x≈178y"));
        assert_eq!(format_equal_length_ref(1024, 768).as_deref(), Some("100x≈133y"));
        assert_eq!(format_equal_length_ref(884, 1837).as_deref(), Some("100x≈48y"));
        assert_eq!(format_equal_length_ref(692, 1296).as_deref(), Some("100x≈53y"));
        assert_eq!(format_equal_length_ref(1000, 1000).as_deref(), Some("100x≈100y"));
        assert_eq!(format_equal_length_ref(0, 1080), None);

        // D19 & D28 scenario: same full source frame v2 (3840x2160 -> 1920x1080),
        // two different portrait zoom crops must receive distinct frame IDs and
        // separate per-image dimensions/scopes/equal_len ratios.
        let captured = Arc::new(Mutex::new(Vec::<CapturedVisionRequest>::new()));
        let slot = VisionFrameSlot::new();
        let source = serde_json::json!({"x": 0, "y": 0, "width": 3840, "height": 2160});
        let full = vision_test_frame(2, &[1, 2], Some(source.clone()), Some(source.clone()), 1920, 1080);
        slot.set(full);
        let mut tail = Map::new();
        tail.insert("frame".into(), Value::String("v2".into()));
        slot.set_tail_state(tail);

        let backend = MeteredVisionBackend::new(
            Box::new(CaptureVisionBackend {
                captured: Arc::clone(&captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let turns = [
            Turn::new("u1", TurnRole::User, "draw"),
            Turn::new("a1", TurnRole::Assistant, ""),
            Turn::new("t1", TurnRole::Tool, "{}"),
        ];

        // Crop 1 (D19-like portrait crop 884x1837 on left toolbar)
        slot.set_zoom(vision_test_frame(
            2,
            &[3, 4],
            Some(serde_json::json!({"x": 0, "y": 100, "width": 884, "height": 1837})),
            Some(source.clone()),
            884,
            1837,
        ));
        backend
            .complete(CompletionRequest::new("op-d19", &turns, None, &[]))
            .unwrap();

        // Crop 2 (D28-like different portrait crop 692x1296 on slider/panel)
        slot.set_zoom(vision_test_frame(
            2,
            &[5, 6],
            Some(serde_json::json!({"x": 1920, "y": 432, "width": 692, "height": 1296})),
            Some(source),
            692,
            1296,
        ));
        backend
            .complete(CompletionRequest::new("op-d28", &turns, None, &[]))
            .unwrap();

        let caps = captured.lock().unwrap();
        let parse_images = |idx: usize| -> Value {
            let tail_json = caps[idx].last_content.split_once('\n').unwrap().1;
            serde_json::from_str::<Value>(tail_json).unwrap()["images"].clone()
        };
        let imgs1 = parse_images(0);
        let imgs2 = parse_images(1);
        assert_eq!(imgs1[0]["image_px"], serde_json::json!([1920, 1080]));
        assert_eq!(imgs1[0]["coord_scope"], "full");
        assert_eq!(imgs1[0]["equal_len"], "100x≈178y");
        assert_eq!(imgs1[1]["image_px"], serde_json::json!([884, 1837]));
        assert_eq!(imgs1[1]["coord_scope"], "zoom_relative");
        assert_eq!(imgs1[1]["equal_len"], "100x≈48y");

        assert_eq!(imgs2[1]["image_px"], serde_json::json!([692, 1296]));
        assert_eq!(imgs2[1]["coord_scope"], "zoom_relative");
        assert_eq!(imgs2[1]["equal_len"], "100x≈53y");
        assert_ne!(
            imgs1[1]["frame"], imgs2[1]["frame"],
            "same-source different zoom crops must have distinct frame identifiers: {imgs1} vs {imgs2}"
        );
        assert_ne!(imgs1[1]["crop_norm1000"], imgs2[1]["crop_norm1000"]);
    }

    #[test]
    fn d12_vision_slot_estimator_matches_actual_ephemeral_tokens_and_eviction() {
        assert_eq!(estimate_ephemeral_image_tokens(1600, 900), 1024);
        assert_eq!(estimate_ephemeral_image_tokens(400, 300), 165);
        assert_eq!(estimate_ephemeral_image_tokens(0, 0), 1);

        let captured = Arc::new(Mutex::new(Vec::<CapturedVisionRequest>::new()));
        let slot = VisionFrameSlot::new();
        let bounds = serde_json::json!({"x": 0, "y": 0, "width": 1600, "height": 900});
        let initial_bytes = vec![0xFF, 0xD8, 0x07];
        let initial = vision_test_frame(
            7,
            &initial_bytes,
            Some(bounds.clone()),
            Some(bounds.clone()),
            1600,
            900,
        );
        let mut tail7 = Map::new();
        tail7.insert("device".into(), Value::String("local".into()));
        tail7.insert("frame".into(), Value::String("v7".into()));
        slot.set_tail_state(tail7.clone());

        let backend = MeteredVisionBackend::new(
            Box::new(CaptureVisionBackend {
                captured: Arc::clone(&captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(slot.clone()),
            Some(initial.clone()),
            Arc::new(AtomicBool::new(false)),
        );

        // 1. Initial frame already handed to the backend is counted until commit.
        let initial_desc = EphemeralImageDescriptor::from_frame(&initial, "Current");
        let expected_tail_initial = build_ephemeral_tail_text(&tail7, &[initial_desc]);
        let expected_initial_tokens = u64::try_from(expected_tail_initial.len())
            .unwrap()
            .div_ceil(4)
            + estimate_ephemeral_image_tokens(1600, 900);
        assert_eq!(slot.next_request_token_delta(), expected_initial_tokens as i64);

        let user_turns = [Turn::new("u1", TurnRole::User, "hi")];
        backend
            .complete(CompletionRequest::new("op-1", &user_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 1);
            assert_eq!(caps[0].attachment_bytes, vec![initial_bytes.clone()]);
            assert_eq!(caps[0].last_content, expected_tail_initial);
            let actual_tokens = u64::try_from(caps[0].last_content.len())
                .unwrap()
                .div_ceil(4)
                + estimate_ephemeral_image_tokens(1600, 900);
            assert_eq!(
                actual_tokens, expected_initial_tokens,
                "slot estimate equals actual tail + image tokens on the wire"
            );
        }

        // After the initial request commits, its image is folded into the usage
        // anchor; the next tail-only request projects a negative delta eviction.
        let tail_only7 = build_ephemeral_tail_text(&tail7, &[]);
        let tail_only7_tokens = u64::try_from(tail_only7.len()).unwrap().div_ceil(4);
        assert_eq!(
            slot.next_request_token_delta(),
            tail_only7_tokens as i64 - expected_initial_tokens as i64
        );
        assert!(slot.next_request_token_delta() < 0);

        // 2. Pending full frame + same-frame zoom crop: estimator includes both.
        let bounds9 = serde_json::json!({"x": 0, "y": 0, "width": 1600, "height": 900});
        let full9_bytes = vec![0xFF, 0xD8, 0x09];
        let crop9_bytes = vec![0xFF, 0xD8, 0x19];
        let full9 = vision_test_frame(
            9,
            &full9_bytes,
            Some(bounds9.clone()),
            Some(bounds9.clone()),
            1600,
            900,
        );
        let crop9 = vision_test_frame(
            9,
            &crop9_bytes,
            Some(serde_json::json!({"x": 100, "y": 100, "width": 400, "height": 300})),
            Some(bounds9),
            400,
            300,
        );
        slot.set(full9.clone());
        slot.set_zoom(crop9.clone());
        let mut tail9 = Map::new();
        tail9.insert("device".into(), Value::String("local".into()));
        tail9.insert("frame".into(), Value::String("v9".into()));
        slot.set_tail_state(tail9.clone());
        let expected_tail9 = build_ephemeral_tail_text(
            &tail9,
            &[
                EphemeralImageDescriptor::from_frame(&full9, "Current"),
                EphemeralImageDescriptor::from_frame(&crop9, "Zoom"),
            ],
        );
        let expected9_tokens = u64::try_from(expected_tail9.len()).unwrap().div_ceil(4)
            + estimate_ephemeral_image_tokens(1600, 900)
            + estimate_ephemeral_image_tokens(400, 300);
        assert_eq!(
            slot.next_request_token_delta(),
            expected9_tokens as i64 - expected_initial_tokens as i64
        );

        let tool_turns = [
            Turn::new("u1", TurnRole::User, "hi"),
            Turn::new("a1", TurnRole::Assistant, ""),
            Turn::new("t1", TurnRole::Tool, "{}"),
        ];
        backend
            .complete(CompletionRequest::new("op-2", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 2);
            assert_eq!(
                caps[1].attachment_bytes,
                vec![full9_bytes, crop9_bytes]
            );
            assert_eq!(caps[1].last_content, expected_tail9);
            let actual_tokens = u64::try_from(caps[1].last_content.len())
                .unwrap()
                .div_ceil(4)
                + estimate_ephemeral_image_tokens(1600, 900)
                + estimate_ephemeral_image_tokens(400, 300);
            assert_eq!(actual_tokens, expected9_tokens);
        }

        // Both images are now evicted: the next tail-only request subtracts the
        // full previous ephemeral payload.
        let tail_only9 = build_ephemeral_tail_text(&tail9, &[]);
        let tail_only9_tokens = u64::try_from(tail_only9.len()).unwrap().div_ceil(4);
        assert_eq!(
            slot.next_request_token_delta(),
            tail_only9_tokens as i64 - expected9_tokens as i64
        );
        assert!(slot.next_request_token_delta() < 0);
        backend
            .complete(CompletionRequest::new("op-3", &tool_turns, None, &[]))
            .unwrap();
        {
            let caps = captured.lock().unwrap();
            assert_eq!(caps.len(), 3);
            assert!(caps[2].attachment_bytes.is_empty());
            assert_eq!(caps[2].last_content, tail_only9);
        }
        assert_eq!(
            slot.next_request_token_delta(),
            0,
            "identical tail-only request has zero ephemeral delta"
        );
    }

    #[test]
    fn install_on_idle_agent_wires_live_threshold_and_vision_slot_delta() {
        use std::sync::atomic::AtomicUsize;
        use tempfile::tempdir;
        use zenpi::backend::{StopReason, Usage};
        use zenpi::context::ContextBudget;
        use zenpi::providers::registry::{ModelDescriptor, ModelOverride, ModelRegistry};
        use zenpi::session::SessionStore;

        #[derive(Default)]
        struct WiringCounters {
            normal: AtomicUsize,
            summary: AtomicUsize,
        }

        struct WiringBackend {
            counters: Arc<WiringCounters>,
        }

        fn wiring_descriptor() -> ModelDescriptor {
            ModelRegistry::with_overrides(&[ModelOverride {
                provider: "deepseek".into(),
                id: "deepseek-flash".into(),
                version: "test-1".into(),
                status: None,
                context_window: Some(1_000_000),
                max_output_tokens: Some(32_768),
                text: Some(true),
                images: Some(true),
                files: Some(false),
                tools: Some(true),
                structured_output: Some(true),
                streaming: Some(true),
                reasoning_levels: None,
                price: None,
            }])
            .unwrap()
            .resolve("deepseek", "deepseek-flash")
            .unwrap()
        }

        impl Backend for WiringBackend {
            fn name(&self) -> &str {
                "wiring-test"
            }

            fn model(&self) -> Option<&str> {
                Some("deepseek-flash")
            }

            fn model_descriptor(
                &self,
                _model: Option<&str>,
            ) -> Result<Option<ModelDescriptor>, BackendError> {
                Ok(Some(wiring_descriptor()))
            }

            fn complete_with_request_control(
                &self,
                request: CompletionRequest<'_>,
                _control: &mut RequestControl<'_>,
                _sink: &mut dyn FnMut(ProviderEvent) -> Result<(), BackendError>,
            ) -> Result<Completion, BackendError> {
                self.complete(request)
            }

            fn complete(
                &self,
                request: CompletionRequest<'_>,
            ) -> Result<Completion, BackendError> {
                let purpose = request
                    .metadata
                    .and_then(|metadata| metadata.get("purpose"))
                    .and_then(Value::as_str);
                if purpose == Some("semantic_compaction") {
                    self.counters.summary.fetch_add(1, Ordering::SeqCst);
                    return Ok(Completion {
                        content: "## Goal\nsummary".into(),
                        usage: Some(Usage::new(100, 20, 120)),
                        model: Some("deepseek-flash".into()),
                        stop_reason: StopReason::Stop,
                        ..Completion::default()
                    });
                }
                self.counters.normal.fetch_add(1, Ordering::SeqCst);
                Ok(Completion {
                    content: "ok".into(),
                    // Keep a real ~300k usage anchor after every normal response.
                    usage: Some(Usage::new(299_990, 10, 300_000)),
                    model: Some("deepseek-flash".into()),
                    stop_reason: StopReason::Stop,
                    ..Completion::default()
                })
            }
        }

        let dir = tempdir().unwrap();
        let path = dir.path().join("wiring.jsonl");
        let counters = Arc::new(WiringCounters::default());
        {
            let mut session = SessionStore::open(&path).unwrap();
            session
                .append_turn(Turn::new("u0", TurnRole::User, "goal"))
                .unwrap();
            let mut assistant =
                Turn::new("a0", TurnRole::Assistant, "done ".repeat(16_000));
            assistant.metadata = Some(serde_json::json!({
                "usage": {
                    "input_tokens": 299_980,
                    "output_tokens": 20,
                    "total_tokens": 300_000,
                }
            }));
            session.append_turn(assistant).unwrap();
        }

        let slot = VisionFrameSlot::new();
        slot.set_tail_state(serde_json::Map::new());
        let bounds = serde_json::json!({"x": 0, "y": 0, "width": 1600, "height": 900});
        let initial_frame = vision_test_frame(
            5,
            &[0xFF, 0xD8, 0x05],
            Some(bounds.clone()),
            Some(bounds.clone()),
            1600,
            900,
        );
        slot.set(initial_frame.clone());
        assert!(slot.next_ephemeral_tokens() >= 1024);

        let live = Arc::new(AtomicU64::new(1_000_000));
        let mut config = ZenpiBridgeConfig::new(dir.path());
        // Stale launch-time snapshot; the live provider and slot delta must win.
        config.auto_compact_tokens = Some(250_000);
        config.auto_compact_threshold_live = Some(Arc::clone(&live));
        config.vision_slot = Some(slot.clone());

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut vision_route = sample_route(
            EnginePresetId::DeepSeek,
            WireProtocol::OpenAiChat,
            "http://127.0.0.1:1/v1",
            "deepseek-vision",
            None,
            None,
        );
        vision_route.capabilities.vision_input = true;
        let metered = MeteredVisionBackend::new(
            Box::new(WiringBackend {
                counters: Arc::clone(&counters),
            }),
            vision_route.clone(),
            None,
            Some(slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let mut agent = Agent::new(SessionStore::open(&path).unwrap(), Box::new(metered));
        agent.set_context_budget(ContextBudget {
            max_tokens: 1_000_000,
            reserved_output_tokens: 16_384,
        });
        install_on_idle_agent(&mut agent, &config, runtime.handle().clone(), None, None).unwrap();

        let mut probe = Turn::new("probe", TurnRole::User, "next");
        // A submitted user turn records ordered content metadata; include it so
        // the base projection matches the real next request exactly.
        probe.metadata = Some(serde_json::json!({
            "zenpi_content_v1": {
                "version": 1,
                "parts": [{"type": "text", "text": "next"}]
            }
        }));
        let next_turn_tokens =
            zenpi::context::estimate_tokens(&[probe]).input_tokens;

        // 1. Live threshold 1_000_000: MeteredVisionBackend consumes frame #5 and
        //    persists `context_projection.ephemeral_tokens = 1024` on the anchor turn.
        let first = agent
            .process(TurnInputRequest::new("next"))
            .unwrap();
        assert_eq!(first.assistant.unwrap().content, "ok");
        assert_eq!(counters.summary.load(Ordering::SeqCst), 0);
        assert_eq!(counters.normal.load(Ordering::SeqCst), 1);

        // 2. Live threshold 0 disables automatic compaction mid-session; no new image
        //    is pending so this turn persists `ephemeral_tokens = 0`.
        live.store(0, Ordering::SeqCst);
        let second = agent
            .process(TurnInputRequest::new("next"))
            .unwrap();
        assert_eq!(second.assistant.unwrap().content, "ok");
        assert_eq!(
            counters.summary.load(Ordering::SeqCst),
            0,
            "live 0 disables proactive compaction for the next request"
        );
        assert_eq!(counters.normal.load(Ordering::SeqCst), 2);

        // 3. Attach a fresh 1024-token frame while live threshold sits between
        //    `base` and `base + 1024`: only the real +1024 delta crosses it.
        slot.set(vision_test_frame(
            6,
            &[0xFF, 0xD8, 0x06],
            Some(bounds.clone()),
            Some(bounds.clone()),
            1600,
            900,
        ));
        let base = 300_000 + next_turn_tokens;
        live.store(base + 500, Ordering::SeqCst);
        let third = agent
            .process(TurnInputRequest::new("next"))
            .unwrap();
        assert_eq!(third.assistant.unwrap().content, "ok");
        assert_eq!(
            counters.summary.load(Ordering::SeqCst),
            1,
            "base {base} + fresh image delta 1024 crosses the live threshold {}",
            base + 500
        );
        assert_eq!(counters.normal.load(Ordering::SeqCst), 3);

        // 4. D12 resume deduction: persist a turn carrying a 1024-token image, then
        //    reopen the journal with a brand-new VisionFrameSlot carrying a same-size
        //    1024-token initial frame. Net ephemeral delta is 1024 - 1024 = 0, so
        //    threshold `base + 500` must NOT spuriously compact.
        let resume_path = dir.path().join("resume_deduct.jsonl");
        let resume_counters = Arc::new(WiringCounters::default());
        {
            let mut s = SessionStore::open(&resume_path).unwrap();
            s.append_turn(Turn::new("old-u", TurnRole::User, "old ".repeat(24_000)))
                .unwrap();
            s.append_turn(Turn::with_parent(
                "old-a",
                "old-u",
                TurnRole::Assistant,
                "ack ".repeat(24_000),
            ))
            .unwrap();
            let slot_a = VisionFrameSlot::new();
            slot_a.set_tail_state(serde_json::Map::new());
            let frame_a = vision_test_frame(
                10,
                &[0xFF, 0xD8, 0x0A],
                Some(bounds.clone()),
                Some(bounds.clone()),
                1600,
                900,
            );
            slot_a.note_initial_frame(frame_a.clone());
            let mut cfg_a = ZenpiBridgeConfig::new(dir.path());
            cfg_a.auto_compact_tokens = Some(1_000_000);
            cfg_a.vision_slot = Some(slot_a.clone());
            let metered_a = MeteredVisionBackend::new(
                Box::new(WiringBackend {
                    counters: Arc::clone(&resume_counters),
                }),
                vision_route.clone(),
                None,
                Some(slot_a),
                Some(frame_a),
                Arc::new(AtomicBool::new(false)),
            );
            let mut agent_a = Agent::new(s, Box::new(metered_a));
            agent_a.set_context_budget(ContextBudget {
                max_tokens: 1_000_000,
                reserved_output_tokens: 16_384,
            });
            install_on_idle_agent(&mut agent_a, &cfg_a, runtime.handle().clone(), None, None)
                .unwrap();
            agent_a.process(TurnInputRequest::new("first")).unwrap();
        }
        {
            let slot_b = VisionFrameSlot::new();
            slot_b.set_tail_state(serde_json::Map::new());
            let frame_b = vision_test_frame(
                11,
                &[0xFF, 0xD8, 0x0B],
                Some(bounds.clone()),
                Some(bounds),
                1600,
                900,
            );
            slot_b.note_initial_frame(frame_b.clone());
            let mut cfg_b = ZenpiBridgeConfig::new(dir.path());
            cfg_b.auto_compact_tokens = Some(base + 500);
            cfg_b.vision_slot = Some(slot_b.clone());
            let metered_b = MeteredVisionBackend::new(
                Box::new(WiringBackend {
                    counters: Arc::clone(&resume_counters),
                }),
                vision_route,
                None,
                Some(slot_b),
                Some(frame_b),
                Arc::new(AtomicBool::new(false)),
            );
            let mut agent_b = Agent::new(
                SessionStore::open_existing(&resume_path).unwrap(),
                Box::new(metered_b),
            );
            agent_b.set_context_budget(ContextBudget {
                max_tokens: 1_000_000,
                reserved_output_tokens: 16_384,
            });
            install_on_idle_agent(&mut agent_b, &cfg_b, runtime.handle().clone(), None, None)
                .unwrap();
            let resumed = agent_b.process(TurnInputRequest::new("next")).unwrap();
            assert_eq!(resumed.assistant.unwrap().content, "ok");
            assert_eq!(
                resume_counters.summary.load(Ordering::SeqCst),
                0,
                "D12: resumed session with same-size initial frame must deduct previous 1024 image tokens and stay under threshold"
            );
        }
    }

    fn phone_screenshot_test_payload() -> (Value, Vec<u8>) {
        use base64::Engine as _;
        let image_width = 576_u32;
        let image_height = 1280_u32;
        let rgb = image::RgbImage::from_fn(image_width, image_height, |x, y| {
            image::Rgb([
                (x * 255 / image_width) as u8,
                (y * 255 / image_height) as u8,
                ((x ^ y) & 0xFF) as u8,
            ])
        });
        let mut jpeg_bytes = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 82);
        encoder.encode_image(&rgb).expect("encode test jpeg");
        let payload = serde_json::json!({
            "serial": "phone-sim-01",
            "width": 1440,
            "height": 3200,
            "image_width": image_width,
            "image_height": image_height,
            "bytes_len": jpeg_bytes.len(),
            "original_png_bytes_len": 2_580_000_u64,
            "mime_type": "image/jpeg",
            "image_base64": base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes),
        });
        (payload, jpeg_bytes)
    }

    #[derive(Debug, Clone)]
    struct CapturedPhoneVisionRequest {
        attachment_turn_ids: Vec<String>,
        attachment_mimes: Vec<String>,
        attachment_filenames: Vec<Option<String>>,
        attachment_bytes: Vec<Vec<u8>>,
        last_content: String,
    }

    struct CapturePhoneVisionBackend {
        captured: Arc<Mutex<Vec<CapturedPhoneVisionRequest>>>,
    }

    impl Backend for CapturePhoneVisionBackend {
        fn name(&self) -> &str {
            "capture-phone-vision"
        }

        fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
            let last = request.turns.last().expect("at least one turn");
            self.captured.lock().unwrap().push(CapturedPhoneVisionRequest {
                attachment_turn_ids: request
                    .attachments
                    .iter()
                    .map(|attachment| attachment.turn_id.clone())
                    .collect(),
                attachment_mimes: request
                    .attachments
                    .iter()
                    .map(|attachment| attachment.input.mime_type.clone())
                    .collect(),
                attachment_filenames: request
                    .attachments
                    .iter()
                    .map(|attachment| attachment.filename.clone())
                    .collect(),
                attachment_bytes: request
                    .attachments
                    .iter()
                    .map(|attachment| attachment.data.clone().unwrap_or_default())
                    .collect(),
                last_content: last.content.clone(),
            });
            Ok(Completion::text("ok"))
        }
    }

    #[test]
    fn phone_screenshot_tool_result_attaches_vision_frame_and_strips_base64_from_json() {
        let slot = VisionFrameSlot::new();
        let (mut output, jpeg_bytes) = phone_screenshot_test_payload();
        let original_json_len = serde_json::to_vec(&output).expect("serialize original").len();
        assert!(
            original_json_len > 1024,
            "fixture payload must contain an embedded base64 image (got {original_json_len} bytes)"
        );

        assert!(attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_1",
            &mut output,
            &slot,
        ));
        assert!(output.get("image_base64").is_none());
        assert!(output.get("png_base64").is_none());
        let stripped_len = serde_json::to_vec(&output).expect("serialize stripped").len();
        assert!(
            stripped_len < 1024,
            "output without base64 must stay compact (got {stripped_len} bytes)"
        );
        assert_eq!(output["vision_attached"], serde_json::json!(true));
        assert_eq!(
            output["image_omitted_from_json"],
            serde_json::json!(true)
        );
        // Physical coordinate metadata stays visible to the model.
        assert_eq!(output["width"], serde_json::json!(1440));
        assert_eq!(output["height"], serde_json::json!(3200));
        assert_eq!(output["image_width"], serde_json::json!(576));
        assert_eq!(output["image_height"], serde_json::json!(1280));

        let frame = slot.take().expect("phone screenshot frame attached");
        assert!(frame.observation_id >= 1_000_000_000);
        assert_eq!(frame.source, "phone_screenshot");
        assert_eq!(frame.tool_call_id.as_deref(), Some("call_phone_1"));
        assert_eq!(frame.mime_type, "image/jpeg");
        assert_eq!((frame.width, frame.height), (576, 1280));
        assert_eq!(frame.monitor_id.as_deref(), Some("phone-sim-01"));
        assert_eq!(frame.bytes, jpeg_bytes);
        assert!(frame.roi.is_none());
        assert!(frame.source_bounds.is_none());
        assert!(
            frame.caption.contains("1440x3200"),
            "caption must name physical dimensions: {}",
            frame.caption
        );
        assert!(
            frame.caption.contains("576x1280"),
            "caption must name transmitted image dimensions: {}",
            frame.caption
        );
        assert!(frame.caption.contains("phone-sim-01"));
        assert!(frame.caption.contains("phone_screenshot"));

        // Observation ids are monotonically increasing across process-wide high ids.
        let (mut second_output, _) = phone_screenshot_test_payload();
        assert!(attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_2",
            &mut second_output,
            &slot,
        ));
        let second_frame = slot.take().expect("second frame");
        assert!(second_frame.observation_id > frame.observation_id);

        // Ordinary tool output without an image returns false and is left untouched.
        let mut plain = serde_json::json!({"ok": true, "serial": "phone-sim-01", "x": 10, "y": 20});
        let plain_before = plain.clone();
        assert!(!attach_tool_result_image_to_vision_slot(
            "phone_tap",
            "call_phone_3",
            &mut plain,
            &slot,
        ));
        assert_eq!(plain, plain_before);
        assert!(slot.take().is_none());

        // Invalid base64 or non-image bytes are refused without mutating output.
        let mut bad_base64 = serde_json::json!({"image_base64": "!!!not-base64!!!"});
        let bad_base64_before = bad_base64.clone();
        assert!(!attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_4",
            &mut bad_base64,
            &slot,
        ));
        assert_eq!(bad_base64, bad_base64_before);

        let mut non_image = serde_json::json!({
            "image_base64": base64::engine::general_purpose::STANDARD.encode(b"plain text, not an image")
        });
        let non_image_before = non_image.clone();
        assert!(!attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_5",
            &mut non_image,
            &slot,
        ));
        assert_eq!(non_image, non_image_before);
        assert!(slot.take().is_none());

        // Legacy PNG payloads carrying `png_base64` also work and infer image/png.
        let mut png_bytes = Vec::new();
        let mut png_cursor = std::io::Cursor::new(&mut png_bytes);
        image::RgbaImage::from_pixel(8, 16, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut png_cursor, image::ImageFormat::Png)
            .expect("encode small png");
        let mut png_output = serde_json::json!({
            "target_id": "tablet-sim-01",
            "width": 8,
            "height": 16,
            "png_base64": base64::engine::general_purpose::STANDARD.encode(&png_bytes),
        });
        assert!(attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_6",
            &mut png_output,
            &slot,
        ));
        assert!(png_output.get("image_base64").is_none());
        assert!(png_output.get("png_base64").is_none());
        assert_eq!(png_output["vision_attached"], serde_json::json!(true));
        let png_frame = slot.take().expect("png frame attached");
        assert_eq!(png_frame.mime_type, "image/png");
        assert_eq!(png_frame.bytes, png_bytes);
        assert_eq!((png_frame.width, png_frame.height), (8, 16));
        assert_eq!(png_frame.monitor_id.as_deref(), Some("tablet-sim-01"));
    }

    #[test]
    fn phone_screenshot_attached_frame_becomes_multimodal_attachment_in_both_vision_modes() {
        let tool_turns = [
            Turn::new("u1", TurnRole::User, "check the phone screen"),
            Turn::new("a1", TurnRole::Assistant, ""),
            Turn::new("t1", TurnRole::Tool, "{\"serial\":\"phone-sim-01\"}"),
        ];

        // Mode 1: `slot_tail == None` (fresh slot without an ephemeral desktop tail).
        let legacy_captured = Arc::new(Mutex::new(Vec::<CapturedPhoneVisionRequest>::new()));
        let legacy_slot = VisionFrameSlot::new();
        let (mut legacy_payload, legacy_jpeg) = phone_screenshot_test_payload();
        assert!(attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_1",
            &mut legacy_payload,
            &legacy_slot,
        ));
        let (_, _, legacy_tail) = legacy_slot.peek_bundle();
        assert!(legacy_tail.is_none(), "legacy mode must have no tail_state");
        let legacy_obs_id = legacy_slot
            .peek_tool_frames()
            .first()
            .expect("pending legacy tool frame")
            .observation_id;
        assert!(legacy_obs_id >= 1_000_000_000);

        let legacy_backend = MeteredVisionBackend::new(
            Box::new(CapturePhoneVisionBackend {
                captured: Arc::clone(&legacy_captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(legacy_slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        legacy_backend
            .complete(CompletionRequest::new(
                "op-phone-legacy",
                &tool_turns,
                None,
                &[],
            ))
            .expect("legacy complete");
        {
            let caps = legacy_captured.lock().unwrap();
            assert_eq!(caps.len(), 1);
            assert_eq!(caps[0].attachment_mimes, vec!["image/jpeg".to_owned()]);
            assert_eq!(caps[0].attachment_bytes, vec![legacy_jpeg.clone()]);
            assert_eq!(
                caps[0].attachment_turn_ids,
                vec![format!("obs-frame-{legacy_obs_id}")]
            );
            assert_eq!(
                caps[0].attachment_filenames,
                vec![Some(format!("obs-{legacy_obs_id}.jpg"))]
            );
            assert!(caps[0].last_content.contains("1440x3200"));
            assert!(caps[0].last_content.contains("576x1280"));
            assert!(caps[0].last_content.contains("phone-sim-01"));
        }
        assert!(
            legacy_slot.take().is_none(),
            "pending phone frame is consumed after the vision request commits"
        );

        // Mode 2: `slot_tail == Some(...)` (ephemeral tail package path).
        let tail_captured = Arc::new(Mutex::new(Vec::<CapturedPhoneVisionRequest>::new()));
        let tail_slot = VisionFrameSlot::new();
        let mut tail = Map::new();
        tail.insert("device".into(), Value::String("phone".into()));
        tail_slot.set_tail_state(tail);
        let (mut tail_payload, tail_jpeg) = phone_screenshot_test_payload();
        assert!(attach_tool_result_image_to_vision_slot(
            "phone_screenshot",
            "call_phone_tail",
            &mut tail_payload,
            &tail_slot,
        ));
        let (_, _, observed_tail) = tail_slot.peek_bundle();
        assert!(observed_tail.is_some(), "tail mode must have tail_state");
        let tail_obs_id = tail_slot
            .peek_tool_frames()
            .first()
            .expect("pending tail tool frame")
            .observation_id;
        assert!(tail_obs_id > legacy_obs_id);

        let tail_backend = MeteredVisionBackend::new(
            Box::new(CapturePhoneVisionBackend {
                captured: Arc::clone(&tail_captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(tail_slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        tail_backend
            .complete(CompletionRequest::new(
                "op-phone-tail",
                &tool_turns,
                None,
                &[],
            ))
            .expect("tail complete");
        {
            let caps = tail_captured.lock().unwrap();
            assert_eq!(caps.len(), 1);
            assert_eq!(caps[0].attachment_mimes, vec!["image/jpeg".to_owned()]);
            assert_eq!(caps[0].attachment_bytes, vec![tail_jpeg.clone()]);
            assert_eq!(
                caps[0].attachment_turn_ids,
                vec![format!("obs-tail-{tail_obs_id}-op-phone-tail")]
            );
            assert_eq!(
                caps[0].attachment_filenames,
                vec![Some(format!("obs-{tail_obs_id}.jpg"))]
            );
            let tail_json = caps[0]
                .last_content
                .split_once('\n')
                .expect("tail header + json")
                .1;
            let parsed: Value = serde_json::from_str(tail_json).expect("valid tail json");
            assert_eq!(parsed["device"], "phone");
            assert_eq!(parsed["images"][0]["role"], "Current");
            assert_eq!(parsed["images"][0]["frame"], format!("v{tail_obs_id}"));
            assert_eq!(
                parsed["images"][0]["image_px"],
                serde_json::json!([576, 1280])
            );
            assert_eq!(parsed["images"][0]["coord_scope"], "full");
        }
        assert!(
            tail_slot.take().is_none(),
            "pending phone frame is consumed after the tail vision request commits"
        );
    }

    #[test]
    fn phone_screenshot_m9_same_turn_multiple_images_and_desktop_coexist_without_clobber() {
        use base64::Engine as _;

        let make_solid_jpeg = |r: u8, g: u8, b: u8| -> Vec<u8> {
            let rgb = image::RgbImage::from_pixel(32, 64, image::Rgb([r, g, b]));
            let mut out = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85)
                .encode_image(&rgb)
                .expect("encode jpeg");
            out
        };
        let jpeg_a = make_solid_jpeg(220, 40, 40);
        let jpeg_b = make_solid_jpeg(40, 220, 40);
        let jpeg_desktop = make_solid_jpeg(40, 40, 220);

        let tool_turns = [
            Turn::new("u1", TurnRole::User, "compare both phones and desktop"),
            Turn::new("a1", TurnRole::Assistant, ""),
            Turn::new("t1", TurnRole::Tool, "{\"vision_attached\":true}"),
            Turn::new("t2", TurnRole::Tool, "{\"vision_attached\":true}"),
        ];

        // Case 1: Two phone_screenshot calls in the same turn (tail mode) -> BOTH arrive in order.
        let cap1 = Arc::new(Mutex::new(Vec::<CapturedPhoneVisionRequest>::new()));
        let slot1 = VisionFrameSlot::new();
        slot1.set_tail_state(Map::new());
        let mut out_a = serde_json::json!({
            "serial": "phone-a",
            "width": 1080,
            "height": 2400,
            "image_width": 32,
            "image_height": 64,
            "mime_type": "image/jpeg",
            "image_base64": base64::engine::general_purpose::STANDARD.encode(&jpeg_a),
        });
        let mut out_b = serde_json::json!({
            "serial": "phone-b",
            "width": 1440,
            "height": 3200,
            "image_width": 32,
            "image_height": 64,
            "mime_type": "image/jpeg",
            "image_base64": base64::engine::general_purpose::STANDARD.encode(&jpeg_b),
        });
        assert!(attach_tool_result_image_to_vision_slot("phone_screenshot", "call_a", &mut out_a, &slot1));
        assert!(attach_tool_result_image_to_vision_slot("phone_screenshot", "call_b", &mut out_b, &slot1));
        assert_eq!(out_a["vision_attached"], serde_json::json!(true));
        assert_eq!(out_b["vision_attached"], serde_json::json!(true));

        let backend1 = MeteredVisionBackend::new(
            Box::new(CapturePhoneVisionBackend { captured: Arc::clone(&cap1) }),
            vision_flash_route_for_tests(),
            None,
            Some(slot1.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        backend1
            .complete(CompletionRequest::new("op-m9-dual-phone", &tool_turns, None, &[]))
            .expect("dual phone complete");
        {
            let caps = cap1.lock().unwrap();
            assert_eq!(caps.len(), 1);
            assert_eq!(caps[0].attachment_bytes.len(), 2, "both phone screenshots must be attached");
            assert_eq!(caps[0].attachment_bytes[0], jpeg_a);
            assert_eq!(caps[0].attachment_bytes[1], jpeg_b);
            let tail_json = caps[0].last_content.split_once('\n').unwrap().1;
            let parsed: Value = serde_json::from_str(tail_json).unwrap();
            assert_eq!(parsed["images"].as_array().unwrap().len(), 2);
            assert_eq!(parsed["images"][0]["tool_call_id"], "call_a");
            assert_eq!(parsed["images"][1]["tool_call_id"], "call_b");
        }
        assert!(slot1.peek_tool_frames().is_empty());

        // Case 2 & 3: Desktop + phone in BOTH orders (desktop->phone AND phone->desktop).
        for phone_first in [false, true] {
            let cap = Arc::new(Mutex::new(Vec::<CapturedPhoneVisionRequest>::new()));
            let slot = VisionFrameSlot::new();
            slot.set_tail_state(Map::new());
            let desktop_frame = PendingVisionFrame {
                observation_id: 42,
                mime_type: "image/jpeg".to_owned(),
                bytes: jpeg_desktop.clone(),
                caption: "desktop screen".to_owned(),
                roi_label: None,
                width: 32,
                height: 64,
                monitor_id: Some("local:primary".to_owned()),
                source: "desktop_observe".to_owned(),
                roi: None,
                source_bounds: None,
                tool_call_id: Some("call_desktop".to_owned()),
            };
            let mut out_phone = serde_json::json!({
                "serial": "phone-a",
                "width": 1080,
                "height": 2400,
                "image_width": 32,
                "image_height": 64,
                "mime_type": "image/jpeg",
                "image_base64": base64::engine::general_purpose::STANDARD.encode(&jpeg_a),
            });
            if phone_first {
                assert!(attach_tool_result_image_to_vision_slot("phone_screenshot", "call_p", &mut out_phone, &slot));
                slot.set(desktop_frame);
            } else {
                slot.set(desktop_frame);
                assert!(attach_tool_result_image_to_vision_slot("phone_screenshot", "call_p", &mut out_phone, &slot));
            }
            let backend = MeteredVisionBackend::new(
                Box::new(CapturePhoneVisionBackend { captured: Arc::clone(&cap) }),
                vision_flash_route_for_tests(),
                None,
                Some(slot.clone()),
                None,
                Arc::new(AtomicBool::new(false)),
            );
            backend
                .complete(CompletionRequest::new("op-m9-mixed", &tool_turns, None, &[]))
                .expect("mixed desktop+phone complete");
            let caps = cap.lock().unwrap();
            assert_eq!(caps[0].attachment_bytes.len(), 2, "phone_first={phone_first} must send BOTH desktop and phone");
            assert!(caps[0].attachment_bytes.contains(&jpeg_desktop));
            assert!(caps[0].attachment_bytes.contains(&jpeg_a));
            assert!(slot.take().is_none());
            assert!(slot.peek_tool_frames().is_empty());
        }
    }

    #[test]
    fn operator_authority_recovers_contract_and_latest_rev_after_compaction() {
        use std::sync::atomic::AtomicU64;

        struct CaptureTurnTextsBackend {
            captured: Arc<Mutex<Vec<Vec<(String, String)>>>>,
        }
        impl Backend for CaptureTurnTextsBackend {
            fn complete(&self, request: CompletionRequest<'_>) -> Result<Completion, BackendError> {
                let pairs: Vec<(String, String)> = request
                    .turns
                    .iter()
                    .map(|t| (t.id.clone(), t.content.clone()))
                    .collect();
                self.captured.lock().unwrap().push(pairs);
                Ok(Completion::text("ok"))
            }
        }

        let rev = Arc::new(AtomicU64::new(0));
        let steer_text = Arc::new(Mutex::new(Option::<String>::None));
        let slot = VisionFrameSlot::new();
        let mut tail = Map::new();
        tail.insert("vision".into(), Value::Bool(true));
        slot.set_tail_state(tail);

        let rev_ref = Arc::clone(&rev);
        let steer_ref = Arc::clone(&steer_text);
        slot.set_operator_authority(Some(Arc::new(move || {
            let r = rev_ref.load(Ordering::Acquire);
            let steer = steer_ref.lock().unwrap().clone();
            Some(format!(
                "[宿主权威合同与最新纠偏；以本块为准，不可由摘要反推]\n<operator_contract_authority rev=\"{r}\">\n{{\"rev\":{r},\"forbidden_actions\":[\"never delete archive\"],\"latest_steer\":{:?}}}\n</operator_contract_authority>",
                steer
            ))
        })));

        let captured = Arc::new(Mutex::new(Vec::new()));
        let backend = MeteredVisionBackend::new(
            Box::new(CaptureTurnTextsBackend {
                captured: Arc::clone(&captured),
            }),
            vision_flash_route_for_tests(),
            None,
            Some(slot.clone()),
            None,
            Arc::new(AtomicBool::new(false)),
        );

        // Simulate post-compaction history: ONLY a model summary turn that omitted `rev`
        // and `forbidden_actions`, while host rev advanced to 2 with a mid-run steer.
        rev.store(2, Ordering::Release);
        *steer_text.lock().unwrap() = Some("Only inspect Cancel dialog".into());
        let compacted_turns = [Turn::new(
            "summary-1",
            TurnRole::User,
            "Compressed summary: user asked to check settings.",
        )];

        // 1. During compaction itself, authority/tail must NOT be injected.
        let compaction_req = CompletionRequest::new("compact-1", &compacted_turns, None, &[]);
        assert!(
            backend
                .augment_request_with_vision(&compaction_req, "sess-op", true)
                .is_none(),
            "compaction requests must never inject ephemeral authority or tail turns"
        );

        // 2. First normal request after compaction MUST inject host-owned authority with rev=2,
        //    forbidden_actions, and latest_steer!
        backend
            .complete(CompletionRequest::new(
                "op-post-compact",
                &compacted_turns,
                None,
                &[],
            ))
            .expect("post-compaction complete");
        let caps = captured.lock().unwrap();
        assert_eq!(caps.len(), 1);
        let auth_turn = caps[0]
            .iter()
            .find(|(id, _)| id.starts_with("op-auth-"))
            .expect("expected op-auth-* turn after compaction");
        assert!(
            auth_turn.1.contains("\"rev\":2"),
            "missing latest rev=2 in authority block: {}",
            auth_turn.1
        );
        assert!(
            auth_turn.1.contains("never delete archive"),
            "missing forbidden_actions in authority block: {}",
            auth_turn.1
        );
        assert!(
            auth_turn.1.contains("Only inspect Cancel dialog"),
            "missing latest_steer in authority block: {}",
            auth_turn.1
        );
        assert!(
            slot.next_ephemeral_tokens() > 20,
            "ephemeral token estimator must include operator authority block"
        );
    }
}
