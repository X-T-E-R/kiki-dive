//! Provider clients speak the same streaming event contract to control.
pub(crate) mod anthropic;
pub(crate) mod chat;
pub(crate) mod deepseek;
pub(crate) mod echo;
pub(crate) mod gemini_http;
pub(super) mod gemini_live;
pub mod history;
pub(super) mod media;
pub(crate) mod ollama;
pub(crate) mod openai_compat;
pub(crate) mod qwen_omni_realtime;
pub(crate) mod responses;
pub(super) mod tools;
pub(super) mod transport;

use std::sync::Arc;

use super::{Brain, BrainEvent, BrainInput, Ctx, Input, ModelError, Output, ProfileConfig};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptEpoch {
    pub connection_id: super::ConnectionId,
    pub prompt_epoch: history::EpochId,
}

/// Names the retiring socket and prefix. Neither is a turn or generation ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EpochRotation {
    pub connection_id: super::ConnectionId,
    pub prompt_epoch: history::EpochId,
    pub reason: history::EpochRotationReason,
}

impl EpochRotation {
    pub fn epoch(self) -> PromptEpoch {
        PromptEpoch {
            connection_id: self.connection_id,
            prompt_epoch: self.prompt_epoch,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MotorMode {
    Direct,
    Grounded,
    #[default]
    Unspecified,
}

struct Disabled;

impl Brain for Disabled {
    fn open(&self, _: Ctx, _: Input<BrainInput>) -> Output<BrainEvent> {
        Box::pin(futures::stream::once(async {
            Err(ModelError::Unavailable(
                "No brain selected. Choose a profile with --config.".into(),
            ))
        }))
    }
}

pub fn build(profile: &ProfileConfig, api_key: Option<&str>) -> Result<Arc<dyn Brain>, ModelError> {
    build_with_motor(profile, api_key, MotorMode::Unspecified)
}

pub(crate) fn build_with_motor(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    motor: MotorMode,
) -> Result<Arc<dyn Brain>, ModelError> {
    build_with_vision(profile, api_key, motor, Vision::default())
}

pub use media::Vision;

pub(crate) fn gemini_http_operational() -> bool {
    gemini_http::OPERATIONAL
}

/// Apply the selected brain role's viewport independently of motor and verify.
pub fn build_with_vision(
    profile: &ProfileConfig,
    api_key: Option<&str>,
    motor: MotorMode,
    vision: Vision,
) -> Result<Arc<dyn Brain>, ModelError> {
    if profile.adapter == "disabled" {
        return Ok(Arc::new(Disabled));
    }
    if profile.adapter == "qwen-omni-realtime" {
        return qwen_omni_realtime::build(profile, api_key, motor);
    }
    if profile.adapter == "gemini-live" {
        return Ok(Arc::new(gemini_live::Live::with_motor(
            profile, api_key, motor,
        )?));
    }
    if profile.adapter == "gemini-http" {
        return Ok(Arc::new(gemini_http::GeminiHttp::new(
            profile, api_key, motor, vision,
        )?));
    }
    if profile.adapter == "openai-responses" {
        return Ok(Arc::new(responses::Responses::new(
            profile, api_key, motor, vision,
        )?));
    }
    Ok(Arc::new(chat::Chat::new_with_motor(
        profile, api_key, motor, vision,
    )?))
}

/// Canonical session usage record owned by `cua_brain::catalog`.
pub use cua_brain::catalog::Usage;

#[derive(Clone, Default)]
pub(super) struct UsageMeter(Arc<std::sync::Mutex<Usage>>);

impl UsageMeter {
    pub(super) fn record_image(&self) {
        self.0.lock().unwrap().images_sent += 1;
    }

    pub(super) fn record_retry(&self) {
        let mut total = self.0.lock().unwrap();
        total.retries = total.retries.saturating_add(1);
    }

    pub(super) fn snapshot(&self) -> Usage {
        *self.0.lock().unwrap()
    }

    pub(super) fn record(&self, usage: &serde_json::Value) {
        self.0.lock().unwrap().record(usage);
    }
}

const MAX_RETRIES: usize = 2;
