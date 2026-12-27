//! Form B resident user-message delivery service, SQLite store, single-writer
//! runtime event bus, and dual-gate TTS scheduler (`USER_MESSAGE_AND_TOOL_MAPPING_63A.md`).

pub mod clock;
pub mod event_bus;
pub mod service;
pub mod store;
#[cfg(all(test, feature = "audio"))]
mod tests;

pub use clock::{DeliveryClock, ManualDeliveryClock, SystemDeliveryClock};
pub use event_bus::{DEFAULT_BUS_CAPACITY, RuntimeEventHub};
pub use service::{
    ArcDeliveryPort, AudioStage, AudioTerminalReason, DeliverySubmitPayload,
    DeliverySubmitRequest, EntrySnapshot, TextGateState, UserMessageDeliveryService,
};
pub use store::{
    AdmitOutcome, AdmitRequest, ArtifactRecord, DeliveryStore, PersistedVisibility, StoreError,
    StoredEntryKind, StoredMessageRecord, payload_fingerprint,
};
