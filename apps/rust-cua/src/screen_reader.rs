//! `read_screen`: lets the chat model ask a helper vision model about the current screen.
//!
//! Exists only when the user picked a helper (`[assist]`): the description mode covers for
//! a chat model that cannot see, the text mode is available to every chat model.

use std::collections::BTreeSet;
use std::sync::Arc;

use cua_brain::catalog::{
    DiveTool, DiveToolCatalog, InvocationScope, ResolvedRoute, SessionMeter, ToolChannel,
    ToolConcurrency, ToolEntry, ToolError as CatalogToolError,
};
use cua_brain::key_ref::EnvAndFileKeyStore;
use cua_brain::local_guard::LocalModePolicy;
use cua_brain::zenpi_bridge::{HelperImageRequest, read_image_with_helper};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::redact::redact_text;
use crate::tool_wiring::DesktopE1Runtime;

pub const READ_SCREEN_TOOL: &str = "read_screen";

const MAX_OUTPUT_TOKENS: u64 = 4_096;

/// Helper routes usable by one conversation.
#[derive(Clone, Debug, Default)]
pub struct HelperRoutes {
    pub describe: Option<ResolvedRoute>,
    pub text: Option<ResolvedRoute>,
}

pub struct ReadScreenTool {
    routes: HelperRoutes,
    runtime: Arc<DesktopE1Runtime>,
    store: Arc<EnvAndFileKeyStore>,
    local_only: bool,
    meter: SessionMeter,
    declaration: Value,
}

fn declaration(routes: &HelperRoutes) -> Value {
    let mut modes = Vec::new();
    let mut explained = Vec::new();
    if routes.text.is_some() {
        modes.push("text");
        explained.push("text 逐字取出画面里的文字");
    }
    if routes.describe.is_some() {
        modes.push("describe");
        explained.push("describe 描述画面");
    }
    json!({
        "name": READ_SCREEN_TOOL,
        "description": format!(
            "让辅助模型看一眼当前屏幕，用文字返回结果：{}。结果不含坐标，点击前仍以控件表或画面为准。",
            explained.join("，")
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": modes},
                "question": {"type": "string", "description": "想从画面里知道什么，可省略。"},
                "monitor_id": {"type": "string", "minLength": 1}
            },
            "required": ["mode"],
            "additionalProperties": false
        }
    })
}

fn helper_prompt(mode: &str, question: Option<&str>) -> String {
    let task = if mode == "text" {
        "这是用户电脑的屏幕截图。按阅读顺序逐字写出其中的文字，保留原文，不翻译、不解释；没有文字就写“没有文字”。"
    } else {
        "这是用户电脑的屏幕截图。说清是什么应用和界面、有哪些可见控件和内容、它们的大致位置和状态。只写看得见的。"
    };
    match question {
        Some(question) => format!("{task}\n重点回答：{question}"),
        None => task.to_owned(),
    }
}

impl DiveTool for ReadScreenTool {
    fn declaration(&self) -> &Value {
        &self.declaration
    }

    fn invoke<'a>(
        &'a self,
        _scope: &'a InvocationScope,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, CatalogToolError>> {
        Box::pin(async move {
            let text_arg = |name: &str| {
                args.get(name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            };
            let mode = text_arg("mode").unwrap_or_default();
            let route = match mode.as_str() {
                "text" => self.routes.text.clone(),
                "describe" => self.routes.describe.clone(),
                _ => None,
            }
            .ok_or_else(|| {
                CatalogToolError::InvalidArguments(format!("read_screen has no mode '{mode}'"))
            })?;
            let (mime_type, image) = self
                .runtime
                .capture_screen_image(text_arg("monitor_id"))
                .await
                .map_err(|error| {
                    CatalogToolError::Internal(format!("read_screen_capture_failed: {error}"))
                })?;
            let policy = if self.local_only {
                LocalModePolicy::LocalOnly
            } else {
                route.egress
            };
            let prompt = helper_prompt(&mode, text_arg("question").as_deref());
            let store = Arc::clone(&self.store);
            let meter = self.meter.clone();
            let text = tokio::task::spawn_blocking(move || {
                crate::redact::register_redacted_route_credential(&route.credential, &*store);
                read_image_with_helper(
                    &route,
                    &*store,
                    policy,
                    HelperImageRequest {
                        prompt: &prompt,
                        mime_type,
                        image_bytes: image,
                        max_output_tokens: MAX_OUTPUT_TOKENS,
                        meter: Some(meter),
                    },
                )
            })
            .await
            .map_err(|error| CatalogToolError::Internal(error.to_string()))?
            .map_err(|error| {
                CatalogToolError::Internal(format!(
                    "read_screen_failed: {}",
                    redact_text(&error.to_string())
                ))
            })?;
            Ok(json!({ "mode": mode, "text": text }))
        })
    }
}

/// Register the tool when at least one helper is usable. Returns whether it was registered.
pub fn register_read_screen(
    catalog: &mut DiveToolCatalog,
    routes: HelperRoutes,
    runtime: Arc<DesktopE1Runtime>,
    store: Arc<EnvAndFileKeyStore>,
    local_only: bool,
    meter: SessionMeter,
) -> Result<bool, CatalogToolError> {
    if routes.describe.is_none() && routes.text.is_none() {
        return Ok(false);
    }
    catalog.register_all(vec![ToolEntry {
        tool: Arc::new(ReadScreenTool {
            declaration: declaration(&routes),
            routes,
            runtime,
            store,
            local_only,
            meter,
        }),
        required_capabilities: BTreeSet::new(),
        supported_channels: BTreeSet::from([ToolChannel::Zenpi]),
        root_session_only: false,
        concurrency: ToolConcurrency::Sequential,
    }])?;
    Ok(true)
}
