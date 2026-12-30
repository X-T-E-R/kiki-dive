use futures::future::BoxFuture;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::{
    Host, HostError, HostObservation, ObserveResult, ObserveToken, Rejection, SubmissionOutcome,
    observation::crop,
};
use crate::{
    control::{
        ControlError, ControlHandle, ControlStatus, Envelope, GrantOwner, ResultMsg,
        SessionResetOutcome, SessionResetReason, SessionState, Update,
    },
    desktop::{CaptureRequest, Observation, Rect},
};

#[derive(Clone, Debug)]
pub struct LocalHost {
    control: ControlHandle,
    jpeg_encodes: Arc<AtomicU64>,
    monitor_id: Option<String>,
}

impl LocalHost {
    pub fn new(control: ControlHandle) -> Self {
        Self {
            control,
            jpeg_encodes: Default::default(),
            monitor_id: None,
        }
    }

    /// Actual JPEG encoder invocations across clones of this host.
    pub fn jpeg_encodes(&self) -> u64 {
        self.jpeg_encodes.load(Ordering::Relaxed)
    }

    pub fn with_monitor(mut self, monitor_id: Option<String>) -> Self {
        self.monitor_id = monitor_id;
        self
    }

    /// Preserve native geometry and pixels for local consumers (pointer checks,
    /// differential capture). Validate the crop before publishing its frame ID.
    pub async fn capture(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> Result<Observation, HostError> {
        request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
        match roi {
            Some(roi) => self.control.observe_roi(request, roi).await,
            None => self.control.observe(request).await,
        }
        .map_err(|error| match error {
            ControlError::Blocked(state) => HostError::Blocked(state),
            other => HostError::Control(other),
        })
    }

    pub fn control(&self) -> &ControlHandle {
        &self.control
    }
}

impl Host for LocalHost {
    fn status(&self) -> BoxFuture<'_, Result<ControlStatus, HostError>> {
        Box::pin(async move { Ok(self.control.client_status().await?) })
    }

    fn observe(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
    ) -> BoxFuture<'_, Result<HostObservation, HostError>> {
        Box::pin(async move {
            request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
            let mut capture = request.clone();
            if roi.is_some() {
                // Keep native source resolution so ROI crops come from raw pixels, not downscaled JPEGs.
                capture.max_size = None;
            }
            let obs = self.capture(capture, roi).await?;
            let encodes = self.jpeg_encodes.clone();
            tokio::task::spawn_blocking(move || {
                let cropped = roi.map(|r| crop(&obs.frame, obs.bounds, r, request.max_size));
                encode(obs, cropped, &encodes)
            })
            .await
            .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        })
    }

    fn observe_since(
        &self,
        mut request: CaptureRequest,
        roi: Option<Rect>,
        since: Option<ObserveToken>,
    ) -> BoxFuture<'_, Result<ObserveResult, HostError>> {
        Box::pin(async move {
            request.monitor_id = request.monitor_id.or_else(|| self.monitor_id.clone());
            let mut capture = request.clone();
            if roi.is_some() {
                // The action frame remains the full display. Resize only after cropping.
                capture.max_size = None;
            }
            let obs = self.capture(capture, roi).await?;
            let encodes = self.jpeg_encodes.clone();
            tokio::task::spawn_blocking(move || {
                let (cropped, token) = if let Some(r) = roi {
                    if let Ok(zoom) = divekit_frame::crop_observation_hd(&obs, r, request.max_size, 0) {
                        let tok = ObserveToken::from_zoom_crop(&obs, request, &zoom);
                        (Some(zoom.image), tok)
                    } else {
                        let img = crop(&obs.frame, obs.bounds, r, request.max_size);
                        let tok = ObserveToken::from_frame(&obs, request, Some(r), &img);
                        (Some(img), tok)
                    }
                } else {
                    let tok = ObserveToken::from_frame(&obs, request, None, &obs.frame);
                    (None, tok)
                };
                if since.as_ref() == Some(&token) {
                    return Ok(ObserveResult::Unchanged {
                        observation_id: obs.observation_id,
                        bounds: obs.bounds,
                        monitors: obs.monitors,
                        active_window: obs.active_window,
                        pointer: obs.pointer,
                        digest: token.raw_digest,
                    });
                }
                let mut full = encode(obs, cropped, &encodes)?;
                full.attach_token(&token)?;
                Ok(ObserveResult::Full(full))
            })
            .await
            .map_err(|_| HostError::Unavailable("capture encode task aborted".into()))?
        })
    }

    fn submit(
        &self,
        owner: Option<GrantOwner>,
        envelope: Envelope,
        update: Update,
    ) -> BoxFuture<'_, Result<SubmissionOutcome, HostError>> {
        Box::pin(async move {
            // An omitted wire owner must never bypass the execution grant.
            let res = self
                .control
                .submit_with_owner(owner.unwrap_or(GrantOwner::Cli), envelope, update)
                .await;
            match res {
                Err(ControlError::Busy(holder)) => Err(HostError::Busy(holder)),
                Err(ControlError::Blocked(state)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Blocked(state)))
                }
                Err(ControlError::Desktop(crate::desktop::DesktopError::Unavailable(reason))) => {
                    Err(HostError::Unavailable(reason))
                }
                Err(ControlError::InvalidRequest(msg)) => {
                    Ok(SubmissionOutcome::Rejected(Rejection::Invalid(msg)))
                }
                Err(ControlError::InvalidRoi { .. }) => Ok(SubmissionOutcome::Rejected(
                    Rejection::Invalid("invalid roi".into()),
                )),
                Err(err) => Ok(SubmissionOutcome::Rejected(Rejection::Failed(
                    err.to_string(),
                ))),
                Ok(msg) => {
                    let (pending, state) = if matches!(msg, ResultMsg::Nack { .. }) {
                        let st = self.control.client_status().await?;
                        (st.review_id, st.state)
                    } else {
                        (None, SessionState::Ready)
                    };
                    Ok(SubmissionOutcome::from_result(msg, pending, state))
                }
            }
        })
    }

    fn pause(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.pause().await?) })
    }

    fn cancel_command(
        &self,
        owner: Option<GrantOwner>,
        command_id: Option<String>,
    ) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move {
            let _ = self.control.cancel_active_command(owner, command_id).await?;
            Ok(())
        })
    }

    fn resume(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.resume().await?) })
    }

    fn stop(&self) -> BoxFuture<'_, Result<(), HostError>> {
        Box::pin(async move { Ok(self.control.stop().await?) })
    }

    fn reset_session(&self) -> BoxFuture<'_, Result<SessionResetOutcome, HostError>> {
        Box::pin(async move {
            Ok(self
                .control
                .reset_session(SessionResetReason::UserRequested)
                .await?)
        })
    }
}

fn encode(
    obs: Observation,
    cropped: Option<image::RgbaImage>,
    encodes: &AtomicU64,
) -> Result<HostObservation, HostError> {
    encodes.fetch_add(1, Ordering::Relaxed);
    let image = divekit_frame::encode_jpeg_rgba(
        cropped.as_ref().unwrap_or(&obs.frame),
        divekit_contract::DEFAULT_JPEG_QUALITY,
        divekit_contract::JpegSubsampling::S444,
    )
    .map_err(HostError::Unavailable)?;
    Ok(HostObservation {
        observation_id: obs.observation_id,
        bounds: obs.bounds,
        image,
        monitors: obs.monitors,
        active_window: obs.active_window,
        pointer: obs.pointer,
    })
}
