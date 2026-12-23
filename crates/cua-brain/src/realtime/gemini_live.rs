//! Gemini Live setup, media and function-response framing.
//!
//! Ported from `upstream lymvista/DeskDive (src/models/brain/gemini_live.rs)`, without the
//! socket driver: this module owns endpoint normalization and wire messages.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use crate::{
    local_guard::{self, LocalModePolicy},
    routing::{BrainError, ProfileConfig},
};

use super::system_text;

/// Remove JSON Schema `additionalProperties` recursively, as Gemini rejects it.
pub fn strip_additional_properties(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("additionalProperties");
            for child in map.values_mut() {
                strip_additional_properties(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_additional_properties(item);
            }
        }
        _ => {}
    }
}

pub const GEMINI_LIVE_API_PATH: &str = "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
pub const GEMINI_LIVE_DEFAULT_MODEL: &str = "gemini-4-live";

fn normalize_model(model: &str) -> String {
    let model = model.trim();
    let model = model.strip_prefix("models/").unwrap_or(model);
    if model.is_empty() {
        GEMINI_LIVE_DEFAULT_MODEL.to_owned()
    } else {
        model.to_owned()
    }
}

/// Validate and normalize a Gemini Live WebSocket endpoint.
pub fn normalize_endpoint(base: &str) -> Result<Url, BrainError> {
    let mut url = local_guard::parse_endpoint(base)?;
    if !matches!(url.scheme(), "ws" | "wss") {
        return Err(BrainError::Config(
            "Gemini Live endpoint must use ws:// or wss://".into(),
        ));
    }
    let path = url.path().trim_end_matches('/');
    let prefix = path.strip_suffix(GEMINI_LIVE_API_PATH).unwrap_or(path);
    url.set_path(&format!("{prefix}{GEMINI_LIVE_API_PATH}"));
    Ok(url)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeminiLiveConfig {
    pub endpoint: Url,
    pub model: String,
    pub stable_prefix: bool,
}

impl GeminiLiveConfig {
    pub fn new(endpoint: Url, model: impl AsRef<str>) -> Self {
        Self {
            endpoint,
            model: normalize_model(model.as_ref()),
            stable_prefix: false,
        }
    }

    pub fn from_endpoint(base: &str, model: Option<&str>) -> Result<Self, BrainError> {
        let endpoint = normalize_endpoint(base)?;
        Ok(Self::new(endpoint, model.unwrap_or(GEMINI_LIVE_DEFAULT_MODEL)))
    }

    pub fn from_profile(profile: &ProfileConfig) -> Result<Self, BrainError> {
        let endpoint = normalize_endpoint(profile.endpoint_url()?)?;
        let model = profile
            .model_id()
            .unwrap_or_else(|| GEMINI_LIVE_DEFAULT_MODEL.to_owned());
        let stable_prefix = profile
            .cache
            .as_ref()
            .is_some_and(|cache| cache.gemini_prefix == Some(true));
        Ok(Self {
            endpoint,
            model: normalize_model(&model),
            stable_prefix,
        })
    }

    pub fn validate_egress(&self, policy: LocalModePolicy) -> Result<(), BrainError> {
        local_guard::check_endpoint(policy, &self.endpoint)
    }

    /// Build the `setup` frame. `system` is only sent alongside tool declarations,
    /// matching the original interactive wire.
    pub fn setup_message(&self, system: Option<&str>, tools: Option<Vec<Value>>) -> Value {
        let mut setup = json!({
            "model": format!("models/{}", self.model),
            "generationConfig": {"responseModalities": ["AUDIO"]},
            "inputAudioTranscription": {},
            "outputAudioTranscription": {},
        });
        if let Some(mut tools) = tools {
            if let Some(text) = system_text(system) {
                setup["systemInstruction"] = json!({"parts": [{"text": text}]});
            }
            for declaration in &mut tools {
                strip_additional_properties(declaration);
            }
            setup["tools"] = json!([{"functionDeclarations": tools}]);
        }
        json!({"setup": setup})
    }

    pub fn text_message(&self, text: &str) -> Value {
        json!({"realtimeInput": {"text": text}})
    }

    pub fn audio_message(&self, pcm: &[i16]) -> Value {
        let bytes: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        json!({
            "realtimeInput": {
                "audio": {"mimeType": "audio/pcm;rate=16000", "data": STANDARD.encode(bytes)},
            },
        })
    }

    pub fn image_message(&self, jpeg_base64: &str) -> Value {
        json!({"realtimeInput": {"video": {"mimeType": "image/jpeg", "data": jpeg_base64}}})
    }

    pub fn audio_stream_end_message(&self) -> Value {
        json!({"realtimeInput": {"audioStreamEnd": true}})
    }

    pub fn tool_responses_message(&self, items: &[ToolResponseItem<'_>]) -> Value {
        let responses: Vec<Value> = items
            .iter()
            .map(|item| {
                let response = if item.correction {
                    item.output.clone()
                } else {
                    json!({"result": item.output})
                };
                json!({"id": item.id, "name": item.name, "response": response})
            })
            .collect();
        json!({"toolResponse": {"functionResponses": responses}})
    }
}

/// One function response to echo back over a Gemini Live session.
#[derive(Clone, Copy, Debug)]
pub struct ToolResponseItem<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub output: &'a Value,
    pub correction: bool,
}

/// True when `mime` is 24 kHz PCM (parameters are case-insensitive; `rate=24000`).
pub fn is_pcm_24k(mime: &str) -> bool {
    let mut parts = mime.split(';');
    let Some(kind) = parts.next() else {
        return false;
    };
    if !kind.trim().eq_ignore_ascii_case("audio/pcm") {
        return false;
    }
    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((key, value)) = param.split_once('=') else {
            return false;
        };
        if !key.trim().eq_ignore_ascii_case("rate") || value.trim() != "24000" {
            return false;
        }
    }
    true
}

/// Decode a 24 kHz PCM inline-audio payload into little-endian 16-bit samples.
pub fn decode_audio_pcm(data: &Value) -> Result<Vec<i16>, BrainError> {
    let invalid = || BrainError::Protocol("Malformed model event".into());
    let mime = data["mimeType"].as_str().ok_or_else(invalid)?;
    if !is_pcm_24k(mime) {
        return Err(BrainError::Protocol("Expected 24 kHz PCM audio".into()));
    }
    let raw = data["data"].as_str().ok_or_else(invalid)?;
    let bytes = STANDARD.decode(raw).map_err(|_| invalid())?;
    if bytes.len() % 2 != 0 {
        return Err(BrainError::Protocol("Expected complete 16-bit audio samples".into()));
    }
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(mime: &str, bytes: &[u8]) -> Value {
        json!({"mimeType": mime, "data": STANDARD.encode(bytes)})
    }

    #[test]
    fn audio_is_little_endian_16_bit_samples_in_order() {
        let bytes = [0x01, 0x00, 0xff, 0xff, 0x00, 0x80, 0xff, 0x7f];
        for mime in ["audio/pcm;rate=24000", "audio/pcm"] {
            let samples = decode_audio_pcm(&pcm(mime, &bytes)).expect("decodes");
            assert_eq!(samples, [1, -1, i16::MIN, i16::MAX]);
        }
        assert!(
            decode_audio_pcm(&pcm("audio/pcm", &[]))
                .expect("empty decodes")
                .is_empty()
        );
    }

    #[test]
    fn a_half_sample_is_rejected_instead_of_silently_dropped() {
        for len in [1, 3, 101] {
            assert!(decode_audio_pcm(&pcm("audio/pcm", &vec![0; len])).is_err(), "{len}");
        }
    }

    #[test]
    fn other_formats_and_malformed_events_are_protocol_errors() {
        let bad = [
            pcm("audio/pcm;rate=16000", &[0, 0]),
            json!({"data": "AAA="}),
            json!({"mimeType": "audio/pcm"}),
            json!({"mimeType": "audio/pcm", "data": "not base64!"}),
        ];
        for data in bad {
            assert!(
                matches!(decode_audio_pcm(&data), Err(BrainError::Protocol(_))),
                "{data}"
            );
        }
    }

    #[test]
    fn mime_parameters_are_case_and_space_insensitive() {
        let bytes = [0x01, 0x00, 0xff, 0xff];
        for mime in [
            "audio/pcm; rate=24000",
            "Audio/PCM; RATE=24000",
            "audio/pcm; rate = 24000",
        ] {
            let samples = decode_audio_pcm(&pcm(mime, &bytes)).expect("decodes");
            assert_eq!(samples, [1, -1], "{mime}");
        }
        for bad in [
            "audio/pcm; rate=16000",
            "audio/pcm; rate=24000; channels=2",
            "audio/wav; rate=24000",
        ] {
            assert!(
                matches!(decode_audio_pcm(&pcm(bad, &bytes)), Err(BrainError::Protocol(_))),
                "{bad}"
            );
        }
    }

    #[test]
    fn setup_carries_model_audio_modalities_and_stripped_tools() {
        let config =
            GeminiLiveConfig::from_endpoint("wss://generativelanguage.googleapis.com", Some("models/gemini-4-live"))
                .expect("config");
        assert_eq!(
            config.endpoint.as_str(),
            "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent"
        );
        let tools = vec![json!({
            "name": "click",
            "description": "click",
            "parameters": {"type": "object", "additionalProperties": false, "properties": {"x": {"type": "integer"}}},
        })];
        let setup = config.setup_message(Some("be careful"), Some(tools));
        assert_eq!(setup["setup"]["model"], "models/gemini-4-live");
        assert_eq!(setup["setup"]["generationConfig"]["responseModalities"][0], "AUDIO");
        assert_eq!(setup["setup"]["systemInstruction"]["parts"][0]["text"], "be careful");
        assert_eq!(
            setup["setup"]["tools"][0]["functionDeclarations"][0]["parameters"].get("additionalProperties"),
            None
        );
        let without_tools = config.setup_message(Some("ignored"), None);
        assert!(without_tools["setup"].get("systemInstruction").is_none());
        assert!(without_tools["setup"].get("tools").is_none());
        assert!(GeminiLiveConfig::from_endpoint("https://example.com", None).is_err());
    }

    #[test]
    fn tool_responses_wrap_output_unless_correction() {
        let config = GeminiLiveConfig::from_endpoint("ws://127.0.0.1:9000", Some("gemini-test")).expect("config");
        let output = json!("ok");
        let normal = ToolResponseItem {
            id: "call_1",
            name: "click",
            output: &output,
            correction: false,
        };
        let message = config.tool_responses_message(&[normal]);
        assert_eq!(
            message["toolResponse"]["functionResponses"][0]["response"],
            json!({"result": "ok"})
        );
        let correction = ToolResponseItem {
            correction: true,
            ..normal
        };
        let message = config.tool_responses_message(&[correction]);
        assert_eq!(message["toolResponse"]["functionResponses"][0]["response"], json!("ok"));
        let audio = config.audio_message(&[1, -1]);
        assert_eq!(audio["realtimeInput"]["audio"]["mimeType"], "audio/pcm;rate=16000");
        assert_eq!(audio["realtimeInput"]["audio"]["data"], "AQD//w==");
        assert_eq!(
            config.audio_stream_end_message()["realtimeInput"]["audioStreamEnd"],
            true
        );
    }
}
