//! Read-only loopback WebSocket runtime event bus (`/v1/events/runtime`).
//!
//! Uses the single-writer [`kiki_dive_runtime::delivery::RuntimeEventHub`] so `seq`
//! numbering, per-session `user.message` full-window caching, and broadcast
//! publication are strictly serialized while network sends happen outside the lock.
//!
//! Security guarantees (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md` §3):
//! - Strictly read-only: any client text/binary write frame is ignored.
//! - Private topic isolation: unauthenticated subscriptions, missing `topics`,
//!   and all-invalid `topics` filters NEVER receive `user.message`.
//! - Explicit `topics=...user.message...` requires a short-lived host-issued
//!   [`VerifiedReadOnlySession`] grant; revocation immediately emits an empty
//!   window clear frame and closes the socket.
//! - Artifacts are projected title-only; bodies never enter the WS stream.

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use axum::{
    Extension,
    extract::{
        Query, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
};
use kiki_dive_contract::{RuntimeEvent, RuntimeEventPayload, RuntimeEventTopic, UserMessageWindow};
pub use kiki_dive_runtime::delivery::{DEFAULT_BUS_CAPACITY, RuntimeEventHub};
use serde::Deserialize;
use tokio::sync::broadcast;

use super::auth::{ReadOnlySessionAuth, VerifiedReadOnlySession};

#[derive(Debug, Default, Deserialize)]
pub struct RuntimeWsQuery {
    /// Optional comma-separated topic allowlist (e.g. `hotkey,text,user.message`).
    #[serde(default)]
    pub topics: Option<String>,
    /// Optional client-declared pointer.move throttle cap in Hz (`1..=240`).
    #[serde(default)]
    pub max_fps: Option<u16>,
    /// Optional short-lived read-only session token (never the mutating console control token).
    #[serde(default)]
    pub session_token: Option<String>,
}

/// Parsed topic filter distinguishing omitted `topics` from an all-invalid filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopicFilter {
    /// `topics` omitted or blank: permits all **public** topics only (NEVER private topics).
    AllPublicOnly,
    /// `topics` explicitly supplied: strictly matches only the parsed set.
    /// An all-invalid `topics` query yields an empty set (delivers nothing!).
    Explicit(BTreeSet<RuntimeEventTopic>),
}

impl TopicFilter {
    pub fn allows_public(&self, topic: RuntimeEventTopic) -> bool {
        if topic.is_private() {
            return false;
        }
        match self {
            Self::AllPublicOnly => true,
            Self::Explicit(set) => set.contains(&topic),
        }
    }

    pub fn requests_user_message(&self) -> bool {
        match self {
            Self::AllPublicOnly => false,
            Self::Explicit(set) => set.contains(&RuntimeEventTopic::UserMessage),
        }
    }
}

impl RuntimeWsQuery {
    pub fn parsed_topics(&self) -> TopicFilter {
        let Some(raw) = self.topics.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return TopicFilter::AllPublicOnly;
        };
        let parsed: BTreeSet<RuntimeEventTopic> = raw
            .split(',')
            .filter_map(RuntimeEventTopic::parse)
            .collect();
        TopicFilter::Explicit(parsed)
    }

    fn pointer_min_interval(&self) -> Option<Duration> {
        let fps = self.max_fps?.clamp(1, 240);
        Some(Duration::from_secs_f64(1.0 / f64::from(fps)))
    }
}

/// Axum WebSocket upgrade handler for `GET /v1/events/runtime`.
pub async fn runtime_events_ws(
    ws: WebSocketUpgrade,
    Query(query): Query<RuntimeWsQuery>,
    verified: Option<Extension<VerifiedReadOnlySession>>,
    State((hub, readonly_sessions)): State<(RuntimeEventHub, ReadOnlySessionAuth)>,
) -> impl IntoResponse {
    let filter = query.parsed_topics();
    let grant = verified.map(|Extension(g)| g);

    // Belt-and-suspenders check even if called outside middleware:
    if filter.requests_user_message() && grant.is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    ws.on_upgrade(move |socket| {
        serve_readonly_socket(socket, hub, readonly_sessions, query, filter, grant)
    })
    .into_response()
}

async fn serve_readonly_socket(
    mut socket: WebSocket,
    hub: RuntimeEventHub,
    readonly_sessions: ReadOnlySessionAuth,
    query: RuntimeWsQuery,
    topic_filter: TopicFilter,
    grant: Option<VerifiedReadOnlySession>,
) {
    let pointer_min_interval = query.pointer_min_interval();
    let mut last_pointer_emit: Option<Instant> = None;
    let mut revoke_rx = readonly_sessions.subscribe_revocations();
    let mut remote_epoch_rx = hub.subscribe_remote_epoch();

    // Only when explicitly requested AND backed by a verified short-lived session
    // grant may this socket subscribe to `user.message`.
    let authorized_session_id = if topic_filter.requests_user_message() {
        grant.map(|g| g.session_id)
    } else {
        None
    };

    let (mut rx, mut user_msg_watermark) = if let Some(ref sid) = authorized_session_id {
        // Atomic single-writer subscribe-then-snapshot!
        let (rx, snapshot) = hub.subscribe_with_session_snapshot(sid);
        let wm = snapshot.seq;
        if let Ok(text) = serde_json::to_string(&snapshot) {
            if socket.send(Message::Text(text.into())).await.is_err() {
                return;
            }
        }
        (rx, wm)
    } else {
        (hub.subscribe(), 0)
    };

    loop {
        tokio::select! {
            biased;
            revoked = revoke_rx.recv() => {
                if let Ok(revoked_sid) = revoked {
                    if authorized_session_id.as_deref() == Some(revoked_sid.as_str()) {
                        let clear_frame = RuntimeEvent {
                            seq: user_msg_watermark.saturating_add(1),
                            ts_ms: 0,
                            session_id: revoked_sid,
                            monitor_id: None,
                            payload: RuntimeEventPayload::UserMessage(UserMessageWindow::default()),
                        };
                        if let Ok(text) = serde_json::to_string(&clear_frame) {
                            let _ = socket.send(Message::Text(text.into())).await;
                        }
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code: 4001,
                                reason: "session_revoked".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
            epoch_changed = remote_epoch_rx.changed() => {
                if epoch_changed.is_ok() {
                    // Daemon restarted / reconnected on a new sequence domain:
                    // reset remote `user.message` watermark and resync immediately.
                    if let Some(ref sid) = authorized_session_id {
                        let (fresh_rx, snapshot) = hub.subscribe_with_session_snapshot(sid);
                        rx = fresh_rx;
                        user_msg_watermark = snapshot.seq;
                        if let Ok(text) = serde_json::to_string(&snapshot) {
                            if socket.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                    } else {
                        user_msg_watermark = 0;
                    }
                }
            }
            recv = rx.recv() => {
                match recv {
                    Ok(event) => {
                        if event.topic() == RuntimeEventTopic::UserMessage {
                            let Some(ref sid) = authorized_session_id else {
                                continue;
                            };
                            if event.session_id != *sid || event.seq <= user_msg_watermark {
                                continue;
                            }
                            user_msg_watermark = event.seq;
                        } else if !topic_filter.allows_public(event.topic()) {
                            continue;
                        }

                        if event.topic() == RuntimeEventTopic::PointerMove
                            && let Some(min_gap) = pointer_min_interval
                        {
                            let now = Instant::now();
                            if last_pointer_emit.is_some_and(|prev| now.duration_since(prev) < min_gap) {
                                continue;
                            }
                            last_pointer_emit = Some(now);
                        }
                        let Ok(text) = serde_json::to_string(&event) else {
                            continue;
                        };
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Resync via single-writer subscribe-then-snapshot so slow subscribers
                        // always converge to the final full visible window even if emissions stop!
                        if let Some(ref sid) = authorized_session_id {
                            let (fresh_rx, snapshot) = hub.subscribe_with_session_snapshot(sid);
                            rx = fresh_rx;
                            user_msg_watermark = snapshot.seq;
                            if let Ok(text) = serde_json::to_string(&snapshot) {
                                if socket.send(Message::Text(text.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    // Strictly read-only bus: ignore any client text/binary write payloads.
                    Some(Ok(Message::Text(_))) | Some(Ok(Message::Binary(_))) | Some(Ok(Message::Pong(_))) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::{ConsoleConfig, ConsoleState, start_console_if_enabled};
    use divekit_contract::{MouseButton, NormPoint, PointerButtonPhase};
    use kiki_dive_contract::UserMessageItem;
    use futures::StreamExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[test]
    fn hub_sanitizes_before_broadcast_and_increments_seq() {
        let hub = RuntimeEventHub::default();
        let mut rx = hub.subscribe();

        let published = hub.publish(
            "sess_test",
            Some("local:monitor-0".into()),
            RuntimeEventPayload::Text {
                preview: Some("Bearer super-secret-token-xyz".into()),
                char_count: 29,
                masked: false,
                anchor_norm: None,
                app_name: None,
            },
        );
        assert_eq!(published.seq, 1);

        let received = rx.try_recv().expect("event received");
        assert_eq!(received.seq, 1);
        match received.payload {
            RuntimeEventPayload::Text {
                preview, masked, ..
            } => {
                assert!(masked);
                assert!(preview.is_none());
            }
            other => panic!("unexpected payload: {other:?}"),
        }

        let click = hub.publish(
            "sess_test",
            None,
            RuntimeEventPayload::PointerButton {
                point: NormPoint { x: 0.5, y: 0.5 },
                button: MouseButton::Left,
                phase: PointerButtonPhase::Click,
                count: 1,
            },
        );
        assert_eq!(click.seq, 2);
    }

    #[test]
    fn ws_query_parses_topic_filter_and_never_turns_all_invalid_into_unrestricted() {
        let q = RuntimeWsQuery {
            topics: Some("hotkey, text, invalid.topic".into()),
            max_fps: Some(60),
            session_token: None,
        };
        let filter = q.parsed_topics();
        assert!(filter.allows_public(RuntimeEventTopic::Hotkey));
        assert!(filter.allows_public(RuntimeEventTopic::Text));
        assert!(!filter.allows_public(RuntimeEventTopic::UserMessage));
        assert!(!filter.requests_user_message());
        assert!(q.pointer_min_interval().is_some());

        // All-invalid filter yields empty set -> allows NOTHING!
        let all_invalid = RuntimeWsQuery {
            topics: Some("not.a.topic, fake.topic".into()),
            max_fps: None,
            session_token: None,
        };
        let invalid_filter = all_invalid.parsed_topics();
        assert!(!invalid_filter.allows_public(RuntimeEventTopic::Hotkey));
        assert!(!invalid_filter.requests_user_message());

        // Omitted topics allows public topics only, never `user.message`.
        let omitted = RuntimeWsQuery::default().parsed_topics();
        assert!(omitted.allows_public(RuntimeEventTopic::Hotkey));
        assert!(!omitted.requests_user_message());
    }

    #[tokio::test]
    async fn ws_auth_snapshot_lagged_resync_and_revocation_contract() {
        let hub = RuntimeEventHub::new(16);
        let ro_auth = ReadOnlySessionAuth::new();
        let state = ConsoleState::with_runtime_events_and_auth(
            crate::console::ConsoleStatus::default,
            || Box::pin(async { Ok(()) }),
            hub.clone(),
            ro_auth.clone(),
        );
        let cfg = ConsoleConfig::enabled_on_loopback(0, "control-secret-token");
        let handle = start_console_if_enabled(cfg, state)
            .await
            .unwrap()
            .unwrap();
        let ws_base = handle.runtime_ws_url();

        // Publish an existing user.message window BEFORE any client connects.
        hub.publish_user_message_window(
            "dive-7",
            UserMessageWindow {
                items: vec![
                    UserMessageItem::Final {
                        id: "1".into(),
                        text: "结论含 Bearer top-secret-val".into(),
                    },
                    UserMessageItem::Artifact {
                        id: "2".into(),
                        title: "report.csv".into(),
                    },
                ],
            },
        );

        // 1. Explicit `topics=user.message` WITHOUT read-only session token -> 401 rejected!
        let unauth_url = format!("{ws_base}?topics=user.message");
        let err = tokio_tungstenite::connect_async(unauth_url)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("401"),
            "expected 401 unauthorized, got {err}"
        );

        // 2. Unauthenticated connection with omitted topics connects, but NEVER receives `user.message`!
        let (mut pub_ws, _) = tokio_tungstenite::connect_async(&ws_base).await.unwrap();
        hub.publish_user_message_window(
            "dive-7",
            UserMessageWindow {
                items: vec![UserMessageItem::Final {
                    id: "3".into(),
                    text: "private".into(),
                }],
            },
        );
        hub.publish(
            "dive-7",
            None,
            RuntimeEventPayload::KeyUp { key: "Enter".into() },
        );
        let first_pub = pub_ws.next().await.unwrap().unwrap();
        let parsed_pub: RuntimeEvent = serde_json::from_str(first_pub.to_text().unwrap()).unwrap();
        assert_eq!(parsed_pub.topic(), RuntimeEventTopic::KeyUp);

        // 3. Issue a short-lived read-only session token through the real host-authenticated
        //    HTTP endpoint `POST /v1/events/runtime/sessions` and verify the atomic initial snapshot!
        let http_client = reqwest::Client::new();
        let origin = format!("http://{}", handle.local_addr());
        let issue_resp = http_client
            .post(format!("{origin}/v1/events/runtime/sessions"))
            .header("origin", &origin)
            .header("authorization", "Bearer control-secret-token")
            .json(&serde_json::json!({ "session_id": "dive-7", "ttl_secs": 60 }))
            .send()
            .await
            .unwrap();
        assert_eq!(issue_resp.status(), reqwest::StatusCode::OK);
        let issue_body: serde_json::Value = issue_resp.json().await.unwrap();
        let ro_tok = issue_body["session_token"].as_str().unwrap().to_owned();
        let mut req = format!("{ws_base}?topics=user.message")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("x-dive-session-token", ro_tok.parse().unwrap());
        let (mut auth_ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        let snap_msg = auth_ws.next().await.unwrap().unwrap();
        let snap_evt: RuntimeEvent = serde_json::from_str(snap_msg.to_text().unwrap()).unwrap();
        assert_eq!(snap_evt.topic(), RuntimeEventTopic::UserMessage);
        assert_eq!(snap_evt.session_id, "dive-7");
        match snap_evt.payload {
            RuntimeEventPayload::UserMessage(w) => {
                assert_eq!(w.items.len(), 1);
                assert_eq!(w.items[0].id(), "3");
            }
            other => panic!("unexpected snapshot: {other:?}"),
        }

        // 4. Overflow the 16-slot broadcast ring to trigger `Lagged` on the WS subscriber, then stop publishing.
        for i in 10..=35u64 {
            hub.publish_user_message_window(
                "dive-7",
                UserMessageWindow {
                    items: vec![UserMessageItem::Final {
                        id: i.to_string(),
                        text: format!("win-{i}"),
                    }],
                },
            );
        }
        // Drain frames until we observe the final window `id == "35"`.
        let mut saw_final = false;
        for _ in 0..40 {
            let next = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let evt: RuntimeEvent = serde_json::from_str(next.to_text().unwrap()).unwrap();
            if let RuntimeEventPayload::UserMessage(w) = evt.payload {
                if w.items.last().is_some_and(|i| i.id() == "35") {
                    saw_final = true;
                    break;
                }
            }
        }
        assert!(saw_final, "lagged WS subscriber must resync to final window #35");

        // 4b. Simulate daemon restart (`begin_remote_epoch`): low seq=1 from restarted daemon
        //     must be accepted cleanly by the live WS subscriber (L8)!
        hub.begin_remote_epoch();
        let reset_msg = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reset_evt: RuntimeEvent = serde_json::from_str(reset_msg.to_text().unwrap()).unwrap();
        assert_eq!(reset_evt.seq, 0);
        hub.forward_daemon_event(RuntimeEvent {
            seq: 1,
            ts_ms: 999,
            session_id: "dive-7".into(),
            monitor_id: None,
            payload: RuntimeEventPayload::UserMessage(UserMessageWindow {
                items: vec![UserMessageItem::Final {
                    id: "1".into(),
                    text: "重启后首条".into(),
                }],
            }),
        });
        let post_restart = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let post_evt: RuntimeEvent = serde_json::from_str(post_restart.to_text().unwrap()).unwrap();
        assert_eq!(post_evt.seq, 1);
        assert!(matches!(
            post_evt.payload,
            RuntimeEventPayload::UserMessage(ref w) if w.items.len() == 1 && w.items[0].id() == "1"
        ));

        // 5. Revoking the session via the host-authenticated HTTP DELETE route
        //    immediately pushes an empty clear window, sends a Close frame, and rejects reconnects!
        let revoke_resp = http_client
            .delete(format!("{origin}/v1/events/runtime/sessions/dive-7"))
            .header("origin", &origin)
            .header("authorization", "Bearer control-secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(revoke_resp.status(), reqwest::StatusCode::OK);

        let clear_msg = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let clear_evt: RuntimeEvent = serde_json::from_str(clear_msg.to_text().unwrap()).unwrap();
        assert_eq!(
            clear_evt.payload,
            RuntimeEventPayload::UserMessage(UserMessageWindow { items: vec![] })
        );
        let close_msg = tokio::time::timeout(Duration::from_secs(2), auth_ws.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            matches!(close_msg, tokio_tungstenite::tungstenite::Message::Close(_)),
            "revoked WS must receive an explicit Close frame, got {close_msg:?}"
        );

        // Reconnecting with the revoked read-only token must fail with 401!
        let mut stale_req = format!("{ws_base}?topics=user.message")
            .into_client_request()
            .unwrap();
        stale_req
            .headers_mut()
            .insert("x-dive-session-token", ro_tok.parse().unwrap());
        let reconnect_err = tokio_tungstenite::connect_async(stale_req)
            .await
            .expect_err("revoked read-only token must not reconnect");
        assert!(
            reconnect_err.to_string().contains("401"),
            "expected 401 Unauthorized on revoked reconnect, got: {reconnect_err}"
        );

        handle.shutdown().await;
    }
}
