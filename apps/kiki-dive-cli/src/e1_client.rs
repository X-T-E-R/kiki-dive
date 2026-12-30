//! Shared E1 core IPC client for `kikidive` subcommands (`skydive`, `brain-run`,
//! and future Stage 1B / Stage 2 commands).
//!
//! Wraps [`kiki_dive_runtime::daemon::CoreLocalIpcClient`] with typed request/response
//! decoding so callers never duplicate status/lease/observe/submit/stop plumbing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use divekit_contract::{
    BROWSER_DEFAULT_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS, BROWSER_MIN_TIMEOUT_MS, BatchReceipt,
    BrowserCall, BrowserReceipt, BrowserRequest, CaptureRequest, ClientIdentity, CoexistencePolicy,
    ControlStatus, CoreAction, CoreIpcRequest, CoreIpcResponse, DesktopDirect,
    DesktopDirectResponse, Envelope, ExecutionReceipt,
    GrantOwner, InputDomain, InstanceMetadata, IpcErrorCode, LeaseToken, MonitorInfo,
    ObservationMeta, ObserveViewRequest, PointerState, Rect, ResidentRouteInfo,
    ServiceCapabilities, StopReport, WindowInfo,
};
use kiki_dive_runtime::daemon::{CoreLocalIpcClient, DaemonIpc as _};
use thiserror::Error;
use uuid::Uuid;

/// Typed E1 client failure surfaced to `kikidive` CLI subcommands.
#[derive(Debug, Error)]
pub enum E1ClientError {
    #[error("could not reach the E1 service: {0}")]
    Transport(String),
    #[error("the desktop is controlled by another E1 client ({0:?})")]
    Busy(GrantOwner),
    #[error("E1 error ({code}): {message}")]
    Ipc { code: IpcErrorCode, message: String },
    #[error("unexpected E1 response: {0}")]
    UnexpectedResponse(String),
}

impl E1ClientError {
    pub fn code_str(&self) -> &'static str {
        match self {
            Self::Transport(_) => "e1_unreachable",
            Self::Busy(_) => "e1_busy",
            Self::Ipc { code, .. } => code.as_str(),
            Self::UnexpectedResponse(_) => "unexpected_response",
        }
    }
}

/// Full status snapshot returned by `CoreIpcRequest::Status`.
#[derive(Clone, Debug)]
pub struct E1StatusSnapshot {
    pub session: ControlStatus,
    pub coexistence: CoexistencePolicy,
    pub instance: InstanceMetadata,
    pub capabilities: ServiceCapabilities,
    pub route: Option<ResidentRouteInfo>,
}

/// Full desktop observation returned by `CoreIpcRequest::Observe` or `ObservePassive`.
#[derive(Clone, Debug)]
pub struct E1Observation {
    pub observation_id: u64,
    pub bounds: Rect,
    pub image: Vec<u8>,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
    pub pointer: Option<PointerState>,
}

/// Settled response from `CoreIpcRequest::Submit`.
#[derive(Clone, Debug)]
pub enum E1SubmitOutcome {
    Submitted(ExecutionReceipt),
    BatchSubmitted(BatchReceipt),
    Planned {
        observation_id: Option<u64>,
        planned_steps: Option<usize>,
    },
    Accepted,
}

/// Shared E1 core IPC client reused across `kikidive` subcommands.
#[derive(Clone)]
pub struct E1Client {
    inner: CoreLocalIpcClient,
}

impl E1Client {
    pub fn new(endpoint: PathBuf) -> Self {
        Self {
            inner: CoreLocalIpcClient::new(endpoint),
        }
    }

    pub fn from_inner(inner: CoreLocalIpcClient) -> Self {
        Self { inner }
    }

    pub fn endpoint(&self) -> &Path {
        self.inner.endpoint()
    }

    pub fn inner(&self) -> &CoreLocalIpcClient {
        &self.inner
    }

    async fn send(&self, request: CoreIpcRequest) -> Result<CoreIpcResponse, E1ClientError> {
        self.inner
            .request(request)
            .await
            .map_err(|error| E1ClientError::Transport(error.to_string()))
    }

    pub async fn status_full(&self) -> Result<E1StatusSnapshot, E1ClientError> {
        match self.send(CoreIpcRequest::Status).await? {
            CoreIpcResponse::Status {
                session,
                coexistence,
                instance,
                capabilities,
                route,
            } => Ok(E1StatusSnapshot {
                session,
                coexistence,
                instance,
                capabilities,
                route,
            }),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Status, got {other:?}"
            ))),
        }
    }

    pub async fn status(&self) -> Result<ControlStatus, E1ClientError> {
        Ok(self.status_full().await?.session)
    }

    pub async fn capabilities(&self) -> Result<ServiceCapabilities, E1ClientError> {
        Ok(self.status_full().await?.capabilities)
    }

    pub async fn observe(&self, capture: CaptureRequest) -> Result<E1Observation, E1ClientError> {
        self.decode_observation(self.send(CoreIpcRequest::Observe(capture)).await?)
    }

    /// Read-only video must not advance the observation pool of a concurrent writer.
    pub(crate) async fn observe_video(
        &self,
        capture: CaptureRequest,
        input_enabled: bool,
    ) -> Result<E1Observation, E1ClientError> {
        if input_enabled {
            self.observe(capture).await
        } else {
            self.observe_passive(capture).await
        }
    }

    pub async fn observe_passive(
        &self,
        capture: CaptureRequest,
    ) -> Result<E1Observation, E1ClientError> {
        self.decode_observation(self.send(CoreIpcRequest::ObservePassive(capture)).await?)
    }

    fn decode_observation(
        &self,
        response: CoreIpcResponse,
    ) -> Result<E1Observation, E1ClientError> {
        match response {
            CoreIpcResponse::Observation {
                observation_id,
                bounds,
                image,
                monitors,
                active_window,
                pointer,
            } => Ok(E1Observation {
                observation_id,
                bounds,
                image,
                monitors,
                active_window,
                pointer,
            }),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Observation, got {other:?}"
            ))),
        }
    }

    pub async fn observe_view(
        &self,
        request: ObserveViewRequest,
    ) -> Result<(ObservationMeta, Vec<u8>), E1ClientError> {
        match self.send(CoreIpcRequest::ObserveView(request)).await? {
            CoreIpcResponse::ObservationView { meta, image } => Ok((meta, image)),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected ObservationView, got {other:?}"
            ))),
        }
    }

    /// Truly passive observation view: never steals focus and never advances the
    /// foreground writer's `observation_id` (Operator v2 `observe` mode).
    pub async fn observe_view_passive(
        &self,
        request: ObserveViewRequest,
    ) -> Result<(ObservationMeta, Vec<u8>), E1ClientError> {
        let client = kiki_dive_runtime::daemon::LocalIpcClient::new(self.endpoint().to_path_buf());
        match client
            .request(kiki_dive_runtime::daemon::IpcRequest::ObserveViewPassive(request))
            .await
            .map_err(|err| E1ClientError::Transport(err.to_string()))?
        {
            kiki_dive_runtime::daemon::IpcResponse::ObservationView { meta, image } => Ok((meta, image)),
            kiki_dive_runtime::daemon::IpcResponse::Error { message, .. } => Err(E1ClientError::Ipc {
                code: IpcErrorCode::ControlUnavailable,
                message,
            }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected ObservationView, got {other:?}"
            ))),
        }
    }

    /// Enumerate visible top-level window titles via read-only E1 `DesktopDirect::ListWindows`.
    /// Returns `None` when the backend does not support window enumeration (fail-closed -> `Unknown`),
    /// and `Some(titles)` when complete enumeration succeeded.
    pub async fn list_visible_window_titles(&self) -> Option<Vec<String>> {
        let wire = CoreIpcRequest::DesktopDirect {
            lease: None,
            envelope: None,
            request: DesktopDirect::ListWindows { query: None },
        };
        match self.send(wire).await {
            Ok(CoreIpcResponse::DesktopDirect(DesktopDirectResponse::Outcome(outcome)))
                if outcome.ok =>
            {
                Some(outcome.windows.into_iter().map(|w| w.title).collect())
            }
            _ => None,
        }
    }

    pub async fn acquire_lease(
        &self,
        holder: ClientIdentity,
        domain: InputDomain,
        ttl_ms: Option<u64>,
    ) -> Result<LeaseToken, E1ClientError> {
        match self
            .send(CoreIpcRequest::AcquireLease {
                holder,
                domain,
                ttl_ms,
            })
            .await?
        {
            CoreIpcResponse::LeaseGranted(lease) => Ok(lease),
            CoreIpcResponse::Busy { owner } => Err(E1ClientError::Busy(owner)),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected LeaseGranted, got {other:?}"
            ))),
        }
    }

    pub async fn release_lease(&self, lease: &LeaseToken) -> Result<(), E1ClientError> {
        match self
            .send(CoreIpcRequest::ReleaseLease {
                lease_id: lease.lease_id,
                holder: lease.holder.clone(),
            })
            .await?
        {
            CoreIpcResponse::LeaseReleased => Ok(()),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected LeaseReleased, got {other:?}"
            ))),
        }
    }

    pub async fn submit(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        action: CoreAction,
    ) -> Result<E1SubmitOutcome, E1ClientError> {
        match self
            .send(CoreIpcRequest::Submit {
                lease,
                envelope,
                action,
            })
            .await?
        {
            CoreIpcResponse::Submitted { receipt } => Ok(E1SubmitOutcome::Submitted(receipt)),
            CoreIpcResponse::BatchSubmitted { receipt } => {
                Ok(E1SubmitOutcome::BatchSubmitted(receipt))
            }
            CoreIpcResponse::Planned {
                observation_id,
                planned_steps,
            } => Ok(E1SubmitOutcome::Planned {
                observation_id,
                planned_steps,
            }),
            CoreIpcResponse::Accepted => Ok(E1SubmitOutcome::Accepted),
            CoreIpcResponse::Busy { owner } => Err(E1ClientError::Busy(owner)),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Submit response, got {other:?}"
            ))),
        }
    }

    pub async fn submit_batch(
        &self,
        lease: LeaseToken,
        envelope: Envelope,
        steps: Vec<CoreAction>,
    ) -> Result<BatchReceipt, E1ClientError> {
        match self
            .submit(lease, envelope, CoreAction::Batch { steps })
            .await?
        {
            E1SubmitOutcome::BatchSubmitted(receipt) => Ok(receipt),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected BatchSubmitted, got {other:?}"
            ))),
        }
    }

    pub async fn stop(&self) -> Result<StopReport, E1ClientError> {
        match self.send(CoreIpcRequest::Stop).await? {
            CoreIpcResponse::Stopped(report) => Ok(report),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Stopped, got {other:?}"
            ))),
        }
    }

    /// Preempts only the currently active in-flight batch/direct action and releases held
    /// inputs without latching emergency stop (`SessionState::Terminated`).
    pub async fn cancel_active(
        &self,
        lease: Option<LeaseToken>,
    ) -> Result<(bool, bool), E1ClientError> {
        match self.send(CoreIpcRequest::CancelActive { lease }).await? {
            CoreIpcResponse::ActiveCancelled {
                cancelled,
                cleanup_confirmed,
            } => Ok((cancelled, cleanup_confirmed)),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected ActiveCancelled, got {other:?}"
            ))),
        }
    }

    pub async fn pause(&self) -> Result<(), E1ClientError> {
        self.expect_accepted(self.send(CoreIpcRequest::Pause).await?)
    }

    pub async fn resume(&self) -> Result<(), E1ClientError> {
        self.expect_accepted(self.send(CoreIpcRequest::Resume).await?)
    }

    pub async fn reset_session(&self) -> Result<(), E1ClientError> {
        self.expect_accepted(self.send(CoreIpcRequest::ResetSession).await?)
    }

    pub async fn update_coexistence(&self, policy: CoexistencePolicy) -> Result<(), E1ClientError> {
        self.expect_accepted(self.send(CoreIpcRequest::UpdateCoexistence(policy)).await?)
    }

    pub async fn browser_call(&self, call: BrowserCall) -> Result<BrowserReceipt, E1ClientError> {
        // Align the client IPC read timeout with the browser script's budget
        // (120 s default, up to 600 s) plus headroom for process shutdown and
        // receipt framing so long scripts are never prematurely reported as a
        // transport failure while still executing on the daemon.
        let ipc_timeout = match &call.request {
            BrowserRequest::Run { timeout_ms, .. } => {
                let script_ms = timeout_ms
                    .unwrap_or(BROWSER_DEFAULT_TIMEOUT_MS)
                    .clamp(BROWSER_MIN_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS);
                Duration::from_millis(script_ms).saturating_add(Duration::from_secs(15))
            }
            BrowserRequest::Status => Duration::from_secs(30),
        };
        let command_id = call.command_id;
        let caller = call.caller.clone();
        let client = CoreLocalIpcClient::new(self.inner.endpoint()).with_timeout(ipc_timeout);
        let response = match client.request(CoreIpcRequest::Browser(call)).await {
            Ok(response) => response,
            Err(error) => {
                // Server disconnect handling already cancels in-flight commands;
                // send an explicit cancel as well so no child lingers.
                let _ = self.browser_cancel(command_id, caller).await;
                return Err(E1ClientError::Transport(error.to_string()));
            }
        };
        match response {
            CoreIpcResponse::Browser(receipt) => Ok(receipt),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Browser receipt, got {other:?}"
            ))),
        }
    }

    pub async fn browser_cancel(
        &self,
        command_id: Uuid,
        caller: ClientIdentity,
    ) -> Result<BrowserReceipt, E1ClientError> {
        match self
            .send(CoreIpcRequest::BrowserCancel { command_id, caller })
            .await?
        {
            CoreIpcResponse::Browser(receipt) => Ok(receipt),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Browser receipt, got {other:?}"
            ))),
        }
    }

    fn expect_accepted(&self, response: CoreIpcResponse) -> Result<(), E1ClientError> {
        match response {
            CoreIpcResponse::Accepted => Ok(()),
            CoreIpcResponse::Error { code, message } => Err(E1ClientError::Ipc { code, message }),
            other => Err(E1ClientError::UnexpectedResponse(format!(
                "expected Accepted, got {other:?}"
            ))),
        }
    }
}
