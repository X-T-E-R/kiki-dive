//! Single-writer read-only [`RuntimeEventHub`] shared between Form B daemon
//! (`kiki-dive-runtime`) and the opt-in loopback console WebSocket (`apps/kiki-dive-cli`).
//!
//! Guarantees (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §3):
//! - Sequence numbering, per-session `user.message` window caching, and
//!   broadcast publication are serialized under one writer mutex so two threads
//!   can never publish out-of-order `seq` numbers or bind two bodies to one `seq`.
//! - Network writes (WS / IPC) happen strictly outside the mutex.
//! - Subscribers call [`RuntimeEventHub::subscribe_with_session_snapshot`] to
//!   subscribe FIRST and read the exact session watermark snapshot inside the
//!   same writer boundary, closing the subscribe/snapshot race window.
//! - On `RecvError::Lagged`, subscribers re-call the same snapshot boundary to
//!   recover the full visible window without replaying audio.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload, UserMessageWindow};
use tokio::sync::{broadcast, watch};

/// Default broadcast ring buffer size for read-only runtime event subscribers.
pub const DEFAULT_BUS_CAPACITY: usize = 512;

struct HubWriter {
    next_seq: u64,
    tx: broadcast::Sender<RuntimeEvent>,
    /// Latest sanitized full-window replacement frame per `session_id`.
    user_message_windows: BTreeMap<String, RuntimeEvent>,
    /// Monotonic daemon/relay connection epoch so daemon restarts reset stale
    /// watermarks and cached windows cleanly.
    remote_epoch: u64,
    remote_epoch_tx: watch::Sender<u64>,
}

/// Axum-free single-writer read-only runtime event hub.
#[derive(Clone)]
pub struct RuntimeEventHub {
    writer: Arc<Mutex<HubWriter>>,
    mask_sensitive_text: Arc<AtomicBool>,
}

impl RuntimeEventHub {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        let (remote_epoch_tx, _) = watch::channel(1_u64);
        Self {
            writer: Arc::new(Mutex::new(HubWriter {
                next_seq: 1,
                tx,
                user_message_windows: BTreeMap::new(),
                remote_epoch: 1,
                remote_epoch_tx,
            })),
            mask_sensitive_text: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Watch receiver notified whenever a downstream relay reconnects to a
    /// restarted daemon (`begin_remote_epoch`).
    pub fn subscribe_remote_epoch(&self) -> watch::Receiver<u64> {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_epoch_tx
            .subscribe()
    }

    /// Advance the remote relay epoch (e.g. when `console` reconnects to a
    /// freshly restarted daemon whose sequence starts back at 1). Clears stale
    /// cached remote `user.message` windows so old state never lingers.
    pub fn begin_remote_epoch(&self) -> u64 {
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        guard.remote_epoch = guard.remote_epoch.saturating_add(1);
        guard.user_message_windows.clear();
        let epoch = guard.remote_epoch;
        let _ = guard.remote_epoch_tx.send(epoch);
        epoch
    }

    pub fn set_mask_sensitive_text(&self, enabled: bool) {
        self.mask_sensitive_text.store(enabled, Ordering::Relaxed);
    }

    /// Subscribe to the live sanitized broadcast stream (without session snapshot).
    pub fn subscribe(&self) -> broadcast::Receiver<RuntimeEvent> {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx
            .subscribe()
    }

    /// Subscribe FIRST and capture the authoritative latest `user.message`
    /// full-window frame for `session_id` inside the same single-writer lock.
    ///
    /// If the session has not yet published a `user.message` frame, returns an
    /// initial empty-window replacement frame anchored at `seq = 0` (NOT the
    /// local public event `next_seq`), so local public events never raise the
    /// remote `user.message` watermark and drop daemon `seq = 1`.
    pub fn subscribe_with_session_snapshot(
        &self,
        session_id: &str,
    ) -> (broadcast::Receiver<RuntimeEvent>, RuntimeEvent) {
        let guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let rx = guard.tx.subscribe();
        let snapshot = guard
            .user_message_windows
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| RuntimeEvent {
                seq: 0,
                ts_ms: current_ts_ms(),
                session_id: session_id.to_owned(),
                monitor_id: None,
                payload: RuntimeEventPayload::UserMessage(UserMessageWindow::default()),
            });
        (rx, snapshot)
    }

    /// Subscribe FIRST and capture every currently cached per-session `user.message`
    /// window plus the authoritative `user.message` watermark `seq` inside the same
    /// single-writer lock. Used by the trusted local IPC-to-console relay.
    pub fn subscribe_all_with_snapshots(
        &self,
    ) -> (broadcast::Receiver<RuntimeEvent>, Vec<RuntimeEvent>, u64) {
        let guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let rx = guard.tx.subscribe();
        let watermark = guard
            .user_message_windows
            .values()
            .map(|e| e.seq)
            .max()
            .unwrap_or(0);
        let snapshots = guard.user_message_windows.values().cloned().collect();
        (rx, snapshots, watermark)
    }

    pub fn subscriber_count(&self) -> usize {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tx
            .receiver_count()
    }

    /// Read the latest cached sanitized `user.message` window for `session_id`.
    pub fn latest_user_message(&self, session_id: &str) -> Option<RuntimeEvent> {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .user_message_windows
            .get(session_id)
            .cloned()
    }

    /// Sanitize, atomically assign the next monotonic `seq`, update per-session
    /// cache (for `user.message`), and broadcast to all live subscribers.
    pub fn publish(
        &self,
        session_id: impl Into<String>,
        monitor_id: Option<String>,
        payload: RuntimeEventPayload,
    ) -> RuntimeEvent {
        let session_id = session_id.into();
        let mask = self.mask_sensitive_text.load(Ordering::Relaxed);
        let ts_ms = current_ts_ms();

        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let seq = guard.next_seq;
        guard.next_seq += 1;

        let event = RuntimeEvent {
            seq,
            ts_ms,
            session_id: session_id.clone(),
            monitor_id,
            payload,
        }
        .sanitized(mask);

        if matches!(event.payload, RuntimeEventPayload::UserMessage(_)) {
            guard
                .user_message_windows
                .insert(session_id, event.clone());
        }
        let _ = guard.tx.send(event.clone());
        event
    }

    /// Publish a full-window `user.message` replacement frame for `session_id`.
    pub fn publish_user_message_window(
        &self,
        session_id: impl Into<String>,
        window: UserMessageWindow,
    ) -> RuntimeEvent {
        self.publish(session_id, None, RuntimeEventPayload::UserMessage(window))
    }

    /// Forward an already-numbered event from the resident daemon stream into
    /// a downstream relay hub (e.g. `console`) WITHOUT re-numbering `event.seq`
    /// and WITHOUT letting local public `next_seq` collide with remote private
    /// `user.message` watermarks.
    pub fn forward_daemon_event(&self, event: RuntimeEvent) -> RuntimeEvent {
        let mask = self.mask_sensitive_text.load(Ordering::Relaxed);
        let sanitized = event.sanitized(mask);
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(sanitized.payload, RuntimeEventPayload::UserMessage(_)) {
            guard
                .user_message_windows
                .insert(sanitized.session_id.clone(), sanitized.clone());
        } else if sanitized.seq >= guard.next_seq {
            guard.next_seq = sanitized.seq.saturating_add(1);
        }
        let _ = guard.tx.send(sanitized.clone());
        sanitized
    }

    /// Publish an empty `user.message` window clearing the session view.
    pub fn clear_user_message_window(&self, session_id: impl Into<String>) -> RuntimeEvent {
        self.publish_user_message_window(session_id, UserMessageWindow::default())
    }
}

impl Default for RuntimeEventHub {
    fn default() -> Self {
        Self::new(DEFAULT_BUS_CAPACITY)
    }
}

fn current_ts_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiki_dive_contract::UserMessageItem;

    #[test]
    fn single_writer_guarantees_monotonic_seq_and_atomic_subscribe_snapshot() {
        let hub = RuntimeEventHub::new(16);

        // Empty initial snapshot at watermark seq 0.
        let (mut rx0, snap0) = hub.subscribe_with_session_snapshot("s1");
        assert_eq!(snap0.seq, 0);
        assert_eq!(
            snap0.payload,
            RuntimeEventPayload::UserMessage(UserMessageWindow { items: vec![] })
        );

        let e1 = hub.publish_user_message_window(
            "s1",
            UserMessageWindow {
                items: vec![UserMessageItem::Final {
                    id: "1".into(),
                    text: "done".into(),
                }],
            },
        );
        assert_eq!(e1.seq, 1);
        assert_eq!(rx0.try_recv().unwrap(), e1);

        // New subscriber captures e1 at seq 1 as initial snapshot and sees e2 at seq 2.
        let (mut rx1, snap1) = hub.subscribe_with_session_snapshot("s1");
        assert_eq!(snap1, e1);

        let e2 = hub.publish_user_message_window(
            "s1",
            UserMessageWindow {
                items: vec![
                    UserMessageItem::Final {
                        id: "1".into(),
                        text: "done".into(),
                    },
                    UserMessageItem::Alert {
                        id: "2".into(),
                        text: "warn".into(),
                    },
                ],
            },
        );
        assert_eq!(e2.seq, 2);
        assert_eq!(rx1.try_recv().unwrap(), e2);
    }

    #[test]
    fn lagged_subscriber_recovers_latest_window_without_missing_state() {
        let hub = RuntimeEventHub::new(16);
        let (mut slow_rx, _snap) = hub.subscribe_with_session_snapshot("s-lag");

        // Overflow ring buffer (> 16 events) and stop emitting.
        for i in 1..=25u64 {
            hub.publish_user_message_window(
                "s-lag",
                UserMessageWindow {
                    items: vec![UserMessageItem::Final {
                        id: i.to_string(),
                        text: format!("msg-{i}"),
                    }],
                },
            );
        }

        // Slow subscriber hits Lagged, re-subscribes with snapshot, and gets final window #25.
        assert!(matches!(
            slow_rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let (_fresh_rx, resync) = hub.subscribe_with_session_snapshot("s-lag");
        assert_eq!(resync.seq, 25);
        match resync.payload {
            RuntimeEventPayload::UserMessage(w) => {
                assert_eq!(w.items.len(), 1);
                assert_eq!(w.items[0].id(), "25");
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn event_bus_defaults_to_verbatim_diagnostics_without_truncation_or_masking() {
        let hub = RuntimeEventHub::new(16);
        let (mut rx, _) = hub.subscribe_with_session_snapshot("s-raw");
        let long_error = format!(
            "错误路径 C:\\用户\\项目\\日志.txt URL=https://example.test/api?token=abc123&code=654321 {}",
            "长诊断详情".repeat(120)
        );
        assert!(long_error.chars().count() > 500);

        let text_ev = hub.publish(
            "s-raw",
            None,
            RuntimeEventPayload::Text {
                preview: Some(long_error.clone()),
                char_count: long_error.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("微信".into()),
            },
        );
        let browser_ev = hub.publish(
            "s-raw",
            None,
            RuntimeEventPayload::BrowserStep {
                op: "goto".into(),
                summary: format!("打开 {long_error}"),
            },
        );
        let msg_ev = hub.publish_user_message_window(
            "s-raw",
            UserMessageWindow {
                items: vec![UserMessageItem::Alert {
                    id: "99".into(),
                    text: long_error.clone(),
                }],
            },
        );

        assert_eq!(rx.try_recv().unwrap(), text_ev);
        assert_eq!(rx.try_recv().unwrap(), browser_ev);
        assert_eq!(rx.try_recv().unwrap(), msg_ev);

        match text_ev.payload {
            RuntimeEventPayload::Text {
                preview, masked, ..
            } => {
                assert!(!masked);
                assert_eq!(preview.as_deref(), Some(long_error.as_str()));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        match browser_ev.payload {
            RuntimeEventPayload::BrowserStep { summary, .. } => {
                assert_eq!(summary, format!("打开 {long_error}"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
        match msg_ev.payload {
            RuntimeEventPayload::UserMessage(w) => {
                assert_eq!(
                    w.items,
                    vec![UserMessageItem::Alert {
                        id: "99".into(),
                        text: long_error,
                    }]
                );
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }

    #[test]
    fn event_bus_honors_user_mask_sensitive_text_toggle_for_text_only() {
        let hub = RuntimeEventHub::new(16);
        let mut rx = hub.subscribe();
        let text = "普通输入 123456 中文";

        // 1) Default (false): ordinary text visible, password field hidden.
        hub.publish(
            "s-mask",
            None,
            RuntimeEventPayload::Text {
                preview: Some(text.into()),
                char_count: text.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("记事本".into()),
            },
        );
        hub.publish(
            "s-mask",
            None,
            RuntimeEventPayload::Text {
                preview: Some("secret-pw".into()),
                char_count: 9,
                masked: true,
                anchor_norm: None,
                app_name: Some("登录".into()),
            },
        );

        let ev_off_ordinary = rx.try_recv().unwrap();
        let ev_off_pw = rx.try_recv().unwrap();
        assert_eq!(
            ev_off_ordinary.payload,
            RuntimeEventPayload::Text {
                preview: Some(text.into()),
                char_count: text.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("记事本".into()),
            }
        );
        assert_eq!(
            ev_off_pw.payload,
            RuntimeEventPayload::Text {
                preview: None,
                char_count: 9,
                masked: true,
                anchor_norm: None,
                app_name: Some("登录".into()),
            }
        );

        // 2) Enabled (true): same ordinary text hidden on display projection,
        // password field still hidden, browser diagnostics untouched.
        hub.set_mask_sensitive_text(true);
        hub.publish(
            "s-mask",
            None,
            RuntimeEventPayload::Text {
                preview: Some(text.into()),
                char_count: text.chars().count(),
                masked: false,
                anchor_norm: None,
                app_name: Some("记事本".into()),
            },
        );
        hub.publish(
            "s-mask",
            None,
            RuntimeEventPayload::Text {
                preview: Some("secret-pw".into()),
                char_count: 9,
                masked: true,
                anchor_norm: None,
                app_name: Some("登录".into()),
            },
        );
        hub.publish(
            "s-mask",
            None,
            RuntimeEventPayload::BrowserStep {
                op: "goto".into(),
                summary: "https://example.test/path?q=中文".into(),
            },
        );

        let ev_on_ordinary = rx.try_recv().unwrap();
        let ev_on_pw = rx.try_recv().unwrap();
        let ev_on_browser = rx.try_recv().unwrap();
        assert_eq!(
            ev_on_ordinary.payload,
            RuntimeEventPayload::Text {
                preview: None,
                char_count: text.chars().count(),
                masked: true,
                anchor_norm: None,
                app_name: Some("记事本".into()),
            }
        );
        assert_eq!(
            ev_on_pw.payload,
            RuntimeEventPayload::Text {
                preview: None,
                char_count: 9,
                masked: true,
                anchor_norm: None,
                app_name: Some("登录".into()),
            }
        );
        assert_eq!(
            ev_on_browser.payload,
            RuntimeEventPayload::BrowserStep {
                op: "goto".into(),
                summary: "https://example.test/path?q=中文".into(),
            }
        );
    }
}
