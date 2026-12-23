//! Local voice engine runtime, adapters, and custom script/HTTP providers.
//!
//! Strictly gated behind `#[cfg(feature = "voice-hub")]` so the model-free bridge (`cua-kiki-bridge`
//! and `deskdive --no-default-features`) incurs zero dependency or binary overhead.

pub mod audio_norm;
pub mod audiocpp_server;
pub mod audiocpp_tts;
pub mod capabilities;
pub mod custom_http;
pub mod custom_script;
pub mod definitions;
pub mod process_tree;
pub mod receipts;
pub mod runtime;
pub mod self_test;
pub mod sherpa_asr;
pub mod sherpa_tts;
pub mod transcribe_asr;
pub mod transcribe_supervisor;

pub use capabilities::probe_host_capabilities;
pub use definitions::VoiceDefinitionStore;
pub use receipts::VoiceStoragePaths;
pub use runtime::VoiceRuntime;
