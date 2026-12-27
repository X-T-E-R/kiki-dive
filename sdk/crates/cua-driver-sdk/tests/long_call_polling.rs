// Integration tests for bounded long-call polling and targeted cancellation.
// These tests drive the public Rust SDK API with read-only query and targeted
// cancel callbacks; they deliberately send no `ego.v1` IPC frames because the
// wire contract is not frozen yet.
#![allow(clippy::unwrap_used, clippy::clone_on_ref_ptr)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_driver_sdk::{
    DEFAULT_POLL_SLICE_MS, DriverError, IPC_CLIENT_TIMEOUT, LongCallHandle, LongCallPolicy, LongCallPollOutcome,
    poll_long_call,
};
use tokio::sync::oneshot;
use uuid::Uuid;

type NoCancel = fn(Uuid) -> std::future::Ready<Result<(), DriverError>>;

#[tokio::test]
async fn poll_wait_must_be_strictly_shorter_than_client_timeout() {
    assert!((DEFAULT_POLL_SLICE_MS as u128) < IPC_CLIENT_TIMEOUT.as_millis());
    assert!(LongCallPolicy::default().validate(IPC_CLIENT_TIMEOUT).is_ok());

    let equal = LongCallPolicy {
        poll_wait: IPC_CLIENT_TIMEOUT,
        ..LongCallPolicy::default()
    };
    let error = equal.validate(IPC_CLIENT_TIMEOUT).unwrap_err();
    assert!(matches!(error, DriverError::Configuration { .. }));

    let longer = LongCallPolicy {
        poll_wait: IPC_CLIENT_TIMEOUT + Duration::from_millis(1),
        ..LongCallPolicy::default()
    };
    assert!(matches!(
        longer.validate(IPC_CLIENT_TIMEOUT),
        Err(DriverError::Configuration { .. })
    ));

    let shorter = LongCallPolicy {
        poll_wait: IPC_CLIENT_TIMEOUT - Duration::from_millis(1),
        ..LongCallPolicy::default()
    };
    assert!(shorter.validate(IPC_CLIENT_TIMEOUT).is_ok());
    assert!(
        LongCallPolicy::default()
            .validate(Duration::from_millis(4_999))
            .is_err()
    );

    // poll_long_call re-validates before issuing any query.
    let command_id = Uuid::new_v4();
    let handle = LongCallHandle::new(command_id);
    let fetch_calls = Arc::new(AtomicUsize::new(0));
    let fetch_calls_clone = Arc::clone(&fetch_calls);
    let result = poll_long_call(
        command_id,
        move |_id: Uuid, _wait: Duration| {
            fetch_calls_clone.fetch_add(1, Ordering::SeqCst);
            async { Ok(LongCallPollOutcome::<String>::Completed("never".to_owned())) }
        },
        None::<NoCancel>,
        handle.cancellation(),
        equal,
        IPC_CLIENT_TIMEOUT,
    )
    .await;
    assert!(matches!(result, Err(DriverError::Configuration { .. })));
    assert_eq!(fetch_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pending_then_completed_polls_same_command_id_and_returns_result() {
    let command_id = Uuid::new_v4();
    let handle = LongCallHandle::new(command_id);
    let policy = LongCallPolicy {
        total_budget: Duration::from_secs(5),
        poll_wait: Duration::from_millis(500),
        poll_interval: Duration::from_millis(5),
        max_reconnect_retries: 1,
    };
    let seen = Arc::new(Mutex::new(Vec::<(Uuid, Duration)>::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen);
    let attempts_clone = Arc::clone(&attempts);

    let fetch = move |requested_id: Uuid, bounded_wait: Duration| {
        let seen = Arc::clone(&seen_clone);
        let attempts = Arc::clone(&attempts_clone);
        async move {
            seen.lock().unwrap().push((requested_id, bounded_wait));
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => Ok(LongCallPollOutcome::Pending {
                    command_id: requested_id,
                    retry_after_ms: None,
                }),
                _ => Ok(LongCallPollOutcome::Completed("long-call-result".to_owned())),
            }
        }
    };
    let cancel_calls = Arc::new(Mutex::new(Vec::<Uuid>::new()));
    let cancel_calls_clone = Arc::clone(&cancel_calls);
    let send_cancel = move |id: Uuid| {
        let calls = Arc::clone(&cancel_calls_clone);
        async move {
            calls.lock().unwrap().push(id);
            Ok(())
        }
    };

    let outcome = poll_long_call(
        command_id,
        fetch,
        Some(send_cancel),
        handle.cancellation(),
        policy,
        IPC_CLIENT_TIMEOUT,
    )
    .await
    .unwrap();

    assert!(matches!(
        outcome,
        LongCallPollOutcome::Completed(value) if value == "long-call-result"
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    for (requested_id, bounded_wait) in recorded.iter() {
        assert_eq!(*requested_id, command_id);
        assert_eq!(*bounded_wait, policy.poll_wait);
        assert!(*bounded_wait < IPC_CLIENT_TIMEOUT);
    }
    assert!(cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn transient_disconnect_only_requeries_the_same_command_id() {
    let command_id = Uuid::new_v4();
    let handle = LongCallHandle::new(command_id);
    let policy = LongCallPolicy {
        total_budget: Duration::from_secs(5),
        poll_wait: Duration::from_millis(250),
        poll_interval: Duration::from_millis(5),
        max_reconnect_retries: 2,
    };
    let queries = Arc::new(Mutex::new(Vec::<(Uuid, Duration)>::new()));
    let queries_clone = Arc::clone(&queries);
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);

    let fetch = move |requested_id: Uuid, bounded_wait: Duration| {
        let queries = Arc::clone(&queries_clone);
        let attempts = Arc::clone(&attempts_clone);
        async move {
            queries.lock().unwrap().push((requested_id, bounded_wait));
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(DriverError::RuntimeUnavailable {
                    endpoint: "\\\\.\\pipe\\cua-wu12-long-call-stub".to_owned(),
                    reason: "simulated transient disconnect".to_owned(),
                }),
                1 => Ok(LongCallPollOutcome::Pending {
                    command_id: requested_id,
                    retry_after_ms: None,
                }),
                _ => Ok(LongCallPollOutcome::Completed("recovered-after-reconnect".to_owned())),
            }
        }
    };
    let cancel_calls = Arc::new(Mutex::new(Vec::<Uuid>::new()));
    let cancel_calls_clone = Arc::clone(&cancel_calls);
    let send_cancel = move |id: Uuid| {
        let calls = Arc::clone(&cancel_calls_clone);
        async move {
            calls.lock().unwrap().push(id);
            Ok(())
        }
    };

    let outcome = poll_long_call(
        command_id,
        fetch,
        Some(send_cancel),
        handle.cancellation(),
        policy,
        IPC_CLIENT_TIMEOUT,
    )
    .await
    .unwrap();

    assert!(matches!(
        outcome,
        LongCallPollOutcome::Completed(value) if value == "recovered-after-reconnect"
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    let recorded = queries.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    for (queried_id, bounded_wait) in recorded.iter() {
        assert_eq!(*queried_id, command_id);
        assert_eq!(*bounded_wait, policy.poll_wait);
    }
    // Only the read-only query was ever repeated; no re-submit and no cancel.
    assert!(cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reconnect_retry_exhaustion_returns_pending_with_the_same_command_id() {
    let command_id = Uuid::new_v4();
    let handle = LongCallHandle::new(command_id);
    let policy = LongCallPolicy {
        total_budget: Duration::from_secs(5),
        poll_wait: Duration::from_millis(100),
        poll_interval: Duration::from_millis(5),
        max_reconnect_retries: 2,
    };
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_clone = Arc::clone(&attempts);
    let fetch = move |_requested_id: Uuid, _bounded_wait: Duration| {
        attempts_clone.fetch_add(1, Ordering::SeqCst);
        async {
            Err::<LongCallPollOutcome<String>, DriverError>(DriverError::RuntimeUnavailable {
                endpoint: "\\\\.\\pipe\\cua-wu12-long-call-stub".to_owned(),
                reason: "still offline".to_owned(),
            })
        }
    };

    let outcome = poll_long_call(
        command_id,
        fetch,
        None::<NoCancel>,
        handle.cancellation(),
        policy,
        IPC_CLIENT_TIMEOUT,
    )
    .await
    .unwrap();

    assert!(matches!(
        outcome,
        LongCallPollOutcome::Pending { command_id: returned, .. } if returned == command_id
    ));
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn targeted_cancel_stops_immediately_and_does_not_affect_a_sibling_poll() {
    let target_id = Uuid::new_v4();
    let sibling_id = Uuid::new_v4();
    let target_handle = LongCallHandle::new(target_id);
    let sibling_handle = LongCallHandle::new(sibling_id);

    // The target would otherwise sleep far beyond the test timeout, proving
    // cancellation interrupts the poll interval immediately.
    let target_policy = LongCallPolicy {
        total_budget: Duration::from_secs(120),
        poll_wait: Duration::from_secs(5),
        poll_interval: Duration::from_secs(30),
        max_reconnect_retries: 1,
    };
    let sibling_policy = LongCallPolicy {
        total_budget: Duration::from_secs(5),
        poll_wait: Duration::from_millis(500),
        poll_interval: Duration::from_millis(30),
        max_reconnect_retries: 0,
    };

    let target_fetches = Arc::new(AtomicUsize::new(0));
    let target_fetches_clone = Arc::clone(&target_fetches);
    let (started_tx, started_rx) = oneshot::channel::<()>();
    let mut started_tx = Some(started_tx);
    let target_fetch = move |requested_id: Uuid, _bounded_wait: Duration| {
        target_fetches_clone.fetch_add(1, Ordering::SeqCst);
        if let Some(sender) = started_tx.take() {
            let _ = sender.send(());
        }
        async move {
            Ok(LongCallPollOutcome::<String>::Pending {
                command_id: requested_id,
                retry_after_ms: None,
            })
        }
    };

    let sibling_fetches = Arc::new(AtomicUsize::new(0));
    let sibling_fetches_clone = Arc::clone(&sibling_fetches);
    let sibling_attempts = Arc::new(AtomicUsize::new(0));
    let sibling_attempts_clone = Arc::clone(&sibling_attempts);
    let sibling_fetch = move |requested_id: Uuid, _bounded_wait: Duration| {
        let fetches = Arc::clone(&sibling_fetches_clone);
        let attempts = Arc::clone(&sibling_attempts_clone);
        async move {
            fetches.fetch_add(1, Ordering::SeqCst);
            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                Ok(LongCallPollOutcome::Pending {
                    command_id: requested_id,
                    retry_after_ms: None,
                })
            } else {
                Ok(LongCallPollOutcome::Completed("sibling-ok".to_owned()))
            }
        }
    };

    let target_cancel_calls = Arc::new(Mutex::new(Vec::<Uuid>::new()));
    let target_cancel_calls_clone = Arc::clone(&target_cancel_calls);
    let target_send_cancel = move |id: Uuid| {
        let calls = Arc::clone(&target_cancel_calls_clone);
        async move {
            calls.lock().unwrap().push(id);
            Ok(())
        }
    };
    let sibling_cancel_calls = Arc::new(Mutex::new(Vec::<Uuid>::new()));
    let sibling_cancel_calls_clone = Arc::clone(&sibling_cancel_calls);
    let sibling_send_cancel = move |id: Uuid| {
        let calls = Arc::clone(&sibling_cancel_calls_clone);
        async move {
            calls.lock().unwrap().push(id);
            Ok(())
        }
    };

    let target_handle_for_task = target_handle.clone();
    let target_task = tokio::spawn(async move {
        poll_long_call(
            target_handle_for_task.command_id(),
            target_fetch,
            Some(target_send_cancel),
            target_handle_for_task.cancellation(),
            target_policy,
            IPC_CLIENT_TIMEOUT,
        )
        .await
    });
    let sibling_task = tokio::spawn(async move {
        poll_long_call(
            sibling_handle.command_id(),
            sibling_fetch,
            Some(sibling_send_cancel),
            sibling_handle.cancellation(),
            sibling_policy,
            IPC_CLIENT_TIMEOUT,
        )
        .await
    });

    tokio::time::timeout(Duration::from_secs(1), started_rx)
        .await
        .unwrap()
        .unwrap();
    let cancel_started = tokio::time::Instant::now();
    target_handle.cancel();
    let target_outcome = tokio::time::timeout(Duration::from_secs(1), target_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(cancel_started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        target_outcome,
        LongCallPollOutcome::Cancelled {
            command_id: target_id,
            remote_cancel_sent: true,
        }
    );
    assert_eq!(target_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(*target_cancel_calls.lock().unwrap(), vec![target_id]);

    let sibling_outcome = tokio::time::timeout(Duration::from_secs(2), sibling_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(sibling_outcome, LongCallPollOutcome::Completed("sibling-ok".to_owned()));
    assert_eq!(sibling_fetches.load(Ordering::SeqCst), 3);
    assert!(sibling_cancel_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn exhausted_total_budget_returns_pending_with_command_id() {
    let command_id = Uuid::new_v4();
    let handle = LongCallHandle::new(command_id);
    let policy = LongCallPolicy {
        total_budget: Duration::from_millis(40),
        poll_wait: Duration::from_millis(5),
        poll_interval: Duration::from_millis(10),
        max_reconnect_retries: 0,
    };
    let fetches = Arc::new(AtomicUsize::new(0));
    let fetches_clone = Arc::clone(&fetches);
    let fetch = move |requested_id: Uuid, _bounded_wait: Duration| {
        let fetches = Arc::clone(&fetches_clone);
        async move {
            fetches.fetch_add(1, Ordering::SeqCst);
            Ok(LongCallPollOutcome::<String>::Pending {
                command_id: requested_id,
                retry_after_ms: Some(7),
            })
        }
    };
    let cancel_calls = Arc::new(Mutex::new(Vec::<Uuid>::new()));
    let cancel_calls_clone = Arc::clone(&cancel_calls);
    let send_cancel = move |id: Uuid| {
        let calls = Arc::clone(&cancel_calls_clone);
        async move {
            calls.lock().unwrap().push(id);
            Ok(())
        }
    };

    let outcome = tokio::time::timeout(
        Duration::from_secs(1),
        poll_long_call(
            command_id,
            fetch,
            Some(send_cancel),
            handle.cancellation(),
            policy,
            IPC_CLIENT_TIMEOUT,
        ),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(
        outcome,
        LongCallPollOutcome::Pending {
            command_id,
            retry_after_ms: Some(7),
        }
    );
    assert!(fetches.load(Ordering::SeqCst) >= 1);
    assert!(cancel_calls.lock().unwrap().is_empty());
}
