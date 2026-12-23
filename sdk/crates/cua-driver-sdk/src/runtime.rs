// Adapted from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-sdk/src/{lib.rs,runtime.rs})
// IPC-only driver runtime for the RustCUA single-writer architecture. Every
// operation crosses the E1 IPC boundary as `IpcWireEnvelope<CoreIpcRequest>`;
// no platform desktop backend, input writer, or listener is linked.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cua_contract::{ClientIdentity, CoreIpcResponse, GrantOwner, IPC_PROTOCOL_VERSION, IpcErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::DriverActivityEvent;
use crate::DriverActivityKind;
use crate::DriverActivityObserver;
use crate::DriverError;
use crate::ipc::{CoreIpcClient, IPC_CLIENT_TIMEOUT, default_ipc_endpoint};
use crate::tools;

pub const TRANSPORT_IPC: &str = "ipc";
pub const TOOLS_LIST_SCHEMA_VERSION: &str = "cua-driver-sdk.tools.v1";

/// Transport-independent identity reported by `cua_driver_metadata_json_v1`.
/// `transport = "ipc"` and `native_desktop_write = false` are invariants of the
/// RustCUA SDK: no desktop write backend is linked into this crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct DriverMetadata {
    pub driver_version: String,
    pub contract_version: String,
    pub tools_list_schema_version: String,
    pub capability_version: String,
    pub mcp_protocol_version: String,
    pub pid: u32,
    pub embedded: bool,
    pub host_bundle_id: Option<String>,
    pub transport: String,
    pub native_desktop_write: bool,
    pub ipc_protocol_version: u32,
    pub ipc_endpoint: String,
}

/// Structured result of one tool invocation. `raw_json` is the canonical
/// caller-facing UTF-8 JSON envelope returned by `cua_driver_invoke_v1`:
///
/// ```json
/// {"tool":"status","transport":"ipc","is_error":false,"error_code":null,"message":null,"response":{...}}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct ToolResult {
    pub tool: String,
    pub transport: String,
    pub is_error: bool,
    pub error_code: Option<String>,
    pub message: Option<String>,
    pub response_json: String,
    pub raw_json: String,
}

impl ToolResult {
    fn from_response(tool: &str, response: CoreIpcResponse) -> (Self, DriverActivityKind, Option<String>) {
        let (is_error, error_code, message, kind, refusal_code) = match &response {
            CoreIpcResponse::Error { code, message } => {
                let code_text = code.as_str().to_owned();
                if is_authorization_refusal(*code) {
                    (
                        true,
                        Some(code_text.clone()),
                        Some(message.clone()),
                        DriverActivityKind::AuthorizationRefused,
                        Some(code_text),
                    )
                } else {
                    (
                        true,
                        Some(code_text),
                        Some(message.clone()),
                        DriverActivityKind::ActionFailed,
                        None,
                    )
                }
            }
            CoreIpcResponse::Busy { owner } => (
                true,
                Some("busy".to_owned()),
                Some(format!("input domain is busy; current owner: {owner:?}")),
                DriverActivityKind::AuthorizationRefused,
                Some("busy".to_owned()),
            ),
            _ => (false, None, None, DriverActivityKind::AuthorizedAction, None),
        };
        let response_value = serde_json::to_value(&response).unwrap_or(Value::Null);
        let envelope = serde_json::json!({
            "tool": tool,
            "transport": TRANSPORT_IPC,
            "is_error": is_error,
            "error_code": &error_code,
            "message": &message,
            "response": &response_value,
        });
        let raw_json = serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".to_owned());
        let response_json = serde_json::to_string(&response_value).unwrap_or_else(|_| "null".to_owned());
        let result = Self {
            tool: tool.to_owned(),
            transport: TRANSPORT_IPC.to_owned(),
            is_error,
            error_code,
            message,
            response_json,
            raw_json,
        };
        (result, kind, refusal_code)
    }
}

fn is_authorization_refusal(code: IpcErrorCode) -> bool {
    matches!(
        code,
        IpcErrorCode::Busy
            | IpcErrorCode::Blocked
            | IpcErrorCode::LeaseInvalid
            | IpcErrorCode::LeaseExpired
            | IpcErrorCode::DomainMismatch
            | IpcErrorCode::InstanceMismatch
            | IpcErrorCode::HolderMismatch
            | IpcErrorCode::HumanTakeoverActive
            | IpcErrorCode::UipiElevatedWindow
            | IpcErrorCode::BackgroundStrictDenied
    )
}

/// Options for creating an IPC-only SDK driver.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(default, deny_unknown_fields)]
pub struct DriverOptions {
    /// Explicit E1 IPC endpoint. `None` uses `default_ipc_endpoint()`.
    #[uniffi(default = None)]
    pub ipc_endpoint: Option<String>,
    /// Per-request timeout in milliseconds. `None` uses 15000 ms.
    #[uniffi(default = None)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum SessionPermissionMode {
    #[default]
    Standard,
    Bounded,
    Unrestricted,
}

/// Options for creating a session handle bound to an immutable public session
/// name and SDK client identity. E1 remains the authority over desktop access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
#[serde(deny_unknown_fields)]
pub struct TrustedSessionOptions {
    pub public_session: String,
    pub mode: SessionPermissionMode,
    pub ttl_seconds: u64,
    pub idle_ttl_seconds: u64,
}

#[derive(Clone, Default)]
pub(crate) struct RuntimeOptions {
    pub ipc_endpoint: Option<String>,
    pub timeout_ms: Option<u64>,
    pub activity_observer: Option<Arc<dyn DriverActivityObserver>>,
}

/// Runtime behind both the versioned C ABI and the UniFFI shell. It owns only
/// an IPC client: creation never connects, never binds a listener, and never
/// touches a desktop backend.
pub struct DriverRuntime {
    client: CoreIpcClient,
    default_identity: ClientIdentity,
    running: AtomicBool,
    lifecycle: tokio::sync::RwLock<()>,
    activity_observer: Option<Arc<dyn DriverActivityObserver>>,
}

impl DriverRuntime {
    pub(crate) fn create(options: RuntimeOptions) -> Result<Arc<Self>, DriverError> {
        let endpoint = match options.ipc_endpoint.as_deref() {
            Some(raw) => {
                if raw.trim().is_empty() {
                    return Err(DriverError::Configuration {
                        reason: "ipc_endpoint must not be empty".to_owned(),
                    });
                }
                std::path::PathBuf::from(raw)
            }
            None => default_ipc_endpoint(),
        };
        let timeout = match options.timeout_ms {
            Some(0) => {
                return Err(DriverError::Configuration {
                    reason: "timeout_ms must be positive".to_owned(),
                });
            }
            Some(timeout_ms) => Duration::from_millis(timeout_ms),
            None => IPC_CLIENT_TIMEOUT,
        };
        let client = CoreIpcClient::new(endpoint).with_timeout(timeout);
        let default_identity = ClientIdentity::new(
            format!("cua-driver-sdk:{}", Uuid::new_v4()),
            GrantOwner::Cli,
            Some(std::process::id()),
        );
        Ok(Arc::new(Self {
            client,
            default_identity,
            running: AtomicBool::new(true),
            lifecycle: tokio::sync::RwLock::new(()),
            activity_observer: options.activity_observer,
        }))
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn endpoint_display(&self) -> String {
        self.client.endpoint_display()
    }

    pub fn metadata(&self) -> Result<DriverMetadata, DriverError> {
        if !self.is_running() {
            return Err(DriverError::Shutdown);
        }
        Ok(DriverMetadata {
            driver_version: env!("CARGO_PKG_VERSION").to_owned(),
            contract_version: format!("cua-contract/ipc-v{IPC_PROTOCOL_VERSION}"),
            tools_list_schema_version: TOOLS_LIST_SCHEMA_VERSION.to_owned(),
            capability_version: format!(
                "cua-driver-sdk-abi-{}.{}.{}",
                crate::CUA_DRIVER_ABI_MAJOR,
                crate::CUA_DRIVER_ABI_MINOR,
                crate::CUA_DRIVER_ABI_PATCH
            ),
            mcp_protocol_version: "none".to_owned(),
            pid: std::process::id(),
            embedded: false,
            host_bundle_id: None,
            transport: TRANSPORT_IPC.to_owned(),
            native_desktop_write: false,
            ipc_protocol_version: IPC_PROTOCOL_VERSION,
            ipc_endpoint: self.client.endpoint_display(),
        })
    }

    pub fn tools_list_json(&self) -> Result<String, DriverError> {
        if !self.is_running() {
            return Err(DriverError::Shutdown);
        }
        serde_json::to_string(&tools::tools_list(TRANSPORT_IPC)).map_err(|error| DriverError::Protocol {
            reason: error.to_string(),
        })
    }

    /// Stop admitting calls and wait for admitted calls to finish.
    pub async fn shutdown(&self) {
        self.running.store(false, Ordering::Release);
        let _drained = self.lifecycle.write().await;
    }

    pub(crate) async fn invoke_default(&self, tool: &str, arguments: Value) -> Result<ToolResult, DriverError> {
        self.invoke(tool, arguments, self.default_identity.clone(), None).await
    }

    pub(crate) async fn invoke(
        &self,
        tool: &str,
        arguments: Value,
        identity: ClientIdentity,
        public_session: Option<String>,
    ) -> Result<ToolResult, DriverError> {
        if !self.is_running() {
            return Err(DriverError::Shutdown);
        }
        let _operation = self.lifecycle.read().await;
        if !self.is_running() {
            return Err(DriverError::Shutdown);
        }
        let request = match tools::build_request(tool, &arguments, &identity) {
            Ok(request) => request,
            Err(error) => {
                self.emit_activity(tool, public_session.as_deref(), DriverActivityKind::ActionFailed, None);
                return Err(error);
            }
        };
        let response = match self.client.request(request).await {
            Ok(response) => response,
            Err(error) => {
                self.emit_activity(tool, public_session.as_deref(), DriverActivityKind::ActionFailed, None);
                return Err(error);
            }
        };
        let (result, kind, refusal_code) = ToolResult::from_response(tool, response);
        self.emit_activity(tool, public_session.as_deref(), kind, refusal_code);
        if !result.is_error {
            match tool {
                "acquire_lease" => {
                    self.emit_activity(tool, public_session.as_deref(), DriverActivityKind::GrantIssued, None)
                }
                "release_lease" => {
                    self.emit_activity(tool, public_session.as_deref(), DriverActivityKind::GrantRevoked, None)
                }
                _ => {}
            }
        }
        Ok(result)
    }

    pub(crate) fn create_session(
        self: &Arc<Self>,
        options: TrustedSessionOptions,
    ) -> Result<Arc<RuntimeSession>, DriverError> {
        if !self.is_running() {
            return Err(DriverError::Shutdown);
        }
        let public_session = options.public_session.trim().to_owned();
        if public_session.is_empty() {
            return Err(DriverError::InvalidArguments {
                tool: "session_create".to_owned(),
                reason: "public_session must not be empty".to_owned(),
            });
        }
        if public_session.chars().any(char::is_control) {
            return Err(DriverError::InvalidArguments {
                tool: "session_create".to_owned(),
                reason: "public_session must not contain control characters".to_owned(),
            });
        }
        if options.ttl_seconds == 0 {
            return Err(DriverError::InvalidArguments {
                tool: "session_create".to_owned(),
                reason: "ttl_seconds must be positive".to_owned(),
            });
        }
        if options.idle_ttl_seconds == 0 {
            return Err(DriverError::InvalidArguments {
                tool: "session_create".to_owned(),
                reason: "idle_ttl_seconds must be positive".to_owned(),
            });
        }
        let identity = ClientIdentity::new(
            format!("cua-driver-sdk:session:{}", Uuid::new_v4()),
            GrantOwner::Cli,
            Some(std::process::id()),
        );
        let session = Arc::new(RuntimeSession {
            runtime: Arc::clone(self),
            public_session: public_session.clone(),
            mode: options.mode,
            ttl_seconds: options.ttl_seconds,
            idle_ttl_seconds: options.idle_ttl_seconds,
            identity,
            closed: AtomicBool::new(false),
        });
        self.emit_activity(
            "session_create",
            Some(&public_session),
            DriverActivityKind::SessionStarted,
            None,
        );
        Ok(session)
    }

    fn emit_activity(
        &self,
        tool: &str,
        public_session: Option<&str>,
        kind: DriverActivityKind,
        refusal_code: Option<String>,
    ) {
        self.notify_observer(DriverActivityEvent {
            kind,
            unix_ms: now_unix_ms(),
            tool_name: tool.to_owned(),
            adapter_ids: tools::adapter_ids(tool),
            risk_class: tools::classify_risk(tool).to_owned(),
            public_session: public_session.map(str::to_owned),
            refusal_code,
        });
    }

    fn notify_observer(&self, event: DriverActivityEvent) {
        let Some(observer) = self.activity_observer.as_ref() else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observer.on_activity(event);
        }));
    }
}

/// Session handle whose actions carry an immutable public session name and SDK
/// client identity. It owns no desktop authority; E1 grants leases and executes.
pub struct RuntimeSession {
    runtime: Arc<DriverRuntime>,
    public_session: String,
    mode: SessionPermissionMode,
    ttl_seconds: u64,
    idle_ttl_seconds: u64,
    identity: ClientIdentity,
    closed: AtomicBool,
}

impl RuntimeSession {
    pub fn public_session(&self) -> &str {
        &self.public_session
    }

    pub fn mode(&self) -> SessionPermissionMode {
        self.mode
    }

    pub fn ttl_seconds(&self) -> u64 {
        self.ttl_seconds
    }

    pub fn idle_ttl_seconds(&self) -> u64 {
        self.idle_ttl_seconds
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Revoke the session binding. Idempotent; repeated calls and `Drop` are
    /// harmless and emit at most one `SessionEnded` lifecycle event.
    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.runtime.emit_activity(
                "session_destroy",
                Some(&self.public_session),
                DriverActivityKind::SessionEnded,
                None,
            );
        }
    }

    pub(crate) async fn invoke(&self, tool: &str, arguments: Value) -> Result<ToolResult, DriverError> {
        if self.is_closed() {
            return Err(DriverError::Shutdown);
        }
        self.runtime
            .invoke(
                tool,
                arguments,
                self.identity.clone(),
                Some(self.public_session.clone()),
            )
            .await
    }
}

impl Drop for RuntimeSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}
