//! The runtime events overlays draw, from the running service.

use std::time::Duration;

use kiki_dive_contract::{RuntimeEvent, RuntimeEventTopic};
use kiki_dive_runtime::daemon::ipc::LocalIpcClient;
use tokio::sync::mpsc;

use crate::host::DesktopApp;

const RETRY: Duration = Duration::from_secs(1);

/// Follows `topics` of every session for as long as the receiver is kept. Waits
/// for the service to start, and finds it again after a restart. The built-in
/// hints in `draws` are off for as long.
#[must_use]
pub fn follow_events(
    app: &DesktopApp,
    topics: Vec<RuntimeEventTopic>,
    draws: Vec<String>,
) -> mpsc::Receiver<RuntimeEvent> {
    let service = LocalIpcClient::new(app.ipc_endpoint.clone());
    let (tx, rx) = mpsc::channel(64);
    app.spawn(async move {
        loop {
            let subscribed = tokio::select! {
                () = tx.closed() => return,
                events = service.subscribe_events_drawing(String::new(), topics.clone(), draws.clone()) => events,
            };
            if let Ok(mut events) = subscribed {
                loop {
                    let event = tokio::select! {
                        () = tx.closed() => return,
                        event = events.recv() => event,
                    };
                    let Some(event) = event else { break };
                    if tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
            tokio::select! {
                () = tx.closed() => return,
                () = tokio::time::sleep(RETRY) => {}
            }
        }
    });
    rx
}
