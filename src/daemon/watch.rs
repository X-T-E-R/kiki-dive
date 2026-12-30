//! Passive condition notifications. Each resident worker owns its comparison baseline.

use std::{sync::Arc, time::Duration};

use divekit_frame::FrameGate;
use crate::{
    config::{AppConfig, WatchConfig},
    control::{ControlConfig, ExecutionMode},
    desktop::{CaptureRequest, DesktopBackend, Observation},
    models::{
        ConditionInput, ConditionVerdict, Ctx, Decider, DecisionPlan, DisclosureTier,
        ResolvedRoute, SessionMeter, Tariff,
    },
    overlay::Overlay,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::watch,
    time::{Instant, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchState {
    #[default]
    Idle,
    Watching,
    Matched,
    LocalOnly,
    Unavailable,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchStatus {
    pub state: WatchState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_match_ms: Option<u64>,
    #[serde(default)]
    pub calls_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub struct Watcher {
    config: WatchConfig,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    request: CaptureRequest,
    decider: Arc<dyn Decider>,
    route: Option<ResolvedRoute>,
    meter: SessionMeter,
    timeout: Duration,
    status: watch::Sender<WatchStatus>,
    power_gate: Option<watch::Receiver<bool>>,
}

fn is_free_local(route: &ResolvedRoute) -> bool {
    route.disclosure == DisclosureTier::Local
        && route.engine.is_known_local_engine()
        && route.tariff == Some(Tariff::FreeLocal)
}

impl Watcher {
    /// Use the plan and meter that were bound to this exact decider. A local
    /// first composite can still upload a frame to its secondary route.
    pub fn new(
        app: &AppConfig,
        plan: DecisionPlan,
        meter: SessionMeter,
        decider: Arc<dyn Decider>,
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
    ) -> Self {
        let config = app.watch.clone();
        let mut status = WatchStatus::default();
        if config.enabled && config.condition.is_some() {
            status.condition.clone_from(&config.condition);
            status.state = WatchState::Watching;
            match &plan {
                DecisionPlan::Disabled => status.unavailable("Decider disabled"),
                DecisionPlan::Local => {}
                DecisionPlan::Composite { remote, .. } => {
                    let free_local = is_free_local(remote);
                    if !free_local && !config.allow_remote {
                        status.state = WatchState::LocalOnly;
                    } else if !remote.capabilities.decision_vision {
                        status.unavailable("Decider lacks visual condition support");
                    }
                }
            }
        }
        let control = ControlConfig::from(app);
        let mut request = control.capture;
        let mut timeout = control.model_timeout;
        let route = match plan {
            DecisionPlan::Composite { remote, .. } => {
                request.max_size = remote
                    .vision_max_edge
                    .filter(|&edge| edge > 0)
                    .map(|edge| (edge, edge));
                timeout = Duration::from_secs(remote.timeout_secs);
                Some(remote)
            }
            _ => None,
        };
        Self {
            config,
            desktop,
            overlay,
            request,
            decider,
            route,
            meter,
            timeout,
            status: watch::channel(status).0,
            power_gate: None,
        }
    }

    /// Gates passive screen capture and decider calls on the unified assistant power state.
    /// When the power gate reports `false`, zero screenshots and zero decider calls occur.
    pub fn with_power_gate(mut self, power_gate: watch::Receiver<bool>) -> Self {
        self.power_gate = Some(power_gate);
        self
    }

    pub(super) fn subscribe(&self) -> watch::Receiver<WatchStatus> {
        self.status.subscribe()
    }

    pub(super) fn status(&self) -> WatchStatus {
        self.status.borrow().clone()
    }

    async fn capture(&self, cancel: &CancellationToken) -> Option<Observation> {
        // Some surfaces exclude the HUD natively, others require a synchronized
        // hide. Balance it even on capture failure, cancellation or timeout.
        let frame = if self.overlay.hide_for_capture().await.is_ok() {
            if self.timeout.is_zero() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    frame = self.desktop.observe_passive(self.request.clone()) => frame.ok(),
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    frame = timeout(self.timeout, self.desktop.observe_passive(self.request.clone())) => frame.ok().and_then(Result::ok),
                }
            }
        } else {
            None
        };
        self.overlay.restore_after_capture().await.ok()?;
        frame
    }

    pub(super) async fn run(&self, cancel: CancellationToken) {
        let mut status = self.status();
        if status.state != WatchState::Watching {
            return;
        }
        let Some(condition) = &self.config.condition else {
            return;
        };
        let mut gate = FrameGate::default();
        let interval = Duration::from_millis(self.config.interval_ms);
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut delay = Duration::ZERO;
        let mut power_rx = self.power_gate.clone();

        struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                if let Some(handle) = self.0.take() {
                    handle.abort();
                }
            }
        }

        loop {
            if let Some(rx) = power_rx.as_mut() {
                while !*rx.borrow_and_update() {
                    let mut idle_status = status.clone();
                    idle_status.state = WatchState::Idle;
                    idle_status.note = None;
                    self.publish(&idle_status);
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        changed = rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                        }
                    }
                    delay = Duration::ZERO;
                }
            }
            if delay.is_zero() {
                tokio::task::yield_now().await;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = async {
                    match power_rx.as_mut() {
                        Some(rx) => {
                            let _ = rx.changed().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                }, if power_rx.is_some() => {
                    continue;
                }
                _ = tokio::time::sleep(delay) => {},
            }
            if power_rx.as_ref().is_some_and(|rx| !*rx.borrow()) {
                continue;
            }
            // Sleep between samples. Slow capture or inference never creates a backlog.
            delay = interval;
            if self.overlay.active_trusted().is_some() {
                continue;
            }
            // One sample-scoped cancellation token covers capture, scan, and remote decide,
            // and cancels immediately whenever assistant power transitions to Off.
            let sample_cancel = cancel.child_token();
            let _power_off_guard = AbortOnDrop(power_rx.clone().map(|mut rx| {
                let child = sample_cancel.clone();
                tokio::spawn(async move {
                    while *rx.borrow_and_update() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                    child.cancel();
                })
            }));
            let capture_res = self.capture(&sample_cancel).await;
            if sample_cancel.is_cancelled() || cancel.is_cancelled() {
                continue;
            }
            let Some(frame) = capture_res else {
                let mut unavailable = status.clone();
                unavailable.unavailable("Passive capture unavailable");
                self.publish(&unavailable);
                continue;
            };
            // Keep the full-raster signature scan off the input-monitor runtime.
            let scan_gate = std::mem::take(&mut gate);
            let scan = tokio::task::spawn_blocking(move || {
                let mut scan_gate = scan_gate;
                let changed = scan_gate.observe(&frame).dirty_rect.is_some();
                (scan_gate, frame, changed)
            });
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = sample_cancel.cancelled() => continue,
                result = scan => result,
            };
            let Ok((baseline, frame, changed)) = result else {
                status.unavailable("Frame comparison unavailable");
                self.publish(&status);
                return;
            };
            gate = baseline;
            if sample_cancel.is_cancelled() || power_rx.as_ref().is_some_and(|rx| !*rx.borrow()) {
                continue;
            }
            if !changed {
                self.publish(&status);
                continue;
            }
            if let Some(route) = &self.route
                && route.tariff.is_none()
            {
                self.meter.mark_unpriced();
            }
            // Do not charge or retry an unchanged scene, even on uncertainty.
            gate.mark_sent(frame.observation_id);
            status.calls_used += 1;
            status.state = WatchState::Watching;
            status.note = None;
            self.publish(&status);
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = sample_cancel.cancelled() => continue,
                result = self.assess(&sample_cancel, &session_id, condition, frame) => result,
            };
            match result {
                Ok(ConditionVerdict::Match { .. }) => {
                    status.state = WatchState::Matched;
                    status.last_match_ms = Some(
                        std::time::UNIX_EPOCH
                            .elapsed()
                            .unwrap_or_default()
                            .as_millis() as u64,
                    );
                }
                Ok(ConditionVerdict::NoMatch { .. }) => {}
                Ok(ConditionVerdict::Uncertain { reason }) => status.unavailable(&reason),
                Err(reason) => status.unavailable(reason),
            }
            if self
                .config
                .max_calls
                .is_some_and(|limit| limit > 0 && status.calls_used >= limit)
            {
                if status.state == WatchState::Watching {
                    status.unavailable("Watch call limit reached");
                }
                self.status.send_replace(status);
                return;
            }
            self.publish(&status);
        }
        self.status.send_replace(WatchStatus::default());
    }

    fn publish(&self, status: &WatchStatus) {
        if *self.status.borrow() != *status {
            self.status.send_replace(status.clone());
        }
    }

    async fn assess(
        &self,
        cancel: &CancellationToken,
        session_id: &str,
        condition: &str,
        frame: Observation,
    ) -> Result<ConditionVerdict, &'static str> {
        let token = cancel.child_token();
        let _guard = token.clone().drop_guard();
        let deadline = if self.timeout.is_zero() {
            Instant::now() + Duration::from_secs(365 * 86_400)
        } else {
            Instant::now() + self.timeout
        };
        let ctx = Ctx {
            budget: None,
            memory: Default::default(),
            execution_mode: ExecutionMode::Guide,
            command_origin: None,
            session_id: session_id.to_owned(),
            generation_id: 0,
            deadline,
            cancellation_token: token,
        };
        let input = ConditionInput {
            frame: frame.frame,
            condition: condition.to_owned(),
        };
        if self.timeout.is_zero() {
            self.decider
                .assess_condition(ctx, input)
                .await
                .map_err(|_| "Condition assessment failed")
        } else {
            timeout_at(deadline, self.decider.assess_condition(ctx, input))
                .await
                .map_err(|_| "Condition assessment timed out")?
                .map_err(|_| "Condition assessment failed")
        }
    }
}

impl WatchStatus {
    fn unavailable(&mut self, reason: &str) {
        self.state = WatchState::Unavailable;
        self.note = Some(
            reason
                .chars()
                .filter(|c| !c.is_control())
                .take(256)
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{FakeDesktop, MonitorInfo, Rect},
        models::{
            AddressabilityVerdict, NoopDecider, RerankInput, RerankVerdict, Verdict,
            VerifyFramesInput, decider::Decision,
        },
        overlay::NoopOverlay,
    };
    use image::{Rgba, RgbaImage};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingDecider {
        inner: NoopDecider,
        assess_calls: Arc<AtomicUsize>,
        cancel: CancellationToken,
    }

    impl Decider for CountingDecider {
        fn addressability(&self, ctx: Ctx, transcript: String) -> Decision<AddressabilityVerdict> {
            self.inner.addressability(ctx, transcript)
        }
        fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
            self.inner.verify_frames(ctx, input)
        }
        fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
            self.inner.rerank_candidates(ctx, input)
        }
        fn assess_condition(
            &self,
            _ctx: Ctx,
            _input: ConditionInput,
        ) -> Decision<ConditionVerdict> {
            let n = self.assess_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= 2 {
                self.cancel.cancel();
            }
            Box::pin(std::future::ready(Ok(ConditionVerdict::NoMatch {
                reason: format!("call-{n}"),
            })))
        }
    }

    #[tokio::test]
    async fn watch_unlimited_calls_zero_timeout_and_exceeded_meter_do_not_preblock() {
        let mut app = AppConfig::default();
        app.watch.enabled = true;
        app.watch.condition = Some("screen changed".into());
        app.watch.interval_ms = 5;
        app.watch.max_calls = Some(0);
        app.control.model_timeout_secs = Some(0);

        let meter = SessionMeter::new(Some(1));
        meter.record_micro_usd(500);
        assert!(meter.exceeded(), "precondition: SessionMeter starts over limit");

        let desktop = Arc::new(
            FakeDesktop::with_monitors(vec![MonitorInfo {
                id: "primary".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            }])
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let decider = Arc::new(CountingDecider {
            inner: NoopDecider,
            assess_calls: Arc::clone(&calls),
            cancel: cancel.clone(),
        });

        let watcher = Watcher::new(
            &app,
            DecisionPlan::Local,
            meter,
            decider,
            desktop.clone(),
            Arc::new(NoopOverlay::default()),
        );
        assert_eq!(watcher.config.max_calls, Some(0));
        assert!(watcher.timeout.is_zero());

        // Mutate the frame in the background so FrameGate observes distinct changes across polls.
        let desktop_bg = Arc::clone(&desktop);
        let cancel_bg = cancel.clone();
        let mutator = tokio::spawn(async move {
            for step in 1u8..=40 {
                if cancel_bg.is_cancelled() {
                    break;
                }
                let frame = RgbaImage::from_pixel(
                    64,
                    64,
                    Rgba([step.wrapping_mul(37), step.wrapping_mul(73), 80, 255]),
                );
                let _ = desktop_bg.set_frame(frame);
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
        });

        tokio::time::timeout(Duration::from_secs(3), watcher.run(cancel.clone()))
            .await
            .expect("watcher should stop once CountingDecider cancels after 2 calls");
        mutator.abort();

        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "max_calls=Some(0) and exceeded SessionMeter must not pre-block watch assessments"
        );
    }
}
