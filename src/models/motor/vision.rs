//! Shared HTTP and image handling for the two visual model roles.
use base64::{Engine, engine::general_purpose::STANDARD};
use divekit_contract::{PngCompression, PngFilter, ResizeFilter};
use image::RgbaImage;
use serde_json::{Value, json};

use divekit_frame::{encode_png_rgba, fit_rgba_inside};
use crate::{
    models::{
        ModelError, ProfileConfig,
        brain::{
            deepseek, openai_compat,
            transport::{self, Transport},
        },
        exchange::{bounded::request_timeout, usage::Billing},
    },
};

#[derive(Clone)]
pub struct Http {
    transport: Transport,
    pub(in crate::models) model: Option<String>,
    billing: Billing,
    timeout_secs: Option<u64>,
    pub vision_max_edge: Option<u32>,
    anthropic: bool,
    chat_path: &'static str,
    chat_options: Value,
}

impl Http {
    pub fn chat(profile: &ProfileConfig, key: Option<&str>) -> Result<Self, ModelError> {
        let mut client = Self::new(profile, key, profile.endpoint_url()?)?;
        if profile.adapter == "deepseek-chat" {
            deepseek::Mode::new(profile).configure(&mut client.chat_options);
        } else {
            if transport::disable_thinking(profile) {
                client.chat_options["chat_template_kwargs"] = json!({"enable_thinking":false});
            }
            if let Some(cache) = &profile.cache {
                openai_compat::cache(&mut client.chat_options, cache);
            }
        }
        Ok(client)
    }

    pub fn new(profile: &ProfileConfig, key: Option<&str>, base: &str) -> Result<Self, ModelError> {
        let mut endpoint = transport::parse_endpoint(base)?;
        if !matches!(endpoint.scheme(), "http" | "https") {
            return Err(ModelError::Config("Invalid HTTP vision endpoint".into()));
        }
        let adapter = profile.adapter.as_str();
        if endpoint.path() == "/" && !matches!(adapter, "ollama" | "deepseek-chat" | "gemini-http")
        {
            endpoint.set_path("/v1");
        }
        let header = match adapter {
            "anthropic" => "x-api-key",
            "gemini-http" => "x-goog-api-key",
            _ => "authorization",
        };
        // A compatible grounder may be configured with a complete custom URL.
        let chat_path = if adapter == "deepseek-chat"
            || endpoint.path().trim_end_matches('/').ends_with("/v1")
        {
            "/chat/completions"
        } else {
            ""
        };
        Ok(Self {
            transport: Transport::new(endpoint.as_str(), key, header)?,
            model: profile.model.clone(),
            billing: Billing::default(),
            timeout_secs: profile.timeout_secs,
            vision_max_edge: profile.vision_max_edge,
            anthropic: adapter == "anthropic",
            chat_path,
            chat_options: json!({"stream":false}),
        })
    }

    pub fn with_billing(mut self, billing: Billing) -> Self {
        if let Some(route) = billing.route() {
            self.vision_max_edge = route.vision_max_edge;
        }
        self.billing = billing;
        self
    }

    pub fn accepts_decision_images(&self) -> bool {
        self.billing
            .route()
            .is_none_or(|route| route.capabilities.decision_vision)
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value, ModelError> {
        match request_timeout(&self.billing, self.timeout_secs) {
            Some(dur) => tokio::time::timeout(dur, self.send(path, body))
                .await
                .map_err(|_| ModelError::DeadlineExceeded)?,
            None => self.send(path, body).await,
        }
    }

    async fn send(&self, path: &str, body: Value) -> Result<Value, ModelError> {
        let mut request = self.transport.post(path);
        if self.anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        let _reservation = self.billing.reserve_http().await?;
        let response = request.json(&body).send().await.map_err(transport_error)?;
        let status = response.status();
        let body = response.json::<Value>().await;
        if let Ok(reply) = &body {
            self.billing.settle_json(reply);
        }
        if !status.is_success() {
            let message = format!("Vision HTTP {status}");
            return Err(match status.as_u16() {
                408 | 429 | 502..=504 => ModelError::Transport(message),
                _ => ModelError::Unavailable(message),
            });
        }
        let response = body.map_err(transport_error)?;
        if let Some(ms) = response
            .pointer("/usage/latency_ms")
            .and_then(Value::as_f64)
            && ms >= 0.
        {
            super::telemetry::record(|trace| trace.server_latency_ms = Some(ms));
        }
        Ok(response)
    }

    pub async fn structured(
        &self,
        prompt: String,
        images: Vec<String>,
    ) -> Result<Value, ModelError> {
        let mut content = vec![json!({"type": "text", "text": prompt})];
        content.extend(
            images
                .into_iter()
                .map(|url| json!({"type":"image_url", "image_url":{"url":url}})),
        );
        let mut body = self.chat_options.clone();
        body["messages"] = json!([{"role":"user","content":content}]);
        body["response_format"] = json!({"type":"json_object"});
        body["temperature"] = json!(0);
        if let Some(model) = &self.model {
            body["model"] = json!(model);
        }
        let mut response = self.post(self.chat_path, body).await?;
        if response.get("choices").is_none() {
            // Some local endpoints return the requested JSON object directly.
            return Ok(response);
        }
        let choice = &response["choices"][0];
        if (!choice["finish_reason"].is_null() && choice["finish_reason"] != "stop")
            || !choice["message"]["refusal"].is_null()
        {
            return Err(ModelError::Protocol("Incomplete vision answer".into()));
        }
        let content = response
            .pointer_mut("/choices/0/message/content")
            .map(Value::take)
            .ok_or_else(|| ModelError::Protocol("Missing vision answer".into()))?;
        match content {
            Value::String(text) => parse_json(&text),
            Value::Object(_) | Value::Array(_) => Ok(content),
            _ => Err(ModelError::Protocol("Missing vision answer".into())),
        }
    }
}

pub fn parse_json(text: &str) -> Result<Value, ModelError> {
    let text = text.trim();
    let text = text
        .strip_prefix("<think>")
        .and_then(|body| body.split_once("</think>"))
        .map_or(text, |(_, answer)| answer.trim_start());
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .unwrap_or(text);
    serde_json::from_str(text)
        .map_err(|_| ModelError::Protocol("Expected a JSON vision answer".into()))
}

fn transport_error(err: reqwest::Error) -> ModelError {
    if err.is_decode() {
        ModelError::Protocol("Invalid vision JSON".into())
    } else if err.is_connect() && !err.is_timeout() {
        ModelError::Unavailable("Cannot connect to vision endpoint".into())
    } else {
        ModelError::Transport(err.without_url().to_string())
    }
}

pub fn png_url(frame: &RgbaImage, limit: u32) -> Result<(String, (u32, u32)), ModelError> {
    let max_size = (limit > 0).then_some((limit, limit));
    let resized = fit_rgba_inside(frame, max_size, ResizeFilter::FastBilinear)
        .map_err(|_| ModelError::Config("Cannot resize observation for PNG".into()))?;
    let target = resized.as_ref().unwrap_or(frame);
    let encoded = encode_png_rgba(target, PngCompression::Fast, PngFilter::Sub)
        .map_err(|_| ModelError::Config("Cannot encode observation as PNG".into()))?;
    let mut data = String::from("data:image/png;base64,");
    STANDARD.encode_string(encoded, &mut data);
    Ok((data, target.dimensions()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        CapabilityRole, CredentialRef, DisclosureTier, Endpoint, EnginePresetId, ResolvedRoute,
        SessionMeter, Tariff, WireProtocol, catalog::Capabilities,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn r2_over_budget_and_zero_timeout_vision_http_executes_and_settles_meter() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            hits_srv.fetch_add(1, Ordering::SeqCst);
            // Delay 80ms so an erroneously applied `Duration::ZERO` deadline would expire immediately.
            tokio::time::sleep(Duration::from_millis(80)).await;
            let body = r#"{"choices":[{"finish_reason":"stop","message":{"content":"{\"ok\":true}"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        });

        let profile = ProfileConfig {
            cache: None,
            adapter: "openai-compat".to_owned(),
            model: Some("test-vision".to_owned()),
            endpoint: Some(format!("http://{addr}/v1")),
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            timeout_secs: Some(0),
            vision_max_edge: None,
        };

        let meter = SessionMeter::new(Some(1));
        meter.record_micro_usd(500);
        assert!(meter.exceeded(), "precondition: meter starts over cap");
        let spent_before = meter.known_micro_usd();

        let route = ResolvedRoute {
            provider_name: "watch-test".to_owned(),
            engine: EnginePresetId::OpenAiCompat,
            protocol: WireProtocol::OpenAiChat,
            model: Some("test-vision".to_owned()),
            endpoint: Endpoint(format!("http://{addr}/v1")),
            disclosure: DisclosureTier::Local,
            capabilities: Capabilities::default(),
            credential: CredentialRef::Keyless,
            tariff: Some(Tariff::Flat {
                fresh_in_nano: 1_000,
                cached_in_nano: 500,
                out_nano: 2_000,
            }),
            role: CapabilityRole::Decide,
            timeout_secs: 0,
            vision_max_edge: None,
        };
        let billing = Billing::new(&route, &meter, &Arc::new(Mutex::new(())));
        let client = Http::chat(&profile, None).unwrap().with_billing(billing);

        let answer = client
            .structured("check screen".to_owned(), Vec::new())
            .await
            .expect("over-budget and timeout_secs=0 vision request must still execute and succeed");
        assert_eq!(answer, json!({"ok": true}));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "HTTP request must actually fire");
        assert!(
            meter.known_micro_usd() > spent_before,
            "meter must still settle post-response usage"
        );
        srv.abort();
    }

    #[test]
    fn png_url_uses_fir_downscale_and_fast_sub_lossless_png() {
        let mut src = RgbaImage::new(200, 100);
        for (x, y, px) in src.enumerate_pixels_mut() {
            *px = image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]);
        }
        let (url, dims) = png_url(&src, 100).expect("downscaled png_url");
        assert_eq!(dims, (100, 50));
        let b64 = url
            .strip_prefix("data:image/png;base64,")
            .expect("png data URL prefix");
        let raw_png = STANDARD.decode(b64).expect("base64 decode");
        assert!(raw_png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&raw_png).expect("decode PNG");
        assert_eq!((decoded.width(), decoded.height()), (100, 50));

        // No-downscale path preserves exact lossless RGBA pixels.
        let (full_url, full_dims) = png_url(&src, 400).expect("full png_url");
        assert_eq!(full_dims, (200, 100));
        let full_raw = STANDARD
            .decode(full_url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let full_dec = image::load_from_memory(&full_raw).unwrap().to_rgba8();
        assert_eq!(full_dec.as_raw(), src.as_raw());
    }
}
