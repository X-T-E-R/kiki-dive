//! Local voice engine, model download center, and custom script/HTTP provider contracts.
//!
//! Strictly gated behind the default-off `delivery` feature so the model-free bridge
//! (`cua-kiki-bridge` and `deskdive --no-default-features`) stays zero-polluted.
//! All shapes follow the local voice hub contract §2.1, §3.1–§3.4, §4.1–§4.2.
//!
//! Numeric byte counts (`Bytes`) and timeout milliseconds (`timeoutMs`) are stored
//! as `u64` in Rust and serialized as decimal strings (or `null` when unknown) across
//! JSON IPC to preserve exact 64-bit precision in JavaScript.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

// ───────────────────────── u64 decimal string serde helpers ─────────────────────────

pub mod serde_u64_string {
    use super::*;

    pub fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum StrOrNum {
            Str(String),
            Num(u64),
        }
        match StrOrNum::deserialize(deserializer)? {
            StrOrNum::Str(s) => s
                .trim()
                .parse::<u64>()
                .map_err(serde::de::Error::custom),
            StrOrNum::Num(n) => Ok(n),
        }
    }
}

pub mod serde_opt_u64_string {
    use super::*;

    pub fn serialize<S: Serializer>(
        value: &Option<u64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) => serializer.serialize_some(&v.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u64>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OptStrOrNum {
            Str(String),
            Num(u64),
        }
        match Option::<OptStrOrNum>::deserialize(deserializer)? {
            None => Ok(None),
            Some(OptStrOrNum::Str(s)) if s.trim().is_empty() => Ok(None),
            Some(OptStrOrNum::Str(s)) => s
                .trim()
                .parse::<u64>()
                .map(Some)
                .map_err(serde::de::Error::custom),
            Some(OptStrOrNum::Num(n)) => Ok(Some(n)),
        }
    }
}

// ───────────────────────── Event Name Constants ─────────────────────────

pub const VOICE_EVENT_DOWNLOAD_PROGRESS: &str = "voice:download-progress";
pub const VOICE_EVENT_INVENTORY_CHANGED: &str = "voice:inventory-changed";
pub const VOICE_EVENT_RUNTIME_STATE: &str = "voice:runtime-state";
pub const VOICE_EVENT_OPERATION: &str = "voice:operation";

// ───────────────────────── Structured Error ─────────────────────────

/// Structured rejection payload for all local voice commands (`Result<T, VoiceError>`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceError {
    pub code: String,
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub message: String,
    pub retryable: bool,
}

impl VoiceError {
    pub fn new(
        code: impl Into<String>,
        stage: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            code: code.into(),
            stage: stage.into(),
            field: None,
            operation_id: None,
            message: message.into(),
            retryable,
        }
    }

    pub fn with_field(mut self, field: impl Into<String>) -> Self {
        self.field = Some(field.into());
        self
    }

    pub fn with_operation_id(mut self, operation_id: impl Into<String>) -> Self {
        self.operation_id = Some(operation_id.into());
        self
    }
}

impl std::fmt::Display for VoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}:{}] {}", self.code, self.stage, self.message)
    }
}

impl std::error::Error for VoiceError {}

// ───────────────────────── Catalog & Artifact Types (§2.1) ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LocalImportHandling {
    Link,
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Origin {
    Hf {
        repo: String,
        revision: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "endpointRef")]
        endpoint_ref: Option<String>,
    },
    Release {
        repo: String,
        tag: String,
        #[serde(rename = "assetId")]
        asset_id: String,
        asset: String,
    },
    Url {
        #[serde(rename = "sourceRef")]
        source_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Local {
        #[serde(rename = "sourceRef")]
        source_ref: String,
        handling: LocalImportHandling,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ArchiveKind {
    #[default]
    #[serde(rename = "none")]
    None,
    #[serde(rename = "zip")]
    Zip,
    #[serde(rename = "tar")]
    Tar,
    #[serde(rename = "tar.bz2")]
    TarBz2,
    #[serde(rename = "tar.gz")]
    TarGz,
    #[serde(rename = "gz")]
    Gz,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    pub role: String,
    pub source: Origin,
    #[serde(default)]
    pub mirrors: Vec<Origin>,
    pub install_as: String,
    #[serde(default)]
    pub archive: ArchiveKind,
    #[serde(default, with = "serde_opt_u64_string")]
    pub bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub expanded_bytes: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CatalogEntryKind {
    Asr,
    Tts,
    Runtime,
    Asset,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputCapability {
    Online,
    Segment,
    #[default]
    None,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutputCapability {
    PcmStream,
    Sentence,
    Whole,
    #[default]
    None,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    #[serde(default)]
    pub input: InputCapability,
    #[serde(default)]
    pub output: OutputCapability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voices: Option<Vec<String>>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, Value>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LayoutEntry {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPackageSpec {
    pub key: String,
    #[serde(default)]
    pub quant: Option<String>,
    pub format: String,
    #[serde(default)]
    pub sources: Vec<Artifact>,
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub runtime_choices: Vec<String>,
    #[serde(default)]
    pub layout: BTreeMap<String, LayoutEntry>,
    #[serde(default)]
    pub load: BTreeMap<String, Value>,
    #[serde(default)]
    pub session: BTreeMap<String, Value>,
    #[serde(default)]
    pub defaults: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogEntry {
    pub id: String,
    pub revision: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kind: CatalogEntryKind,
    pub engine: String,
    pub family: String,
    pub variant: String,
    #[serde(default)]
    pub min_engine: Option<String>,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default)]
    pub hardware: Vec<String>,
    #[serde(default)]
    pub targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended_rank: Option<u32>,
    #[serde(default)]
    pub recommended: bool,
    pub capabilities: ModelCapabilities,
    pub default_package: String,
    pub packages: Vec<ModelPackageSpec>,
}

/// Canonical installation identity `(id, revision, packageKey, target)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageRef {
    pub id: String,
    pub revision: String,
    pub package_key: String,
    pub target: String,
}

impl PackageRef {
    /// Canonical string representation `<id>@<revision>/<packageKey>#<target>`.
    pub fn canonical_key(&self) -> String {
        format!(
            "{}@{}/{}#{}",
            self.id, self.revision, self.package_key, self.target
        )
    }

    /// Parse a canonical key string `<id>@<revision>/<packageKey>#<target>`.
    pub fn parse_canonical_key(raw: &str) -> Option<Self> {
        let (id_rev_pkg, target) = raw.rsplit_once('#')?;
        let (id, rev_pkg) = id_rev_pkg.split_once('@')?;
        let (revision, package_key) = rev_pkg.split_once('/')?;
        if id.is_empty() || revision.is_empty() || package_key.is_empty() || target.is_empty() {
            return None;
        }
        Some(Self {
            id: id.to_owned(),
            revision: revision.to_owned(),
            package_key: package_key.to_owned(),
            target: target.to_owned(),
        })
    }
}

// ───────────────────────── Installed Receipts & Download Jobs (§2.3, §4.2) ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PackageOwnership {
    Managed,
    External,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VerificationLevel {
    UpstreamDigest,
    LocalFingerprint,
    Unverified,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledFileRecord {
    pub relative_path: String,
    #[serde(with = "serde_u64_string")]
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPackageReceipt {
    pub package: PackageRef,
    pub engine: String,
    pub kind: CatalogEntryKind,
    pub name: String,
    pub ownership: PackageOwnership,
    pub verification_level: VerificationLevel,
    pub installed_at_ms: u64,
    pub root_path: String,
    #[serde(with = "serde_u64_string")]
    pub total_bytes: u64,
    #[serde(with = "serde_u64_string")]
    pub expanded_bytes: u64,
    #[serde(default)]
    pub files: Vec<InstalledFileRecord>,
    #[serde(default)]
    pub layout: BTreeMap<String, LayoutEntry>,
    #[serde(default)]
    pub dependencies: Vec<PackageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_ref: Option<PackageRef>,
    #[serde(default)]
    pub missing_runtime: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_summary: Option<String>,
    #[serde(default)]
    pub needs_relocate: bool,
    #[serde(default)]
    pub pending_cleanup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_capabilities: Option<ModelCapabilities>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadJobPhase {
    Queued,
    Resolving,
    Downloading,
    Verifying,
    Extracting,
    Committing,
    Installed,
    Cancelling,
    Paused,
    Cancelled,
    Failed,
}

impl DownloadJobPhase {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Installed | Self::Paused | Self::Cancelled | Self::Failed
        )
    }
}

/// Download job status; also emitted verbatim as `voice:download-progress` payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadJob {
    pub job_id: String,
    pub seq: u64,
    pub package: PackageRef,
    pub artifact_role: String,
    pub phase: DownloadJobPhase,
    #[serde(with = "serde_u64_string")]
    pub received_bytes: u64,
    #[serde(default, with = "serde_opt_u64_string")]
    pub total_bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub expanded_bytes: Option<u64>,
    pub bytes_per_second: f64,
    pub can_resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<InstalledPackageReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

// ───────────────────────── Runtime Slots, Bindings & Operations (§4.1–4.2) ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceSlot {
    Asr,
    Refiner,
    Tts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceScope {
    #[default]
    All,
    Chat,
    Skydive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MicRoute {
    #[default]
    EngineAudio,
    SpeechText,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VoiceBinding {
    Package {
        package: PackageRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<PackageRef>,
        #[serde(default)]
        options: BTreeMap<String, Value>,
    },
    Profile {
        #[serde(rename = "profileId")]
        profile_id: String,
    },
    SystemVoice {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voice: Option<String>,
    },
    NativeEngine,
    #[default]
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceSlotPhase {
    #[default]
    Unloaded,
    Loading,
    Active,
    Unloading,
    Paused,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSlotState {
    pub scope: VoiceScope,
    pub slot: VoiceSlot,
    pub desired: VoiceBinding,
    pub active: VoiceBinding,
    pub resident: bool,
    pub phase: VoiceSlotPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub idle_unload_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_route: Option<MicRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceHostKind {
    #[default]
    Embedded,
    External,
}

/// Whether one voice engine can run on this host, and why not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceEngineStatus {
    pub engine: String,
    pub available: bool,
    /// Stable cause for programs, e.g. `worker_missing` or `unsupported_platform`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// The same cause in words for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl VoiceEngineStatus {
    pub fn available(engine: impl Into<String>) -> Self {
        Self {
            engine: engine.into(),
            available: true,
            code: None,
            reason: None,
        }
    }

    pub fn unavailable(
        engine: impl Into<String>,
        code: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            engine: engine.into(),
            available: false,
            code: Some(code.into()),
            reason: Some(reason.into()),
        }
    }
}

/// Voice engines a host can run. `Default` is a host that runs none.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceHostCapabilities {
    pub supported: bool,
    pub host_kind: VoiceHostKind,
    /// Engines that can run right now.
    #[serde(default)]
    pub engines: Vec<String>,
    /// Every engine the host knows about, including unavailable ones. Empty from older hosts.
    #[serde(default)]
    pub engine_status: Vec<VoiceEngineStatus>,
    pub supports_streaming_asr: bool,
    pub supports_streaming_tts: bool,
    pub supports_custom_providers: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
}

impl VoiceHostCapabilities {
    /// Derive the summary fields from what each engine reported.
    pub fn from_engine_status(
        host_kind: VoiceHostKind,
        engine_status: Vec<VoiceEngineStatus>,
    ) -> Self {
        let engines: Vec<String> = engine_status
            .iter()
            .filter(|status| status.available)
            .map(|status| status.engine.clone())
            .collect();
        let any = |names: &[&str]| engines.iter().any(|engine| names.contains(&engine.as_str()));
        Self {
            supported: !engines.is_empty(),
            host_kind,
            supports_streaming_asr: any(&["sherpa", "transcribe_cpp"]),
            supports_streaming_tts: any(&["sherpa", "audio_cpp", "script", "http"]),
            supports_custom_providers: any(&["script", "http"]),
            unsupported_reason: None,
            engines,
            engine_status,
        }
    }

    pub fn unsupported(host_kind: VoiceHostKind, reason: impl Into<String>) -> Self {
        Self {
            host_kind,
            unsupported_reason: Some(reason.into()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceOperationKind {
    Download,
    Import,
    Select,
    Test,
    Unload,
    Delete,
    Cleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceOperationPhase {
    Queued,
    Running,
    Cancelling,
    Succeeded,
    Cancelled,
    Failed,
}

impl VoiceOperationPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Cancelled | Self::Failed)
    }
}

/// Silent self-test receipt (§3.4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTestReceipt {
    pub slot: VoiceSlot,
    pub provider_kind: String,
    pub ok: bool,
    pub stage: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_keywords: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_pcm_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sample_rate_hz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_sample_rate_hz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_count: Option<u64>,
    pub audio_observed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceOperation {
    pub operation_id: String,
    pub kind: VoiceOperationKind,
    pub phase: VoiceOperationPhase,
    pub revision: u64,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_receipt: Option<VoiceTestReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

/// Live voice runtime snapshot; also emitted verbatim as `voice:runtime-state`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceState {
    pub host_id: String,
    pub revision: u64,
    pub session_epoch: u64,
    pub selection_revision: u64,
    pub capabilities: VoiceHostCapabilities,
    #[serde(default)]
    pub bindings: Vec<VoiceSlotState>,
    #[serde(default)]
    pub operations: Vec<VoiceOperation>,
}

// ───────────────────────── Custom Script & HTTP API Specs (§3.2–3.3) ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum ScriptLaunch {
    Argv {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Shell {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        command: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptInputMode {
    AudioPath,
    StdinWav,
    StdinPcm,
    StdinText,
    TextArg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptAudioVia {
    Stdout,
    OutputPath,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScriptAudioFormat {
    Wav,
    Pcm,
    #[default]
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PcmSampleFormat {
    #[default]
    S16le,
    F32le,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ScriptOutputSpec {
    Text,
    Json {
        pointer: String,
    },
    Audio {
        via: ScriptAudioVia,
        #[serde(default)]
        format: ScriptAudioFormat,
        #[serde(default)]
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleRateHz")]
        sample_rate_hz: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleFormat")]
        sample_format: Option<PcmSampleFormat>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptSpec {
    pub launch: ScriptLaunch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub inherit_env: bool,
    /// `0` explicitly means no timeout limit.
    #[serde(default, with = "serde_u64_string")]
    pub timeout_ms: u64,
    pub input: ScriptInputMode,
    pub output: ScriptOutputSpec,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HttpBodySpec {
    Multipart {
        #[serde(rename = "fileField")]
        file_field: String,
        #[serde(default, rename = "fileFormat")]
        file_format: ScriptAudioFormat,
        #[serde(default)]
        fields: BTreeMap<String, String>,
    },
    Json {
        template: Value,
    },
    Raw {
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "contentType")]
        content_type: Option<String>,
        template: String,
    },
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "contentType")]
        content_type: Option<String>,
        template: String,
    },
    Form {
        #[serde(default)]
        fields: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum HttpResponseSpec {
    Text,
    Json {
        pointer: String,
    },
    SseText {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pointer: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "doneSentinel")]
        done_sentinel: Option<String>,
    },
    Audio {
        #[serde(default)]
        format: ScriptAudioFormat,
        #[serde(default)]
        streaming: bool,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleRateHz")]
        sample_rate_hz: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleFormat")]
        sample_format: Option<PcmSampleFormat>,
    },
    JsonBase64Audio {
        pointer: String,
        #[serde(default)]
        format: ScriptAudioFormat,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleRateHz")]
        sample_rate_hz: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleFormat")]
        sample_format: Option<PcmSampleFormat>,
    },
    SseBase64Audio {
        #[serde(rename = "audioField")]
        audio_field: String,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "eventType")]
        event_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "doneEventType")]
        done_event_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "doneSentinel")]
        done_sentinel: Option<String>,
        #[serde(default)]
        format: ScriptAudioFormat,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleRateHz")]
        sample_rate_hz: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        channels: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none", rename = "sampleFormat")]
        sample_format: Option<PcmSampleFormat>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HttpTlsMode {
    #[default]
    System,
    CustomCa,
    Insecure,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpTlsSpec {
    #[serde(default)]
    pub mode: HttpTlsMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_pem_path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub method: String,
    pub endpoint: String,
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    pub body: HttpBodySpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_json: Option<Value>,
    pub response: HttpResponseSpec,
    /// `0` explicitly means no timeout limit.
    #[serde(default, with = "serde_u64_string")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub tls: HttpTlsSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirects: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CustomProviderKind {
    Script,
    Http,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceProviderDefinition {
    pub id: String,
    pub name: String,
    pub slot: VoiceSlot,
    pub kind: CustomProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<ScriptSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpSpec>,
    #[serde(default)]
    pub idle_unload_secs: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceSourceKind {
    Hf,
    Url,
    Mirror,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSourceDefinition {
    pub id: String,
    pub name: String,
    pub kind: VoiceSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default)]
    pub headers: Vec<HttpHeader>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub mirrors_first: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_ref: Option<String>,
}

/// Non-secret summary projected into `VoiceInventory.providers`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceProviderSummary {
    pub id: String,
    pub name: String,
    pub slot: VoiceSlot,
    pub kind: CustomProviderKind,
    pub revision: u64,
    pub summary: String,
    pub idle_unload_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_error: Option<String>,
}

/// Non-secret summary projected into `VoiceInventory.sources`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSourceSummary {
    pub id: String,
    pub name: String,
    pub kind: VoiceSourceKind,
    pub revision: u64,
    pub summary: String,
    pub priority: i32,
    pub mirrors_first: bool,
}

/// Complete local snapshot returned by `list_voice_models()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceInventory {
    pub catalog_revision: String,
    pub entries: Vec<ModelCatalogEntry>,
    pub installed: Vec<InstalledPackageReceipt>,
    pub jobs: Vec<DownloadJob>,
    pub providers: Vec<VoiceProviderSummary>,
    pub sources: Vec<VoiceSourceSummary>,
    pub state: VoiceState,
}

// ───────────────────────── Events (§4.2) ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceInventoryChangedEvent {
    pub catalog_revision: String,
    #[serde(default)]
    pub changed_keys: Vec<String>,
    #[serde(default)]
    pub removed_keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceOperationEvent {
    pub operation_id: String,
    pub revision: u64,
    pub phase: VoiceOperationPhase,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

// ───────────────────────── Voice Command Payloads (§4.1) ─────────────────────────

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveVoiceSourceRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind_hint: Option<CatalogEntryKind>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedSourceFile {
    pub path: String,
    #[serde(default, with = "serde_opt_u64_string")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    pub download_url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveVoiceSourceResult {
    pub resolved_revision: String,
    pub files: Vec<ResolvedSourceFile>,
    #[serde(default)]
    pub candidates: Vec<ModelCatalogEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanVoiceDownloadRequest {
    pub package: PackageRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PackageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedArtifactItem {
    pub package: PackageRef,
    pub role: String,
    pub install_as: String,
    pub already_installed: bool,
    #[serde(default, with = "serde_opt_u64_string")]
    pub download_bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub expanded_bytes: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadPlanResult {
    pub target_dir: String,
    pub missing: Vec<PlannedArtifactItem>,
    pub reused: Vec<PlannedArtifactItem>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub new_download_bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub expanded_bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub peak_temp_bytes: Option<u64>,
    #[serde(default, with = "serde_opt_u64_string")]
    pub available_disk_bytes: Option<u64>,
    #[serde(default)]
    pub missing_runtime_choices: Vec<PackageRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadVoiceModelRequest {
    pub request_id: String,
    pub package: PackageRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PackageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_job_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelVoiceDownloadRequest {
    pub job_id: String,
    #[serde(default)]
    pub keep_partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLocalVoiceModelRequest {
    pub request_id: String,
    pub path: String,
    pub handling: LocalImportHandling,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<BTreeMap<String, LayoutEntry>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<CatalogEntryKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingSlotPrompt {
    pub slot_key: String,
    pub label: String,
    pub required: bool,
    #[serde(default)]
    pub candidates: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportLocalReceipt {
    pub operation_id: String,
    pub needs_mapping: bool,
    #[serde(default)]
    pub detected_engine: Option<String>,
    #[serde(default)]
    pub detected_family: Option<String>,
    #[serde(default)]
    pub missing_slots: Vec<MappingSlotPrompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<InstalledPackageReceipt>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteVoiceModelRequest {
    pub package: PackageRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_with: Option<VoiceBinding>,
    #[serde(default)]
    pub disable_slot: bool,
    pub expected_selection_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeleteOutcome {
    Removed,
    Unregistered,
    RetainedByReferences,
    PendingCleanup,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteVoiceModelResult {
    pub outcome: DeleteOutcome,
    pub package: PackageRef,
    pub selection_revision: u64,
    #[serde(with = "serde_u64_string")]
    pub reclaimed_bytes: u64,
    #[serde(default)]
    pub referenced_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CleanupItemKind {
    OrphanPackage,
    UncommittedStaging,
    FailedTemp,
    ResumablePartial,
    PendingDelete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupVoiceModelsRequest {
    pub dry_run: bool,
    #[serde(default)]
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupCandidateItem {
    pub item_id: String,
    pub kind: CleanupItemKind,
    pub path: String,
    #[serde(with = "serde_u64_string")]
    pub bytes: u64,
    pub removed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupVoiceModelsResult {
    pub dry_run: bool,
    pub items: Vec<CleanupCandidateItem>,
    #[serde(with = "serde_u64_string")]
    pub total_candidate_bytes: u64,
    #[serde(with = "serde_u64_string")]
    pub reclaimed_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectVoiceModelRequest {
    pub request_id: String,
    pub scope: VoiceScope,
    pub slot: VoiceSlot,
    pub binding: VoiceBinding,
    pub expected_selection_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_route: Option<MicRoute>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SelectVoiceStatus {
    SavedForNextUse,
    Applying,
    Active,
    Reverted,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectVoiceResult {
    pub selection_revision: u64,
    pub status: SelectVoiceStatus,
    pub active_binding: VoiceBinding,
    pub desired_binding: VoiceBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceResidencyAction {
    Unload,
    Resume,
    SetTtl,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetVoiceResidencyRequest {
    pub scope: VoiceScope,
    pub slot: VoiceSlot,
    pub action: VoiceResidencyAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_unload_secs: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetVoiceResidencyResult {
    pub confirmed: bool,
    pub slot_state: VoiceSlotState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<VoiceError>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum VoiceDefinitionKind {
    Provider,
    Source,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetVoiceDefinitionRequest {
    pub kind: VoiceDefinitionKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveVoiceDefinitionRequest {
    pub kind: VoiceDefinitionKind,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<VoiceProviderDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<VoiceSourceDefinition>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceDefinitionRecord {
    pub kind: VoiceDefinitionKind,
    pub id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<VoiceProviderDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<VoiceSourceDefinition>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveVoiceDefinitionRequest {
    pub kind: VoiceDefinitionKind,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveVoiceDefinitionResult {
    pub removed: bool,
    pub id: String,
    #[serde(default)]
    pub referenced_by: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestCustomVoiceProviderRequest {
    pub request_id: String,
    pub slot: VoiceSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft: Option<VoiceProviderDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestVoiceModelRequest {
    pub request_id: String,
    pub slot: VoiceSlot,
    pub package: PackageRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PackageRef>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelVoiceOperationRequest {
    pub operation_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetVoiceOperationRequest {
    pub operation_id: String,
}

// ───────────────────────── Daemon Voice IPC Payloads (§1.1) ─────────────────────────

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonVoiceApplyPayload {
    pub config_dir_id: String,
    pub session_epoch: u64,
    pub selection_revision: u64,
    pub operation_id: String,
    pub scope: VoiceScope,
    pub slot: VoiceSlot,
    pub binding: VoiceBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_route: Option<MicRoute>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonVoiceSelfTestPayload {
    pub config_dir_id: String,
    pub operation_id: String,
    pub slot: VoiceSlot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<PackageRef>,
    #[serde(default)]
    pub options: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_and_timeout_serialize_as_decimal_strings_and_null() {
        let artifact = Artifact {
            role: "model".into(),
            source: Origin::Hf {
                repo: "handy-computer/Qwen3-ASR-1.7B-gguf".into(),
                revision: "abc123".into(),
                path: "qwen3-asr-1.7b-q8_0.gguf".into(),
                endpoint_ref: None,
            },
            mirrors: vec![],
            install_as: "qwen3-asr-1.7b-q8_0.gguf".into(),
            archive: ArchiveKind::None,
            bytes: Some(2_185_030_624),
            expanded_bytes: None,
            sha256: Some("0".repeat(64)),
        };
        let v = serde_json::to_value(&artifact).unwrap();
        assert_eq!(v["bytes"], serde_json::json!("2185030624"));
        assert_eq!(v["expandedBytes"], serde_json::Value::Null);
        let back: Artifact = serde_json::from_value(v).unwrap();
        assert_eq!(back, artifact);

        let script = ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: "python".into(),
                args: vec!["run.py".into(), "{audio_path}".into()],
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::AudioPath,
            output: ScriptOutputSpec::Json {
                pointer: "/result/text".into(),
            },
        };
        let sv = serde_json::to_value(&script).unwrap();
        assert_eq!(sv["timeoutMs"], serde_json::json!("0"));
        let sback: ScriptSpec = serde_json::from_value(sv).unwrap();
        assert_eq!(sback.timeout_ms, 0);
    }

    #[test]
    fn package_ref_canonical_key_round_trips() {
        let pr = PackageRef {
            id: "sherpa:x-asr-zh-en-480-punct".into(),
            revision: "2026-06-05".into(),
            package_key: "int8".into(),
            target: "win-x64".into(),
        };
        let key = pr.canonical_key();
        assert_eq!(key, "sherpa:x-asr-zh-en-480-punct@2026-06-05/int8#win-x64");
        assert_eq!(PackageRef::parse_canonical_key(&key), Some(pr));
    }

    #[test]
    fn voice_error_serializes_structured_camel_case() {
        let err = VoiceError::new(
            "checksum_mismatch",
            "verify",
            "SHA-256 mismatch for model.int8.onnx",
            true,
        )
        .with_field("sha256")
        .with_operation_id("op-123");
        let v = serde_json::to_value(&err).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "code": "checksum_mismatch",
                "stage": "verify",
                "field": "sha256",
                "operationId": "op-123",
                "message": "SHA-256 mismatch for model.int8.onnx",
                "retryable": true
            })
        );
    }
}
