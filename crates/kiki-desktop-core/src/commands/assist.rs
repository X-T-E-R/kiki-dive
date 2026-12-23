//! Trying out the assisting models on a sample.

use base64::Engine as _;
use cua_brain::{catalog::CapabilityRole, local_guard::LocalModePolicy, routing::BrainError};
use rust_cua::redact::redact_text;
use serde::{Deserialize, Serialize};

use super::{DesktopAppState, desktop_key_store};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistTestReceipt {
    pub ok: bool,
    pub output: Option<String>,
    pub error: Option<String>,
}

/// Real 64x64 black/white 8px checkerboard PNG used as the default assist sample.
const ASSIST_SAMPLE_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAEAAAABACAIAAAAlC+aJAAAAW0lEQVR42u3XoQ0AAAgDMP5/Gi5YgiUUjemmVhWuw135BwAAAADY/UsaAAAA4DdAMwAAAAD2gKQBAAAA7AHNAAAAANgDkgYAAACwBzQDAAAAYA9IGgAAAOANYAD9Qula9nNS7gAAAABJRU5ErkJggg==";

fn decode_assist_sample(image_base64: Option<&str>) -> Result<Vec<u8>, String> {
    let Some(raw) = image_base64.map(str::trim).filter(|value| !value.is_empty()) else {
        return base64::engine::general_purpose::STANDARD
            .decode(ASSIST_SAMPLE_PNG_BASE64)
            .map_err(|_| "内置识别样例图无效。".to_owned());
    };
    let encoded = raw
        .strip_prefix("data:image/png;base64,")
        .unwrap_or(raw)
        .trim();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| "样例图片不是有效的 Base64 编码。".to_owned())?;
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err("样例图片必须是有效的 PNG 图像。".to_owned());
    }
    Ok(bytes)
}

fn map_assist_brain_error(err: &BrainError) -> String {
    match err {
        BrainError::CloudEgressBlocked { .. } => {
            "已开启仅本机模式，该服务地址不在本机范围，未发起识别请求。".to_owned()
        }
        BrainError::MissingCredential { .. } => {
            "尚未保存该识别服务的密钥，请先在设置中填写并保存密钥。".to_owned()
        }
        BrainError::InvalidKeyRef { .. } => {
            "该识别服务的凭据名称无效，请检查密钥配置。".to_owned()
        }
        BrainError::CredentialIo { .. } => {
            "读取该识别服务的密钥失败，请检查本机凭据文件权限。".to_owned()
        }
        BrainError::HttpStatus { status, .. } => match status {
            401 | 403 => "识别服务拒绝了当前凭据，请检查密钥是否有效。".to_owned(),
            404 => "识别服务接口地址未找到，请检查服务地址是否正确。".to_owned(),
            429 => "识别服务请求过于频繁，请稍后重试。".to_owned(),
            500..=599 => "识别服务暂时不可用，请稍后重试。".to_owned(),
            other => format!("识别服务返回状态码 {other}。"),
        },
        BrainError::VisionRequired { .. } => {
            "当前模型不支持图像识别，请选择支持视觉输入的模型。".to_owned()
        }
        BrainError::DeadlineExceeded => "识别请求超时，请检查网络或稍后重试。".to_owned(),
        BrainError::Transport(_) => "无法连接识别服务，请检查服务地址与网络。".to_owned(),
        BrainError::Unavailable(_) => "识别服务当前不可用，请稍后重试。".to_owned(),
        BrainError::Protocol(_) => "识别服务返回了无法解析的响应。".to_owned(),
        BrainError::Config(message) => {
            format!("识别服务配置无效：{}", redact_text(message))
        }
        BrainError::Cancelled => "识别请求已取消。".to_owned(),
        BrainError::BudgetExceeded(_) => "已超出当前会话额度上限。".to_owned(),
    }
}

pub async fn test_assist(
    state: &DesktopAppState,
    slot: String,
    provider_id: String,
    sample_name: String,
    image_base64: Option<String>,
) -> Result<AssistTestReceipt, String> {
    Ok(
        test_assist_impl(
            &state,
            &slot,
            &provider_id,
            &sample_name,
            image_base64.as_deref(),
        )
        .await,
    )
}

pub async fn test_assist_impl(
    state: &DesktopAppState,
    slot: &str,
    provider_id: &str,
    sample_name: &str,
    image_base64: Option<&str>,
) -> AssistTestReceipt {
    let slot_norm = slot.trim().to_ascii_lowercase();
    if slot_norm != "vision" && slot_norm != "ocr" {
        return assist_test_failure("不支持的辅助识别类型。");
    }
    let (config, _legacy, load_err) = state.load_config_checked();
    if load_err.is_some() {
        return assist_test_failure("配置文件无法读取或格式无效，请先修复配置。");
    }
    let provider_id = provider_id.trim();
    let Some(provider) = config.providers.get(provider_id) else {
        return assist_test_failure("未找到所选识别服务，请先添加并保存该服务。");
    };
    let route = match cua_brain::catalog::Catalog::builtin().resolve_provider(
        provider_id,
        provider,
        CapabilityRole::Verify,
    ) {
        Ok(route) => route,
        Err(BrainError::Config(_)) => {
            return assist_test_failure("所选服务不支持视觉识别用途，请更换服务或检查其类型配置。");
        }
        Err(err) => return assist_test_failure(&map_assist_brain_error(&err)),
    };
    let image_bytes = match decode_assist_sample(image_base64) {
        Ok(bytes) => bytes,
        Err(message) => return assist_test_failure(&message),
    };
    let sample = sanitize_sample_name(sample_name);
    let prompt = if slot_norm == "ocr" {
        format!("请提取这张测试图片（样例：{sample}）中的文字内容；如果没有文字，请明确说明图片中没有文字。")
    } else {
        format!("请识别并描述这张测试图片（样例：{sample}）的视觉内容，包括主体、颜色和布局。")
    };
    let store = desktop_key_store(&state.config_dir);
    let joined = tokio::task::spawn_blocking(move || {
        cua_brain::zenpi_bridge::run_vision_assist_turn(
            &route,
            &store,
            LocalModePolicy::AllowCloud,
            &prompt,
            "image/png",
            image_bytes,
        )
    })
    .await;
    match joined {
        Ok(Ok(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return assist_test_failure("识别服务返回了空响应，未获得识别结果。");
            }
            AssistTestReceipt {
                ok: true,
                output: Some(redact_text(trimmed)),
                error: None,
            }
        }
        Ok(Err(err)) => assist_test_failure(&map_assist_brain_error(&err)),
        Err(_) => assist_test_failure("识别任务执行失败，请稍后重试。"),
    }
}

fn assist_test_failure(error: &str) -> AssistTestReceipt {
    AssistTestReceipt {
        ok: false,
        output: None,
        error: Some(error.to_owned()),
    }
}

fn sanitize_sample_name(sample_name: &str) -> String {
    let cleaned: String = sample_name
        .chars()
        .filter(|ch| !ch.is_control())
        .take(48)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "样例".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use deskdive::config::AppConfig;

    use super::*;
    use crate::commands::save_secret_impl;
    use crate::test_support::TestHttpServer;

    #[tokio::test]
    async fn test_assist_probes_vision_provider_over_real_loopback_chat_completions() {
        let server = TestHttpServer::start(
            200,
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-vision-test","choices":[{"index":0,"message":{"role":"assistant","content":"图片为黑白棋盘格测试图案"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
        );

        let tmp = tempfile::tempdir().expect("tempdir");
        let state = DesktopAppState::with_config_dir(tmp.path().to_path_buf());
        let key_name = format!("DESKDIVE_TEST_ASSIST_KEY_{}", std::process::id());
        let source = format!(
            "version = 1\nlocal_only = true\n\n[routing]\n\n[providers.vision]\nkind = \"openai-compatible\"\nendpoint = \"{}/v1\"\nmodel = \"gpt-vision-test\"\ncredential_name = \"{key_name}\"\n",
            server.url
        );
        let cfg = AppConfig::from_toml_str(&source).expect("parse assist config");
        state.save_config(&cfg).expect("save assist config");
        let secret = "sk-test-assist-9c4d";
        save_secret_impl(&state, "provider:vision", secret).expect("store provider secret");

        let receipt = test_assist_impl(&state, "vision", "vision", "checkerboard.png", None).await;
        assert!(receipt.ok, "loopback vision assist should succeed: {:?}", receipt.error);
        let output = receipt.output.unwrap_or_default();
        assert!(
            output.contains("图片为黑白棋盘格测试图案"),
            "output must carry the real model response: {output}"
        );
        assert!(
            !output.contains("共 2 个可用模型"),
            "assist must not fabricate model-list probe text: {output}"
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "vision assist must send exactly one completion request");
        let request = &requests[0];
        assert!(
            request.starts_with("POST /v1/chat/completions "),
            "request line: {request}"
        );
        assert!(request.contains("\"image_url\""), "request must send image_url: {request}");
        assert!(
            request.contains("\"data:image/png;base64,"),
            "request must send an inline PNG data URL: {request}"
        );
        assert!(request.contains("gpt-vision-test"), "request must name the configured model: {request}");
        assert!(
            request.to_ascii_lowercase().contains(&format!("bearer {secret}")),
            "request must carry the stored credential: {request}"
        );

        // Explicit user-clicked assist test must not be blocked by local_only.
        let tmp2 = tempfile::tempdir().expect("tempdir2");
        let state2 = DesktopAppState::with_config_dir(tmp2.path().to_path_buf());
        let remote = "version = 1\nlocal_only = true\n\n[routing]\n\n[providers.vision]\nkind = \"openai-compatible\"\nendpoint = \"http://127.0.0.1:9/v1\"\nmodel = \"gpt-vision-test\"\ncredential_name = \"vision\"\n";
        let cfg2 = AppConfig::from_toml_str(remote).expect("parse remote config");
        state2.save_config(&cfg2).expect("save remote config");
        let attempted = test_assist_impl(&state2, "vision", "vision", "checkerboard.png", None).await;
        assert!(!attempted.ok);
        assert!(
            !attempted.error.unwrap_or_default().contains("仅本机模式"),
            "explicit user test must not be blocked by local_only"
        );
    }
}
