//! Local session contracts. The daemon owns grants and physical review stays in control.

#[cfg(feature = "byok")]
pub mod acp;
pub mod ipc;
pub mod lifecycle;
#[cfg(feature = "byok")]
pub mod local_stream;
#[cfg(feature = "byok")]
pub mod server;
#[cfg(feature = "byok")]
pub mod uplink;
#[cfg(feature = "byok")]
pub mod watch;

pub use crate::control::GrantOwner;
pub use crate::host::IPC_PROTOCOL_VERSION;
pub use ipc::{
    CoreDaemonServer, CoreLocalIpcClient, default_ipc_endpoint, spawn_core_ipc_server,
};
#[cfg(feature = "byok")]
pub use ipc::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server};
pub use lifecycle::InstanceMetadata;
#[cfg(feature = "byok")]
pub use lifecycle::{
    ConfigApplyIssue, ConfigApplyReport, DaemonStatus, RuntimeSettings, RuntimeSettingsPatch, SteerDelivery, SteerReceipt, UplinkInfo,
    UplinkProgressEntry, UplinkProgressPage,
};
#[cfg(feature = "byok")]
pub use server::{
    DELIVERY_SUPERSEDED, DaemonServer, ShutdownSignal, WatcherFactory, run_server_until_signal,
};
#[cfg(feature = "byok")]
pub use uplink::{
    AgentPermissionDecision, AgentPermissionRequest, JobRef, PromptReceipt, UplinkAdaptor,
    UplinkCapabilities, UplinkEvent,
};
#[cfg(feature = "byok")]
pub use watch::{WatchState, WatchStatus};
