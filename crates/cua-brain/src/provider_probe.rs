//! Shared model-list probing primitive for configured BYOK providers.
//!
//! Consumed by both `kiki-desktop-core` (settings UI) and Form B `Operator`
//! (`discover(refresh=true)`), keeping protocol URL rules, `local_only`
//! enforcement, credential header selection, and body-redacting error handling
//! in one Form B lower-layer module without introducing circular dependencies.

use std::{fmt, time::Duration};

const PROBE_HTTP_TIMEOUT: Duration = Duration::from_secs(4);

/// Returns `true` when `raw` parses as a URL pointing at a local loopback host.
#[must_use]
pub fn is_loopback_http_url(raw: &str) -> bool {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "::1" || h == "[::1]")
}

/// Why a provider did not return a model list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
    /// The endpoint responded with HTTP 401 or 403.
    KeyRejected { status: u16 },
    /// Any other sanitized failure (never echoes raw upstream bodies or secrets).
    Failed(String),
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyRejected { status } => write!(f, "密钥被拒绝（状态码 {status}）。"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ProbeError {}

impl From<String> for ProbeError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Probe one HTTP/HTTPS model endpoint for its listed model IDs.
///
/// Enforces `local_only`, selects provider-appropriate auth headers (`x-api-key`
/// for Anthropic, `x-goog-api-key` for native Google Gemini, `Bearer` otherwise),
/// resolves `/models` / `/v1/models` / `/v1beta/models` / Ollama `/api/tags`,
/// strips any leading `models/` prefix, and never returns raw upstream error bodies.
pub async fn probe_endpoint_models(
    endpoint: &str,
    kind: &str,
    key: Option<String>,
    local_only: bool,
) -> Result<Vec<String>, ProbeError> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err("请先填写接口地址。".to_owned().into());
    }
    let url = url::Url::parse(endpoint).map_err(|_| "接口地址格式无效。".to_owned())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("仅支持 http 或 https 接口地址".to_owned().into());
    }
    if local_only && !is_loopback_http_url(endpoint) {
        return Err("当前处于仅本地模式，已阻止探测非本机模型接口。".to_owned().into());
    }
    ask_for_models(&url, endpoint, kind, key).await
}

/// Low-level model-list HTTP probe against an already-parsed URL.
pub async fn ask_for_models(
    url: &url::Url,
    endpoint: &str,
    kind: &str,
    key: Option<String>,
) -> Result<Vec<String>, ProbeError> {
    let kind = kind.to_ascii_lowercase();
    let host_is = |host: &str| url.host_str().is_some_and(|h| h.eq_ignore_ascii_case(host));
    let is_anthropic = kind.contains("anthropic") || host_is("api.anthropic.com");
    let is_gemini = kind.contains("gemini")
        || kind.contains("google")
        || host_is("generativelanguage.googleapis.com");
    let base = endpoint.trim_end_matches('/');
    let is_ollama = url.port() == Some(11434) && (host_is("127.0.0.1") || host_is("localhost"));
    let target = if is_gemini && !base.contains("/openai") {
        if base.ends_with("/v1beta") || base.ends_with("/v1") {
            format!("{base}/models")
        } else {
            format!("{base}/v1beta/models")
        }
    } else if base.ends_with("/v1") || base.contains("/v1/") {
        format!("{base}/models")
    } else if is_ollama {
        format!("{base}/api/tags")
    } else {
        format!("{base}/v1/models")
    };

    let client = reqwest::Client::builder()
        .timeout(PROBE_HTTP_TIMEOUT)
        .build()
        .map_err(|_| "初始化探测客户端失败。".to_owned())?;
    let mut req = client.get(&target);
    if let Some(key) = key {
        if is_anthropic {
            req = req
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01");
        } else if is_gemini && !base.contains("/openai") {
            req = req.header("x-goog-api-key", key);
        } else {
            req = req.bearer_auth(key);
        }
    }
    let resp = req
        .send()
        .await
        .map_err(|err| format!("无法连接模型服务：{}", network_error_summary(&err)))?;
    match resp.status().as_u16() {
        200..=299 => {}
        status @ (401 | 403) => return Err(ProbeError::KeyRejected { status }),
        status => return Err(format!("模型列表接口返回状态码 {status}").into()),
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| "解析模型列表响应失败，响应不是有效的 JSON。".to_owned())?;
    let list = |key: &str, id: &str| {
        let models = body.get(key)?.as_array()?;
        let ids = models
            .iter()
            .filter_map(|model| Some(model.get(id)?.as_str()?.to_owned()));
        Some(ids.collect::<Vec<_>>())
    };
    let ids: Vec<String> = list("data", "id")
        .or_else(|| list("models", "name"))
        .unwrap_or_default()
        .into_iter()
        .map(|id| id.strip_prefix("models/").map(ToOwned::to_owned).unwrap_or(id))
        .collect();
    if ids.is_empty() {
        return Err("接口已响应但未返回可用模型列表".to_owned().into());
    }
    Ok(ids)
}

fn network_error_summary(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "连接超时，请检查网络或服务地址。"
    } else if err.is_connect() {
        "无法建立连接，请检查服务地址与网络。"
    } else {
        "请求未完成，请稍后重试。"
    }
}
