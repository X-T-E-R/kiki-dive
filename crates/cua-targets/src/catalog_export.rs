//! Thin canonical tool descriptor and runner export boundary for Form B targets.
//!
//! Exports validated canonical `{ name, description, parameters }` declarations
//! ready to register directly into the single B1 `DiveToolCatalog` (which owns
//! catalog freezing, revocation views, and protocol projections to `zenpi` and
//! Skydive). No second catalog or Skydive projector is maintained here.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{TargetError, TargetKind};

/// Maximum UTF-8 byte length of a tool name (aligned with `DiveToolCatalog` / `zenpi`).
pub const MAX_TOOL_NAME_BYTES: usize = 64;
/// Maximum UTF-8 byte length of a tool description (aligned with `zenpi`).
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 1_024;
/// Maximum serialized UTF-8 byte length of a tool `parameters` schema (aligned with `zenpi`).
pub const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;

/// Canonical descriptor for one tool provided by a Form B target adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetToolDescriptor {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub read_only: bool,
    pub target_kind: TargetKind,
}

impl TargetToolDescriptor {
    /// Validates descriptor invariants aligned with B1 `DiveToolCatalog` and `zenpi`.
    pub fn validate(&self) -> Result<(), TargetError> {
        validate_tool_name(&self.name)?;
        let desc = self.description.trim();
        if desc.is_empty() || self.description.len() > MAX_TOOL_DESCRIPTION_BYTES {
            return Err(TargetError::InvalidArguments(format!(
                "tool '{}' description must be non-empty and at most {MAX_TOOL_DESCRIPTION_BYTES} bytes",
                self.name
            )));
        }
        let params_obj = self.parameters.as_object().ok_or_else(|| {
            TargetError::InvalidArguments(format!(
                "tool '{}' parameters must be a JSON Schema object",
                self.name
            ))
        })?;
        if params_obj.get("type").and_then(Value::as_str) != Some("object") {
            return Err(TargetError::InvalidArguments(format!(
                "tool '{}' parameters schema must have `\"type\": \"object\"`",
                self.name
            )));
        }
        if let Some(props) = params_obj.get("properties")
            && !props.is_object()
        {
            return Err(TargetError::InvalidArguments(format!(
                "tool '{}' parameters.properties must be a JSON object",
                self.name
            )));
        }
        if let Some(required) = params_obj.get("required") {
            let items = required.as_array().ok_or_else(|| {
                TargetError::InvalidArguments(format!(
                    "tool '{}' parameters.required must be a JSON array",
                    self.name
                ))
            })?;
            for item in items {
                if item.as_str().is_none_or(|s| s.is_empty()) {
                    return Err(TargetError::InvalidArguments(format!(
                        "tool '{}' parameters.required entries must be non-empty strings",
                        self.name
                    )));
                }
            }
        }
        let schema_bytes = serde_json::to_vec(&self.parameters)
            .map_err(|err| TargetError::Protocol(format!("failed to serialize schema: {err}")))?
            .len();
        if schema_bytes > MAX_TOOL_SCHEMA_BYTES {
            return Err(TargetError::InvalidArguments(format!(
                "tool '{}' parameters schema ({schema_bytes} B) exceeds {MAX_TOOL_SCHEMA_BYTES} B limit",
                self.name
            )));
        }
        Ok(())
    }

    /// Exports canonical `{ name, description, parameters }` shape consumed by
    /// `DiveToolCatalog` and `cua_brain::turn_engine::CatalogToolSpec::from_catalog_declaration`.
    ///
    /// Preserves all valid JSON Schema fields without stripping `title` or
    /// business properties such as `properties.title` / `properties.enum`.
    pub fn to_catalog_declaration(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters,
        })
    }
}

/// Async execution interface implemented by each Form B target adapter.
pub trait TargetToolRunner: Send + Sync {
    /// Returns the descriptors currently authorized and executable by this runner.
    fn descriptors(&self) -> Vec<TargetToolDescriptor>;

    /// Executes one declared tool by exact name.
    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>>;
}

/// Validates tool name syntax and byte limit (aligned with B1 `DiveToolCatalog`:
/// ASCII alphanumeric, `_`, `-`, `.`, without colons).
pub fn validate_tool_name(name: &str) -> Result<(), TargetError> {
    if name.is_empty() || name.len() > MAX_TOOL_NAME_BYTES {
        return Err(TargetError::InvalidArguments(format!(
            "tool name '{name}' must be 1..={MAX_TOOL_NAME_BYTES} bytes"
        )));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(TargetError::InvalidArguments(format!(
            "tool name '{name}' contains unsupported characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_declaration_preserves_title_and_properties_title_and_enum() {
        let desc = TargetToolDescriptor {
            name: "sample_artifact".to_owned(),
            description: "Sample tool with title and enum business fields.".to_owned(),
            parameters: json!({
                "type": "object",
                "title": "SampleArtifactInput",
                "properties": {
                    "title": {
                        "type": "string",
                        "title": "Document Title",
                        "description": "Display title."
                    },
                    "enum": {
                        "type": "string",
                        "enum": ["alpha", "beta"],
                        "default": "alpha",
                        "description": "Business property literally named enum."
                    }
                },
                "required": ["title"],
                "additionalProperties": false
            }),
            read_only: true,
            target_kind: TargetKind::ExternalMcp,
        };

        desc.validate().expect("descriptor valid");

        let catalog = desc.to_catalog_declaration();
        assert_eq!(catalog["name"], "sample_artifact");
        assert_eq!(catalog["parameters"]["title"], "SampleArtifactInput");
        assert_eq!(
            catalog["parameters"]["properties"]["title"]["title"],
            "Document Title"
        );
        assert_eq!(
            catalog["parameters"]["properties"]["enum"]["enum"],
            json!(["alpha", "beta"])
        );
    }

    #[test]
    fn tool_name_validation_rejects_colons_and_empty_names() {
        assert!(validate_tool_name("ego_status").is_ok());
        assert!(validate_tool_name("mcp__srv_http__fetch-ticket.v1").is_ok());
        assert!(validate_tool_name("").is_err());
        assert!(validate_tool_name("mcp:srv:tool").is_err());
    }
}
