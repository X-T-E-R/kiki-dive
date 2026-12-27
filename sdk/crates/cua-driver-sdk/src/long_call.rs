// Bounded long-call polling and targeted cancellation primitives for the
// RustCUA IPC-only SDK. This module deliberately does not encode `ego.v1` IPC
// frames: callers supply the read-only result query and targeted cancel
// callbacks once WU-0.1 freezes the wire contract.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use crate::DriverError;
use crate::ipc::IPC_CLIENT_TIMEOUT;

/// Default upper bound for one bounded wait slice, in milliseconds.
///
/// This must remain strictly below [`IPC_CLIENT_TIMEOUT`] so the outer IPC
/// transport timeout never fires before an inner bounded wait returns.
pub const DEFAULT_POLL_SLICE_MS: u64 = 5_000;
/// Default wall-clock budget for one bounded polling call.
pub const DEFAULT_TOTAL_BUDGET: Duration = Duration::from_secs(120);
/// Default bounded wait passed to each read-only result query.
pub const DEFAULT_POLL_WAIT: Duration = Duration::from_millis(DEFAULT_POLL_SLICE_MS);
/// Default delay between `Pending` results that carry no retry hint.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(150);
/// Default number of reconnect retries after a transient `RuntimeUnavailable`.
pub const DEFAULT_MAX_RECONNECT_RETRIES: u32 = 3;

const _: () = assert!(
    (DEFAULT_POLL_SLICE_MS as u128) < IPC_CLIENT_TIMEOUT.as_millis(),
    "DEFAULT_POLL_SLICE_MS must stay strictly below IPC_CLIENT_TIMEOUT"
);

/// Bounded polling policy for one already-dispatched long-running command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongCallPolicy {
    /// Wall-clock budget for the whole polling loop.
    pub total_budget: Duration,
    /// Maximum wait passed to any single result query. It must stay strictly
    /// below the client timeout so the outer IPC request cannot time out first.
    pub poll_wait: Duration,
    /// Base delay between polls when the server returns `Pending`.
    pub poll_interval: Duration,
    /// Maximum reconnect retries for transient `DriverError::RuntimeUnavailable`.
    pub max_reconnect_retries: u32,
}

impl Default for LongCallPolicy {
    fn default() -> Self {
        Self {
            total_budget: DEFAULT_TOTAL_BUDGET,
            poll_wait: DEFAULT_POLL_WAIT,
            poll_interval: DEFAULT_POLL_INTERVAL,
            max_reconnect_retries: DEFAULT_MAX_RECONNECT_RETRIES,
        }
    }
}

impl LongCallPolicy {
    /// Validate the transport budget alignment against `client_timeout`.
    ///
    /// `poll_wait` must be strictly shorter than the IPC client timeout so the
    /// outer transport timeout never preempts a bounded inner wait.
    pub fn validate(&self, client_timeout: Duration) -> Result<(), DriverError> {
        if client_timeout.is_zero() {
            return Err(DriverError::Configuration {
                reason: "long-call client_timeout must be greater than zero".to_owned(),
            });
        }
        if self.poll_wait >= client_timeout {
            return Err(DriverError::Configuration {
                reason: format!(
                    "long-call poll_wait ({} ms) must be strictly less than client_timeout ({} ms)",
                    self.poll_wait.as_millis(),
                    client_timeout.as_millis()
                ),
            });
        }
        Ok(())
    }
}

/// Result of one bounded long-call polling attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LongCallPollOutcome<T> {
    /// The command is still in flight. Keep `command_id` for read-only
    /// reconciliation instead of replaying the original write request.
    Pending {
        command_id: Uuid,
        retry_after_ms: Option<u64>,
    },
    /// The command completed with a server result.
    Completed(T),
    /// Polling stopped because of targeted cancellation.
    Cancelled { command_id: Uuid, remote_cancel_sent: bool },
}

/// Local cancellation signal for one long-call handle.
///
/// This is the same primitive used by the C ABI operation token behind
/// `cua_driver_operation_cancel_v1`, so a future C ABI long-call binding can
/// share one signal between the operation token and its [`LongCallHandle`].
#[derive(Debug, Default)]
pub struct LongCallCancel {
    cancelled: AtomicBool,
    changed: Notify,
}

impl LongCallCancel {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            changed: Notify::new(),
        }
    }

    /// Request cancellation. Idempotent; repeated calls are harmless.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        // There is one polling waiter per signal. `notify_one` stores a permit
        // when cancellation wins the race before that waiter first polls.
        self.changed.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Resolve once cancellation has been requested.
    pub async fn cancelled(&self) {
        loop {
            let changed = self.changed.notified();
            if self.is_cancelled() {
                return;
            }
            changed.await;
        }
    }
}

/// Handle for one in-flight command: immutable `command_id` plus a local
/// cancellation signal.
#[derive(Debug, Clone)]
pub struct LongCallHandle {
    command_id: Uuid,
    cancel: Arc<LongCallCancel>,
}

impl LongCallHandle {
    pub fn new(command_id: Uuid) -> Self {
        Self {
            command_id,
            cancel: Arc::new(LongCallCancel::new()),
        }
    }

    /// Build a handle around an existing cancellation signal, for example one
    /// shared with an operation cancelled through `cua_driver_operation_cancel_v1`.
    pub fn with_cancel(command_id: Uuid, cancel: Arc<LongCallCancel>) -> Self {
        Self { command_id, cancel }
    }

    pub fn command_id(&self) -> Uuid {
        self.command_id
    }

    /// Signal local cancellation for this command.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Borrow the cancellation signal for [`poll_long_call`].
    pub fn cancellation(&self) -> &LongCallCancel {
        &self.cancel
    }

    /// Clone the shared cancellation signal.
    pub fn cancel_signal(&self) -> Arc<LongCallCancel> {
        Arc::clone(&self.cancel)
    }

    /// Resolve once this handle has been cancelled.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Poll this handle's command id with its own cancellation signal.
    pub async fn poll<T, Fetch, FetchFuture, Cancel, CancelFuture>(
        &self,
        fetch_result: Fetch,
        send_cancel: Option<Cancel>,
        policy: LongCallPolicy,
        client_timeout: Duration,
    ) -> Result<LongCallPollOutcome<T>, DriverError>
    where
        Fetch: FnMut(Uuid, Duration) -> FetchFuture,
        FetchFuture: Future<Output = Result<LongCallPollOutcome<T>, DriverError>>,
        Cancel: FnMut(Uuid) -> CancelFuture,
        CancelFuture: Future<Output = Result<(), DriverError>>,
    {
        poll_long_call(
            self.command_id,
            fetch_result,
            send_cancel,
            self.cancellation(),
            policy,
            client_timeout,
        )
        .await
    }
}

/// Poll one already-dispatched command until it completes, is cancelled, or the
/// policy's total budget is exhausted.
///
/// # Invariants
///
/// - Every `fetch_result(command_id, bounded_wait)` receives the same
///   `command_id` and a `bounded_wait` no greater than `policy.poll_wait`, which
///   validation keeps strictly below `client_timeout`.
/// - A transient `DriverError::RuntimeUnavailable` is retried only by
///   re-querying the same `command_id`, bounded by
///   `policy.max_reconnect_retries`. This function has no write callback and
///   never re-submits the original command.
/// - Targeted cancellation stops polling immediately, calls
///   `send_cancel(command_id)` at most once, and returns
///   [`LongCallPollOutcome::Cancelled`] with whether that callback succeeded.
///   It never emits a global stop.
/// - Exhausting `total_budget` (or the reconnect retry budget) returns
///   [`LongCallPollOutcome::Pending`] carrying the original `command_id`; it
///   never fabricates a failure that would overwrite the dispatched state.
/// - A `Pending` or `Cancelled` callback outcome naming a different
///   `command_id` is rejected as [`DriverError::Protocol`].
pub async fn poll_long_call<T, Fetch, FetchFuture, Cancel, CancelFuture>(
    command_id: Uuid,
    mut fetch_result: Fetch,
    mut send_cancel: Option<Cancel>,
    cancel: &LongCallCancel,
    policy: LongCallPolicy,
    client_timeout: Duration,
) -> Result<LongCallPollOutcome<T>, DriverError>
where
    Fetch: FnMut(Uuid, Duration) -> FetchFuture,
    FetchFuture: Future<Output = Result<LongCallPollOutcome<T>, DriverError>>,
    Cancel: FnMut(Uuid) -> CancelFuture,
    CancelFuture: Future<Output = Result<(), DriverError>>,
{
    policy.validate(client_timeout)?;
    let deadline = Instant::now().checked_add(policy.total_budget);
    let mut reconnect_retries: u32 = 0;
    let mut last_retry_after_ms: Option<u64> = None;

    loop {
        if cancel.is_cancelled() {
            let remote_cancel_sent = send_targeted_cancel(command_id, &mut send_cancel).await;
            return Ok(LongCallPollOutcome::Cancelled {
                command_id,
                remote_cancel_sent,
            });
        }

        let bounded_wait = match remaining_budget(deadline) {
            Some(remaining) if remaining.is_zero() => {
                return Ok(pending_outcome(command_id, &policy, last_retry_after_ms));
            }
            Some(remaining) => policy.poll_wait.min(remaining),
            None => policy.poll_wait,
        };

        let fetch_future = fetch_result(command_id, bounded_wait);
        tokio::pin!(fetch_future);
        let fetched = {
            let deadline_future = wait_until(deadline);
            tokio::pin!(deadline_future);
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    let remote_cancel_sent = send_targeted_cancel(command_id, &mut send_cancel).await;
                    return Ok(LongCallPollOutcome::Cancelled {
                        command_id,
                        remote_cancel_sent,
                    });
                }
                () = &mut deadline_future => {
                    return Ok(pending_outcome(command_id, &policy, last_retry_after_ms));
                }
                outcome = &mut fetch_future => outcome,
            }
        };

        let outcome = match fetched {
            Ok(outcome) => outcome,
            Err(DriverError::RuntimeUnavailable { .. }) => {
                if cancel.is_cancelled() {
                    let remote_cancel_sent = send_targeted_cancel(command_id, &mut send_cancel).await;
                    return Ok(LongCallPollOutcome::Cancelled {
                        command_id,
                        remote_cancel_sent,
                    });
                }
                if reconnect_retries >= policy.max_reconnect_retries {
                    return Ok(pending_outcome(command_id, &policy, last_retry_after_ms));
                }
                reconnect_retries = reconnect_retries.saturating_add(1);
                match wait_between_polls(command_id, policy.poll_interval, deadline, cancel, &mut send_cancel).await {
                    WaitOutcome::Ready => continue,
                    WaitOutcome::BudgetExpired => {
                        return Ok(pending_outcome(command_id, &policy, last_retry_after_ms));
                    }
                    WaitOutcome::Cancelled { remote_cancel_sent } => {
                        return Ok(LongCallPollOutcome::Cancelled {
                            command_id,
                            remote_cancel_sent,
                        });
                    }
                }
            }
            Err(error) => return Err(error),
        };

        match outcome {
            LongCallPollOutcome::Pending {
                command_id: returned_id,
                retry_after_ms,
            } => {
                ensure_same_command(command_id, returned_id)?;
                last_retry_after_ms = retry_after_ms;
                let delay = retry_delay(&policy, retry_after_ms);
                match wait_between_polls(command_id, delay, deadline, cancel, &mut send_cancel).await {
                    WaitOutcome::Ready => continue,
                    WaitOutcome::BudgetExpired => {
                        return Ok(pending_outcome(command_id, &policy, last_retry_after_ms));
                    }
                    WaitOutcome::Cancelled { remote_cancel_sent } => {
                        return Ok(LongCallPollOutcome::Cancelled {
                            command_id,
                            remote_cancel_sent,
                        });
                    }
                }
            }
            LongCallPollOutcome::Completed(value) => return Ok(LongCallPollOutcome::Completed(value)),
            LongCallPollOutcome::Cancelled {
                command_id: returned_id,
                remote_cancel_sent,
            } => {
                ensure_same_command(command_id, returned_id)?;
                return Ok(LongCallPollOutcome::Cancelled {
                    command_id,
                    remote_cancel_sent,
                });
            }
        }
    }
}

enum WaitOutcome {
    Ready,
    BudgetExpired,
    Cancelled { remote_cancel_sent: bool },
}

async fn send_targeted_cancel<Cancel, CancelFuture>(command_id: Uuid, send_cancel: &mut Option<Cancel>) -> bool
where
    Cancel: FnMut(Uuid) -> CancelFuture,
    CancelFuture: Future<Output = Result<(), DriverError>>,
{
    match send_cancel.as_mut() {
        Some(callback) => callback(command_id).await.is_ok(),
        None => false,
    }
}

async fn wait_between_polls<Cancel, CancelFuture>(
    command_id: Uuid,
    delay: Duration,
    deadline: Option<Instant>,
    cancel: &LongCallCancel,
    send_cancel: &mut Option<Cancel>,
) -> WaitOutcome
where
    Cancel: FnMut(Uuid) -> CancelFuture,
    CancelFuture: Future<Output = Result<(), DriverError>>,
{
    if cancel.is_cancelled() {
        let remote_cancel_sent = send_targeted_cancel(command_id, send_cancel).await;
        return WaitOutcome::Cancelled { remote_cancel_sent };
    }
    let sleep_for = match remaining_budget(deadline) {
        Some(remaining) if remaining.is_zero() => return WaitOutcome::BudgetExpired,
        Some(remaining) => delay.min(remaining),
        None => delay,
    };
    if sleep_for.is_zero() {
        tokio::task::yield_now().await;
        if cancel.is_cancelled() {
            let remote_cancel_sent = send_targeted_cancel(command_id, send_cancel).await;
            return WaitOutcome::Cancelled { remote_cancel_sent };
        }
        return WaitOutcome::Ready;
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let remote_cancel_sent = send_targeted_cancel(command_id, send_cancel).await;
            WaitOutcome::Cancelled { remote_cancel_sent }
        }
        () = tokio::time::sleep(sleep_for) => {
            if cancel.is_cancelled() {
                let remote_cancel_sent = send_targeted_cancel(command_id, send_cancel).await;
                WaitOutcome::Cancelled { remote_cancel_sent }
            } else {
                WaitOutcome::Ready
            }
        }
    }
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn remaining_budget(deadline: Option<Instant>) -> Option<Duration> {
    deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

fn retry_delay(policy: &LongCallPolicy, retry_after_ms: Option<u64>) -> Duration {
    match retry_after_ms {
        Some(ms) => policy
            .poll_interval
            .max(Duration::from_millis(ms))
            .min(policy.total_budget),
        None => policy.poll_interval,
    }
}

fn pending_outcome<T>(
    command_id: Uuid,
    policy: &LongCallPolicy,
    retry_after_ms: Option<u64>,
) -> LongCallPollOutcome<T> {
    LongCallPollOutcome::Pending {
        command_id,
        retry_after_ms: Some(retry_after_ms.unwrap_or_else(|| duration_millis(policy.poll_interval))),
    }
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn ensure_same_command(expected: Uuid, actual: Uuid) -> Result<(), DriverError> {
    if expected == actual {
        Ok(())
    } else {
        Err(DriverError::Protocol {
            reason: format!("long-call response command_id mismatch: expected {expected}, got {actual}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    type NoCancel = fn(Uuid) -> std::future::Ready<Result<(), DriverError>>;

    #[test]
    fn default_policy_is_transport_aligned() {
        assert_eq!(DEFAULT_POLL_SLICE_MS, 5_000);
        assert!((DEFAULT_POLL_SLICE_MS as u128) < IPC_CLIENT_TIMEOUT.as_millis());
        let policy = LongCallPolicy::default();
        assert_eq!(policy.total_budget, Duration::from_secs(120));
        assert_eq!(policy.poll_wait, Duration::from_secs(5));
        assert_eq!(policy.poll_interval, Duration::from_millis(150));
        assert_eq!(policy.max_reconnect_retries, 3);
        assert!(policy.validate(IPC_CLIENT_TIMEOUT).is_ok());
    }

    #[test]
    fn validate_rejects_poll_wait_not_strictly_shorter_than_client_timeout() {
        let default = LongCallPolicy::default();
        assert!(default.validate(Duration::from_secs(5)).is_err());
        assert!(default.validate(Duration::from_millis(4_999)).is_err());

        let equal = LongCallPolicy {
            poll_wait: Duration::from_secs(15),
            ..LongCallPolicy::default()
        };
        assert!(equal.validate(Duration::from_secs(15)).is_err());

        let longer = LongCallPolicy {
            poll_wait: Duration::from_millis(15_001),
            ..LongCallPolicy::default()
        };
        assert!(longer.validate(Duration::from_secs(15)).is_err());

        let shorter = LongCallPolicy {
            poll_wait: Duration::from_millis(14_999),
            ..LongCallPolicy::default()
        };
        assert!(shorter.validate(Duration::from_secs(15)).is_ok());
        assert!(shorter.validate(Duration::ZERO).is_err());
    }

    #[tokio::test]
    async fn already_cancelled_signal_skips_fetch_and_sends_cancel_once() {
        let command_id = Uuid::new_v4();
        let handle = LongCallHandle::new(command_id);
        handle.cancel();
        let fetch_calls = Arc::new(AtomicUsize::new(0));
        let fetch_calls_clone = Arc::clone(&fetch_calls);
        let cancel_calls = Arc::new(Mutex::new(Vec::new()));
        let cancel_calls_clone = Arc::clone(&cancel_calls);

        let outcome = poll_long_call(
            command_id,
            move |_id: Uuid, _wait: Duration| {
                fetch_calls_clone.fetch_add(1, Ordering::SeqCst);
                async { Ok(LongCallPollOutcome::<String>::Completed("never".to_owned())) }
            },
            Some(move |id: Uuid| {
                let calls = Arc::clone(&cancel_calls_clone);
                async move {
                    calls.lock().unwrap().push(id);
                    Ok(())
                }
            }),
            handle.cancellation(),
            LongCallPolicy::default(),
            IPC_CLIENT_TIMEOUT,
        )
        .await
        .unwrap();

        assert_eq!(
            outcome,
            LongCallPollOutcome::Cancelled {
                command_id,
                remote_cancel_sent: true
            }
        );
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 0);
        assert_eq!(*cancel_calls.lock().unwrap(), vec![command_id]);
    }

    #[tokio::test]
    async fn missing_cancel_callback_reports_remote_cancel_not_sent() {
        let command_id = Uuid::new_v4();
        let cancel = LongCallCancel::new();
        cancel.cancel();
        let outcome = poll_long_call(
            command_id,
            |_id: Uuid, _wait: Duration| async { Ok(LongCallPollOutcome::<String>::Completed("never".to_owned())) },
            None::<NoCancel>,
            &cancel,
            LongCallPolicy::default(),
            IPC_CLIENT_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            LongCallPollOutcome::Cancelled {
                command_id,
                remote_cancel_sent: false
            }
        );
    }

    #[tokio::test]
    async fn total_budget_interrupts_an_in_flight_fetch() {
        let command_id = Uuid::new_v4();
        let cancel = LongCallCancel::new();
        let policy = LongCallPolicy {
            total_budget: Duration::from_millis(25),
            poll_wait: Duration::from_millis(10),
            poll_interval: Duration::from_millis(5),
            max_reconnect_retries: 1,
        };
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            poll_long_call(
                command_id,
                |_id: Uuid, _wait: Duration| std::future::pending::<Result<LongCallPollOutcome<String>, DriverError>>(),
                None::<NoCancel>,
                &cancel,
                policy,
                IPC_CLIENT_TIMEOUT,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            outcome,
            LongCallPollOutcome::Pending { command_id: returned, .. } if returned == command_id
        ));
    }

    #[tokio::test]
    async fn non_transient_fetch_error_is_propagated() {
        let command_id = Uuid::new_v4();
        let cancel = LongCallCancel::new();
        let fetch_calls = Arc::new(AtomicUsize::new(0));
        let fetch_calls_clone = Arc::clone(&fetch_calls);
        let error = poll_long_call(
            command_id,
            move |_id: Uuid, _wait: Duration| {
                fetch_calls_clone.fetch_add(1, Ordering::SeqCst);
                async {
                    Err::<LongCallPollOutcome<String>, DriverError>(DriverError::Protocol {
                        reason: "malformed result".to_owned(),
                    })
                }
            },
            None::<NoCancel>,
            &cancel,
            LongCallPolicy::default(),
            IPC_CLIENT_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, DriverError::Protocol { .. }));
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn mismatched_response_command_id_is_rejected() {
        let command_id = Uuid::new_v4();
        let cancel = LongCallCancel::new();
        let error = poll_long_call(
            command_id,
            |_id: Uuid, _wait: Duration| async {
                Ok(LongCallPollOutcome::<String>::Pending {
                    command_id: Uuid::new_v4(),
                    retry_after_ms: None,
                })
            },
            None::<NoCancel>,
            &cancel,
            LongCallPolicy::default(),
            IPC_CLIENT_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, DriverError::Protocol { .. }));
    }

    #[test]
    fn handle_can_share_an_external_cancel_signal() {
        let command_id = Uuid::new_v4();
        let signal = Arc::new(LongCallCancel::new());
        let handle = LongCallHandle::with_cancel(command_id, Arc::clone(&signal));
        assert_eq!(handle.command_id(), command_id);
        assert!(!handle.is_cancelled());
        signal.cancel();
        assert!(handle.is_cancelled());
        assert!(handle.cancel_signal().is_cancelled());
        handle.cancel();
        assert!(signal.is_cancelled());
    }

    #[tokio::test]
    async fn handle_poll_wrapper_uses_handle_command_and_signal() {
        let command_id = Uuid::new_v4();
        let handle = LongCallHandle::new(command_id);
        let outcome = handle
            .poll(
                |requested_id: Uuid, bounded_wait: Duration| async move {
                    assert_eq!(requested_id, command_id);
                    assert!(bounded_wait < IPC_CLIENT_TIMEOUT);
                    Ok(LongCallPollOutcome::Completed(42_u32))
                },
                None::<NoCancel>,
                LongCallPolicy {
                    total_budget: Duration::from_secs(1),
                    poll_wait: Duration::from_millis(100),
                    poll_interval: Duration::from_millis(10),
                    max_reconnect_retries: 0,
                },
                IPC_CLIENT_TIMEOUT,
            )
            .await
            .unwrap();
        assert_eq!(outcome, LongCallPollOutcome::Completed(42));
    }
}
