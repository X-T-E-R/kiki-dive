//! Versioned `cua-devices` sub-endpoint IPC server and client.
//!
//! Directly reuses `deskdive::daemon::ipc::local_transport` (Windows SDDL
//! same-user named pipes / Unix 0o600 sockets + u32 BE bounded MessagePack
//! framing) without modifying Form A's `CoreIpcRequest` or creating a cycle.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cua_contract::InstanceMetadata;
use deskdive::daemon::ipc::local_transport::{
    self, LocalListener, MAX_REQUEST, MAX_RESPONSE, ServerStream,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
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

/// Baseline capabilities advertised by the Wave 0 `cua-devices` sub-endpoint
/// (actual handshake announcements are computed dynamically from [`DeviceRuntime`]).
pub const DEFAULT_DEVICE_CAPABILITIES: &[&str] = &[
    "catalog.snapshot.l0",
    "catalog.watch.v1",
    "lifecycle.v1",
    "arbiter.physical_domains.v1",
    "control.takeover.v1",
    "control.emergency_stop.v1",
    "observe.passive_isolated.v1",
    CAP_OBSERVE_OVERLAY_GRID_V1,
    "screen.dive_screen_v2",
    "local.desktop.v1",
];

fn append_ipc_capabilities(caps: &mut Vec<String>, extra: &[String]) {
    if !caps.iter().any(|c| c == CAP_OBSERVE_OVERLAY_GRID_V1) {
        caps.push(CAP_OBSERVE_OVERLAY_GRID_V1.to_owned());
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
    },
    ReleaseLease {
        lease_id: u64,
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
            } => f
                .debug_struct("Claim")
                .field("target_keys", target_keys)
                .field("owner_id", owner_id)
                .field("override_soft_takeover", override_soft_takeover)
                .finish(),
            Self::ReleaseLease { lease_id } => f
                .debug_struct("ReleaseLease")
                .field("lease_id", lease_id)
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
            Self::Act { envelope } => f.debug_struct("Act").field("envelope", envelope).finish(),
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
            Self::SubscribeScreen { binding, offer } => f
                .debug_struct("SubscribeScreen")
                .field("binding", binding)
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
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok(stream) => {
                                let rt = Arc::clone(&runtime);
                                let extra = Arc::clone(&extra_caps);
                                let htok = Arc::clone(&host_token);
                                let conn_cancel = cancel.child_token();
                                tokio::spawn(async move {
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
            Ok(())
        }))
    }
}

async fn wait_peer_eof(reader: &mut tokio::io::ReadHalf<ServerStream>) {
    let mut buf = [0u8; 16];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

async fn handle_connection(
    mut stream: ServerStream,
    runtime: Arc<DeviceRuntime>,
    extra_caps: Arc<Vec<String>>,
    host_token: Arc<String>,
    cancel: CancellationToken,
) -> io::Result<()> {
    let wire: DeviceIpcWireRequest =
        local_transport::receive_msgpack(&mut stream, MAX_REQUEST).await?;
    if wire.protocol_version != DEVICE_IPC_PROTOCOL_VERSION {
        let resp = DeviceIpcResponse::Error(DeviceError::ProtocolVersionMismatch {
            client_version: wire.protocol_version,
            server_version: DEVICE_IPC_PROTOCOL_VERSION,
        });
        return local_transport::send_msgpack(&mut stream, &resp, MAX_RESPONSE).await;
    }

    let is_trusted_host = wire
        .host_token
        .as_deref()
        .is_some_and(|t| !t.is_empty() && t == host_token.as_str());

    let (mut read_half, mut write_half) = tokio::io::split(stream);

    match wire.request {
        DeviceIpcRequest::Watch { after_rev, scope } => {
            let mut watcher = runtime.watch(after_rev, &scope);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    () = wait_peer_eof(&mut read_half) => break,
                    ev = watcher.recv() => {
                        let Some(ev) = ev else { break; };
                        let resp = DeviceIpcResponse::WatchEvent(ev);
                        if local_transport::send_msgpack(&mut write_half, &resp, MAX_RESPONSE).await.is_err() {
                            break;
                        }
                    }
                }
            }
            Ok(())
        }
        DeviceIpcRequest::SubscribeScreen { binding, offer } => {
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
            let ready_resp =
                DeviceIpcResponse::ScreenFrame(WireScreenStreamFrame::Ready(sub.ready().clone()));
            local_transport::send_msgpack(&mut write_half, &ready_resp, MAX_RESPONSE).await?;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    () = wait_peer_eof(&mut read_half) => break,
                    ev = sub.recv() => {
                        let Some(ev) = ev else { break; };
                        let wire_ev = match ev {
                            ScreenEvent::Frame(pkt) => WireScreenStreamFrame::Media {
                                wire_bytes: pkt.to_wire_bytes(),
                            },
                            ScreenEvent::Meta(meta) => WireScreenStreamFrame::Meta(meta),
                            ScreenEvent::Lost(lost) => WireScreenStreamFrame::Lost(lost),
                            ScreenEvent::Takeover(ctrl) => WireScreenStreamFrame::Takeover(ctrl),
                            ScreenEvent::Closed { reason } => WireScreenStreamFrame::Closed { reason },
                        };
                        if local_transport::send_msgpack(
                            &mut write_half,
                            &DeviceIpcResponse::ScreenFrame(wire_ev),
                            MAX_RESPONSE,
                        ).await.is_err() {
                            break;
                        }
                    }
                }
            }
            sub.close();
            Ok(())
        }
        other => {
            // F07: Propagate peer disconnect directly into `req_cancel` so cancelling/dropping
            // an IPC client cancels its connect waiter or active action cleanly.
            let req_cancel = cancel.child_token();
            let peer_cancel = req_cancel.clone();
            let peer_watch = tokio::spawn(async move {
                wait_peer_eof(&mut read_half).await;
                peer_cancel.cancel();
            });
            let response = dispatch_oneshot(
                other,
                &runtime,
                &extra_caps,
                is_trusted_host,
                req_cancel,
            )
            .await;
            peer_watch.abort();
            local_transport::send_msgpack(&mut write_half, &response, MAX_RESPONSE).await
        }
    }
}

async fn dispatch_oneshot(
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
        } => match runtime
            .claim_async(&target_keys, &owner_id, override_soft_takeover)
            .await
        {
            Ok(lease) => DeviceIpcResponse::Lease(lease),
            Err(err) => DeviceIpcResponse::Error(err),
        },
        DeviceIpcRequest::ReleaseLease { lease_id } => match runtime.release_lease(lease_id).await {
            Ok(()) => DeviceIpcResponse::LeaseReleased,
            Err(err) => DeviceIpcResponse::Error(err),
        },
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
        DeviceIpcRequest::Act { envelope } => {
            match runtime.act_with_trust(envelope, cancel, is_trusted_host).await {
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

/// Client for the versioned `cua-devices` sub-endpoint IPC.
#[derive(Clone)]
pub struct DeviceIpcClient {
    endpoint: PathBuf,
    timeout: Duration,
    protocol_version: u32,
    host_token: Option<String>,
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

    pub async fn exchange(&self, request: DeviceIpcRequest) -> io::Result<DeviceIpcResponse> {
        tokio::time::timeout(self.timeout, async {
            let mut stream = local_transport::connect(&self.endpoint).await?;
            let wire = DeviceIpcWireRequest {
                protocol_version: self.protocol_version,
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
    async fn exchange_mutating(
        &self,
        op_label: &str,
        request: DeviceIpcRequest,
    ) -> Result<DeviceIpcResponse, DeviceError> {
        let sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent_inner = std::sync::Arc::clone(&sent);
        let fut = async {
            let mut stream = local_transport::connect(&self.endpoint)
                .await
                .map_err(|e| DeviceError::TransportBeforeDispatch {
                    message: format!("{op_label}: {e}"),
                })?;
            let wire = DeviceIpcWireRequest {
                protocol_version: self.protocol_version,
                request,
                host_token: self.host_token.clone(),
            };
            local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST)
                .await
                .map_err(|e| DeviceError::TransportBeforeDispatch {
                    message: format!("{op_label}: {e}"),
                })?;
            sent_inner.store(true, std::sync::atomic::Ordering::Release);
            local_transport::receive_msgpack::<DeviceIpcResponse>(&mut stream, MAX_RESPONSE)
                .await
                .map_err(|e| DeviceError::DeliveryUnknownAfterSend {
                    message: format!("{op_label}: {e}"),
                })
        };
        match tokio::time::timeout(self.timeout, fut).await {
            Ok(res) => res,
            Err(_) => {
                if sent.load(std::sync::atomic::Ordering::Acquire) {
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
        let owner_id = owner_id.into();
        let label = format!("claim(owner={owner_id})");
        let resp = self
            .exchange_mutating(
                &label,
                DeviceIpcRequest::Claim {
                    target_keys,
                    owner_id,
                    override_soft_takeover,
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
        let label = format!("release_lease(lease_id={lease_id})");
        let resp = self
            .exchange_mutating(&label, DeviceIpcRequest::ReleaseLease { lease_id })
            .await?;
        match resp {
            DeviceIpcResponse::LeaseReleased => Ok(()),
            DeviceIpcResponse::Error(err) => Err(err),
            other => Err(DeviceError::AdapterFailure {
                message: format!("unexpected release_lease response: {other:?}"),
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
        let label = format!("act(call_id={})", envelope.call_id);
        let resp = self
            .exchange_mutating(&label, DeviceIpcRequest::Act { envelope })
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
        let mut stream = local_transport::connect(&self.endpoint)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let wire = DeviceIpcWireRequest {
            protocol_version: self.protocol_version,
            request: DeviceIpcRequest::Watch { after_rev, scope },
            host_token: self.host_token.clone(),
        };
        local_transport::send_msgpack(&mut stream, &wire, MAX_REQUEST)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    () = tx.closed() => break,
                    frame = local_transport::receive_msgpack::<DeviceIpcResponse>(&mut stream, MAX_RESPONSE) => frame,
                };
                let Ok(DeviceIpcResponse::WatchEvent(ev)) = frame else {
                    break;
                };
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        Ok(rx)
    }

    /// Open a streaming `dive.screen.v2` subscription over the dedicated sub-endpoint.
    pub async fn subscribe_screen(
        &self,
        binding: Binding,
        offer: ScreenOffer,
    ) -> Result<(ScreenReady, tokio::sync::mpsc::Receiver<ScreenEvent>), DeviceError> {
        let channel_cap = offer.max_buffered_frames.max(1);
        let mut stream = local_transport::connect(&self.endpoint)
            .await
            .map_err(|e| DeviceError::TransportBeforeDispatch {
                message: e.to_string(),
            })?;
        let wire = DeviceIpcWireRequest {
            protocol_version: self.protocol_version,
            request: DeviceIpcRequest::SubscribeScreen { binding, offer },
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
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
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
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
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
