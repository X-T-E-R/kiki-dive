//! Model-free `E1` browser execution lane (`ego.v1`).
//!
//! Owns the shared stop latch connecting desktop `Authority` (`CoreOwner` /
//! `Owner`) with `BrowserRuntime`, per-command cancellation, and caller-bound
//! `BrowserCancel`. All TaskSpace, Page, snapshot, handoff, and finish
//! semantics live in the official `ego-browser nodejs` runtime behind
//! [`BrowserServiceAdapter`].

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use cua_contract::{
    BrowserCall, BrowserReceipt, BrowserRequest, ClientIdentity, CoexistencePolicy, ExecutionEpoch, ExecutionMode,
};
use futures::future::BoxFuture;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Bounded time `execute` waits for an adapter to unwind after cancellation
/// before returning a synthesized cancelled receipt.
const CANCEL_UNWIND_WAIT: Duration = Duration::from_secs(2);

/// Consistent point-in-time snapshot of the shared stop/epoch/policy state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrowserStopSnapshot {
    pub epoch: ExecutionEpoch,
    pub stopped: bool,
    pub coexistence: CoexistencePolicy,
}

struct StopHubState {
    epoch: ExecutionEpoch,
    stopped: bool,
    coexistence: CoexistencePolicy,
    active_tokens: HashMap<Uuid, CancellationToken>,
    notify_seq: u64,
    stop_listeners: Vec<Arc<dyn Fn(ExecutionEpoch, bool) + Send + Sync>>,
}

/// Shared synchronous stop & policy hub connecting desktop `Authority`
/// (`CoreOwner` / `Owner`) with `BrowserRuntime`.
///
/// `latch_stop` is strictly lock-fast and never awaits browser I/O, keeping
/// explicit `Stop` latching well under 50 ms even when browser scripts hang.
pub struct BrowserStopHub {
    state: Mutex<StopHubState>,
    stop_notify: watch::Sender<u64>,
    estop_in_progress: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for BrowserStopHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snap = self.snapshot();
        f.debug_struct("BrowserStopHub")
            .field("epoch", &snap.epoch)
            .field("stopped", &snap.stopped)
            .field("coexistence", &snap.coexistence)
            .finish()
    }
}

impl BrowserStopHub {
    pub fn new(initial_coexistence: CoexistencePolicy) -> Arc<Self> {
        let (stop_notify, _) = watch::channel(0_u64);
        Arc::new(Self {
            state: Mutex::new(StopHubState {
                epoch: ExecutionEpoch(1),
                stopped: false,
                coexistence: initial_coexistence,
                active_tokens: HashMap::new(),
                notify_seq: 0,
                stop_listeners: Vec::new(),
            }),
            stop_notify,
            estop_in_progress: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Mark whether the current synchronous `latch_stop` transition originated
    /// from a physical E-stop hotkey (`GlobalHotkeyEvent::Estop`) so downstream
    /// stop listeners do not issue a duplicate local domain revocation alongside
    /// the authoritative `emergency_stop` handler.
    pub fn set_estop_in_progress(&self, active: bool) {
        self.estop_in_progress
            .store(active, std::sync::atomic::Ordering::Release);
    }

    #[must_use]
    pub fn is_estop_in_progress(&self) -> bool {
        self.estop_in_progress
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn snapshot(&self) -> BrowserStopSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        BrowserStopSnapshot {
            epoch: guard.epoch,
            stopped: guard.stopped,
            coexistence: guard.coexistence,
        }
    }

    pub fn coexistence(&self) -> CoexistencePolicy {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).coexistence
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.stop_notify.subscribe()
    }

    /// Register a synchronous, non-blocking stop listener invoked immediately on
    /// `latch_stop` (`latched = true`) and `cancel_all_active` (`latched = false`).
    pub fn register_stop_listener(&self, listener: Arc<dyn Fn(ExecutionEpoch, bool) + Send + Sync>) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop_listeners
            .push(listener);
    }

    /// Synchronously latches stopped state at `new_epoch` and cancels every
    /// queued and in-flight browser command token without blocking on JS/I/O.
    pub fn latch_stop(&self, new_epoch: ExecutionEpoch) {
        let (tokens, next_seq, listeners, epoch) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if new_epoch.0 >= guard.epoch.0 {
                guard.epoch = new_epoch;
            }
            guard.stopped = true;
            guard.notify_seq = guard.notify_seq.saturating_add(1);
            let tokens: Vec<CancellationToken> = guard.active_tokens.values().cloned().collect();
            let listeners = guard.stop_listeners.clone();
            (tokens, guard.notify_seq, listeners, guard.epoch)
        };
        for listener in listeners {
            listener(epoch, true);
        }
        for token in tokens {
            token.cancel();
        }
        let _ = self.stop_notify.send(next_seq);
    }

    /// Cancels all currently active browser tokens (e.g. on `ResetSession`)
    /// without latching stopped state if execution remains ready.
    pub fn cancel_all_active(&self) {
        let (tokens, next_seq, listeners, epoch) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.notify_seq = guard.notify_seq.saturating_add(1);
            let tokens: Vec<CancellationToken> = guard.active_tokens.values().cloned().collect();
            let listeners = guard.stop_listeners.clone();
            (tokens, guard.notify_seq, listeners, guard.epoch)
        };
        for listener in listeners {
            listener(epoch, false);
        }
        for token in tokens {
            token.cancel();
        }
        let _ = self.stop_notify.send(next_seq);
    }

    /// Releases the stop latch when `Owner`/`CoreOwner` resumes to `Ready`.
    pub fn clear_stop(&self, new_epoch: ExecutionEpoch) {
        let next_seq = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if new_epoch.0 >= guard.epoch.0 {
                guard.epoch = new_epoch;
            }
            guard.stopped = false;
            guard.notify_seq = guard.notify_seq.saturating_add(1);
            guard.notify_seq
        };
        let _ = self.stop_notify.send(next_seq);
    }

    pub fn set_coexistence(&self, policy: CoexistencePolicy) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.coexistence = policy;
    }

    /// Atomically checks `!stopped` and registers `token` so a concurrent
    /// `latch_stop` cannot miss an in-flight command. Returns `Err(epoch)` with
    /// the current epoch when execution is stopped.
    pub fn register_command(
        &self,
        command_id: Uuid,
        token: CancellationToken,
    ) -> Result<ExecutionEpoch, ExecutionEpoch> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.stopped {
            let epoch = guard.epoch;
            drop(guard);
            token.cancel();
            return Err(epoch);
        }
        guard.active_tokens.insert(command_id, token);
        Ok(guard.epoch)
    }

    pub fn unregister_command(&self, command_id: Uuid) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_tokens.remove(&command_id);
    }
}

/// Model-free browser backend adapter implemented by `crates/cua-browser`'s
/// `EgoRunner` or by test doubles mounted onto `CoreDaemonServer`/`DaemonServer`.
pub trait BrowserServiceAdapter: Send + Sync {
    fn execute<'a>(
        &'a self,
        call: BrowserCall,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, BrowserReceipt>;
}

type ExecutionModeSource = Arc<dyn Fn() -> ExecutionMode + Send + Sync>;
type RunObserver = Arc<dyn Fn(bool) + Send + Sync>;

/// Reports the end of a run even if its future is dropped.
struct RunGuard(Option<RunObserver>);

impl RunGuard {
    fn start(observer: Option<RunObserver>) -> Self {
        if let Some(observer) = &observer {
            observer(true);
        }
        Self(observer)
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some(observer) = &self.0 {
            observer(false);
        }
    }
}

/// Returns the refusal reason when `mode` does not permit launching a
/// side-effecting `BrowserRequest::Run` script. Read-only `Status` probes stay
/// available in every mode.
pub(crate) const fn browser_run_blocked_reason(mode: ExecutionMode) -> Option<&'static str> {
    match mode {
        ExecutionMode::Standard => None,
        ExecutionMode::DryRun => Some("dry_run: browser script execution is disabled in dry_run mode"),
        ExecutionMode::StepConfirm => Some("step_confirm: browser script execution requires local confirmation"),
        ExecutionMode::Guide => Some("guide: browser script execution is disabled in guide mode"),
    }
}

struct ActiveCommand {
    caller: ClientIdentity,
    token: CancellationToken,
}

struct BrowserRuntimeInner {
    stop_hub: Arc<BrowserStopHub>,
    adapter: Arc<dyn BrowserServiceAdapter>,
    active: Mutex<HashMap<Uuid, ActiveCommand>>,
    execution_mode: Mutex<ExecutionModeSource>,
    run_observer: Mutex<Option<RunObserver>>,
}

struct CommandGuard {
    inner: Arc<BrowserRuntimeInner>,
    command_id: Uuid,
    token: CancellationToken,
}

impl Drop for CommandGuard {
    fn drop(&mut self) {
        // Cancelling immediately terminates any child process spawned for an
        // in-flight command whose `execute` future was dropped early (for
        // example, when the server shuts down or aborts the client task).
        self.token.cancel();
        self.inner
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.command_id);
        self.inner.stop_hub.unregister_command(self.command_id);
    }
}

/// Thin `E1` browser execution runtime shared by Form A and Form B daemons.
#[derive(Clone)]
pub struct BrowserRuntime {
    inner: Arc<BrowserRuntimeInner>,
}

impl std::fmt::Debug for BrowserRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserRuntime")
            .field("stop_hub", &self.inner.stop_hub)
            .finish()
    }
}

impl BrowserRuntime {
    pub fn new(stop_hub: Arc<BrowserStopHub>, adapter: Arc<dyn BrowserServiceAdapter>) -> Self {
        Self {
            inner: Arc::new(BrowserRuntimeInner {
                stop_hub,
                adapter,
                active: Mutex::new(HashMap::new()),
                execution_mode: Mutex::new(Arc::new(|| ExecutionMode::Standard)),
                run_observer: Mutex::new(None),
            }),
        }
    }

    /// Calls `observer(true)` when a script starts and `observer(false)` when it ends.
    pub fn with_run_observer(self, observer: impl Fn(bool) + Send + Sync + 'static) -> Self {
        *self
            .inner
            .run_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(observer));
        self
    }

    /// Uses a fixed `ExecutionMode` to gate side-effecting browser scripts.
    pub fn with_execution_mode(self, mode: ExecutionMode) -> Self {
        self.with_execution_mode_source(move || mode)
    }

    /// Reads the live `ExecutionMode` synchronously for every `Run` request
    /// (for example, from Form B's runtime settings watch channel).
    pub fn with_execution_mode_source(
        self,
        source: impl Fn() -> ExecutionMode + Send + Sync + 'static,
    ) -> Self {
        *self
            .inner
            .execution_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Arc::new(source);
        self
    }

    /// Executes one browser call unless the stop latch is active or the call
    /// carries a stale epoch. A stop or cancellation during execution yields a
    /// cancelled receipt at the current epoch.
    pub async fn execute(&self, call: BrowserCall) -> BrowserReceipt {
        let command_id = call.command_id;
        let cancel = CancellationToken::new();
        let admitted_epoch = match self.inner.stop_hub.register_command(command_id, cancel.clone()) {
            Ok(epoch) => epoch,
            Err(epoch) => {
                cancel.cancel();
                return cancelled_receipt(
                    command_id,
                    epoch,
                    "Execution is stopped or paused; resume before dispatching browser work",
                );
            }
        };
        self.inner
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                command_id,
                ActiveCommand {
                    caller: call.caller.clone(),
                    token: cancel.clone(),
                },
            );
        let _guard = CommandGuard {
            inner: self.inner.clone(),
            command_id,
            token: cancel.clone(),
        };
        if matches!(call.request, BrowserRequest::Run { .. })
            && (call.epoch == ExecutionEpoch(0) || call.epoch != admitted_epoch)
        {
            cancel.cancel();
            return BrowserReceipt {
                command_id,
                epoch: admitted_epoch,
                ok: false,
                error: Some(format!(
                    "Browser call epoch {} is invalid or stale (active epoch {})",
                    call.epoch.0, admitted_epoch.0
                )),
                ..Default::default()
            };
        }
        if matches!(call.request, BrowserRequest::Run { .. }) {
            let mode = {
                let source = self
                    .inner
                    .execution_mode
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                source()
            };
            if let Some(reason) = browser_run_blocked_reason(mode) {
                return BrowserReceipt {
                    command_id,
                    epoch: admitted_epoch,
                    ok: false,
                    error: Some(reason.to_owned()),
                    ..Default::default()
                };
            }
        }

        let _running = matches!(call.request, BrowserRequest::Run { .. }).then(|| {
            RunGuard::start(
                self.inner
                    .run_observer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            )
        });
        let run = self.inner.adapter.execute(call, cancel.clone());
        tokio::pin!(run);
        let receipt = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                match tokio::time::timeout(CANCEL_UNWIND_WAIT, &mut run).await {
                    Ok(receipt) => receipt,
                    Err(_) => cancelled_receipt(
                        command_id,
                        self.inner.stop_hub.snapshot().epoch,
                        "Browser command cancelled",
                    ),
                }
            }
            receipt = &mut run => receipt,
        };

        let snapshot = self.inner.stop_hub.snapshot();
        if cancel.is_cancelled() || snapshot.stopped || snapshot.epoch != admitted_epoch {
            let mut receipt = if receipt.cancelled || receipt.error.is_some() {
                receipt
            } else {
                BrowserReceipt {
                    command_id,
                    ..Default::default()
                }
            };
            receipt.command_id = command_id;
            receipt.epoch = snapshot.epoch;
            receipt.ok = false;
            receipt.cancelled = true;
            if receipt.error.is_none() {
                receipt.error = Some("Browser command cancelled by stop or epoch advance".to_owned());
            }
            return receipt;
        }
        receipt
    }

    /// Cancels a single in-flight command if `caller` owns it.
    pub fn cancel(&self, command_id: Uuid, caller: &ClientIdentity) -> BrowserReceipt {
        let epoch = self.inner.stop_hub.snapshot().epoch;
        let entry = {
            let active = self.inner.active.lock().unwrap_or_else(|e| e.into_inner());
            active
                .get(&command_id)
                .map(|entry| (entry.caller.clone(), entry.token.clone()))
        };
        match entry {
            Some((owner, token)) if owner == *caller => {
                token.cancel();
                BrowserReceipt {
                    command_id,
                    epoch,
                    ok: true,
                    cancelled: true,
                    error: None,
                    ..Default::default()
                }
            }
            Some(_) => BrowserReceipt {
                command_id,
                epoch,
                ok: false,
                cancelled: false,
                error: Some("Browser command belongs to another caller".to_owned()),
                ..Default::default()
            },
            None => BrowserReceipt {
                command_id,
                epoch,
                ok: false,
                cancelled: false,
                error: Some(format!("No in-flight browser command with id {command_id}")),
                ..Default::default()
            },
        }
    }
}

fn cancelled_receipt(command_id: Uuid, epoch: ExecutionEpoch, message: &str) -> BrowserReceipt {
    BrowserReceipt {
        command_id,
        epoch,
        ok: false,
        cancelled: true,
        timed_out: false,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        screenshots: Vec::new(),
        error: Some(message.to_owned()),
        cli_path: None,
        cli_version: None,
    }
}

/// Thin `ego.v1` adapter around `cua-browser`'s [`cua_browser::EgoRunner`].
///
/// Compiled only when feature `ego-service` is enabled (Form B / explicit
/// service builds); never enters Form A (`cua-kiki-bridge --no-default-features`).
#[cfg(feature = "ego-service")]
#[derive(Clone, Debug)]
pub struct EgoBrowserAdapter(cua_browser::EgoRunner);

#[cfg(feature = "ego-service")]
impl EgoBrowserAdapter {
    pub fn new(runner: cua_browser::EgoRunner) -> Self {
        Self(runner)
    }

    pub fn discover() -> Option<Self> {
        cua_browser::EgoRunner::discover().map(Self)
    }

    pub fn runner(&self) -> &cua_browser::EgoRunner {
        &self.0
    }
}

#[cfg(feature = "ego-service")]
impl BrowserServiceAdapter for EgoBrowserAdapter {
    fn execute<'a>(
        &'a self,
        call: BrowserCall,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, BrowserReceipt> {
        Box::pin(async move { self.0.execute(call, cancel).await })
    }
}
