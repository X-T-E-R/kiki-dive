//! Pure Rust, model-free device SDK (`cua-devices`) shared by Form B (`rust-cua`),
//! current TypeScript Kiki (via versioned local IPC), and future Rust Kiki hosts.
//!
//! Strictly excludes LLM/model crates (`cua-brain`), browser crates (`cua-browser`),
//! MCP crates (`rmcp`), UI frameworks (`tauri`/`nsh`), HTTP clients (`reqwest`),
//! SQLite (`rusqlite`), and legacy `kiki.cua.provider.v1` HTTP bus code.

pub mod adapter;
#[cfg(any(
    feature = "uu-window",
    feature = "rfb",
    feature = "v42-cli",
    feature = "android"
))]
pub mod adapters;
pub mod arbiter;
pub mod credentials;
pub mod host;
#[cfg(feature = "ipc")]
pub mod ipc;
pub mod model;
pub mod runtime;
pub mod schema_projection;
pub mod store;
pub mod stream;

#[cfg(feature = "desktop")]
pub use adapter::LocalDesktopAdapter;
pub use adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, NativeStreamGuard, WriteFence,
};
#[cfg(feature = "android")]
pub use adapters::AndroidDeviceAdapter;
#[cfg(feature = "android")]
pub use adapters::android::{AndroidAdapterConfig, PhoneSessionHandle};
#[cfg(feature = "rfb")]
pub use adapters::RfbPveDeviceAdapter;
#[cfg(feature = "uu-window")]
pub use adapters::UuRemoteDeviceAdapter;
#[cfg(feature = "v42-cli")]
pub use adapters::V42DeviceAdapter;
pub use arbiter::{AcquiredLease, UnifiedDomainArbiter};
pub use credentials::{CredentialVault, DEFAULT_CREDENTIAL_TTL_MS, IssuedCredentialRef};
pub use cua_contract::{
    DomainAccess, DomainArbiter, DomainConflict, DomainReservation, DomainRevocationEvent,
    PhysicalDomainKey, ReservationReceipt, canonical_domains_for_target, canonicalize_target_key,
    normalize_domain_reservations,
};
pub use host::{
    DEVICE_HOST_DISCOVERY_FILE_NAME, DEVICE_HOST_LOCK_NAME, DEVICE_RUNTIME_FILE_SCHEMA_VERSION, DeviceHost,
    DeviceHostConfig, DeviceHostDisposeReport, DeviceHostLock, DeviceHostMode, DeviceRuntimeDescriptor,
    device_host_lock_base_path,
};
#[cfg(feature = "ipc")]
pub use ipc::{
    CAP_ACT_ORIGIN_V1, CAP_ACT_TRISTATE_V1, CAP_CONTROL_HUMAN_PREEMPT_V1, CAP_DRAIN_V1, CAP_GESTURE_EOF_V1,
    CAP_LEASE_RECEIPT_V1, DEFAULT_DEVICE_CAPABILITIES, DEVICE_IPC_TIMEOUT, DeviceHandshakeAck, DeviceIpcClient,
    DeviceIpcRequest, DeviceIpcResponse, DeviceIpcServer, DeviceIpcWireRequest, WireScreenStreamFrame,
    default_device_ipc_endpoint, device_endpoint_for_main, dispatch_oneshot,
};
pub use model::{
    ActionEnvelope, ActionReceipt, ActionStep, ActorOrigin, Binding, CapabilityState, CatalogScope,
    CleanupUnconfirmedInfo, ConnectionPhase, ConnectionState, ControlHolder, ControlKind,
    ControlPolicy, ControlState, ControlTransitionReceipt, CoordinateMode,
    DEVICE_IPC_PROTOCOL_VERSION, DeliveryStatus, DeviceError, DeviceKind, DeviceLease,
    FrameEncoding, FrameRef, FrameTransform, LifecycleOp, LifecycleReceipt, LifecycleRequest,
    LifecycleStatus, LocalWindowEntry, MAX_ACTION_BATCH_STEPS, ObserveOptions, ObservedFrame,
    RuntimeConfig, SnapshotFreshness, SnapshotResponse, TargetEndpoint, TargetGeometry,
    TargetOrigin, TargetPresence, TargetRecord, WatchEvent, WireObservedFrame,
    is_default_phone_display_name, normalize_scope, now_unix_ms,
};
pub use model::ActionEnvelope as ActionBatchRequest;
#[cfg(feature = "ipc")]
pub use ipc::DeviceIpcRequest as DeviceRequest;
pub use runtime::{CatalogWatcher, DeviceRuntime};
pub use schema_projection::{
    compact_device_four_tool_projection, compose_six_tool_projection, projection_byte_len,
};
pub use store::{
    DeviceStore, MemoryDeviceStore, PersistedManualLock, RuntimePersistedState, SavedDeviceRecord,
    TomlConfigDeviceStore, validate_non_secret_runtime_state, validate_non_secret_saved_device,
};
pub use stream::{
    ActiveConsumerSpec, ConsumerBackpressureStats, DIVE_SCREEN_HEADER_BYTES, DIVE_SCREEN_MAGIC,
    DIVE_SCREEN_VERSION, MediaKind, SCREEN_HEADER_LEN, SCREEN_MAGIC, SCREEN_VERSION, ScreenEvent,
    ScreenFrameHeader, ScreenFramePacket, ScreenHub, ScreenLost, ScreenMeta, ScreenOffer,
    ScreenReady, ScreenSubscription, StreamFrameError, generation_to_wire_epoch, media_flags,
};
