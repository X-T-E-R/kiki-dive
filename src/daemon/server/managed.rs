use super::*;
use std::time::Duration;

#[derive(Debug, Default)]
pub(super) struct Activity {
    count: usize,
    attached: bool,
}

/// One live IPC request/stream or background turn. Dropping the connection (even
/// on abnormal EOF) releases its lease; no client is granted shutdown authority.
pub(crate) struct Lease(watch::Sender<Activity>);

impl Drop for Lease {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.count -= 1);
    }
}

impl DaemonServer {
    pub fn enable_managed_lifetime(&self, grace: Duration) {
        self.0.managed.set((watch::Sender::new(Activity::default()), grace)).expect("daemon lifecycle already set");
    }

    pub(crate) fn start_managed_watchdog(&self) {
        let Some((tx, grace)) = self.0.managed.get() else { return };
        let mut changes = tx.subscribe();
        let grace = *grace;
        let server = self.clone();
        let cancel = self.cancellation_token();
        tokio::spawn(async move {
            // A cold launcher probes status before it can pin its first lease.
            // Give it one handshake window even when EOF means immediate exit.
            let mut timeout = grace.max(crate::daemon::ipc::IPC_CLIENT_TIMEOUT);
            let mut idle = true;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = changes.changed() => {
                        let state = changes.borrow_and_update();
                        idle = state.count == 0;
                        if state.attached {
                            timeout = grace;
                        }
                        continue;
                    }
                    _ = tokio::time::sleep(timeout), if idle => {}
                }
                let job = server.0.job.lock().await;
                let ops = server.0.operators.lock().await;
                if job.is_some() || !ops.active.is_empty() || !ops.launching.is_empty()
                    || server.0.recording.as_ref().is_some_and(|r| r.status().is_active())
                {
                    continue;
                }
                // Keep the watch read lock until cancellation: a new attachment
                // either resets the grace period or observes a closed instance.
                let state = changes.borrow();
                if state.count == 0 && !state.has_changed() {
                    cancel.cancel();
                    break;
                }
            }
        });
    }

    pub(crate) fn keep_alive(&self) -> io::Result<Option<Lease>> {
        self.acquire_activity(false)
    }

    pub(crate) fn attach_client(&self) -> io::Result<Option<Lease>> {
        self.acquire_activity(true)
    }

    fn acquire_activity(&self, attached: bool) -> io::Result<Option<Lease>> {
        let Some((tx, _)) = self.0.managed.get() else { return Ok(None) };
        if !tx.send_if_modified(|state| {
            if self.0.cancel.is_cancelled() {
                return false;
            }
            state.count += 1;
            state.attached |= attached;
            true
        }) {
            return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "daemon stopping"));
        }
        Ok(Some(Lease(tx.clone())))
    }
}
