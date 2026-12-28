//! Bounded execution of one provider tool batch through the existing registry.
//!
//! The caller owns policy/approval decisions, governance reservations, operation
//! journaling, output compaction and result persistence. Prepare runs on that
//! owner in source order and cannot rewrite arguments. Persist returned results
//! in source order, then finish the entire input boundary gate batch. This
//! executor neither writes a second journal nor retries an interrupted call.
use std::collections::BTreeSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use thiserror::Error;

use crate::tools::{
    SideEffectPolicy, ToolCall, ToolContext, ToolError, ToolErrorCode, ToolExecutionMode,
    ToolFailure, ToolPreview, ToolRegistry, ToolResult,
};

pub const MAX_BATCH_CALLS: usize = 32;
/// Serialized batch budget. One call may be as large as
/// `tools::MAX_TOOL_CALL_BYTES`, so a single-call batch must always fit.
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;
const _: () = assert!(crate::tools::MAX_TOOL_CALL_BYTES + 2 <= MAX_BATCH_BYTES);

/// Maximum bytes accepted for one lower-left Arch console submission (ZS1-148).
/// The arch pane is a conversation that belongs to the master session, so its
/// input shares the prompt-size budget instead of growing without bound.
pub const MAX_MASTER_SESSION_INPUT_BYTES: usize = 16 * 1024;

/// A classified submission from the lower-left Arch console (ZS1-148).
///
/// The arch pane is a conversation, but it belongs to the **master session**:
/// unlike the resident discussion prompt it can drive the operator console. A
/// `!command` submission becomes a bounded local bash command executed by the
/// existing user-shell owner; anything else is a steering instruction for the
/// active master turn that must join (never fork) the single master worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterSessionCommand {
    /// A local shell command with the leading `!` already stripped.
    Bash(String),
    /// A steering instruction for the active master turn.
    Steer(String),
}

impl MasterSessionCommand {
    pub const fn is_bash(&self) -> bool {
        matches!(self, Self::Bash(_))
    }

    /// The exact text line shown in the arch transcript. Bash submissions keep
    /// the leading marker so the console remains auditable.
    pub fn display(&self) -> String {
        match self {
            Self::Bash(command) => format!("!{command}"),
            Self::Steer(text) => text.clone(),
        }
    }
}

/// Typed rejection for the arch master-session console. A rejection never
/// executes anything and never consumes the operator's draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MasterSessionInputError {
    #[error("master session input is empty")]
    Empty,
    #[error("master session input exceeds {MAX_MASTER_SESSION_INPUT_BYTES} bytes")]
    TooLong,
    #[error("master session bash command is empty")]
    EmptyBash,
    #[error("master session input contains a control character")]
    ControlCharacter,
    #[error("master session is busy; steer or wait for the active turn")]
    Busy,
}

/// Classify one Arch console submission into the single command the master
/// session may execute (ZS1-148). This is pure and never executes anything so
/// the TUI and the headless owner share exactly the same bounded contract
/// before handing the result to the existing user-shell/steer routes.
///
/// Bash commands keep only the text after `!`; steering keeps the trimmed
/// instruction. Control characters (other than tab/newline) are rejected so
/// the console cannot smuggle terminal escapes through a steering turn.
pub fn classify_master_session_input(
    text: &str,
) -> Result<MasterSessionCommand, MasterSessionInputError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(MasterSessionInputError::Empty);
    }
    if trimmed.len() > MAX_MASTER_SESSION_INPUT_BYTES {
        return Err(MasterSessionInputError::TooLong);
    }
    if trimmed
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\t' | '\n'))
    {
        return Err(MasterSessionInputError::ControlCharacter);
    }
    match trimmed.strip_prefix('!') {
        Some(rest) => {
            let command = rest.trim();
            if command.is_empty() {
                Err(MasterSessionInputError::EmptyBash)
            } else {
                Ok(MasterSessionCommand::Bash(command.to_owned()))
            }
        }
        None => Ok(MasterSessionCommand::Steer(trimmed.to_owned())),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ToolBatchOptions {
    /// Effective remaining concurrency granted by the host's governance owner.
    /// Zero is a visible rejection, never an implicit grant of one worker.
    pub max_concurrency: usize,
    pub sequential: bool,
    /// A length-terminated provider message may contain incomplete arguments.
    /// Reject the whole batch before preparation or dispatch in that case.
    pub arguments_truncated: bool,
}

impl Default for ToolBatchOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            sequential: false,
            arguments_truncated: false,
        }
    }
}

/// Produced only after the host has run skill, worker-binding and approval
/// checks and durably recorded dispatch intent. This is not itself an approval
/// authority. The registry rechecks policy and the immutable gate on dispatch.
#[derive(Debug, Clone)]
pub enum ToolBatchDecision {
    Execute,
    ExecuteApproved(Option<ToolPreview>),
    /// The host registers this call's progress queue before dispatch. Context
    /// cloning preserves the original workspace and immutable policy gate.
    ExecuteWithCapture(crate::tool_output::CommandOutputCapture),
    ExecuteApprovedWithCapture {
        preview: Option<ToolPreview>,
        capture: crate::tool_output::CommandOutputCapture,
    },
    Reject(ToolFailure),
}

#[derive(Debug)]
pub struct ToolBatchOutcome {
    pub mode: ToolExecutionMode,
    /// Exactly one terminal result per source call, in source order.
    pub results: Vec<ToolResult>,
    /// Per-call wall-clock execution duration in milliseconds for each call
    /// that actually ran (`None` for invalid/cancelled/rejected-before-run calls).
    pub durations_ms: Vec<Option<u64>>,
}

/// Execute and join every admitted call. `cancelled` and `prepare` need not be
/// Send/Sync: only the owner calls them. Parallel handlers receive a latched
/// cancellation predicate, polled by the owner at most every 5 ms while waiting.
/// Cooperative handlers must poll that predicate; legacy handlers are joined
/// even if they cannot respond promptly. Nothing is detached on cancellation.
///
/// A single sequential/unknown/mutating tool serializes the WHOLE batch,
/// including its read-only neighbours. Invalid batch identities and truncated
/// arguments prevent all effects. Individual policy failures remain correlated
/// results. Host preparation errors can be returned as Reject; the host should
/// latch cancellation too if persistence failed and later calls must not start.
pub fn execute_tool_batch(
    registry: &ToolRegistry,
    context: &ToolContext,
    policy: SideEffectPolicy,
    calls: &[ToolCall],
    options: ToolBatchOptions,
    cancelled: &dyn Fn() -> bool,
    prepare: &mut dyn FnMut(&ToolCall) -> ToolBatchDecision,
) -> Result<ToolBatchOutcome, ToolError> {
    if options.max_concurrency == 0 || options.max_concurrency > MAX_BATCH_CALLS {
        return Err(ToolError::LimitExceeded(
            "batch concurrency must be between 1 and 32".into(),
        ));
    }
    if calls.len() > MAX_BATCH_CALLS
        || serde_json::to_vec(calls).map_err(ToolError::Json)?.len() > MAX_BATCH_BYTES
    {
        return Err(ToolError::LimitExceeded(
            "tool batch exceeds call/byte budget".into(),
        ));
    }
    let mode = if options.sequential
        || options.max_concurrency == 1
        || calls
            .iter()
            .any(|call| registry.execution_mode(&call.name) == ToolExecutionMode::Sequential)
    {
        ToolExecutionMode::Sequential
    } else {
        ToolExecutionMode::Parallel
    };
    let mut ids = BTreeSet::new();
    let invalid = options.arguments_truncated
        || calls
            .iter()
            .any(|call| crate::tools::validate_call(call).is_err() || !ids.insert(&call.id));
    if invalid {
        return Ok(ToolBatchOutcome {
            mode,
            results: calls
                .iter()
                .map(|call| {
                    failure(
                        call,
                        ToolErrorCode::InvalidCall,
                        "invalid, duplicate or truncated tool batch; no calls executed",
                    )
                })
                .collect(),
            durations_ms: vec![None; calls.len()],
        });
    }
    if mode == ToolExecutionMode::Sequential {
        let mut stopped = false;
        let mut results = Vec::with_capacity(calls.len());
        let mut durations_ms = Vec::with_capacity(calls.len());
        for call in calls {
            stopped |= cancelled();
            let (result, duration_ms) = if stopped {
                (cancellation(call), None)
            } else {
                let decision = prepare(call);
                // Approval can finish after the cancellation epoch changed.
                stopped |= cancelled();
                if stopped {
                    (cancellation(call), None)
                } else {
                    let executed = matches!(decision, ToolBatchDecision::Execute);
                    let started = std::time::Instant::now();
                    let res = dispatch(registry, context, policy, call, &decision, cancelled);
                    let elapsed = executed.then(|| {
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                    });
                    (res, elapsed)
                }
            };
            stopped |= matches!(&result, ToolResult::Error { error, .. } if error.code == ToolErrorCode::Cancelled);
            // A possibly-started side effect with no trustworthy outcome
            // blocks the rest of the batch. The host must persist/reconcile
            // this uncertainty; cancellation is not evidence of rollback.
            if registry.definition(&call.name).is_some_and(|definition| {
                definition.side_effect != crate::tools::ToolSideEffect::ReadOnly
            }) && matches!(&result, ToolResult::Error { error, .. } if matches!(error.code,
                    ToolErrorCode::Io | ToolErrorCode::Internal | ToolErrorCode::CommandTimeout | ToolErrorCode::Cancelled))
            {
                stopped = true;
            }
            results.push(result);
            durations_ms.push(duration_ms);
        }
        return Ok(ToolBatchOutcome {
            mode,
            results,
            durations_ms,
        });
    }

    let stop = AtomicBool::new(false);
    let decisions: Vec<_> = calls
        .iter()
        .map(|call| {
            if cancelled() {
                stop.store(true, Ordering::SeqCst);
            }
            if stop.load(Ordering::SeqCst) {
                ToolBatchDecision::Reject(ToolFailure {
                    code: ToolErrorCode::Cancelled,
                    message: "batch cancelled before preparation".into(),
                })
            } else {
                prepare(call)
            }
        })
        .collect();
    if cancelled() {
        stop.store(true, Ordering::SeqCst);
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<Option<ToolResult>> = vec![None; calls.len()];
    let mut durations_ms: Vec<Option<u64>> = vec![None; calls.len()];
    std::thread::scope(|scope| {
        // On owner unwind, request cancellation BEFORE scope joins workers.
        struct StopOnDrop<'a>(&'a AtomicBool);
        impl Drop for StopOnDrop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _guard = StopOnDrop(&stop);
        let (sender, receiver) = mpsc::channel();
        let mut handles = Vec::new();
        for worker in 0..options.max_concurrency.min(calls.len()) {
            let sender = sender.clone();
            let stop = &stop;
            let next = &next;
            let decisions = &decisions;
            let spawned = std::thread::Builder::new().name(format!("zenpi-tool-{worker}"))
                .spawn_scoped(scope, move || loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(call) = calls.get(index) else { break; };
                    let (result, elapsed_ms) = if stop.load(Ordering::SeqCst) {
                        (cancellation(call), None)
                    } else {
                        let executed = matches!(decisions[index], ToolBatchDecision::Execute);
                        let started = std::time::Instant::now();
                        let res = dispatch(
                            registry,
                            context,
                            policy,
                            call,
                            &decisions[index],
                            &|| stop.load(Ordering::SeqCst),
                        );
                        let elapsed = executed.then(|| {
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
                        });
                        (res, elapsed)
                    };
                    if matches!(&result, ToolResult::Error { error, .. } if error.code == ToolErrorCode::Cancelled) {
                        stop.store(true, Ordering::SeqCst);
                    }
                    if sender.send((index, result, elapsed_ms)).is_err() { break; }
                });
            match spawned {
                Ok(handle) => handles.push(handle),
                Err(_) => {
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        drop(sender);
        let mut received = 0;
        while received < calls.len() {
            if cancelled() {
                stop.store(true, Ordering::SeqCst);
            }
            match receiver.recv_timeout(Duration::from_millis(5)) {
                Ok((index, result, elapsed_ms)) => {
                    results[index] = Some(result);
                    durations_ms[index] = elapsed_ms;
                    received += 1;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        for handle in handles {
            if handle.join().is_err() {
                stop.store(true, Ordering::SeqCst);
            }
        }
    });
    Ok(ToolBatchOutcome {
        mode,
        results: results
            .into_iter()
            .zip(calls)
            .map(|(result, call)| {
                result.unwrap_or_else(|| {
                    failure(
                        call,
                        ToolErrorCode::Internal,
                        "batch worker unavailable; inspect operation journal before retry",
                    )
                })
            })
            .collect(),
        durations_ms,
    })
}

/// Execute a single pre-validated `ReadOnly` tool call during SSE streaming
/// through the exact same `dispatch` + panic-isolation + call-id binding path
/// used by `execute_tool_batch`.
pub(crate) fn execute_prefetched_readonly(
    registry: &ToolRegistry,
    context: &ToolContext,
    policy: SideEffectPolicy,
    call: &ToolCall,
    cancelled: &dyn Fn() -> bool,
) -> (ToolResult, u64) {
    let started = std::time::Instant::now();
    let result = dispatch(
        registry,
        context,
        policy,
        call,
        &ToolBatchDecision::Execute,
        cancelled,
    );
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    (result, duration_ms)
}

fn dispatch(
    registry: &ToolRegistry,
    context: &ToolContext,
    policy: SideEffectPolicy,
    call: &ToolCall,
    decision: &ToolBatchDecision,
    cancelled: &dyn Fn() -> bool,
) -> ToolResult {
    catch_unwind(AssertUnwindSafe(|| {
        if cancelled() {
            return cancellation(call);
        }
        let bound_context = context.clone().with_bound_call_id(&call.id);
        let context = &bound_context;
        match decision {
            ToolBatchDecision::ExecuteWithCapture(capture) => {
                match context.clone().with_output_capture(capture.clone()) {
                    Ok(context) => dispatch(
                        registry,
                        &context,
                        policy,
                        call,
                        &ToolBatchDecision::Execute,
                        cancelled,
                    ),
                    Err(error) => failure(
                        call,
                        error.code(),
                        &crate::security::redact_text(&error.to_string(), &[]),
                    ),
                }
            }
            ToolBatchDecision::ExecuteApprovedWithCapture { preview, capture } => {
                match context.clone().with_output_capture(capture.clone()) {
                    Ok(context) => dispatch(
                        registry,
                        &context,
                        policy,
                        call,
                        &ToolBatchDecision::ExecuteApproved(preview.clone()),
                        cancelled,
                    ),
                    Err(error) => failure(
                        call,
                        error.code(),
                        &crate::security::redact_text(&error.to_string(), &[]),
                    ),
                }
            }
            ToolBatchDecision::Reject(error) => ToolResult::Error {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                error: ToolFailure {
                    code: error.code,
                    message: crate::security::redact_text(&error.message, &[]),
                },
            },
            ToolBatchDecision::ExecuteApproved(expected) => {
                match registry.approval_preview(context, call) {
                    Ok(actual) if &actual == expected => {}
                    Ok(_) => {
                        return failure(
                            call,
                            ToolErrorCode::StalePreview,
                            "workspace changed after approval; review the new diff and retry",
                        );
                    }
                    Err(error) => {
                        return failure(
                            call,
                            error.code(),
                            &crate::security::redact_text(&error.to_string(), &[]),
                        );
                    }
                }
                registry.execute_cancellable(context, policy, call.clone(), cancelled)
            }
            ToolBatchDecision::Execute => {
                registry.execute_cancellable(context, policy, call.clone(), cancelled)
            }
        }
    }))
    .unwrap_or_else(|_| {
        failure(
            call,
            ToolErrorCode::Internal,
            "tool handler panicked; inspect operation journal before retry",
        )
    })
}

fn cancellation(call: &ToolCall) -> ToolResult {
    failure(
        call,
        ToolErrorCode::Cancelled,
        "batch cancelled; pending call was not executed",
    )
}

fn failure(call: &ToolCall, code: ToolErrorCode, message: &str) -> ToolResult {
    ToolResult::Error {
        call_id: call.id.clone(),
        tool: call.name.clone(),
        error: ToolFailure {
            code,
            message: message.into(),
        },
    }
}
