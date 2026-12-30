//! Ego Browser Use adapter thinly wrapping [`cua_browser::EgoRunner`] and
//! reusing the single-source tool schemas and parser in
//! [`cua_brain::browser_tools`].
//!
//! Zero second browser runtime or duplicate tool schema/parser is defined here.
//! Never fabricates login status, Space names, or Profile IDs.

use std::path::{Path, PathBuf};

use cua_brain::browser_tools::{
    ego_run_schema, ego_status_schema, parse_ego_tool_call,
};
use cua_browser::{EgoRunner, EgoStatus};
use divekit_contract::{
    BROWSER_DEFAULT_TIMEOUT_MS, BROWSER_MAX_TIMEOUT_MS, BROWSER_MIN_TIMEOUT_MS, BrowserCall,
    BrowserReceipt, BrowserRequest, ClientIdentity, ExecutionEpoch, GrantOwner,
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    TargetCapabilities, TargetDeviceInfo, TargetDeviceState, TargetError, TargetKind,
    TargetToolDescriptor, TargetToolRunner,
};

pub use cua_brain::browser_tools::{EGO_RUN_TOOL, EGO_STATUS_TOOL};

/// Thin Form B target adapter around [`cua_browser::EgoRunner`].
#[derive(Clone, Debug)]
pub struct EgoTargetAdapter {
    runner: EgoRunner,
    default_timeout_ms: u64,
    target_id: String,
    label: String,
}

impl EgoTargetAdapter {
    /// Creates an adapter wrapping an existing [`EgoRunner`].
    pub fn new(runner: EgoRunner) -> Self {
        Self {
            runner,
            default_timeout_ms: BROWSER_DEFAULT_TIMEOUT_MS,
            target_id: "ego:local".to_owned(),
            label: "Ego Browser".to_owned(),
        }
    }

    /// Creates an adapter targeting an explicit `ego-browser` binary path.
    pub fn from_cli_path(cli_path: impl Into<PathBuf>) -> Self {
        Self::new(EgoRunner::new(cli_path.into()))
    }

    /// Discovers an installed local `ego-browser` CLI using [`EgoRunner::discover`].
    pub fn discover() -> Option<Self> {
        EgoRunner::discover().map(Self::new)
    }

    /// Refuse before even discovering a standalone runner for a host-owned browser.
    pub fn discover_for_host(forbid_standalone_ego: bool) -> Result<Option<Self>, TargetError> {
        if forbid_standalone_ego {
            return Err(TargetError::Unauthorized {
                target_id: "ego".into(),
                reason: "browser_owned_by_kiki_host: use BrowserConnections / BrowserTabs / browser__ego_run".into(),
            });
        }
        Ok(Self::discover())
    }

    /// Configures the default script timeout in milliseconds (`0` = no hard upper limit,
    /// or `1_000..=600_000`).
    pub fn with_default_timeout_ms(mut self, timeout_ms: u64) -> Result<Self, TargetError> {
        validate_ego_timeout_ms(timeout_ms)?;
        self.default_timeout_ms = timeout_ms;
        Ok(self)
    }

    pub fn default_timeout_ms(&self) -> u64 {
        self.default_timeout_ms
    }

    pub fn cli_path(&self) -> &Path {
        self.runner.cli_path()
    }

    pub fn target_id(&self) -> &str {
        &self.target_id
    }

    /// Read-only probe of the installed `ego-browser` CLI (`<cli> --version`).
    /// Never creates, modifies, or deletes any browser Space or profile.
    pub async fn probe_status(&self, cancel: CancellationToken) -> EgoStatus {
        self.runner.status(cancel).await
    }

    /// Inspects the Ego browser CLI and maps the real probe result to
    /// [`TargetDeviceInfo`] without fabricating login state, Space names, or
    /// claiming a live browser session when only `--version` was probed.
    pub async fn inspect_device(&self, cancel: CancellationToken) -> TargetDeviceInfo {
        let status = self.probe_status(cancel).await;
        let state = if status.available {
            TargetDeviceState::OnlineObserved
        } else {
            TargetDeviceState::Offline
        };
        let detail = if status.available {
            status.cli_version.clone()
        } else {
            status.error.clone()
        };
        TargetDeviceInfo {
            id: self.target_id.clone(),
            kind: TargetKind::EgoBrowser,
            label: self.label.clone(),
            state,
            provider: Some("ego-browser".to_owned()),
            resource_id: Some(status.cli_path),
            bounds: None,
            latency_ms: None,
            capabilities: TargetCapabilities {
                observe: false,
                input: false,
                screenshot: false,
                text_input: false,
                clipboard: false,
                custom_tools: status.available,
            },
            detail,
        }
    }

    /// Executes one `ego_run` script through [`EgoRunner::execute`] using the
    /// validated `timeout_ms` (defaulting to `self.default_timeout_ms`).
    pub async fn run_script(
        &self,
        script: &str,
        timeout_ms: Option<u64>,
        cancel: CancellationToken,
    ) -> Result<BrowserReceipt, TargetError> {
        let trimmed = script.trim();
        if trimmed.is_empty() {
            return Err(TargetError::InvalidArguments(
                "field 'script' must be a non-empty string".to_owned(),
            ));
        }
        let effective_timeout = match timeout_ms {
            Some(ms) => {
                validate_ego_timeout_ms(ms)?;
                ms
            }
            None => self.default_timeout_ms,
        };
        let call = BrowserCall {
            command_id: Uuid::new_v4(),
            caller: ClientIdentity::new("cua-targets", GrantOwner::Cli, Some(std::process::id())),
            epoch: ExecutionEpoch(1),
            request: BrowserRequest::Run {
                script: trimmed.to_owned(),
                timeout_ms: Some(effective_timeout),
            },
        };
        Ok(self.runner.execute(call, cancel).await)
    }
}

fn descriptor_from_brain_schema(
    mut schema: Value,
    read_only: bool,
    configured_timeout_ms: Option<u64>,
) -> TargetToolDescriptor {
    if let Some(ms) = configured_timeout_ms
        && ms != BROWSER_DEFAULT_TIMEOUT_MS
        && let Some(desc) = schema
            .pointer("/parameters/properties/timeout_ms/description")
            .and_then(Value::as_str)
            .map(str::to_owned)
    {
        let updated = desc.replace(
            &format!("default {BROWSER_DEFAULT_TIMEOUT_MS}"),
            &format!("default {ms}"),
        );
        if let Some(slot) = schema.pointer_mut("/parameters/properties/timeout_ms/description") {
            *slot = Value::String(updated);
        }
    }
    let name = schema["name"].as_str().unwrap_or_default().to_owned();
    let description = schema["description"].as_str().unwrap_or_default().to_owned();
    let parameters = schema["parameters"].clone();
    TargetToolDescriptor {
        name,
        description,
        parameters,
        read_only,
        target_kind: TargetKind::EgoBrowser,
    }
}

impl TargetToolRunner for EgoTargetAdapter {
    fn descriptors(&self) -> Vec<TargetToolDescriptor> {
        let timeout = (self.default_timeout_ms > 0).then_some(self.default_timeout_ms);
        vec![
            descriptor_from_brain_schema(ego_status_schema(), true, None),
            descriptor_from_brain_schema(ego_run_schema(), false, timeout),
        ]
    }

    fn invoke<'a>(
        &'a self,
        name: &'a str,
        args: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<Value, TargetError>> {
        Box::pin(async move {
            let request = match parse_ego_tool_call(name, &args) {
                Ok(req) => req,
                Err(err) => {
                    if !matches!(name, EGO_STATUS_TOOL | EGO_RUN_TOOL) {
                        return Err(TargetError::NotFound {
                            target_id: format!("tool:{name}"),
                        });
                    }
                    return Err(TargetError::InvalidArguments(err.to_string()));
                }
            };
            match request {
                BrowserRequest::Status => {
                    let status = self.probe_status(cancel).await;
                    Ok(json!({
                        "ok": status.available,
                        "available": status.available,
                        "cli_path": status.cli_path,
                        "cli_version": status.cli_version,
                        "error": status.error,
                    }))
                }
                BrowserRequest::Run { script, timeout_ms } => {
                    let effective_timeout = timeout_ms.unwrap_or(self.default_timeout_ms);
                    let receipt = self.run_script(&script, Some(effective_timeout), cancel).await?;
                    if receipt.cancelled {
                        return Err(TargetError::Cancelled {
                            operation: EGO_RUN_TOOL.to_owned(),
                        });
                    }
                    if receipt.timed_out {
                        return Err(TargetError::Timeout {
                            operation: EGO_RUN_TOOL.to_owned(),
                            timeout_ms: effective_timeout,
                        });
                    }
                    serde_json::to_value(receipt).map_err(|err| {
                        TargetError::Protocol(format!("failed to serialize BrowserReceipt: {err}"))
                    })
                }
            }
        })
    }
}

/// Validates that `timeout_ms` is `0` (unlimited) or falls within `[1_000, 600_000]`.
pub fn validate_ego_timeout_ms(timeout_ms: u64) -> Result<(), TargetError> {
    if timeout_ms != 0 && !(BROWSER_MIN_TIMEOUT_MS..=BROWSER_MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(TargetError::InvalidArguments(format!(
            "timeout_ms ({timeout_ms}) must be 0 (unlimited) or in {BROWSER_MIN_TIMEOUT_MS}..={BROWSER_MAX_TIMEOUT_MS}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_brain_browser_tools_schemas_and_reflects_custom_timeout() {
        let default_adapter = EgoTargetAdapter::from_cli_path("missing-ego");
        let default_descs = default_adapter.descriptors();
        assert_eq!(default_descs.len(), 2);
        assert_eq!(default_descs[0].to_catalog_declaration(), ego_status_schema());
        assert_eq!(default_descs[1].to_catalog_declaration(), ego_run_schema());

        let custom = EgoTargetAdapter::from_cli_path("missing-ego")
            .with_default_timeout_ms(45_000)
            .expect("valid custom timeout");
        let custom_descs = custom.descriptors();
        let timeout_desc = custom_descs[1].parameters["properties"]["timeout_ms"]["description"]
            .as_str()
            .expect("timeout description");
        assert!(
            timeout_desc.contains("default 45000") && !timeout_desc.contains("default 120000"),
            "custom timeout description must not contradict configured default: {timeout_desc}"
        );
    }

    #[test]
    fn timeout_bounds_enforce_contract_range() {
        assert!(validate_ego_timeout_ms(0).is_ok(), "0 disables hard timeout cap");
        assert!(
            EgoTargetAdapter::from_cli_path("missing-ego")
                .with_default_timeout_ms(0)
                .is_ok()
        );
        assert!(validate_ego_timeout_ms(BROWSER_MIN_TIMEOUT_MS).is_ok());
        assert!(validate_ego_timeout_ms(BROWSER_DEFAULT_TIMEOUT_MS).is_ok());
        assert!(validate_ego_timeout_ms(BROWSER_MAX_TIMEOUT_MS).is_ok());
        assert!(validate_ego_timeout_ms(999).is_err());
        assert!(validate_ego_timeout_ms(600_001).is_err());
    }

    #[tokio::test]
    async fn missing_binary_reports_honest_offline_without_fabricating_version() {
        let adapter = EgoTargetAdapter::from_cli_path("nonexistent-ego-browser-cli");
        let info = adapter.inspect_device(CancellationToken::new()).await;
        assert_eq!(info.kind, TargetKind::EgoBrowser);
        assert_eq!(info.state, TargetDeviceState::Offline);
        assert!(!info.capabilities.input);
        assert!(!info.capabilities.custom_tools);

        let receipt = adapter
            .invoke(EGO_STATUS_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("status invoke returns structured json");
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["available"], false);
        assert!(receipt["cli_version"].is_null());
        assert!(receipt["error"].as_str().is_some());
    }

    #[tokio::test]
    async fn rejects_invalid_ego_tool_arguments_via_brain_parser() {
        let adapter = EgoTargetAdapter::from_cli_path("nonexistent-ego-browser-cli");
        assert!(
            adapter
                .invoke(EGO_STATUS_TOOL, json!({"extra": true}), CancellationToken::new())
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke(EGO_RUN_TOOL, json!({"script": "   "}), CancellationToken::new())
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke(
                    EGO_RUN_TOOL,
                    json!({"script": "console.log(1)", "timeout_ms": 500}),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke(
                    EGO_RUN_TOOL,
                    json!({"script": "console.log(1)", "timeout_ms": 600_001}),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
        assert!(
            adapter
                .invoke(
                    EGO_RUN_TOOL,
                    json!({"script": "console.log(1)", "bogus": 1}),
                    CancellationToken::new()
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn live_ego_status_probe_when_installed() {
        let Some(adapter) = EgoTargetAdapter::discover() else {
            eprintln!("skipping live_ego_status_probe_when_installed: ego-browser not installed");
            return;
        };
        let info = adapter.inspect_device(CancellationToken::new()).await;
        assert_eq!(info.kind, TargetKind::EgoBrowser);
        assert_eq!(
            info.state,
            TargetDeviceState::OnlineObserved,
            "CLI --version probe should report OnlineObserved (not unverified desktop input): {info:?}"
        );
        assert!(info.capabilities.custom_tools);
        assert!(!info.capabilities.input);
        let receipt = adapter
            .invoke(EGO_STATUS_TOOL, json!({}), CancellationToken::new())
            .await
            .expect("live ego_status");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["available"], true);
        let version = receipt["cli_version"]
            .as_str()
            .expect("real cli_version string");
        assert!(!version.trim().is_empty());
        assert!(receipt.get("space_id").is_none(), "must not fabricate Space");
        assert!(receipt.get("logged_in").is_none(), "must not fabricate login");
        eprintln!(
            "live Ego read-only verified: cli_path={} cli_version={}",
            receipt["cli_path"].as_str().unwrap_or(""),
            version
        );
    }
}
