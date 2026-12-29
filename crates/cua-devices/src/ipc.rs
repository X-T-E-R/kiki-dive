//! Versioned `cua-devices` sub-endpoint IPC server and client.
//!
//! Directly reuses `deskdive::daemon::ipc::local_transport` (Windows SDDL
//! same-user named pipes / Unix 0o600 sockets + u32 BE bounded MessagePack
//! framing) without modifying Form A's `CoreIpcRequest` or creating a cycle.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cua_contract::InstanceMetadata;
use deskdive::daemon::ipc::local_transport::{
    self, ClientStream, LocalListener, MAX_REQUEST, MAX_RESPONSE, ServerStream,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::credentials::IssuedCredentialRef;
use crate::model::{
    ActionEnvelope, ActionReceipt, ActorOrigin, Binding, CatalogScope, ControlKind, ControlPolicy,
    ControlState, ControlTransitionReceipt, DEVICE_IPC_PROTOCOL_VERSION, DeviceError, DeviceLease,
    FrameEncoding, LifecycleReceipt, LifecycleRequest, LocalWindowEntry, ObserveOptions,
    ObserveOverlay, ObservedFrame, SnapshotResponse, WatchEvent, WireObservedFrame,
};
use crate::runtime::DeviceRuntime;
use crate::stream::{ScreenEvent, ScreenFramePacket, ScreenOffer, ScreenReady};

pub const DEVICE_IPC_TIMEOUT: Duration = Duration::from_secs(15);

/// IPC capability advertising server-side `normalized_1000` grid overlay painting
/// directly onto the final observed raster prior to encoding.
pub const CAP_OBSERVE_OVERLAY_GRID_V1: &str = "observe.overlay.grid.v1";

/// IPC capability advertising native trusted-host H1 human gesture preemption
/// (`human_preempt_begin` / `human_gesture_end`).
pub const CAP_CONTROL_HUMAN_PREEMPT_V1: &str = "control.human_preempt.v1";
pub const CAP_ACT_ORIGIN_V1: &str = "control.act_origin.v1";
pub const CAP_GESTURE_EOF_V1: &str = "control.gesture_eof.v1";
pub const CAP_ACT_TRISTATE_V1: &str = "control.act_override_tristate.v1";
pub const CAP_LEASE_RECEIPT_V1: &str = "control.lease_receipt.v1";
/// On an active stream/act, a final empty frame requests cancellation. The
/// server closes its end only after the subscription or dispatch has drained.
pub const CAP_DRAIN_V1: &str = "device.drain.v1";

/// Baseline capabilities advertised by the Wave 0 `cua-devices` sub-endpoint
/// (actual handshake announcements are computed dynamically from [`DeviceRuntime`]).
pub const DEFAULT_DEVICE_CAPABILITIES: &[&str] = &[
    "catalog.snapshot.l0",
    "catalog.watch.v1",
    "lifecycle.v1",
    "arbiter.physical_domains.v1",
    "control.takeover.v1",
    CAP_CONTROL_HUMAN_PREEMPT_V1,
    CAP_ACT_ORIGIN_V1,
    CAP_GESTURE_EOF_V1,
    CAP_ACT_TRISTATE_V1,
    CAP_LEASE_RECEIPT_V1,
    CAP_DRAIN_V1,
    "control.emergency_stop.v1",
    "observe.passive_isolated.v1",
    CAP_OBSERVE_OVERLAY_GRID_V1,
    "screen.dive_screen_v2",
    "local.desktop.v1",
];

fn append_ipc_capabilities(caps: &mut Vec<String>, extra: &[String]) {
    for cap in [
        CAP_CONTROL_HUMAN_PREEMPT_V1,
        CAP_OBSERVE_OVERLAY_GRID_V1,
        CAP_ACT_ORIGIN_V1,
        CAP_GESTURE_EOF_V1,
        CAP_ACT_TRISTATE_V1,
        CAP_LEASE_RECEIPT_V1,
        CAP_DRAIN_V1,
    ] {
        if !caps.iter().any(|c| c == cap) {
            caps.push(cap.to_owned());
        }
    }
    for item in extra {
        if !caps.contains(item) {
            caps.push(item.clone());
        }
    }
}

/// Versioned wire envelope sent by [`DeviceIpcClient`].
///
/// Forward-compatible: unknown top-level fields are ignored instead of rejected.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceIpcWireRequest {
    pub protocol_version: u32,
    pub request: DeviceIpcRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_instance: Option<Uuid>,
    /// Optional process-local trusted host token authorizing `Human`/`System`
    /// takeover transitions and `EmergencyStop` / `ClearEmergencyStop` over IPC.
    /// Ordinary untrusted Agent clients omit this field and may only manage
    /// their own `AgentPause`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_token: Option<String>,
}

impl std::fmt::Debug for DeviceIpcWireRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIpcWireRequest")
            .field("protocol_version", &self.protocol_version)
            .field("request", &self.request)
            .field(
                "host_token",
                &self.host_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Closed request surface for the versioned `cua-devices` sub-endpoint.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DeviceIpcRequest {
    Handshake {
        client_name: String,
        #[serde(default)]
        required_capabilities: Vec<String>,
    },
    /// Deposit a process-local, zero-disk, single-use transient credential into
    /// [`crate::CredentialVault`] and receive an opaque `credential_ref`.
    IssueCredentialRef {
        secret: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        purpose: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
    },
    Snapshot {
        #[serde(default)]
        scope: CatalogScope,
    },
    Watch {
        after_rev: u64,
        #[serde(default)]
        scope: CatalogScope,
    },
    Lifecycle {
        request: LifecycleRequest,
    },
    Claim {
        target_keys: Vec<String>,
        owner_id: String,
        #[serde(default)]
        override_soft_takeover: bool,
        /// H2: When `true`, follow each domain's `ControlPolicy::last_actor_wins` (`None`)
        /// instead of forcing `override_soft_takeover` as an explicit boolean override.
        #[serde(default)]
        use_domain_policy: bool,
    },
    ReleaseLease {
        lease_id: u64,
        /// R6-02: Optional runtime instance guard preventing post-restart lease ID collision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime_instance: Option<Uuid>,
        /// R6-02: Optional owner identity guard preventing cross-owner lease release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_id: Option<String>,
    },
    /// H1: Trusted-host human gesture begin (pointer/key/touch DOWN).
    HumanPreemptBegin {
        target: String,
        session_id: String,
        owner_id: String,
        #[serde(default)]
        cause: Option<String>,
    },
    /// H1: Trusted-host human gesture end (pointer/key/touch UP).
    HumanGestureEnd {
        target: String,
        session_id: String,
        #[serde(default)]
        cause: Option<String>,
    },
    /// H3: Explicit retry of unconfirmed held-input cleanup on `target`.
    RetryReleaseInputs {
        target: String,
    },
    Observe {
        target: String,
        #[serde(default)]
        options: ObserveOptions,
        /// Optional server-side visual overlay painted onto the final raster before encoding.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overlay: Option<ObserveOverlay>,
    },
    Act {
        envelope: ActionEnvelope,
        #[serde(default)]
        actor_origin: Option<ActorOrigin>,
    },
    Takeover {
        target: String,
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: String,
        #[serde(default)]
        cause: Option<String>,
    },
    ReleaseTakeover {
        target: String,
        actor: ActorOrigin,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_id: Option<String>,
        #[serde(default)]
        cause: Option<String>,
    },
    SetControlPolicy {
        target: String,
        policy: ControlPolicy,
    },
    EmergencyStop {
        reason: String,
    },
    ClearEmergencyStop {
        actor: ActorOrigin,
    },
    ListWindows {
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        query: Option<String>,
    },
    WindowAction {
        #[serde(default)]
        target: Option<String>,
        action: String,
        window_id: String,
    },
    SubscribeScreen {
        binding: Binding,
        #[serde(default)]
        offer: ScreenOffer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
}

impl std::fmt::Debug for DeviceIpcRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Handshake {
                client_name,
                required_capabilities,
            } => f
                .debug_struct("Handshake")
                .field("client_name", client_name)
                .field("required_capabilities", required_capabilities)
                .finish(),
            Self::IssueCredentialRef {
                secret: _,
                purpose,
                ttl_ms,
            } => f
                .debug_struct("IssueCredentialRef")
                .field("secret", &"[REDACTED]")
                .field("purpose", purpose)
                .field("ttl_ms", ttl_ms)
                .finish(),
            Self::Snapshot { scope } => f.debug_struct("Snapshot").field("scope", scope).finish(),
            Self::Watch { after_rev, scope } => f
                .debug_struct("Watch")
                .field("after_rev", after_rev)
                .field("scope", scope)
                .finish(),
            Self::Lifecycle { request } => {
                f.debug_struct("Lifecycle").field("request", request).finish()
            }
            Self::Claim {
                target_keys,
                owner_id,
                override_soft_takeover,
                use_domain_policy,
            } => f
                .debug_struct("Claim")
                .field("target_keys", target_keys)
                .field("owner_id", owner_id)
                .field("override_soft_takeover", override_soft_takeover)
                .field("use_domain_policy", use_domain_policy)
                .finish(),
            Self::ReleaseLease {
                lease_id,
                runtime_instance,
                owner_id,
            } => f
                .debug_struct("ReleaseLease")
                .field("lease_id", lease_id)
                .field("runtime_instance", runtime_instance)
                .field("owner_id", owner_id)
                .finish(),
            Self::HumanPreemptBegin {
                target,
                session_id,
                owner_id,
                cause,
            } => f
                .debug_struct("HumanPreemptBegin")
                .field("target", target)
                .field("session_id", session_id)
                .field("owner_id", owner_id)
                .field("cause", cause)
                .finish(),
            Self::HumanGestureEnd {
                target,
                session_id,
                cause,
            } => f
                .debug_struct("HumanGestureEnd")
                .field("target", target)
                .field("session_id", session_id)
                .field("cause", cause)
                .finish(),
            Self::RetryReleaseInputs { target } => f
                .debug_struct("RetryReleaseInputs")
                .field("target", target)
                .finish(),
            Self::Observe {
                target,
                options,
                overlay,
            } => f
                .debug_struct("Observe")
                .field("target", target)
                .field("options", options)
                .field("overlay", overlay)
                .finish(),
            Self::Act { envelope, actor_origin } => f
                .debug_struct("Act")
                .field("envelope", envelope)
                .field("actor_origin", actor_origin)
                .finish(),
            Self::Takeover {
                target,
                actor,
                kind,
                owner_id,
                cause,
            } => f
                .debug_struct("Takeover")
                .field("target", target)
                .field("actor", actor)
                .field("kind", kind)
                .field("owner_id", owner_id)
                .field("cause", cause)
                .finish(),
            Self::ReleaseTakeover {
                target,
                actor,
                owner_id,
                cause,
            } => f
                .debug_struct("ReleaseTakeover")
                .field("target", target)
                .field("actor", actor)
                .field("owner_id", owner_id)
                .field("cause", cause)
                .finish(),
            Self::SetControlPolicy { target, policy } => f
                .debug_struct("SetControlPolicy")
                .field("target", target)
                .field("policy", policy)
                .finish(),
            Self::EmergencyStop { reason } => f
                .debug_struct("EmergencyStop")
                .field("reason", reason)
                .finish(),
            Self::ClearEmergencyStop { actor } => f
                .debug_struct("ClearEmergencyStop")
                .field("actor", actor)
                .finish(),
            Self::ListWindows { target, query } => f
                .debug_struct("ListWindows")
                .field("target", target)
                .field("query", query)
                .finish(),
            Self::WindowAction {
                target,
                action,
                window_id,
            } => f
                .debug_struct("WindowAction")
                .field("target", target)
                .field("action", action)
                .field("window_id", window_id)
                .finish(),
            Self::SubscribeScreen {
                binding,
                offer,
                session_id,
            } => f
                .debug_struct("SubscribeScreen")
                .field("binding", binding)
                .field("session_id", session_id)
                .field("offer", offer)
                .finish(),
        }
    }
}

/// Handshake acknowledgement advertising version, `runtime_instance`, and capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceHandshakeAck {
    pub protocol_version: u32,
    pub runtime_instance: Uuid,
    pub pid: u32,
    pub capabilities: Vec<String>,
}

/// Wire event pushed on a `SubscribeScreen` stream (`dive.screen.v2`).
pub type WireScreenStreamFrame = cua_screen_wire::WireScreenStreamFrame<
    cua_contract::Rect,
    crate::model::TargetGeometry,
    ControlState,
>;

/// Responses emitted by [`DeviceIpcServer`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum DeviceIpcResponse {
    HandshakeAck(DeviceHandshakeAck),
    CredentialRef(IssuedCredentialRef),
    Snapshot(SnapshotResponse),
    WatchEvent(WatchEvent),
    Lifecycle(LifecycleReceipt),
    Lease(DeviceLease),
    LeaseReleased,
    ReleasedAdapters(Vec<String>),
    Observed(WireObservedFrame),
    ActReceipt(ActionReceipt),
    ControlTransition(ControlTransitionReceipt),
    ControlPolicy(ControlState),
    Windows(Vec<LocalWindowEntry>),
    WindowActionResult { ok: bool },
    ScreenFrame(WireScreenStreamFrame),
    Error(DeviceError),
}

/// Default sibling device sub-endpoint path derived from the main daemon endpoint.
#[must_use]
pub fn default_device_ipc_endpoint() -> PathBuf {
    local_transport::default_device_ipc_endpoint()
}

/// Derive a device sub-endpoint address from a specific main daemon IPC endpoint.
#[must_use]
pub fn device_endpoint_for_main(main_endpoint: &Path) -> PathBuf {
    local_transport::derive_sub_endpoint(main_endpoint, "devices")
}

/// Versioned `cua-devices` local IPC server bound to one [`DeviceRuntime`].
pub struct DeviceIpcServer {
    endpoint: PathBuf,
    runtime: Arc<DeviceRuntime>,
    extra_capabilities: Vec<String>,
    host_control_token: String,
    cancel: CancellationToken,
}

impl DeviceIpcServer {
    #[must_use]
    pub fn new(
        endpoint: PathBuf,
        runtime: Arc<DeviceRuntime>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            endpoint,
            runtime,
            extra_capabilities: Vec::new(),
            host_control_token: Uuid::new_v4().to_string(),
            cancel,
        }
    }

    /// Supply an explicit process-local host control token (e.g. shared with an
    /// in-process trusted UI controller). Never exposed in [`DeviceHandshakeAck`].
    #[must_use]
    pub fn with_host_control_token(mut self, token: impl Into<String>) -> Self {
        self.host_control_token = token.into();
        self
    }

    #[must_use]
    pub fn with_extra_capabilities(mut self, caps: Vec<String>) -> Self {
        self.extra_capabilities = caps;
        self
    }

    #[must_use]
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Process-local host control token authorizing privileged human/system IPC
    /// control operations. Never broadcast to untrusted agent clients.
    #[must_use]
    pub fn host_control_token(&self) -> &str {
        &self.host_control_token
    }

    #[must_use]
    pub fn capabilities(&self) -> Vec<String> {
        let mut caps = self.runtime.advertised_capabilities();
        append_ipc_capabilities(&mut caps, &self.extra_capabilities);
        caps
    }

    /// Live callback computing the current advertised capabilities on every call
    /// so host `DaemonStatus.device_capabilities` stays in sync across hot-reloads.
    #[must_use]
    pub fn capabilities_provider(&self) -> Arc<dyn Fn() -> Vec<String> + Send + Sync> {
        let rt = Arc::clone(&self.runtime);
        let extra = self.extra_capabilities.clone();
        Arc::new(move || {
            let mut caps = rt.advertised_capabilities();
            append_ipc_capabilities(&mut caps, &extra);
            caps
        })
    }

    /// Bind the exclusive local listener and spawn the accept loop.
    pub fn spawn(self) -> io::Result<JoinHandle<io::Result<()>>> {
        let meta = InstanceMetadata {
            pid: std::process::id(),
            nonce: self.runtime.runtime_instance(),
            protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
        };
        let mut listener = LocalListener::bind(self.endpoint.clone(), &meta)?;
        let runtime = self.runtime;
        let extra_caps = Arc::new(self.extra_capabilities);
        let host_token = Arc::new(self.host_control_token);
        let cancel = self.cancel;

        Ok(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    finished = connections.join_next(), if !connections.is_empty() => {
                        if let Some(Err(err)) = finished {
                            tracing::error!(%err, "device IPC handler failed");
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok(stream) => {
                                let rt = Arc::clone(&runtime);
                                let extra = Arc::clone(&extra_caps);
                                let htok = Arc::clone(&host_token);
                                let conn_cancel = cancel.child_token();
                                connections.spawn(async move {
                                    if let Err(err) = handle_connection(stream, rt, extra, htok, conn_cancel).await {
                                        tracing::debug!(%err, "device IPC connection ended");
                                    }
                                });
                            }
                            Err(err) => {
                                tracing::warn!(%err, "device IPC accept error");
                            }
                        }
                    }
                }
            }
            drop(listener);
            while let Some(result) = connections.join_next().await {
                result.map_err(io::Error::other)?;
            }
            Ok(())
        }))
    }
}

async fn wait_peer_close(reader: &mut tokio::io::ReadHalf<ServerStream>) {
    // No further request is valid after a terminal operation. Either an empty
    // cancellation frame or socket EOF ends its lifetime.
    let _ = local_transport::receive_raw(reader, 0).await;
}

async fn handle_connection(
    mut stream: ServerStream,
    runtime: Arc<DeviceRuntime>,
    extra_caps: Arc<Vec<String>>,
    host_token: Arc<String>,
    cancel: CancellationToken,
) -> io::Result<()> {
    static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);
    let conn_id = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
    // This map belongs to this socket only. EOF destroys the legacy bare-ID
    // authority, not the lease (a full claim receipt can still release it).
    let mut issued = HashMap::<u64, DeviceLease>::new();
    let (wire, is_trusted_host) = loop {
        let mut wire: DeviceIpcWireRequest = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            wire = local_transport::receive_msgpack(&mut stream, MAX_REQUEST) => wire?,
        };
        let trusted = wire
            .host_token
            .as_deref()
            .is_some_and(|t| !t.is_empty() && t == host_token.as_str());
        let response = if wire.protocol_version != DEVICE_IPC_PROTOCOL_VERSION {
            DeviceIpcResponse::Error(DeviceError::ProtocolVersionMismatch {
                client_version: wire.protocol_version,
                server_version: DEVICE_IPC_PROTOCOL_VERSION,
            })
        } else if wire.runtime_instance.is_some_and(|id| id != runtime.runtime_instance()) {
            DeviceIpcResponse::Error(DeviceError::StaleObservation {
                reason: "IPC runtime_instance changed".into(),
            })
        } else {
            match &mut wire.request {
                DeviceIpcRequest::ReleaseLease {
                    lease_id,
                    runtime_instance,
                    owner_id,
                } => {
                    if let Some(lease) = issued.get(lease_id) {
                        runtime_instance.get_or_insert(lease.runtime_instance);
                        owner_id.get_or_insert_with(|| lease.owner_id.clone());
                    }
                }
                DeviceIpcRequest::Handshake { .. } | DeviceIpcRequest::Claim { .. } => {}
                _ => break (wire, trusted),
            }
            let release = match &wire.request {
                DeviceIpcRequest::ReleaseLease { lease_id, .. } => Some(*lease_id),
                _ => None,
            };
            let response = dispatch_oneshot(wire.request, &runtime, &extra_caps, trusted, cancel.child_token()).await;
            if let DeviceIpcResponse::Lease(lease) = &response {
                issued.insert(lease.lease_id, lease.clone());
            } else if let (Some(id), DeviceIpcResponse::LeaseReleased) = (release, &response) {
                issued.remove(&id);
            }
            response
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            sent = local_transport::send_msgpack(&mut stream, &response, MAX_RESPONSE) => sent?,
        }
    };

    let (mut read_half, mut write_half) = tokio::io::split(stream);

    match wire.request {
        DeviceIpcRequest::Watch { after_rev, scope } => {
            let mut watcher = runtime.watch(after_rev, &scope);
            tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                _ = wait_peer_close(&mut read_half) => Ok(()),
                status = async {
                    while let Some(ev) = watcher.recv().await {
                        let resp = DeviceIpcResponse::WatchEvent(ev);
                        local_transport::send_msgpack(&mut write_half, &resp, MAX_RESPONSE).await?;
                    }
                    Ok(())
                } => status,
            }
        }
        DeviceIpcRequest::HumanPreemptBegin {
            target,
            session_id,
            owner_id,
            cause,
        } if is_trusted_host => {
            let response = match runtime
                .begin_gesture(&target, &session_id, &owner_id, cause, Some(conn_id))
                .await
            {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => {
                    return local_transport::send_msgpack(&mut write_half, &DeviceIpcResponse::Error(err), MAX_RESPONSE)
                        .await;
                }
            };
            let status = tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                sent = local_transport::send_msgpack(&mut write_half, &response, MAX_RESPONSE) => sent,
            };
            if status.is_ok() {
                tokio::select! {
                    _ = cancel.cancelled() => {},
                    _ = wait_peer_close(&mut read_half) => {},
                }
            }
            runtime
                .end_gesture(&target, &session_id, Some("control_eof".into()), Some(conn_id))
                .await;
            status
        }
        DeviceIpcRequest::SubscribeScreen {
            binding,
            offer,
            session_id,
        } => {
            let target = binding.key.clone();
            let sub = match runtime.subscribe(binding, &offer) {
                Ok(sub) => sub,
                Err(err) => {
                    return local_transport::send_msgpack(
                        &mut write_half,
                        &DeviceIpcResponse::Error(err),
                        MAX_RESPONSE,
                    )
                    .await;
                }
            };
            let ready_resp = DeviceIpcResponse::ScreenFrame(WireScreenStreamFrame::Ready(sub.ready().clone()));
            let pump = async {
                local_transport::send_msgpack(&mut write_half, &ready_resp, MAX_RESPONSE).await?;
                while let Some(ev) = sub.recv().await {
                    let wire_ev = match ev {
                        ScreenEvent::Frame(pkt) => WireScreenStreamFrame::Media {
                            wire_bytes: pkt.to_wire_bytes(),
                        },
                        ScreenEvent::Meta(meta) => WireScreenStreamFrame::Meta(meta),
                        ScreenEvent::Lost(lost) => WireScreenStreamFrame::Lost(lost),
                        ScreenEvent::Takeover(ctrl) => WireScreenStreamFrame::Takeover(ctrl),
                        ScreenEvent::Closed { reason } => WireScreenStreamFrame::Closed { reason },
                    };
                    local_transport::send_msgpack(
                        &mut write_half,
                        &DeviceIpcResponse::ScreenFrame(wire_ev),
                        MAX_RESPONSE,
                    )
                    .await?;
                }
                Ok(())
            };
            let status = tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                _ = wait_peer_close(&mut read_half) => Ok(()),
                status = pump => status,
            };
            sub.close();
            if is_trusted_host && let Some(session) = session_id {
                runtime
                    .end_gesture(&target, &session, Some("screen_eof".into()), None)
                    .await;
            }
            status
        }
        other => {
            // F07: Propagate peer disconnect directly into `req_cancel` so cancelling/dropping
            // an IPC client cancels its connect waiter or active action cleanly.
            let req_cancel = cancel.child_token();
            let dispatch = dispatch_oneshot(other, &runtime, &extra_caps, is_trusted_host, req_cancel.clone());
            tokio::pin!(dispatch);
            let response = tokio::select! {
                response = &mut dispatch => response,
                _ = wait_peer_close(&mut read_half) => {
                    req_cancel.cancel();
                    dispatch.await;
                    return Ok(());
                }
            };
            tokio::select! {
                _ = cancel.cancelled() => Ok(()),
                status = local_transport::send_msgpack(&mut write_half, &response, MAX_RESPONSE) => status,
            }
        }
    }
}

/// Public oneshot IPC dispatcher so embedded hosts (e.g. `DeviceHost`, NAPI bridge)
/// can dispatch `DeviceIpcRequest` directly against an in-process [`DeviceRuntime`]
/// without spawning an extra socket hop (R6-03).
pub async fn dispatch_oneshot(
    req: DeviceIpcRequest,
    runtime: &Arc<DeviceRuntime>,
    extra_caps: &[String],
    is_trusted_host: bool,
    cancel: CancellationToken,
) -> DeviceIpcResponse {
    match req {
        DeviceIpcRequest::Handshake {
            client_name: _,
            required_capabilities,
        } => {
            let mut capabilities = runtime.advertised_capabilities();
            append_ipc_capabilities(&mut capabilities, extra_caps);
            for needed in required_capabilities {
                if !capabilities.iter().any(|c| c == &needed) {
                    return DeviceIpcResponse::Error(DeviceError::UnsupportedCapability {
                        capability: needed,
                    });
                }
            }
            DeviceIpcResponse::HandshakeAck(DeviceHandshakeAck {
                protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
                runtime_instance: runtime.runtime_instance(),
                pid: std::process::id(),
                capabilities,
            })
        }
        DeviceIpcRequest::IssueCredentialRef {
            secret,
            purpose,
            ttl_ms,
        } => match runtime.issue_credential_ref(secret, purpose, ttl_ms) {
            Ok(issued) => DeviceIpcResponse::CredentialRef(issued),
            Err(err) => DeviceIpcResponse::Error(err),
        },
        DeviceIpcRequest::Snapshot { scope } => {
            DeviceIpcResponse::Snapshot(runtime.snapshot(&scope))
        }
        DeviceIpcRequest::Lifecycle { request } => match runtime.lifecycle(request, cancel).await {
            Ok(receipt) => DeviceIpcResponse::Lifecycle(receipt),
            Err(err) => DeviceIpcResponse::Error(err),
        },
        DeviceIpcRequest::Claim {
            target_keys,
            owner_id,
            override_soft_takeover,
            use_domain_policy,
        } => {
            let soft_override = if use_domain_policy {
                None
            } else {
                Some(override_soft_takeover)
            };
            match runtime
                .claim_async_with_policy(&target_keys, &owner_id, soft_override)
                .await
            {
                Ok(lease) => DeviceIpcResponse::Lease(lease),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::ReleaseLease {
            lease_id,
            runtime_instance: Some(instance),
            owner_id: Some(owner),
        } => match runtime
            .release_lease_checked(lease_id, Some(instance), Some(&owner))
            .await
        {
            Ok(()) => DeviceIpcResponse::LeaseReleased,
            Err(err) => DeviceIpcResponse::Error(err),
        },
        DeviceIpcRequest::ReleaseLease { .. } => DeviceIpcResponse::Error(DeviceError::NotPermitted {
            reason: "release requires a full lease receipt outside the issuing connection".into(),
        }),
        DeviceIpcRequest::HumanPreemptBegin {
            target,
            session_id,
            owner_id,
            cause,
        } => {
            if !is_trusted_host {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "human_preempt_begin over IPC requires trusted host token".to_owned(),
                });
            }
            match runtime
                .human_preempt_begin(&target, &session_id, &owner_id, cause)
                .await
            {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::HumanGestureEnd {
            target,
            session_id,
            cause,
        } => {
            if !is_trusted_host {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "human_gesture_end over IPC requires trusted host token".to_owned(),
                });
            }
            match runtime
                .human_gesture_end(&target, &session_id, cause)
                .await
            {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::RetryReleaseInputs { target } => {
            match runtime.retry_release_inputs(&target).await {
                Ok(adapters) => DeviceIpcResponse::ReleasedAdapters(adapters),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::Observe {
            target,
            options,
            overlay,
        } => {
            let requested_overlay = overlay.filter(|&ov| ov != ObserveOverlay::None);
            if let Some(ov) = requested_overlay {
                let target_encoding = options.encoding;
                let target_quality = options.quality;
                let mut raw_opts = options;
                raw_opts.encoding = FrameEncoding::RgbaRaw;
                match runtime.observe(&target, raw_opts, cancel).await {
                    Ok(frame) => match apply_ipc_observe_overlay(
                        frame,
                        ov,
                        target_encoding,
                        target_quality,
                    ) {
                        Ok(wire_frame) => DeviceIpcResponse::Observed(wire_frame),
                        Err(err) => DeviceIpcResponse::Error(err),
                    },
                    Err(err) => DeviceIpcResponse::Error(err),
                }
            } else {
                match runtime.observe(&target, options, cancel).await {
                    Ok(frame) => DeviceIpcResponse::Observed(frame.into()),
                    Err(err) => DeviceIpcResponse::Error(err),
                }
            }
        }
        DeviceIpcRequest::Act { envelope, actor_origin } => {
            let origin = actor_origin.unwrap_or(ActorOrigin::Agent);
            if origin != ActorOrigin::Agent && !(origin == ActorOrigin::Human && is_trusted_host) {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "only an authenticated host may submit explicit human input".into(),
                });
            }
            match runtime.act_with_origin(envelope, cancel, origin).await {
                Ok(receipt) => DeviceIpcResponse::ActReceipt(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::Takeover {
            target,
            actor,
            kind,
            owner_id,
            cause,
        } => {
            // F03: Untrusted IPC clients cannot impersonate Human/System or engage ManualLock/Soft.
            if (actor != ActorOrigin::Agent || kind != ControlKind::AgentPause) && !is_trusted_host
            {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "human/system takeover over IPC requires trusted host token".to_owned(),
                });
            }
            match runtime.takeover(&target, actor, kind, &owner_id, cause).await {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::ReleaseTakeover {
            target,
            actor,
            owner_id,
            cause,
        } => {
            if actor != ActorOrigin::Agent && !is_trusted_host {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "releasing human/system takeover over IPC requires trusted host token"
                        .to_owned(),
                });
            }
            match runtime
                .release_takeover_for_owner(&target, actor, owner_id.as_deref(), cause)
                .await
            {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::SetControlPolicy { target, policy } => {
            DeviceIpcResponse::ControlPolicy(
                runtime.set_control_policy_and_sync(&target, policy).await,
            )
        }
        DeviceIpcRequest::EmergencyStop { reason } => {
            if !is_trusted_host {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "emergency_stop over IPC requires trusted host token".to_owned(),
                });
            }
            DeviceIpcResponse::ControlTransition(runtime.emergency_stop(reason).await)
        }
        DeviceIpcRequest::ClearEmergencyStop { actor } => {
            if !is_trusted_host || actor == ActorOrigin::Agent {
                return DeviceIpcResponse::Error(DeviceError::NotPermitted {
                    reason: "clearing emergency_stop over IPC requires trusted host token and non-agent actor"
                        .to_owned(),
                });
            }
            match runtime.clear_emergency_stop(actor) {
                Ok(receipt) => DeviceIpcResponse::ControlTransition(receipt),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::ListWindows { target, query } => {
            match runtime
                .list_windows(target.as_deref(), query.as_deref())
                .await
            {
                Ok(windows) => DeviceIpcResponse::Windows(windows),
                Err(err) => DeviceIpcResponse::Error(err),
            }
        }
        DeviceIpcRequest::WindowAction {
            target,
            action,
            window_id,
        } => match runtime
            .window_action(target.as_deref(), &action, &window_id)
            .await
        {
            Ok(ok) => DeviceIpcResponse::WindowActionResult { ok },
            Err(err) => DeviceIpcResponse::Error(err),
        },
        DeviceIpcRequest::Watch { .. } | DeviceIpcRequest::SubscribeScreen { .. } => {
            DeviceIpcResponse::Error(DeviceError::InvalidRequest {
                message: "streaming request reached oneshot handler".to_owned(),
            })
        }
    }
}

fn apply_ipc_observe_overlay(
    frame: ObservedFrame,
    overlay: ObserveOverlay,
    target_encoding: FrameEncoding,
    target_quality: Option<u8>,
) -> Result<WireObservedFrame, DeviceError> {
    let mut img = if frame.encoding == FrameEncoding::RgbaRaw {
        deskdive::frame::paint_grid_on_raw_rgba(frame.bytes.to_vec(), frame.width, frame.height)
            .map_err(|message| DeviceError::AdapterFailure { message })?
    } else {
        let mut decoded = deskdive::frame::decode_rgba_image(&frame.bytes)
            .map_err(|message| DeviceError::AdapterFailure { message })?;
        if overlay == ObserveOverlay::Grid {
            deskdive::frame::draw_grid_overlay(&mut decoded);
        }
        decoded
    };
    if overlay != ObserveOverlay::Grid && frame.encoding == FrameEncoding::RgbaRaw {
        // Guard against future overlay variants.
        let _ = &mut img;
    }
    let (out_w, out_h) = img.dimensions();
    let bytes = match target_encoding {
        FrameEncoding::Png => deskdive::frame::encode_image_view(
            &img,
            cua_contract::ImageFormat::Png,
            None,
        )
        .map_err(|e| DeviceError::AdapterFailure {
            message: format!("png encode failed after overlay: {e}"),
        })?,
        FrameEncoding::Jpeg => deskdive::frame::encode_image_view(
            &img,
            cua_contract::ImageFormat::Jpeg,
            Some(target_quality.unwrap_or(82).clamp(1, 100)),
        )
        .map_err(|e| DeviceError::AdapterFailure {
            message: format!("jpeg encode failed after overlay: {e}"),
        })?,
        FrameEncoding::RgbaRaw => img.into_raw(),
    };
    let mut frame_ref = frame.frame_ref;
    frame_ref.transform.delivered_px = (out_w, out_h);
    Ok(WireObservedFrame {
        frame_ref,
        encoding: target_encoding,
        width: out_w,
        height: out_h,
        bytes,
        pointer: frame.pointer,
        active_window_title: frame.active_window_title,
        applied_overlay: Some(overlay),
    })
}

#[derive(Default)]
struct ClientSession {
    stop: CancellationToken,
    tasks: TaskTracker,
    stream_errors: Mutex<Vec<String>>,
    leases: Mutex<HashMap<u64, DeviceLease>>,
    gestures: Mutex<HashMap<(String, String), ClientStream>>,
}

/// Client for the versioned `cua-devices` sub-endpoint IPC.
#[derive(Clone)]
pub struct DeviceIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
    protocol_version: u32,
    host_token: Option<String>,
    runtime_instance: Option<Uuid>,
    can_drain: bool,
    session: Arc<ClientSession>,
}

impl std::fmt::Debug for DeviceIpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIpcClient")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .field("protocol_version", &self.protocol_version)
            .field(
                "host_token",
                &self.host_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

impl DeviceIpcClient {
    #[must_use]
    pub fn new(endpoint: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            timeout: DEVICE_IPC_TIMEOUT,
            protocol_version: DEVICE_IPC_PROTOCOL_VERSION,
            host_token: None,
            runtime_instance: None,
            can_drain: false,
            session: Arc::new(ClientSession::default()),
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Override the wire protocol version (used for negative version-mismatch tests).
    #[must_use]
    pub fn with_protocol_version(mut self, protocol_version: u32) -> Self {
        self.protocol_version = protocol_version;
        self
    }

    /// Attach a trusted host control token (for in-process trusted UI / host control).
    #[must_use]
    pub fn with_host_token(mut self, token: impl Into<String>) -> Self {
        self.host_token = Some(token.into());
        self
    }

    /// Returns whether this client carries a trusted host control token, without
    /// exposing the token value itself.
    #[must_use]
    pub fn has_host_token(&self) -> bool {
        self.host_token.is_some()
    }

    #[must_use]
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    pub(crate) fn pin_instance(&mut self, ack: &DeviceHandshakeAck) {
        self.runtime_instance = Some(ack.runtime_instance);
        self.can_drain = ack.capabilities.iter().any(|cap| cap == CAP_DRAIN_V1);
    }

    async fn drain_stream(&self, stream: &mut ClientStream) {
        if !self.can_drain || !self.session.stop.is_cancelled() {
            return;
        }
        // A receive may have been interrupted mid-frame. Discard only the tail
        // of this closing socket and use server EOF as the cleanup barrier.
        let drain = async {
            local_transport::send_raw(stream, &[], MAX_REQUEST).await?;
            tokio::io::copy(stream, &mut tokio::io::sink()).await
        };
        let error = match tokio::time::timeout(self.timeout, drain).await {
            Ok(Ok(_)) => return,
            Ok(Err(err)) => err.to_string(),
            Err(err) => err.to_string(),
        };
        self.session
            .stream_errors
            .lock()
            .push(format!("stream cleanup unconfirmed: {error}"));
    }

    pub(crate) async fn dispose(&self) -> Vec<String> {
        self.session.stop.cancel();
        self.session.tasks.close();
        self.session.tasks.wait().await;
        let cleanup = Self {
            session: Arc::new(ClientSession::default()),
            ..self.clone()
        };
        let gestures = std::mem::take(&mut *self.session.gestures.lock());
        let leases = std::mem::take(&mut *self.session.leases.lock());
        let mut errors = std::mem::take(&mut *self.session.stream_errors.lock());
        for ((target, session), stream) in gestures {
            match cleanup
                .human_gesture_end(target, session, Some("host_disposed".into()))
                .await
            {
                Ok(receipt) => errors.extend(receipt.cleanup_unconfirmed),
                Err(err) => errors.push(err.to_string()),
            }
            drop(stream);
        }
        for lease in leases.into_values() {
            if let Err(err) = cleanup.release_lease_for(&lease).await {
                errors.push(err.to_string());
            }
        }
        errors
    }

    pub(crate) fn without_host_token(&self) -> Self {
        Self {
            host_token: None,
            ..self.clone()
        }
    }

    pub async fn exchange(&self, request: DeviceIpcRequest) -> io::Result<DeviceIpcResponse> {
        if !matches!(
            request,
            DeviceIpcRequest::Handshake { .. }
                | DeviceIpcRequest::Snapshot { .. }
                | DeviceIpcRequest::Observe { .. }
                | DeviceIpcRequest::ListWindows { .. }
                | DeviceIpcRequest::Watch { .. }
                | DeviceIpcRequest::SubscribeScreen { .. }
        ) {
            return self
                .exchange_mutating("device IPC", request)
                .await
                .map_err(io::Error::other);
        }
        let _op = self.session.tasks.token();
        if self.session.stop.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "device client disposed"));
        }
        tokio::time::timeout(self.timeout, async {
            let mut stream = local_transport::connect(&self.endpoint).await?;
            let wire = DeviceIpcWireRequest {
                protocol_version: self.protocol_version,
                runtime_instance: self.runtime_instance,
                request,
                host_token: self.host_token.clone(),
            };
            local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST).await?;
            local_transport::receive_msgpack(&mut stream, MAX_RESPONSE).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "device IPC request timed out"))?
    }

    /// F05: Mutating IPC exchange that strictly separates pre-send transport errors
    /// ([`DeviceError::TransportBeforeDispatch`]) from post-send read/EOF/timeout
    /// ambiguity ([`DeviceError::DeliveryUnknownAfterSend`]).
    pub(crate) async fn exchange_mutating(
        &self,
        op_label: &str,
        request: DeviceIpcRequest,
    ) -> Result<DeviceIpcResponse, DeviceError> {
        let _op = self.session.tasks.token();
        if self.session.stop.is_cancelled() {
            return Err(DeviceError::Cancelled {
                reason: "device client disposed".into(),
            });
        }
        let mut sent = false;
        let fut = async {
            let mut stream = local_transport::connect(&self.endpoint)
                .await
                .map_err(|e| DeviceError::TransportBeforeDispatch {
                    message: format!("{op_label}: {e}"),
                })?;
            let wire = DeviceIpcWireRequest {
                protocol_version: self.protocol_version,
                runtime_instance: self.runtime_instance,
                request,
                host_token: self.host_token.clone(),
            };
            local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST)
                .await
                .map_err(|e| DeviceError::TransportBeforeDispatch {
                    message: format!("{op_label}: {e}"),
                })?;
            sent = true;
            let response = tokio::select! {
                result = local_transport::receive_msgpack::<DeviceIpcResponse>(&mut stream, MAX_RESPONSE) => result,
                _ = self.session.stop.cancelled(), if matches!(wire.request, DeviceIpcRequest::Act { .. }) => {
                    self.drain_stream(&mut stream).await;
                    return Err(DeviceError::DeliveryUnknownAfterSend {
                        message: format!("{op_label}: client disposed after dispatch"),
                    });
                }
            }
            .map_err(|e| DeviceError::DeliveryUnknownAfterSend {
                message: format!("{op_label}: {e}"),
            })?;
            match (&wire.request, &response) {
                (
                    DeviceIpcRequest::HumanPreemptBegin { target, session_id, .. },
                    DeviceIpcResponse::ControlTransition(_),
                ) => {
                    // DOWN owns its control socket until UP or the last client clone drops.
                    self.session
                        .gestures
                        .lock()
                        .insert((target.clone(), session_id.clone()), stream);
                }
                (
                    DeviceIpcRequest::HumanGestureEnd { target, session_id, .. },
                    DeviceIpcResponse::ControlTransition(_),
                ) => {
                    self.session
                        .gestures
                        .lock()
                        .remove(&(target.clone(), session_id.clone()));
                }
                (_, DeviceIpcResponse::Lease(lease)) if self.runtime_instance.is_some() => {
                    self.session.leases.lock().insert(lease.lease_id, lease.clone());
                }
                (DeviceIpcRequest::ReleaseLease { lease_id, .. }, DeviceIpcResponse::LeaseReleased) => {
                    self.session.leases.lock().remove(lease_id);
                }
                _ => {}
            }
            Ok(response)
        };
        match tokio::time::timeout(self.timeout, fut).await {
            Ok(res) => res,
            Err(_) => {
                if sent {
                    Err(DeviceError::DeliveryUnknownAfterSend {
                        message: format!(
                            "{op_label}: device IPC timed out awaiting receipt after send"
                        ),
                    })
                } else {
                    Err(DeviceError::TransportBeforeDispatch {
                        message: format!(
                            "{op_label}: device IPC timed out before request was sent"
                        ),
                    })
                }
            }
        }
    }

    pub async fn handshake(
        &self,
        client_name: impl Into<String>,
        required_capabilities: Vec<String>,
    ) -> Result<DeviceHandshakeAck, DeviceError> {
        let resp = self
            .exchange(DeviceIpcRequest::Handshake {
                client_name: client_name.into(),
                required_capabilities,
            })
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        match resp {
            DeviceIpcResponse::HandshakeAck(ack) => Ok(ack),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected handshake response: {other:?}"),
            }),
        }
    }

    pub async fn issue_credential_ref(
        &self,
        secret: impl Into<String>,
        purpose: Option<String>,
        ttl_ms: Option<u64>,
    ) -> Result<IssuedCredentialRef, DeviceError> {
        let resp = self
            .exchange(DeviceIpcRequest::IssueCredentialRef {
                secret: secret.into(),
                purpose,
                ttl_ms,
            })
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        match resp {
            DeviceIpcResponse::CredentialRef(issued) => Ok(issued),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected issue_credential_ref response: {other:?}"),
            }),
        }
    }

    pub async fn snapshot(&self, scope: CatalogScope) -> Result<SnapshotResponse, DeviceError> {
        let resp = self
            .exchange(DeviceIpcRequest::Snapshot { scope })
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        match resp {
            DeviceIpcResponse::Snapshot(s) => Ok(s),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected snapshot response: {other:?}"),
            }),
        }
    }

    pub async fn lifecycle(
        &self,
        request: LifecycleRequest,
    ) -> Result<LifecycleReceipt, DeviceError> {
        let label = format!("lifecycle(call_id={})", request.call_id);
        let resp = self
            .exchange_mutating(&label, DeviceIpcRequest::Lifecycle { request })
            .await?;
        match resp {
            DeviceIpcResponse::Lifecycle(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected lifecycle response: {other:?}"),
            }),
        }
    }

    pub async fn claim(
        &self,
        target_keys: Vec<String>,
        owner_id: impl Into<String>,
        override_soft_takeover: bool,
    ) -> Result<DeviceLease, DeviceError> {
        self.claim_with_policy(target_keys, owner_id, Some(override_soft_takeover))
            .await
    }

    pub async fn claim_with_policy(
        &self,
        target_keys: Vec<String>,
        owner_id: impl Into<String>,
        soft_override: Option<bool>,
    ) -> Result<DeviceLease, DeviceError> {
        let owner_id = owner_id.into();
        let label = format!("claim(owner={owner_id})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::Claim {
                    target_keys,
                    owner_id,
                    override_soft_takeover: soft_override.unwrap_or(false),
                    use_domain_policy: soft_override.is_none(),
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::Lease(lease) => Ok(lease),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected claim response: {other:?}"),
            }),
        }
    }

    pub async fn release_lease(&self, lease_id: u64) -> Result<(), DeviceError> {
        self.release_lease_checked(lease_id, None, None).await
    }

    /// R6-02: Release a lease carrying its exact `runtime_instance` and `owner_id`.
    pub async fn release_lease_for(&self, lease: &DeviceLease) -> Result<(), DeviceError> {
        self.release_lease_checked(
            lease.lease_id,
            Some(lease.runtime_instance),
            Some(lease.owner_id.clone()),
        )
        .await
    }

    pub async fn release_lease_checked(
        &self,
        lease_id: u64,
        runtime_instance: Option<Uuid>,
        owner_id: Option<String>,
    ) -> Result<(), DeviceError> {
        let label = format!("release_lease(lease_id={lease_id})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::ReleaseLease {
                    lease_id,
                    runtime_instance,
                    owner_id,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::LeaseReleased => Ok(()),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected release_lease response: {other:?}"),
            }),
        }
    }

    pub async fn human_preempt_begin(
        &self,
        target: impl Into<String>,
        session_id: impl Into<String>,
        owner_id: impl Into<String>,
        cause: Option<String>,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let target = target.into();
        let label = format!("human_preempt_begin(target={target})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::HumanPreemptBegin {
                    target,
                    session_id: session_id.into(),
                    owner_id: owner_id.into(),
                    cause,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected human_preempt_begin response: {other:?}"),
            }),
        }
    }

    pub async fn human_gesture_end(
        &self,
        target: impl Into<String>,
        session_id: impl Into<String>,
        cause: Option<String>,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let target = target.into();
        let label = format!("human_gesture_end(target={target})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::HumanGestureEnd {
                    target,
                    session_id: session_id.into(),
                    cause,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected human_gesture_end response: {other:?}"),
            }),
        }
    }

    pub async fn retry_release_inputs(
        &self,
        target: impl Into<String>,
    ) -> Result<Vec<String>, DeviceError> {
        let target = target.into();
        let label = format!("retry_release_inputs(target={target})");
        let resp = self
            .exchange_mutating(&label, DeviceIpcRequest::RetryReleaseInputs { target })
            .await?;
        match resp {
            DeviceIpcResponse::ReleasedAdapters(adapters) => Ok(adapters),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected retry_release_inputs response: {other:?}"),
            }),
        }
    }

    pub async fn observe(
        &self,
        target: impl Into<String>,
        options: ObserveOptions,
    ) -> Result<ObservedFrame, DeviceError> {
        self.observe_wire(target, options, None).await.map(Into::into)
    }

    /// Observe a target with an optional server-side [`ObserveOverlay`] and return
    /// the full [`WireObservedFrame`] including `applied_overlay` negotiation state.
    pub async fn observe_wire(
        &self,
        target: impl Into<String>,
        options: ObserveOptions,
        overlay: Option<ObserveOverlay>,
    ) -> Result<WireObservedFrame, DeviceError> {
        let resp = self
            .exchange(DeviceIpcRequest::Observe {
                target: target.into(),
                options,
                overlay: overlay.filter(|&ov| ov != ObserveOverlay::None),
            })
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        match resp {
            DeviceIpcResponse::Observed(frame) => Ok(frame),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected observe response: {other:?}"),
            }),
        }
    }

    /// Execute micro-actions over IPC, clearly separating pre-send transport errors
    /// ([`DeviceError::TransportBeforeDispatch`]) from post-send lost-receipt ambiguity
    /// ([`DeviceError::DeliveryUnknownAfterSend`]) (F05).
    pub async fn act(&self, envelope: ActionEnvelope) -> Result<ActionReceipt, DeviceError> {
        self.act_with_origin(envelope, ActorOrigin::Agent).await
    }

    /// Preview input explicitly selects `Human`; a host token alone never changes origin.
    pub async fn act_with_origin(
        &self,
        envelope: ActionEnvelope,
        origin: ActorOrigin,
    ) -> Result<ActionReceipt, DeviceError> {
        let label = format!("act(call_id={})", envelope.call_id);
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::Act {
                    envelope,
                    actor_origin: Some(origin),
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ActReceipt(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected act response: {other:?}"),
            }),
        }
    }

    pub async fn takeover(
        &self,
        target: impl Into<String>,
        actor: ActorOrigin,
        kind: ControlKind,
        owner_id: impl Into<String>,
        cause: Option<String>,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let target = target.into();
        let label = format!("takeover(target={target})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::Takeover {
                    target,
                    actor,
                    kind,
                    owner_id: owner_id.into(),
                    cause,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected takeover response: {other:?}"),
            }),
        }
    }

    pub async fn release_takeover(
        &self,
        target: impl Into<String>,
        actor: ActorOrigin,
        owner_id: Option<String>,
        cause: Option<String>,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let target = target.into();
        let label = format!("release_takeover(target={target})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::ReleaseTakeover {
                    target,
                    actor,
                    owner_id,
                    cause,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected release_takeover response: {other:?}"),
            }),
        }
    }

    pub async fn set_control_policy(
        &self,
        target: impl Into<String>,
        policy: ControlPolicy,
    ) -> Result<ControlState, DeviceError> {
        let target = target.into();
        let label = format!("set_control_policy(target={target})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::SetControlPolicy { target, policy },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlPolicy(s) => Ok(s),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected set_control_policy response: {other:?}"),
            }),
        }
    }

    pub async fn emergency_stop(
        &self,
        reason: impl Into<String>,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let resp = self
            .exchange_mutating(
                "emergency_stop",
                DeviceIpcRequest::EmergencyStop {
                    reason: reason.into(),
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected emergency_stop response: {other:?}"),
            }),
        }
    }

    pub async fn clear_emergency_stop(
        &self,
        actor: ActorOrigin,
    ) -> Result<ControlTransitionReceipt, DeviceError> {
        let resp = self
            .exchange_mutating(
                "clear_emergency_stop",
                DeviceIpcRequest::ClearEmergencyStop { actor },
            )
            .await?;
        match resp {
            DeviceIpcResponse::ControlTransition(r) => Ok(r),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected clear_emergency_stop response: {other:?}"),
            }),
        }
    }

    pub async fn list_windows(
        &self,
        target: Option<String>,
        query: Option<String>,
    ) -> Result<Vec<LocalWindowEntry>, DeviceError> {
        let resp = self
            .exchange(DeviceIpcRequest::ListWindows { target, query })
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        match resp {
            DeviceIpcResponse::Windows(w) => Ok(w),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected list_windows response: {other:?}"),
            }),
        }
    }

    pub async fn window_action(
        &self,
        target: Option<String>,
        action: impl Into<String>,
        window_id: impl Into<String>,
    ) -> Result<bool, DeviceError> {
        let action = action.into();
        let window_id = window_id.into();
        let label = format!("window_action({action}:{window_id})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::WindowAction {
                    target,
                    action,
                    window_id,
                },
            )
            .await?;
        match resp {
            DeviceIpcResponse::WindowActionResult { ok } => Ok(ok),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected window_action response: {other:?}"),
            }),
        }
    }

    /// Open a streaming `Watch` subscription over the dedicated sub-endpoint.
    pub async fn watch(
        &self,
        after_rev: u64,
        scope: CatalogScope,
    ) -> Result<tokio::sync::mpsc::Receiver<WatchEvent>, DeviceError> {
        let _op = self.session.tasks.token();
        if self.session.stop.is_cancelled() {
            return Err(DeviceError::Cancelled {
                reason: "device client disposed".into(),
            });
        }
        let mut stream = local_transport::connect(&self.endpoint)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let wire = DeviceIpcWireRequest {
            protocol_version: self.protocol_version,
            runtime_instance: self.runtime_instance,
            request: DeviceIpcRequest::Watch { after_rev, scope },
            host_token: self.host_token.clone(),
        };
        local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let client = self.clone();
        let stop = self.session.stop.clone();
        self.session.tasks.spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    () = tx.closed() => break,
                    frame = local_transport::receive_msgpack::<DeviceIpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                let Ok(DeviceIpcResponse::WatchEvent(ev)) = frame else {
                    break;
                };
                tokio::select! {
                    _ = stop.cancelled() => break,
                    result = tx.send(ev) => if result.is_err() { break; },
                }
            }
            client.drain_stream(&mut stream).await;
        });
        Ok(rx)
    }

    /// Open a streaming `dive.screen.v2` subscription over the dedicated sub-endpoint.
    pub async fn subscribe_screen(
        &self,
        binding: Binding,
        offer: ScreenOffer,
    ) -> Result<(ScreenReady, tokio::sync::mpsc::Receiver<ScreenEvent>), DeviceError> {
        self.subscribe_screen_for_session(binding, offer, None).await
    }

    /// Bind the screen lifetime to the corresponding `human_preempt_begin` session.
    pub async fn subscribe_screen_for_session(
        &self,
        binding: Binding,
        offer: ScreenOffer,
        session_id: Option<String>,
    ) -> Result<(ScreenReady, tokio::sync::mpsc::Receiver<ScreenEvent>), DeviceError> {
        let _op = self.session.tasks.token();
        if self.session.stop.is_cancelled() {
            return Err(DeviceError::Cancelled {
                reason: "device client disposed".into(),
            });
        }
        let channel_cap = offer.max_buffered_frames.max(1);
        let mut stream = local_transport::connect(&self.endpoint)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let wire = DeviceIpcWireRequest {
            protocol_version: self.protocol_version,
            runtime_instance: self.runtime_instance,
            request: DeviceIpcRequest::SubscribeScreen {
                binding,
                offer,
                session_id,
            },
            host_token: self.host_token.clone(),
        };
        local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let first: DeviceIpcResponse =
            local_transport::receive_msgpack(&mut stream, MAX_RESPONSE)
                .await
                .map_err(|e| DeviceError::AdapterFailure {
                    message: e.to_string(),
                })?;
        let ready = match first {
            DeviceIpcResponse::ScreenFrame(WireScreenStreamFrame::Ready(r)) => r,
            DeviceIpcResponse::Error(err) => return Err(err),
            other => {
                return Err(DeviceError::AdapterFailure {
                    message: format!("expected ScreenReady, got {other:?}"),
                });
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel(channel_cap);
        let client = self.clone();
        let stop = self.session.stop.clone();
        self.session.tasks.spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    () = tx.closed() => break,
                    frame = local_transport::receive_msgpack::<DeviceIpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                let Ok(DeviceIpcResponse::ScreenFrame(wire_ev)) = frame else {
                    break;
                };
                let ev = match wire_ev {
                    WireScreenStreamFrame::Media { wire_bytes } => {
                        match ScreenFramePacket::from_wire_bytes(&wire_bytes) {
                            Ok(pkt) => ScreenEvent::Frame(pkt),
                            Err(_) => break,
                        }
                    }
                    WireScreenStreamFrame::Meta(m) => ScreenEvent::Meta(m),
                    WireScreenStreamFrame::Lost(l) => ScreenEvent::Lost(l),
                    WireScreenStreamFrame::Takeover(c) => ScreenEvent::Takeover(c),
                    WireScreenStreamFrame::Closed { reason } => ScreenEvent::Closed { reason },
                    WireScreenStreamFrame::Ready(_) => continue,
                };
                tokio::select! {
                    _ = stop.cancelled() => break,
                    result = tx.send(ev) => if result.is_err() { break; },
                }
            }
            client.drain_stream(&mut stream).await;
        });
        Ok((ready, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::DeviceIpcClient;

    #[test]
    fn device_ipc_client_has_host_token_and_redacts_debug() {
        let plain = DeviceIpcClient::new("test-device-ipc");
        assert!(!plain.has_host_token());

        let authed = DeviceIpcClient::new("test-device-ipc").with_host_token("secret-token");
        assert!(authed.has_host_token());

        let debug_repr = format!("{authed:?}");
        assert!(
            debug_repr.contains("[REDACTED]"),
            "expected redacted token in Debug output, got: {debug_repr}"
        );
        assert!(
            !debug_repr.contains("secret-token"),
            "Debug output must not leak raw host token, got: {debug_repr}"
        );
    }

    #[test]
    fn ipc_observe_overlay_paints_grid_on_raw_rgba_and_marks_applied_overlay() {
        use crate::model::{
            Binding, FrameEncoding, FrameRef, FrameTransform, ObserveOverlay, ObservedFrame,
        };
        use cua_contract::Rect;
        use std::sync::Arc;
        use uuid::Uuid;

        let (w, h) = (100u32, 80u32);
        let solid_rgba: Vec<u8> = (0..(w * h)).flat_map(|_| [20u8, 30u8, 40u8, 255u8]).collect();
        let raw_frame = ObservedFrame {
            frame_ref: FrameRef {
                binding: Binding {
                    runtime_instance: Uuid::new_v4(),
                    key: "local:primary".to_owned(),
                    connection_generation: 1,
                    geometry_rev: 1,
                },
                observation_id: 1,
                source_seq: 1,
                captured_at_ms: 1_700_000_000_000,
                passive: false,
                transform: FrameTransform {
                    delivered_px: (w, h),
                    source_px: (w, h),
                    content_rect: Rect {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    },
                    crop_bounds: None,
                    rotation: 0,
                },
            },
            encoding: FrameEncoding::RgbaRaw,
            width: w,
            height: h,
            bytes: Arc::from(solid_rgba.clone()),
            pointer: None,
            active_window_title: None,
        };

        let wire_png = super::apply_ipc_observe_overlay(
            raw_frame.clone(),
            ObserveOverlay::Grid,
            FrameEncoding::Png,
            None,
        )
        .expect("grid overlay PNG");
        assert_eq!(wire_png.applied_overlay, Some(ObserveOverlay::Grid));
        assert_eq!(wire_png.encoding, FrameEncoding::Png);
        assert!(wire_png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = deskdive::frame::decode_rgba_image(&wire_png.bytes).expect("decode grid PNG");
        assert_eq!(decoded.dimensions(), (w, h));
        // Grid lines at 500/1000 must alter pixels relative to the solid background.
        let center_x = ((500.0 / 1000.0) * f64::from(w - 1)).round() as u32;
        assert_ne!(
            decoded.get_pixel(center_x, h / 2).0,
            [20, 30, 40, 255],
            "grid major line at 500 must be painted onto raster"
        );
        // Hash of gridded raster differs from ungridded raster.
        let plain_img =
            deskdive::frame::decode_rgba_image(&deskdive::frame::encode_image_view(
                &deskdive::frame::paint_grid_on_raw_rgba(solid_rgba.clone(), w, h).unwrap(),
                cua_contract::ImageFormat::Png,
                None,
            ).unwrap())
            .unwrap();
        assert_eq!(
            deskdive::frame::sampled_pixel_hash(&decoded),
            deskdive::frame::sampled_pixel_hash(&plain_img),
            "IPC grid overlay must match deskdive::frame::draw_grid_overlay identically"
        );

        // Also supports JPEG output directly after server-side grid painting.
        let wire_jpg = super::apply_ipc_observe_overlay(
            raw_frame,
            ObserveOverlay::Grid,
            FrameEncoding::Jpeg,
            Some(85),
        )
        .expect("grid overlay JPEG");
        assert_eq!(wire_jpg.applied_overlay, Some(ObserveOverlay::Grid));
        assert_eq!(wire_jpg.encoding, FrameEncoding::Jpeg);
        assert!(wire_jpg.bytes.starts_with(&[0xFF, 0xD8]));
    }
}
