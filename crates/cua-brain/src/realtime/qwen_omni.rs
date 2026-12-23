//! Qwen Omni Realtime framing: DashScope workspace routing, semantic VAD and
//! audio-before-image ordering.
//!
//! Ported from `upstream lymvista/DeskDive (src/models/brain/qwen_omni_realtime.rs)` and
//! `upstream lymvista/DeskDive (src/models/wire/realtime.rs)`.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::Url;

use crate::{
    local_guard::{self, LocalModePolicy},
    routing::{BrainError, ProfileConfig, ProviderConfig, QwenRegion},
};

use super::system_text;

pub const QWEN_REALTIME_API_PATH: &str = "/api-ws/v1/realtime";
pub const QWEN_OMNI_DEFAULT_MODEL: &str = "qwen3.8-omni-flash-realtime";

/// Resolve a Qwen Realtime endpoint from provider configuration.
pub fn endpoint_from_provider(provider: &ProviderConfig) -> Option<String> {
    if let Some(endpoint) = &provider.endpoint {
        return Some(endpoint.clone());
    }
    let (region, legacy) = match provider.region.unwrap_or_default() {
        QwenRegion::Beijing => ("cn-beijing", "dashscope.aliyuncs.com"),
        QwenRegion::Singapore => ("ap-southeast-1", "dashscope-intl.aliyuncs.com"),
    };
    if let Some(id) = &provider.workspace_id {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        return Some(format!("wss://{id}.{region}.maas.aliyuncs.com"));
    }
    if provider
        .model
        .as_deref()
        .is_some_and(|model| model.starts_with("qwen3.8"))
    {
        return None;
    }
    Some(format!("wss://{legacy}"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QwenOmniRealtimeConfig {
    pub endpoint: Url,
    pub model: String,
    pub custom: bool,
}

impl QwenOmniRealtimeConfig {
    pub fn from_endpoint(base: &str, model: Option<&str>) -> Result<Self, BrainError> {
        let mut url = local_guard::parse_endpoint(base)?;
        if !matches!(url.scheme(), "ws" | "wss") {
            return Err(BrainError::Config("Qwen Realtime requires a WebSocket endpoint".into()));
        }
        let path = url.path().trim_end_matches('/');
        let prefix = path.strip_suffix(QWEN_REALTIME_API_PATH).unwrap_or(path);
        url.set_path(&format!("{prefix}{QWEN_REALTIME_API_PATH}"));
        let model = model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .unwrap_or(QWEN_OMNI_DEFAULT_MODEL)
            .to_owned();
        url.set_query(None);
        url.query_pairs_mut().append_pair("model", &model);
        let host = url.host_str().unwrap_or_default().to_owned();
        let custom = !matches!(host.as_str(), "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com")
            && !host.ends_with(".maas.aliyuncs.com");
        Ok(Self {
            endpoint: url,
            model,
            custom,
        })
    }

    pub fn from_profile(profile: &ProfileConfig) -> Result<Self, BrainError> {
        Self::from_endpoint(profile.endpoint_url()?, profile.model.as_deref())
    }

    pub fn from_provider(provider: &ProviderConfig) -> Result<Self, BrainError> {
        let base = endpoint_from_provider(provider).ok_or_else(|| {
            BrainError::Config("Qwen Realtime requires a valid workspace_id or custom endpoint for Qwen 3.8".into())
        })?;
        Self::from_endpoint(&base, provider.model.as_deref())
    }

    pub fn validate_egress(&self, policy: LocalModePolicy) -> Result<(), BrainError> {
        local_guard::check_endpoint(policy, &self.endpoint)
    }

    /// Build the initial `session.update` frame: manual response creation is
    /// mandatory so audio and image batches are admitted in order.
    pub fn session_update_message(&self, system: Option<&str>, tools: Vec<Value>) -> Value {
        let tools: Vec<Value> = tools
            .into_iter()
            .map(|mut tool| {
                tool["type"] = json!("function");
                tool
            })
            .collect();
        let session = json!({
            "tools": tools,
            "instructions": system_text(system).unwrap_or_default(),
            "modalities": ["text", "audio"],
            "input_audio_format": "pcm16",
            "output_audio_format": "pcm16",
            "turn_detection": {
                "type": "semantic_vad",
                "create_response": false,
                "interrupt_response": true,
            },
        });
        json!({"type": "session.update", "session": session})
    }

    /// Verify the server acknowledged semantic VAD with manual response creation.
    /// Accepts either the full `session.updated` event or its `session` payload.
    pub fn validate_session_updated(&self, ack: &Value) -> Result<(), BrainError> {
        let session = ack.get("session").filter(|session| session.is_object()).unwrap_or(ack);
        let detection = &session["turn_detection"];
        if detection["type"] != "semantic_vad"
            || detection["create_response"] != false
            || detection["interrupt_response"] != true
        {
            return Err(BrainError::Protocol(
                "Expected Qwen session.updated with semantic_vad and manual response creation".into(),
            ));
        }
        Ok(())
    }

    pub fn input_text_message(&self, text: &str) -> Value {
        json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": text}],
            },
        })
    }

    pub fn input_image_message(&self, jpeg_base64: &str) -> Value {
        json!({
            "type": "conversation.item.create",
            "item": {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_image",
                    "image_url": format!("data:image/jpeg;base64,{jpeg_base64}"),
                }],
            },
        })
    }

    pub fn image_message(&self, jpeg_base64: &str) -> Value {
        json!({"type": "input_image_buffer.append", "image": jpeg_base64})
    }

    pub fn audio_message(&self, pcm: &[i16]) -> Value {
        let bytes: Vec<u8> = pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        json!({"type": "input_audio_buffer.append", "audio": STANDARD.encode(bytes)})
    }

    pub fn commit_message(&self) -> Value {
        json!({"type": "input_audio_buffer.commit"})
    }

    pub fn response_create_message(&self) -> Value {
        json!({"type": "response.create"})
    }

    pub fn function_call_output_message(&self, call_id: &str, output: &Value) -> Value {
        json!({
            "type": "conversation.item.create",
            "item": {"type": "function_call_output", "call_id": call_id, "output": output.to_string()},
        })
    }

    pub fn response_cancel_message(&self, response_id: &str) -> Value {
        json!({"type": "response.cancel", "response_id": response_id})
    }

    pub fn text_turn_messages(&self, text: &str) -> Vec<Value> {
        vec![self.input_text_message(text), self.response_create_message()]
    }

    /// Audio must be committed before the screen image and response trigger.
    pub fn audio_turn_messages(&self, pcm: &[i16]) -> Vec<Value> {
        vec![
            self.audio_message(pcm),
            self.commit_message(),
            self.response_create_message(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(
        endpoint: Option<&str>,
        region: Option<QwenRegion>,
        workspace: Option<&str>,
        model: Option<&str>,
    ) -> ProviderConfig {
        ProviderConfig {
            kind: "qwen-omni-realtime".into(),
            endpoint: endpoint.map(str::to_owned),
            region,
            workspace_id: workspace.map(str::to_owned),
            model: model.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn workspace_routing_matches_dashscope_rules() {
        assert_eq!(
            endpoint_from_provider(&provider(None, None, None, Some("qwen-omni-turbo-realtime"))),
            Some("wss://dashscope.aliyuncs.com".into())
        );
        assert_eq!(
            endpoint_from_provider(&provider(None, Some(QwenRegion::Singapore), None, None)),
            Some("wss://dashscope-intl.aliyuncs.com".into())
        );
        assert_eq!(
            endpoint_from_provider(&provider(
                None,
                None,
                Some("ws-123"),
                Some("qwen3.8-omni-flash-realtime")
            )),
            Some("wss://ws-123.cn-beijing.maas.aliyuncs.com".into())
        );
        assert_eq!(
            endpoint_from_provider(&provider(None, None, Some("bad id!"), None)),
            None
        );
        assert_eq!(
            endpoint_from_provider(&provider(None, None, None, Some("qwen3.8-omni-flash-realtime"))),
            None
        );
        assert_eq!(
            endpoint_from_provider(&provider(
                Some("wss://custom.example/ws"),
                None,
                None,
                Some("qwen3.8-omni-flash-realtime")
            )),
            Some("wss://custom.example/ws".into())
        );
    }

    #[test]
    fn realtime_config_normalizes_path_and_marks_custom_hosts() {
        let config = QwenOmniRealtimeConfig::from_endpoint("ws://127.0.0.1:9000", Some("qwen-test")).expect("config");
        assert_eq!(config.endpoint.scheme(), "ws");
        assert_eq!(config.endpoint.path(), "/api-ws/v1/realtime");
        assert_eq!(config.endpoint.query(), Some("model=qwen-test"));
        assert_eq!(config.model, "qwen-test");
        assert!(config.custom);
        let official = QwenOmniRealtimeConfig::from_endpoint("wss://dashscope.aliyuncs.com/api-ws/v1/realtime", None)
            .expect("config");
        assert!(!official.custom);
        assert_eq!(official.model, QWEN_OMNI_DEFAULT_MODEL);
        assert_eq!(official.endpoint.path(), "/api-ws/v1/realtime");
        assert!(QwenOmniRealtimeConfig::from_endpoint("https://dashscope.aliyuncs.com", None).is_err());
    }

    #[test]
    fn session_update_requires_manual_response_creation() {
        let config = QwenOmniRealtimeConfig::from_endpoint("ws://127.0.0.1:9000", None).expect("config");
        let message = config.session_update_message(Some("  system  "), vec![json!({"name": "click"})]);
        assert_eq!(message["type"], "session.update");
        assert_eq!(message["session"]["instructions"], "system");
        assert_eq!(message["session"]["turn_detection"]["type"], "semantic_vad");
        assert_eq!(message["session"]["turn_detection"]["create_response"], false);
        assert_eq!(message["session"]["turn_detection"]["interrupt_response"], true);
        assert_eq!(message["session"]["input_audio_format"], "pcm16");
        assert_eq!(message["session"]["tools"][0]["type"], "function");
        assert!(config.validate_session_updated(&message["session"]).is_ok());
        let auto_response =
            json!({"turn_detection": {"type": "semantic_vad", "create_response": true, "interrupt_response": true}});
        assert!(matches!(
            config.validate_session_updated(&auto_response),
            Err(BrainError::Protocol(_))
        ));
        let wrong_vad =
            json!({"turn_detection": {"type": "server_vad", "create_response": false, "interrupt_response": true}});
        assert!(config.validate_session_updated(&wrong_vad).is_err());
    }

    #[test]
    fn turn_builders_commit_audio_before_response_create() {
        let config = QwenOmniRealtimeConfig::from_endpoint("ws://127.0.0.1:9000", None).expect("config");
        let turn = config.audio_turn_messages(&[1, -1]);
        assert_eq!(turn[0]["type"], "input_audio_buffer.append");
        assert_eq!(turn[0]["audio"], "AQD//w==");
        assert_eq!(turn[1]["type"], "input_audio_buffer.commit");
        assert_eq!(turn[2]["type"], "response.create");
        let text_turn = config.text_turn_messages("hello");
        assert_eq!(text_turn[0]["type"], "conversation.item.create");
        assert_eq!(text_turn[0]["item"]["content"][0]["text"], "hello");
        assert_eq!(text_turn[1]["type"], "response.create");
        assert_eq!(config.image_message("abc")["type"], "input_image_buffer.append");
        assert_eq!(
            config.function_call_output_message("call_1", &json!({"ok": true}))["item"]["output"],
            "{\"ok\":true}"
        );
    }
}
