//! Local session contracts. The daemon owns grants and physical review stays in control.

#[cfg(feature = "byok")]
pub mod acp;
pub mod ipc;
pub mod lifecycle;
#[cfg(feature = "byok")]
pub mod local_stream;
#[cfg(feature = "byok")]
pub mod operator;
#[cfg(feature = "byok")]
pub mod operator_store;
#[cfg(feature = "byok")]
pub mod server;
#[cfg(feature = "byok")]
pub mod uplink;
#[cfg(feature = "byok")]
pub mod watch;

pub use crate::control::GrantOwner;
pub use crate::host::IPC_PROTOCOL_VERSION;
pub use ipc::{CoreLocalIpcClient, default_ipc_endpoint};
#[cfg(feature = "byok")]
pub use ipc::{DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, spawn_ipc_server};
pub use lifecycle::InstanceMetadata;
#[cfg(feature = "byok")]
pub use lifecycle::{
    ConfigApplyIssue, ConfigApplyReport, DaemonStatus, DeviceIpcAdvertisedInfo, DeviceOwnerMode,
    HostIdentityInfo, LifecycleMode,
    RuntimeSettings, RuntimeSettingsPatch, SteerDelivery, SteerReceipt, UplinkInfo,
    UplinkProgressEntry, UplinkProgressPage,
};
#[cfg(feature = "byok")]
pub use operator::{
    AcceptanceCriterion, ActionDeliveryRecord, ActionDeliveryStatus, ActionRetrySafety,
    ArtifactKind, BindingReport, ConfirmedBinding, ContextFidelity, CriterionCheck, CriterionWhen,
    DEFAULT_OPERATOR_ARTIFACT_CHUNK_BYTES, DEFAULT_OPERATOR_ARTIFACT_TTL_MS, DeliveryMode,
    DeliverySnapshotSlot, DiscoverEngineSummary, DiscoverModelEntry, DiscoverRequest,
    DiscoverResponse, DiscoverScope, DiscoverTargetEntry, DiscoverToolEntry, EvidenceMode,
    InspectCoverage, MAX_OPERATOR_ARTIFACT_CHUNK_BYTES, ModelAvailabilityStatus,
    OPERATOR_PROTOCOL_VERSION, OPERATOR_SCHEMA_VERSION, OPERATOR_SCHEMA_VERSION_V2,
    OPERATOR_SUPPORTED_VERSIONS, OperatorArtifact, OperatorArtifactChunk,
    OperatorArtifactRegistration, OperatorBlocker, OperatorBudget, OperatorCancelReason,
    OperatorCancelResponse, OperatorContextMode, OperatorControl, OperatorControlV2,
    OperatorControlV2Response, OperatorDeliverySnapshot, OperatorDeliverySnapshotProvider,
    OperatorEngine, OperatorEnginePreference, OperatorInspectPage, OperatorJournalResume,
    OperatorMode, OperatorPreparedRun, OperatorReceipt, OperatorResourceKey,
    OperatorResumeSummary, OperatorRunAck, OperatorRunContext, OperatorRunInput, OperatorRunRequest, OperatorRunner,
    OperatorSessionListPage, OperatorSessionState, OperatorSessionSummary, OperatorStartError,
    OperatorStatus, OperatorStatusResponse, OperatorSteerCommand, OperatorSteerError,
    OperatorSteerSink, OperatorSurfaceTile, OperatorSurfaces, OperatorTaskContract,
    OperatorTraceEvent, OperatorTraceEventInput, OperatorValidationError, OperatorWaitResponse,
    PendingHumanInput, QueuedTurnSummary, RequestError, RequestedBinding, ResolvedBinding,
    ResolvedContractTargets, ResourceAccess, ResourceReservation, SideFind, SideFindCategory,
    SteerAck, SubmissionDelivery, SubmissionDisposition, SubmissionRecordView,
    SurfaceLayoutPreference, SurfaceTileMode, TargetBinding, TaskEvent, TaskState, TaskView,
    VerificationEvidence, VerificationKind, VerificationResult, WaitForSpec, WaitTaskState,
    WireBinding, canonical_resource_key_for_ref, canonical_resource_keys_for_ref,
    normalize_resource_reservations, operator_control_schema, operator_control_tool_schema,
    operator_receipt_schema, operator_run_tool_schema, operator_task_contract_schema,
    pin_contract_targets_from_resources,
};
#[cfg(feature = "byok")]
pub use operator_store::{
    OperatorStore, OperatorStoreError, StoredQueuedTurn, StoredSessionRecord, StoredTurnRecord,
    SubmissionCheck,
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
