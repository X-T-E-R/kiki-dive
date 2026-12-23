//! Realtime session framing (Gemini Live, Qwen Omni) and the outbound stream
//! controller that maps Skydive `computer.commands` batches onto operations.

pub mod gemini_live;
pub mod qwen_omni;
pub mod stream;

pub use gemini_live::{
    GEMINI_LIVE_API_PATH, GEMINI_LIVE_DEFAULT_MODEL, GeminiLiveConfig, ToolResponseItem, decode_audio_pcm, is_pcm_24k,
};
pub use qwen_omni::{QWEN_OMNI_DEFAULT_MODEL, QWEN_REALTIME_API_PATH, QwenOmniRealtimeConfig, endpoint_from_provider};
pub use stream::{
    AdmittedAction, CommandOutcome, EnqueueOutcome, OperationId, OutboundStreamItem, RealtimeStreamController,
    StreamBackpressureConfig,
};

/// Trimmed, non-empty system instruction text shared by realtime setup builders.
pub(crate) fn system_text(system: Option<&str>) -> Option<String> {
    system
        .map(str::trim)
        .filter(|system| !system.is_empty())
        .map(str::to_owned)
}
