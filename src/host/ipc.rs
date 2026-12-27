use std::{io, sync::Arc};

use futures::{TryFutureExt, future::BoxFuture};

use super::{
    Host, HostError, HostObservation, IPC_PROTOCOL_VERSION, ObserveResult, ObserveToken,
    SubmissionOutcome, observation::crop,
};
use crate::{
    control::{CommandOutcome, ControlStatus, Envelope, GrantOwner, SessionResetOutcome, Update},
    daemon::{DaemonIpc, IpcRequest, IpcResponse},
    desktop::{CaptureRequest, Rect},
};

#[derive(Clone)]
pub struct IpcHost {
    ipc: Arc<dyn DaemonIpc>,
}

impl IpcHost {
    pub fn new(ipc: Arc<dyn DaemonIpc>) -> Self {
        Self { ipc }
    }

    /// Underlying daemon IPC client sharing the same endpoint.
    #[must_use]
    pub fn ipc(&self) -> Arc<dyn DaemonIpc> {
        Arc::clone(&self.ipc)
    }

    /// Only an absent listener permits starting a standalone owner.
    pub async fn attach(ipc: Arc<dyn DaemonIpc>) -> Result<Option<Self>, HostError> {
        let host = Self::new(ipc);
        match host.status().await {
            Ok(_) => Ok(Some(host)),
            Err(HostError::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn request(&self, request: IpcRequest) -> Result<IpcResponse, HostError> {
        self.check_reply(self.ipc.request(request).await).await
    }

    async fn check_reply(&self, reply: io::Result<IpcResponse>) -> Result<IpcResponse, HostError> {
        let response = reply.map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                HostError::Unavailable(
                    "IPC request timed out. Outcome unknown. Check status before retrying.".into(),
                )
            } else {
                HostError::Io(e)
            }
        })?;
        match response {
            IpcResponse::Busy { owner } => Err(HostError::Busy(owner)),
            IpcResponse::Error { code, message } => Err(match code.as_str() {
                "protocol_mismatch" => HostError::ProtocolMismatch(message),
                "invalid_request" | "invalid_data" => HostError::Invalid(message),
                "blocked" => {
                    // A read-only status query is safe even after a failed mutation.
                    match self.ipc.request(IpcRequest::Status).await? {
                        IpcResponse::Status(status) => HostError::Blocked(status.session.state),
                        _ => HostError::Unavailable(message),
                    }
                }
                _ => HostError::Unavailable(message),
            }),
            reply => Ok(reply),
        }
    }

    async fn legacy_observation(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<ObserveResult, HostError> {
        let Some(roi) = roi else {
            return self.observe(request, None).await.map(ObserveResult::Full);
        };
        // ObserveRoi used to validate the crop but send the entire display.
        // Keep legacy decoding and scaling out of the normal path.
        let max_size = request.max_size.take();
        let mut obs = self.observe(request.clone(), Some(roi)).await?;
        let bounds = obs.bounds;
        if roi.width == 0
            || roi.height == 0
            || !bounds.contains(roi.x, roi.y)
            || roi.width > bounds.width - roi.x.abs_diff(bounds.x)
            || roi.height > bounds.height - roi.y.abs_diff(bounds.y)
        {
            return Err(crate::control::ControlError::InvalidRoi {
                monitor_id: request.monitor_id,
                bounds,
            }
            .into());
        }
        tokio::task::spawn_blocking(move || {
            let frame = image::load_from_memory(&obs.image)?.into_rgba8();
            let cropped = crop(&frame, bounds, roi, max_size);
            obs.image.clear();
            image::codecs::jpeg::JpegEncoder::new(&mut obs.image).encode_image(&cropped)?;
            Ok::<_, image::ImageError>(ObserveResult::Full(obs))
        })
        .await
        .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        .map_err(|e| HostError::Unavailable(e.to_string()))
    }

    /// Session controls and older v2 daemons only acknowledge acceptance.
    pub async fn command(&self, request: IpcRequest) -> Result<Option<CommandOutcome>, HostError> {
        if !matches!(
            request,
            IpcRequest::Prompt { .. } | IpcRequest::Pause | IpcRequest::Resume | IpcRequest::Stop
        ) {
            return Err(HostError::Invalid("Expected session command".into()));
        }
        match self.request(request).await? {
            IpcResponse::CommandOutcome(outcome) => Ok(Some(outcome)),
            IpcResponse::Accepted => Ok(None),
            _ => Err(HostError::Unavailable(
                "Unexpected IPC command response".into(),
            )),
        }
    }
}

impl Host for IpcHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move {
            match self.request(IpcRequest::Status).await? {
                IpcResponse::Status(status) => {
                    if status
                        .instance
                        .is_none_or(|i| i.protocol_version != IPC_PROTOCOL_VERSION)
                    {
                        return Err(HostError::ProtocolMismatch(format!(
                            "Upgrade daemon to IPC v{IPC_PROTOCOL_VERSION}"
                        )));
                    }
                    Ok(status.session)
                }
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC status response".into(),
                )),
            }
        })
    }

    fn observe(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            let req = match roi {
                Some(roi) => IpcRequest::ObserveRoi { request, roi },
                None => IpcRequest::Observe(request),
            };
            full_observation(self.request(req).await?)
        })
    }

    fn observe_since(
        &self,
        request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            let reply = self
                .ipc
                .request(IpcRequest::ObserveSince {
                    request: request.clone(),
                    roi,
                    since,
                })
                .await;
            // Earlier v2 listeners can also close the stream on an unknown variant.
            // Only this read-only operation can fall back. Never retry a timeout.
            if matches!(&reply, Ok(IpcResponse::Error { code, .. }) if matches!(code.as_str(), "protocol_mismatch" | "unavailable"))
                || matches!(&reply, Err(e) if e.kind() == io::ErrorKind::UnexpectedEof)
            {
                return self.legacy_observation(request, roi).await;
            }
            match self.check_reply(reply).await? {
                IpcResponse::ObservationUnchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                } => Ok(ObserveResult::Unchanged {
                    observation_id,
                    bounds,
                    monitors,
                    active_window,
                    pointer,
                    digest,
                }),
                reply => full_observation(reply).map(ObserveResult::Full),
            }
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            match self
                .request(IpcRequest::Submit {
                    envelope,
                    update,
                    owner,
                })
                .await?
            {
                IpcResponse::Submitted(outcome) => Ok(outcome),
                _ => Err(HostError::ProtocolMismatch(
                    "Expected a typed IPC v2 submission outcome".into(),
                )),
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Pause).map_ok(drop))
    }

    fn cancel_command(
        &self,
        owner: Option<GrantOwner>,
        command_id: Option<String>,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            match self
                .request(IpcRequest::CancelCommand { owner, command_id })
                .await?
            {
                IpcResponse::Accepted => Ok(()),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC cancel_command response".into(),
                )),
            }
        })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Resume).map_ok(drop))
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(self.command(IpcRequest::Stop).map_ok(drop))
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            match self.request(IpcRequest::ResetSession).await? {
                IpcResponse::Reset(outcome) => Ok(outcome),
                _ => Err(HostError::Unavailable(
                    "Unexpected IPC reset response".into(),
                )),
            }
        })
    }
}

fn full_observation(reply: IpcResponse) -> Result<HostObservation, HostError> {
    match reply {
        IpcResponse::Observation {
            observation_id,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        } if !image.is_empty() => Ok(HostObservation {
            observation_id,
            bounds,
            image,
            monitors,
            active_window,
            pointer,
        }),
        _ => Err(HostError::Unavailable(
            "Unexpected IPC observation response".into(),
        )),
    }
}
