// Ported and adapted from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-sdk/src/lib.rs:1-24,260-294,1348-1390,2019)
//! Versioned C ABI and UniFFI shell for the RustCUA IPC-only driver SDK.
//!
//! Every runtime operation travels to the E1 service as one
//! `cua_contract::IpcWireEnvelope<cua_contract::CoreIpcRequest>` over the local
//! loopback transport (`u32` big-endian length + `rmp_serde::to_vec_named`).
//! This crate links no platform desktop backend and opens no listener.

mod abi;
mod activity_observer;
mod ipc;
mod long_call;
mod runtime;
mod tools;

use std::sync::Arc;

use thiserror::Error;

pub use abi::{
    CUA_DRIVER_ABI_MAJOR, CUA_DRIVER_ABI_MINOR, CUA_DRIVER_ABI_PATCH, CuaDriverAbiVersion, CuaDriverBuffer,
    CuaDriverCompletionV1, CuaDriverHandle, CuaDriverOperation, CuaDriverSessionHandle, CuaDriverStatus,
};
pub use activity_observer::{DriverActivityEvent, DriverActivityKind, DriverActivityObserver};
pub use ipc::{CoreIpcClient, IPC_CLIENT_TIMEOUT, LocalIpcClient, default_ipc_endpoint};
pub use long_call::{
    DEFAULT_MAX_RECONNECT_RETRIES, DEFAULT_POLL_INTERVAL, DEFAULT_POLL_SLICE_MS, DEFAULT_POLL_WAIT,
    DEFAULT_TOTAL_BUDGET, LongCallCancel, LongCallHandle, LongCallPolicy, LongCallPollOutcome, poll_long_call,
};
pub use runtime::{
    DriverMetadata, DriverOptions, RuntimeSession, SessionPermissionMode, ToolResult, TrustedSessionOptions,
};
pub use tools::TOOL_NAMES;

use runtime::{DriverRuntime, RuntimeOptions};

/// Error surface shared by the UniFFI shell and the versioned C ABI mapping.
#[derive(Debug, Error, uniffi::Error)]
pub enum DriverError {
    #[error("invalid SDK configuration: {reason}")]
    Configuration { reason: String },
    #[error("invalid arguments for {tool}: {reason}")]
    InvalidArguments { tool: String, reason: String },
    #[error("IPC runtime unavailable at {endpoint}: {reason}")]
    RuntimeUnavailable { endpoint: String, reason: String },
    #[error("invalid IPC response: {reason}")]
    Protocol { reason: String },
    #[error("the Cua Driver SDK has been shut down")]
    Shutdown,
}

/// UniFFI object for the IPC-only SDK. Constructors never connect to or bind an
/// endpoint; the first tool call establishes the loopback connection.
#[derive(uniffi::Object)]
pub struct CuaDriver {
    runtime: Arc<DriverRuntime>,
}

impl CuaDriver {
    fn from_options(
        options: Option<DriverOptions>,
        observer: Option<Arc<dyn DriverActivityObserver>>,
    ) -> Result<Arc<Self>, DriverError> {
        let options = options.unwrap_or_default();
        let runtime = DriverRuntime::create(RuntimeOptions {
            ipc_endpoint: options.ipc_endpoint,
            timeout_ms: options.timeout_ms,
            activity_observer: observer,
        })?;
        Ok(Arc::new(Self { runtime }))
    }
}

#[uniffi::export]
impl CuaDriver {
    /// Create an IPC-only SDK driver. `None` uses `default_ipc_endpoint()`.
    #[uniffi::constructor]
    pub fn create(options: Option<DriverOptions>) -> Result<Arc<Self>, DriverError> {
        Self::from_options(options, None)
    }

    /// Create an IPC-only SDK driver with a content-free activity observer.
    #[uniffi::constructor]
    pub fn create_with_activity_observer(
        options: DriverOptions,
        observer: Arc<dyn DriverActivityObserver>,
    ) -> Result<Arc<Self>, DriverError> {
        Self::from_options(Some(options), Some(observer))
    }

    /// Report SDK metadata. `transport` is always `"ipc"` and
    /// `native_desktop_write` is always `false`.
    pub fn metadata(&self) -> Result<DriverMetadata, DriverError> {
        self.runtime.metadata()
    }

    /// Whether this client still accepts operations (not shut down).
    pub fn is_available(&self) -> bool {
        self.runtime.is_running()
    }

    /// Resolved IPC endpoint string.
    pub fn endpoint(&self) -> String {
        self.runtime.endpoint_display()
    }

    /// Canonical SDK tool inventory as UTF-8 JSON.
    pub fn list_tools_json(&self) -> Result<String, DriverError> {
        self.runtime.tools_list_json()
    }

    /// Create a session-bound action surface with an immutable public session
    /// name and SDK client identity.
    pub fn create_session(&self, options: TrustedSessionOptions) -> Result<Arc<CuaDriverSession>, DriverError> {
        let session = self.runtime.create_session(options)?;
        Ok(Arc::new(CuaDriverSession { session }))
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl CuaDriver {
    /// Invoke one E1 IPC tool. `arguments_json` must be a JSON object.
    pub async fn call_tool(&self, name: String, arguments_json: String) -> Result<ToolResult, DriverError> {
        let arguments = tools::parse_arguments_json(&name, &arguments_json)?;
        self.runtime.invoke_default(&name, arguments).await
    }

    /// Stop admitting calls and drain admitted calls.
    pub async fn shutdown(&self) -> Result<(), DriverError> {
        self.runtime.shutdown().await;
        Ok(())
    }
}

/// UniFFI object for a session-bound action surface.
#[derive(uniffi::Object)]
pub struct CuaDriverSession {
    session: Arc<RuntimeSession>,
}

#[uniffi::export]
impl CuaDriverSession {
    pub fn public_session(&self) -> String {
        self.session.public_session().to_owned()
    }

    /// Revoke and close the session binding. Idempotent.
    pub fn close(&self) {
        self.session.close();
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl CuaDriverSession {
    pub async fn call_tool(&self, name: String, arguments_json: String) -> Result<ToolResult, DriverError> {
        let arguments = tools::parse_arguments_json(&name, &arguments_json)?;
        self.session.invoke(&name, arguments).await
    }
}

/// Create a session handle bound to `driver`.
#[uniffi::export]
pub fn create_trusted_session(
    driver: Arc<CuaDriver>,
    options: TrustedSessionOptions,
) -> Result<Arc<CuaDriverSession>, DriverError> {
    driver.create_session(options)
}

uniffi::setup_scaffolding!("cua_driver_sdk");
