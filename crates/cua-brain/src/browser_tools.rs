//! Native `ego_run` / `ego_status` tool declarations and parsing for Form B.
//!
//! The wire protocol lives in `divekit_contract::browser` (`BrowserRequest`,
//! `BrowserReceipt`); this module only declares the model-facing JSON schemas
//! and parses tool arguments into `BrowserRequest`. The real host boundary is
//! the host tool catalog (`cua_targets::EgoTargetAdapter` projected through
//! [`crate::zenpi_bridge`] and Skydive). Browser tools are never mixed
//! into the desktop `CoreAction` vocabulary.

use divekit_contract::{BROWSER_MAX_TIMEOUT_MS, BROWSER_MIN_TIMEOUT_MS, BrowserRequest};
use serde_json::{Value, json};

/// Tool name for executing an Ego browser script (`ego-browser nodejs`).
pub const EGO_RUN_TOOL: &str = "ego_run";
/// Tool name for probing Ego browser CLI availability.
pub const EGO_STATUS_TOOL: &str = "ego_status";

/// Typed error surface for browser tool argument parsing.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BrowserToolError {
    #[error("invalid browser tool arguments: {0}")]
    InvalidArguments(String),
}

impl BrowserToolError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidArguments(_) => "browser_request_invalid",
        }
    }
}

/// JSON schema for `ego_run` in native `{name, description, parameters}` form.
pub fn ego_run_schema() -> Value {
    json!({
        "name": EGO_RUN_TOOL,
        "description": "Execute a self-contained ESM script in the Ego browser runtime (`ego-browser nodejs`). Inspect the page effect or state after acting; never guess success.",
        "parameters": {
            "type": "object",
            "properties": {
                "script": {
                    "type": "string",
                    "description": "Non-empty ESM script source executed by `ego-browser nodejs`."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": BROWSER_MAX_TIMEOUT_MS,
                    "description": "Optional execution timeout in milliseconds (default 120000; 0 disables timeout, or positive range 1000..=600000)."
                }
            },
            "required": ["script"],
            "additionalProperties": false
        }
    })
}

/// JSON schema for `ego_status` in native `{name, description, parameters}` form.
pub fn ego_status_schema() -> Value {
    json!({
        "name": EGO_STATUS_TOOL,
        "description": "Probe whether the Ego browser CLI is installed and ready to execute browser scripts.",
        "parameters": {
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }
    })
}

/// Both native Ego browser tool schemas ready for `ChatRequest::with_tools`.
pub fn ego_tool_schemas() -> Vec<Value> {
    vec![ego_run_schema(), ego_status_schema()]
}

fn reject_unknown_fields(object: &serde_json::Map<String, Value>) -> Result<(), BrowserToolError> {
    for key in object.keys() {
        if !matches!(key.as_str(), "script" | "timeout_ms") {
            return Err(BrowserToolError::InvalidArguments(format!(
                "unsupported field '{key}'"
            )));
        }
    }
    Ok(())
}

/// Parse one `ego_run` / `ego_status` tool call into a contract `BrowserRequest`.
pub fn parse_ego_tool_call(name: &str, args: &Value) -> Result<BrowserRequest, BrowserToolError> {
    let object = args
        .as_object()
        .ok_or_else(|| BrowserToolError::InvalidArguments("arguments must be a JSON object".into()))?;
    match name {
        EGO_STATUS_TOOL => {
            if !object.is_empty() {
                return Err(BrowserToolError::InvalidArguments(
                    "ego_status does not accept arguments".into(),
                ));
            }
            Ok(BrowserRequest::Status)
        }
        EGO_RUN_TOOL => {
            reject_unknown_fields(object)?;
            let script = object
                .get("script")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|script| !script.is_empty())
                .ok_or_else(|| {
                    BrowserToolError::InvalidArguments("field 'script' must be a non-empty string".into())
                })?;
            let timeout_ms = match object.get("timeout_ms") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let timeout = value.as_u64().ok_or_else(|| {
                        BrowserToolError::InvalidArguments(
                            "field 'timeout_ms' must be a non-negative integer".into(),
                        )
                    })?;
                    if timeout != 0
                        && !(BROWSER_MIN_TIMEOUT_MS..=BROWSER_MAX_TIMEOUT_MS).contains(&timeout)
                    {
                        return Err(BrowserToolError::InvalidArguments(format!(
                            "field 'timeout_ms' must be 0 (unlimited) or in {BROWSER_MIN_TIMEOUT_MS}..={BROWSER_MAX_TIMEOUT_MS}"
                        )));
                    }
                    Some(timeout)
                }
            };
            Ok(BrowserRequest::Run {
                script: script.to_owned(),
                timeout_ms,
            })
        }
        other => Err(BrowserToolError::InvalidArguments(format!(
            "unknown browser tool '{other}'"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemas_expose_native_function_shape() {
        let schemas = ego_tool_schemas();
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas[0]["name"], EGO_RUN_TOOL);
        assert_eq!(schemas[0]["parameters"]["required"], json!(["script"]));
        assert_eq!(schemas[0]["parameters"]["additionalProperties"], false);
        assert_eq!(schemas[1]["name"], EGO_STATUS_TOOL);
        assert_eq!(schemas[1]["parameters"]["additionalProperties"], false);
    }

    #[test]
    fn parser_accepts_status_and_run_and_rejects_bad_arguments() {
        assert_eq!(
            parse_ego_tool_call(EGO_STATUS_TOOL, &json!({})).unwrap(),
            BrowserRequest::Status
        );
        assert_eq!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "console.log(1)", "timeout_ms": 5000})).unwrap(),
            BrowserRequest::Run {
                script: "console.log(1)".into(),
                timeout_ms: Some(5000)
            }
        );
        assert_eq!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "console.log(1)", "timeout_ms": 0})).unwrap(),
            BrowserRequest::Run {
                script: "console.log(1)".into(),
                timeout_ms: Some(0)
            }
        );
        assert_eq!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "1"})).unwrap(),
            BrowserRequest::Run {
                script: "1".into(),
                timeout_ms: None
            }
        );
        assert!(matches!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": ""})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "1", "timeout_ms": 999})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "1", "timeout_ms": 600_001})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_ego_tool_call(EGO_RUN_TOOL, &json!({"script": "1", "extra": true})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_ego_tool_call(EGO_STATUS_TOOL, &json!({"x": 1})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            parse_ego_tool_call("browser_session", &json!({})),
            Err(BrowserToolError::InvalidArguments(_))
        ));
    }
}
