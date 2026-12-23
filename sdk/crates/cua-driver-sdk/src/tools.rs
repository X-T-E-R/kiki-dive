// Adapted from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-sdk/src/lib.rs:739-757,1557-1623)
// Canonical tool inventory and JSON-to-contract dispatch for the IPC-only SDK.
// Every tool maps to exactly one `cua_contract::CoreIpcRequest`.

use std::collections::BTreeSet;

use cua_contract::{
    CaptureRequest, ClientIdentity, CoexistencePolicy, CoreAction, CoreIpcRequest, Envelope, GrantId,
    IPC_PROTOCOL_VERSION, InputDomain, LeaseToken,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::DriverError;

pub const TOOL_NAMES: &[&str] = &[
    "status",
    "observe",
    "acquire_lease",
    "release_lease",
    "submit",
    "stop",
    "pause",
    "resume",
    "reset_session",
    "update_coexistence",
    "service_shutdown",
];

pub fn classify_risk(tool: &str) -> &'static str {
    match tool {
        "status" | "observe" | "session_create" | "session_destroy" => "r0",
        "service_shutdown" => "r2",
        _ => "r1",
    }
}

pub fn adapter_ids(tool: &str) -> Vec<String> {
    match tool {
        "submit" => vec!["ipc_core".to_owned()],
        _ => Vec::new(),
    }
}

fn empty_object() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn holder_schema() -> Value {
    json!({
        "type": "object",
        "description": "cua-contract ClientIdentity; omit to use the SDK driver or session identity.",
        "properties": {
            "client_id": { "type": "string" },
            "owner": { "type": "string", "enum": ["voice", "cli", "tui", "mcp", "uplink"] },
            "pid": { "type": ["integer", "null"], "minimum": 0 }
        },
        "required": ["client_id", "owner"],
        "additionalProperties": false
    })
}

fn tool(name: &str, description: &str, risk_class: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "riskClass": risk_class,
        "inputSchema": input_schema
    })
}

/// Canonical SDK tool inventory in the `{"tools": [...]}` shape used by MCP
/// adapters. The SDK never advertises a native desktop writer: every entry is
/// a single `CoreIpcRequest` sent to the E1 service.
pub fn tools_list(transport: &str) -> Value {
    let tools = vec![
        tool(
            "status",
            "Query the E1 service status via CoreIpcRequest::Status.",
            classify_risk("status"),
            empty_object(),
        ),
        tool(
            "observe",
            "Request a capture through CoreIpcRequest::Observe.",
            classify_risk("observe"),
            json!({
                "type": "object",
                "properties": {
                    "monitor_id": { "type": ["string", "null"] },
                    "max_size": {
                        "type": ["array", "null"],
                        "items": { "type": "integer", "minimum": 1 },
                        "minItems": 2,
                        "maxItems": 2
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "acquire_lease",
            "Acquire an exclusive input-domain lease via CoreIpcRequest::AcquireLease.",
            classify_risk("acquire_lease"),
            json!({
                "type": "object",
                "properties": {
                    "holder": holder_schema(),
                    "domain": { "type": "string", "description": "Defaults to local:desktop." },
                    "ttl_ms": { "type": ["integer", "null"], "minimum": 0 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "release_lease",
            "Release an input-domain lease via CoreIpcRequest::ReleaseLease.",
            classify_risk("release_lease"),
            json!({
                "type": "object",
                "properties": {
                    "lease_id": { "type": "integer", "minimum": 0 },
                    "holder": holder_schema()
                },
                "required": ["lease_id"],
                "additionalProperties": false
            }),
        ),
        tool(
            "submit",
            "Submit one grounded action with a held lease via CoreIpcRequest::Submit.",
            classify_risk("submit"),
            json!({
                "type": "object",
                "properties": {
                    "lease": { "type": "object", "description": "cua-contract LeaseToken JSON." },
                    "envelope": { "type": "object", "description": "cua-contract Envelope JSON." },
                    "action": {
                        "type": ["object", "string"],
                        "description": "cua-contract CoreAction externally tagged snake_case JSON."
                    }
                },
                "required": ["lease", "envelope", "action"],
                "additionalProperties": false
            }),
        ),
        tool(
            "stop",
            "Request an out-of-band stop via CoreIpcRequest::Stop.",
            classify_risk("stop"),
            empty_object(),
        ),
        tool(
            "pause",
            "Pause the E1 session via CoreIpcRequest::Pause.",
            classify_risk("pause"),
            empty_object(),
        ),
        tool(
            "resume",
            "Resume the E1 session via CoreIpcRequest::Resume.",
            classify_risk("resume"),
            empty_object(),
        ),
        tool(
            "reset_session",
            "Reset the E1 session via CoreIpcRequest::ResetSession.",
            classify_risk("reset_session"),
            empty_object(),
        ),
        tool(
            "update_coexistence",
            "Update the user-first coexistence policy via CoreIpcRequest::UpdateCoexistence.",
            classify_risk("update_coexistence"),
            json!({
                "type": "object",
                "properties": {
                    "policy": {
                        "type": "object",
                        "description": "cua-contract CoexistencePolicy JSON."
                    }
                },
                "required": ["policy"],
                "additionalProperties": false
            }),
        ),
        tool(
            "service_shutdown",
            "Ask the E1 service to shut down via CoreIpcRequest::Shutdown. This is distinct from cua_driver_shutdown_v1, which only closes this SDK client.",
            classify_risk("service_shutdown"),
            empty_object(),
        ),
    ];
    json!({
        "transport": transport,
        "ipc_protocol_version": IPC_PROTOCOL_VERSION,
        "tools": tools
    })
}

fn invalid(tool: &str, reason: impl Into<String>) -> DriverError {
    DriverError::InvalidArguments {
        tool: tool.to_owned(),
        reason: reason.into(),
    }
}

fn ensure_allowed_keys(object: &Map<String, Value>, tool: &str, allowed: &[&str]) -> Result<(), DriverError> {
    let allowed: BTreeSet<&str> = allowed.iter().copied().collect();
    if let Some(key) = object.keys().find(|key| !allowed.contains(key.as_str())) {
        return Err(invalid(tool, format!("unknown argument `{key}`")));
    }
    Ok(())
}

fn optional_string(object: &Map<String, Value>, key: &str, tool: &str) -> Result<Option<String>, DriverError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(invalid(tool, format!("`{key}` must be a string or null"))),
    }
}

fn required_u64(object: &Map<String, Value>, key: &str, tool: &str) -> Result<u64, DriverError> {
    match object.get(key) {
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid(tool, format!("`{key}` must be a non-negative integer"))),
        None => Err(invalid(tool, format!("missing required `{key}`"))),
    }
}

fn parse_identity(
    object: &Map<String, Value>,
    tool: &str,
    default_identity: &ClientIdentity,
) -> Result<ClientIdentity, DriverError> {
    let Some(value) = object.get("holder") else {
        return Ok(default_identity.clone());
    };
    if value.is_null() {
        return Ok(default_identity.clone());
    }
    let identity: ClientIdentity =
        serde_json::from_value(value.clone()).map_err(|error| invalid(tool, format!("invalid holder: {error}")))?;
    if !identity.is_valid() {
        return Err(invalid(tool, "holder.client_id must not be empty"));
    }
    Ok(identity)
}

fn parse_required<T: for<'de> Deserialize<'de>>(
    object: &Map<String, Value>,
    key: &str,
    tool: &str,
) -> Result<T, DriverError> {
    let value = object
        .get(key)
        .ok_or_else(|| invalid(tool, format!("missing required `{key}`")))?;
    serde_json::from_value(value.clone()).map_err(|error| invalid(tool, format!("invalid `{key}`: {error}")))
}

/// Convert one tool invocation's JSON object into a single core IPC request.
pub fn build_request(
    tool: &str,
    arguments: &Value,
    default_identity: &ClientIdentity,
) -> Result<CoreIpcRequest, DriverError> {
    let object = arguments
        .as_object()
        .ok_or_else(|| invalid(tool, "arguments must be a JSON object"))?;
    match tool {
        "status" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::Status)
        }
        "observe" => {
            ensure_allowed_keys(object, tool, &["monitor_id", "max_size"])?;
            let monitor_id = optional_string(object, "monitor_id", tool)?;
            let max_size = match object.get("max_size") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let size: (u32, u32) = serde_json::from_value(value.clone())
                        .map_err(|error| invalid(tool, format!("invalid `max_size`: {error}")))?;
                    if size.0 == 0 || size.1 == 0 {
                        return Err(invalid(tool, "`max_size` dimensions must be positive"));
                    }
                    Some(size)
                }
            };
            Ok(CoreIpcRequest::Observe(CaptureRequest { monitor_id, max_size }))
        }
        "acquire_lease" => {
            ensure_allowed_keys(object, tool, &["holder", "domain", "ttl_ms"])?;
            let holder = parse_identity(object, tool, default_identity)?;
            let domain = match optional_string(object, "domain", tool)? {
                Some(domain) => {
                    if domain.trim().is_empty() {
                        return Err(invalid(tool, "`domain` must not be empty"));
                    }
                    InputDomain::new(domain)
                }
                None => InputDomain::local_desktop(),
            };
            let ttl_ms = match object.get("ttl_ms") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| invalid(tool, "`ttl_ms` must be a non-negative integer or null"))?,
                ),
            };
            Ok(CoreIpcRequest::AcquireLease { holder, domain, ttl_ms })
        }
        "release_lease" => {
            ensure_allowed_keys(object, tool, &["lease_id", "holder"])?;
            let lease_id = required_u64(object, "lease_id", tool)?;
            let holder = parse_identity(object, tool, default_identity)?;
            Ok(CoreIpcRequest::ReleaseLease {
                lease_id: GrantId(lease_id),
                holder,
            })
        }
        "submit" => {
            ensure_allowed_keys(object, tool, &["lease", "envelope", "action"])?;
            let lease: LeaseToken = parse_required(object, "lease", tool)?;
            let envelope: Envelope = parse_required(object, "envelope", tool)?;
            let action: CoreAction = parse_required(object, "action", tool)?;
            Ok(CoreIpcRequest::Submit {
                lease,
                envelope,
                action,
            })
        }
        "stop" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::Stop)
        }
        "pause" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::Pause)
        }
        "resume" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::Resume)
        }
        "reset_session" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::ResetSession)
        }
        "update_coexistence" => {
            ensure_allowed_keys(object, tool, &["policy"])?;
            let policy: CoexistencePolicy = parse_required(object, "policy", tool)?;
            Ok(CoreIpcRequest::UpdateCoexistence(policy))
        }
        "service_shutdown" => {
            ensure_allowed_keys(object, tool, &[])?;
            Ok(CoreIpcRequest::Shutdown)
        }
        _ => Err(invalid(tool, format!("unknown tool `{tool}`"))),
    }
}

/// Parse a JSON argument string into an object, matching the donor SDK
/// `call_tool(name, arguments_json)` boundary.
pub fn parse_arguments_json(tool: &str, arguments_json: &str) -> Result<Value, DriverError> {
    let value: Value = serde_json::from_str(arguments_json)
        .map_err(|error| invalid(tool, format!("invalid tool arguments JSON: {error}")))?;
    if !value.is_object() {
        return Err(invalid(tool, "arguments must be a JSON object"));
    }
    Ok(value)
}
