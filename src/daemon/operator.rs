//! Kiki Dive Operator v1 protocol contracts, validation, JSON Schemas, and daemon runner boundary.
//!
//! Strictly gated behind `#[cfg(feature = "byok")]` so Form A (`kiki-dive-runtime --no-default-features`)
//! carries zero Operator, model, or multi-surface protocol surface.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use divekit_contract::strip_prefix_ascii_ci;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::AppConfig,
    daemon::{JobRef, SteerDelivery},
};

/// Compose the full 6-tool Kiki Dive manifest projection by combining the 4 pure
/// device tools with caller-supplied authoritative Operator `parameters` schemas.
#[must_use]
pub fn compose_six_tool_projection(
    operator_run_parameters: Value,
    operator_control_parameters: Value,
) -> Value {
    let dive_run = json!({
        "schemaVersion": 1,
        "name": "dive_run",
        "description": "Run or continue a bounded autonomous Operator task sharing the same physical device write arbiter.",
        "parameters": operator_run_parameters,
        "accesses": [{ "kind": "all" }],
        "disclosure": "deferred"
    });
    let dive_control = json!({
        "schemaVersion": 1,
        "name": "dive_control",
        "description": "Discover capabilities and topic docs (summary|models|targets|tools|schema), or inspect/wait/cancel Operator tasks and read chunked artifacts.",
        "parameters": operator_control_parameters,
        "accesses": [{ "kind": "all" }],
        "disclosure": "deferred"
    });
    let mut projection = divekit_tools::compact_device_four_tool_projection();
    projection.as_array_mut().expect("compact device tools are an array").extend([dive_run, dive_control]);
    projection
}

/// Operator protocol version advertised in `DaemonStatus.operator_version`.
/// Kept at `1` so existing v1 clients performing exact `== Some(1)` checks stay compatible;
/// v2 support is advertised additively via `DaemonStatus.operator_versions`.
pub const OPERATOR_PROTOCOL_VERSION: u32 = 1;
/// Legacy v1 schema version in `OperatorTaskContract` and `OperatorReceipt`.
pub const OPERATOR_SCHEMA_VERSION: u32 = 1;
/// Operator v2 schema version supporting 3-axis selection, cross-target BYOK, pure tools, and extended predicates.
pub const OPERATOR_SCHEMA_VERSION_V2: u32 = 2;
/// Supported Operator protocol versions advertised in `DaemonStatus.operator_versions`.
pub const OPERATOR_SUPPORTED_VERSIONS: [u32; 2] = [1, 2];
/// Maximum IEEE-754 safe integer for cross-language JSON parity (2^53 - 1).
pub const MAX_SAFE_JSON_INT: u64 = 9_007_199_254_740_991;

/// Valid normalized `reasoning_effort` values accepted by Operator contracts.
pub const VALID_REASONING_EFFORTS: [&str; 11] = [
    "off", "none", "minimal", "xlow", "low", "medium", "high", "xhigh", "2xhigh", "3xhigh", "max",
];

fn default_true() -> bool {
    true
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn deserialize_target_field<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorContextMode {
    Direct,
    Summary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorMode {
    Observe,
    ReadOnly,
    Execute,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorEnginePreference {
    #[default]
    Auto,
    Byok,
    Skydive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorEngine {
    Byok,
    Skydive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceMode {
    #[default]
    Metadata,
    Screenshot,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CriterionWhen {
    #[default]
    Final,
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CriterionCheck {
    WindowTitleEq {
        title: String,
    },
    AxValueEq {
        window_title: String,
        role: String,
        label: String,
        value: String,
    },
    WindowPresent {
        title: String,
        #[serde(default = "default_true")]
        exists: bool,
    },
    AxPresent {
        window_title: String,
        role: String,
        label: String,
        #[serde(default = "default_true")]
        exists: bool,
    },
    TextContains {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_title: Option<String>,
    },
}

/// Optional host-side read-only polling specification reusing [`CriterionCheck`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WaitForSpec {
    pub check: CriterionCheck,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable_samples: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile: Option<String>,
    #[serde(default)]
    pub when: CriterionWhen,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CriterionCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_for: Option<WaitForSpec>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceLayoutPreference {
    #[default]
    Auto,
    Single,
    Split,
    Grid,
    Strip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceTileMode {
    Direct,
    Observe,
    SelectOnly,
    ProposalOnly,
}

impl SurfaceTileMode {
    #[must_use]
    pub fn as_plan_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Observe => "observe",
            Self::SelectOnly => "select_only",
            Self::ProposalOnly => "proposal_only",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorSurfaceTile {
    pub id: String,
    #[serde(rename = "ref")]
    pub tile_ref: String,
    pub mode: SurfaceTileMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorSurfaces {
    #[serde(default)]
    pub layout: SurfaceLayoutPreference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    pub tiles: Vec<OperatorSurfaceTile>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorBudget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_micro_usd: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorTaskContract {
    /// Sticky host policy, retained in the session template and queued turns.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forbid_standalone_ego: bool,
    pub schema_version: u32,
    pub goal: String,
    pub mode: OperatorMode,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    #[serde(default)]
    pub allowed_side_effects: Vec<String>,
    #[serde(default)]
    pub forbidden_actions: Vec<String>,
    /// Target device selector:
    /// - `None` (field omitted): defaults to `local:desktop` when `surfaces` is also omitted.
    /// - `Some(None)` (explicit JSON `"target": null`): pure-tools task with zero device target.
    /// - `Some(Some(s))`: explicit target reference (`local:primary`, `phone:<serial>`, `remote:<id>`, etc.).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_target_field"
    )]
    #[schemars(with = "Option<String>")]
    pub target: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surfaces: Option<OperatorSurfaces>,
    #[serde(default)]
    pub engine: OperatorEnginePreference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_mode: Option<OperatorContextMode>,
    /// Optional software capability IDs discovered via `discover(scope=tools)`.
    /// `None` = minimal default for target; `Some([])` = explicitly zero extra tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Optional BYOK Skill names discovered from configured skill roots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<OperatorBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub resume_from: Option<Uuid>,
    #[serde(default)]
    pub evidence_mode: EvidenceMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorValidationError {
    pub code: &'static str,
    pub detail: String,
}

impl OperatorValidationError {
    #[must_use]
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }

    #[must_use]
    pub fn browser_owned_by_host() -> Self {
        Self::new("browser_owned_by_kiki_host", "Use the current Kiki BrowserConnections / BrowserTabs / browser__ego_run instead of standalone Ego")
    }

    #[must_use]
    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new("invalid_contract", detail)
    }

    #[must_use]
    pub fn unsupported_target(detail: impl Into<String>) -> Self {
        Self::new("unsupported_target", detail)
    }
}

impl std::fmt::Display for OperatorValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for OperatorValidationError {}

fn is_non_blank(value: &str) -> bool {
    value.chars().any(|c| !c.is_whitespace())
}

fn is_local_target_ref(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.eq_ignore_ascii_case("local:desktop")
        || trimmed.eq_ignore_ascii_case("local:primary")
    {
        return true;
    }
    if let Some(idx) = strip_prefix_ascii_ci(trimmed, "local:monitor-") {
        return !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_local_surface_ref(tile_ref: &str) -> bool {
    strip_prefix_ascii_ci(tile_ref.trim(), "display:").is_some_and(is_non_blank)
}

fn valid_surface_ref_prefix(tile_ref: &str) -> bool {
    let trimmed = tile_ref.trim();
    for prefix in ["display:", "phone:", "remote:", "camera:"] {
        if let Some(rest) = strip_prefix_ascii_ci(trimmed, prefix) {
            return is_non_blank(rest);
        }
    }
    false
}

/// Canonical physical resource key used for atomic multi-task concurrency arbitration.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum OperatorResourceKey {
    /// All local desktop monitors and windows share one keyboard/mouse domain.
    Local,
    /// Concrete Android ADB serial (resolved from `phone:auto` before lock acquisition).
    Phone(String),
    /// Canonical `kiki.cua.provider.v1` remote target ID (with `remote:` wrapper stripped).
    Remote(String),
    /// Independent Ego browser Space (when explicitly isolated).
    EgoSpace(String),
    /// Shared Ego browser instance.
    EgoShared,
    /// Explicit custom resource tag.
    Custom(String),
}

impl OperatorResourceKey {
    /// The discovery group `browser` and the Ego tool IDs share one authority.
    #[must_use]
    pub fn for_browser_tool(tool: &str) -> Option<Self> {
        match tool.trim().to_ascii_lowercase().as_str() {
            "browser" | "ego" | "ego_browser" => Some(Self::EgoShared),
            other => other.strip_prefix("ego:").map(|space| Self::EgoSpace(space.to_owned())),
        }
    }

    #[must_use]
    pub fn is_browser_declaration(tool: &str) -> bool {
        let leaf = tool.rsplit("__").next().unwrap_or(tool).trim();
        Self::for_browser_tool(tool).is_some()
            || (leaf != tool && Self::for_browser_tool(leaf).is_some())
            || leaf.eq_ignore_ascii_case("ego_run") || leaf.eq_ignore_ascii_case("ego_status")
    }

    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::Local => "local".to_owned(),
            Self::Phone(serial) => format!("phone:{serial}"),
            Self::Remote(id) => format!("remote:{id}"),
            Self::EgoSpace(space) => format!("ego:{space}"),
            Self::EgoShared => "ego:shared".to_owned(),
            Self::Custom(id) => id.clone(),
        }
    }

    #[must_use]
    pub fn to_physical_domain_key(&self) -> divekit_contract::PhysicalDomainKey {
        match self {
            Self::Local => divekit_contract::PhysicalDomainKey::Local,
            Self::Phone(serial) => divekit_contract::PhysicalDomainKey::Phone(serial.clone()),
            Self::Remote(id) => divekit_contract::PhysicalDomainKey::Remote(id.clone()),
            Self::EgoSpace(space) => {
                divekit_contract::PhysicalDomainKey::Opaque(format!("ego:{space}"))
            }
            Self::EgoShared => divekit_contract::PhysicalDomainKey::Opaque("ego:shared".to_owned()),
            Self::Custom(id) => divekit_contract::PhysicalDomainKey::Opaque(id.clone()),
        }
    }

    #[must_use]
    pub fn from_physical_domain_key(key: &divekit_contract::PhysicalDomainKey) -> Self {
        match key {
            divekit_contract::PhysicalDomainKey::Local => Self::Local,
            divekit_contract::PhysicalDomainKey::Phone(serial) => Self::Phone(serial.clone()),
            divekit_contract::PhysicalDomainKey::Remote(id) => Self::Remote(id.clone()),
            divekit_contract::PhysicalDomainKey::Opaque(id) => {
                if id == "ego:shared" {
                    Self::EgoShared
                } else if let Some(space) = id.strip_prefix("ego:") {
                    Self::EgoSpace(space.to_owned())
                } else {
                    Self::Custom(id.clone())
                }
            }
        }
    }
}

/// Access mode requested against a physical [`OperatorResourceKey`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResourceAccess {
    /// Exclusive write lease (`execute`, `read_only`, and Uplink).
    Write,
    /// Shared truly passive observation (`observe` mode only; never steals focus or advances writer obs ID).
    PassiveRead,
}

impl From<ResourceAccess> for divekit_contract::DomainAccess {
    fn from(value: ResourceAccess) -> Self {
        match value {
            ResourceAccess::Write => Self::Write,
            ResourceAccess::PassiveRead => Self::PassiveRead,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResourceReservation {
    pub key: OperatorResourceKey,
    pub access: ResourceAccess,
}

impl ResourceReservation {
    #[must_use]
    pub fn to_domain_reservation(&self) -> divekit_contract::DomainReservation {
        divekit_contract::DomainReservation {
            key: self.key.to_physical_domain_key(),
            access: self.access.into(),
        }
    }
}

/// Normalize any target or surface reference into its primary canonical [`OperatorResourceKey`].
///
/// For physical write arbitration, prefer [`canonical_resource_keys_for_ref`] because
/// UU Win32 foreground targets (`uu:*`, `uu-device:*`, `uuyc:*`) require BOTH
/// `Remote(<canonical>)` AND `Local` atomically (63A §7.1).
#[must_use]
pub fn canonical_resource_key_for_ref(raw: &str) -> OperatorResourceKey {
    canonical_resource_keys_for_ref(raw)
        .into_iter()
        .next()
        .unwrap_or_else(|| OperatorResourceKey::Custom(raw.trim().to_owned()))
}

/// Normalize any target or surface reference into ALL physical [`OperatorResourceKey`]s
/// required for atomic write arbitration (delegating directly to
/// [`divekit_contract::canonical_domains_for_target`]).
#[must_use]
pub fn canonical_resource_keys_for_ref(raw: &str) -> Vec<OperatorResourceKey> {
    divekit_contract::canonical_domains_for_target(raw)
        .iter()
        .map(OperatorResourceKey::from_physical_domain_key)
        .collect()
}

/// Deduplicate reservations while preserving tile/declaration order, upgrading to `Write` if any tile writes it.
#[must_use]
pub fn normalize_resource_reservations(
    raw: Vec<ResourceReservation>,
) -> Vec<ResourceReservation> {
    let mut out: Vec<ResourceReservation> = Vec::with_capacity(raw.len());
    for item in raw {
        if let Some(existing) = out.iter_mut().find(|e| e.key == item.key) {
            if item.access == ResourceAccess::Write {
                existing.access = ResourceAccess::Write;
            }
        } else {
            out.push(item);
        }
    }
    out
}

fn is_phone_auto_ref(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("phone") || trimmed.eq_ignore_ascii_case("phone:auto")
}

fn ref_needs_dynamic_resolution(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("phone")
        || strip_prefix_ascii_ci(trimmed, "phone:").is_some()
        || strip_prefix_ascii_ci(trimmed, "remote:").is_some()
        || strip_prefix_ascii_ci(trimmed, "uu-device:").is_some()
        || strip_prefix_ascii_ci(trimmed, "uuyc:").is_some()
}

/// Pin dynamic `phone` / `phone:auto` references in `contract` to the concrete serial selected
/// in `resolved_resources`, excluding any phone serials already explicitly named on other tiles
/// so mixed `phone:A` + `phone:auto` never misbinds `auto` to `A` (R4-08 / D5).
#[must_use]
pub fn pin_contract_targets_from_resources(
    contract: &OperatorTaskContract,
    resolved_resources: &[ResourceReservation],
) -> OperatorTaskContract {
    let mut pinned = contract.clone();
    let explicit_phones: std::collections::HashSet<String> = contract
        .static_resource_reservations()
        .into_iter()
        .filter_map(|r| match r.key {
            OperatorResourceKey::Phone(s) if !s.eq_ignore_ascii_case("auto") => Some(s),
            _ => None,
        })
        .collect();
    let auto_phone_serial = resolved_resources
        .iter()
        .find_map(|r| match &r.key {
            OperatorResourceKey::Phone(s)
                if !s.eq_ignore_ascii_case("auto") && !explicit_phones.contains(s) =>
            {
                Some(s.clone())
            }
            _ => None,
        })
        .or_else(|| {
            resolved_resources.iter().find_map(|r| match &r.key {
                OperatorResourceKey::Phone(s) if !s.eq_ignore_ascii_case("auto") => {
                    Some(s.clone())
                }
                _ => None,
            })
        });

    if let Some(ref serial) = auto_phone_serial {
        if let Some(ref mut surfaces) = pinned.surfaces {
            for tile in &mut surfaces.tiles {
                if is_phone_auto_ref(&tile.tile_ref) {
                    tile.tile_ref = format!("phone:{serial}");
                }
            }
        } else if let Some(Some(ref mut target)) = pinned.target
            && is_phone_auto_ref(target)
        {
            *target = format!("phone:{serial}");
        }
    }
    pinned
}

fn validate_criterion_check(
    criterion_id: &str,
    check: &CriterionCheck,
    resolved_is_local: bool,
    resolved_is_pure_tools: bool,
) -> Result<(), OperatorValidationError> {
    match check {
        CriterionCheck::WindowTitleEq { title } | CriterionCheck::WindowPresent { title, .. } => {
            if !is_non_blank(title) {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{criterion_id}' check.title must not be blank"
                )));
            }
            if !resolved_is_local {
                return Err(OperatorValidationError::new(
                    "unsupported_check",
                    format!(
                        "criterion '{criterion_id}' uses a local window check against a non-local target"
                    ),
                ));
            }
        }
        CriterionCheck::AxValueEq {
            window_title,
            role,
            label,
            value,
        } => {
            if !is_non_blank(window_title)
                || !is_non_blank(role)
                || !is_non_blank(label)
                || !is_non_blank(value)
            {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{criterion_id}' ax_value_eq fields must not be blank"
                )));
            }
            if !resolved_is_local {
                return Err(OperatorValidationError::new(
                    "unsupported_check",
                    format!(
                        "criterion '{criterion_id}' uses a local AX check against a non-local target"
                    ),
                ));
            }
        }
        CriterionCheck::AxPresent {
            window_title,
            role,
            label,
            ..
        } => {
            if !is_non_blank(window_title) || !is_non_blank(role) || !is_non_blank(label) {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{criterion_id}' ax_present fields must not be blank"
                )));
            }
            if !resolved_is_local {
                return Err(OperatorValidationError::new(
                    "unsupported_check",
                    format!(
                        "criterion '{criterion_id}' uses a local AX check against a non-local target"
                    ),
                ));
            }
        }
        CriterionCheck::TextContains { text, window_title } => {
            if !is_non_blank(text) {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{criterion_id}' text_contains.text must not be blank"
                )));
            }
            if let Some(wt) = window_title
                && !is_non_blank(wt)
            {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{criterion_id}' text_contains.window_title must not be blank"
                )));
            }
            if !resolved_is_local && !resolved_is_pure_tools && window_title.is_some() {
                return Err(OperatorValidationError::new(
                    "unsupported_check",
                    format!(
                        "criterion '{criterion_id}' window_title filter requires a local desktop target"
                    ),
                ));
            }
        }
    }
    Ok(())
}

impl OperatorTaskContract {
    /// Explicit string target if provided (returns `None` for both omitted target and `"target": null`).
    #[must_use]
    pub fn target_str(&self) -> Option<&str> {
        self.target
            .as_ref()
            .and_then(|inner| inner.as_deref())
    }

    /// True when the caller explicitly passed `"target": null` (pure software tools task).
    #[must_use]
    pub fn is_pure_tools(&self) -> bool {
        matches!(self.target, Some(None)) && self.surfaces.is_none()
    }

    /// Effective single target string: `None` for pure tools or multi-surface,
    /// `Some("local:desktop")` when omitted, or `Some(explicit)` when provided.
    #[must_use]
    pub fn effective_target_or_default(&self) -> Option<&str> {
        if self.surfaces.is_some() || self.is_pure_tools() {
            return None;
        }
        Some(
            self.target_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("local:desktop"),
        )
    }

    pub fn check_browser_owner(&self, managed: bool) -> Result<(), OperatorValidationError> {
        if managed || self.forbid_standalone_ego {
            let mut declarations = self.tools.iter().flatten().map(String::as_str)
                .chain(self.target_str())
                .chain(self.surfaces.iter().flat_map(|s| &s.tiles).map(|t| t.tile_ref.as_str()));
            if declarations.any(OperatorResourceKey::is_browser_declaration) {
                return Err(OperatorValidationError::browser_owned_by_host());
            }
        }
        Ok(())
    }

    /// Validate every static contract invariant defined in Operator v1 & v2 blueprint §二/§五/§六/§七.
    pub fn validate(&self) -> Result<(), OperatorValidationError> {
        self.check_browser_owner(false)?;
        if self.schema_version != OPERATOR_SCHEMA_VERSION
            && self.schema_version != OPERATOR_SCHEMA_VERSION_V2
        {
            return Err(OperatorValidationError::invalid(format!(
                "unsupported schema_version {} (expected {OPERATOR_SCHEMA_VERSION} or {OPERATOR_SCHEMA_VERSION_V2})",
                self.schema_version
            )));
        }
        if !is_non_blank(&self.goal) {
            return Err(OperatorValidationError::invalid(
                "goal must contain non-whitespace text",
            ));
        }
        if self.acceptance_criteria.is_empty() {
            return Err(OperatorValidationError::invalid(
                "acceptance_criteria must contain at least one criterion",
            ));
        }
        if self.target.is_some() && self.surfaces.is_some() {
            return Err(OperatorValidationError::invalid(
                "target and surfaces are mutually exclusive",
            ));
        }

        if let Some(provider) = &self.provider {
            if !is_non_blank(provider) {
                return Err(OperatorValidationError::invalid(
                    "provider must not be blank when specified",
                ));
            }
            if self.engine == OperatorEnginePreference::Skydive {
                return Err(OperatorValidationError::new(
                    "incompatible_selection",
                    "provider is only valid for BYOK routes and cannot be combined with engine=skydive",
                ));
            }
        }
        if let Some(model) = &self.model
            && !is_non_blank(model)
        {
            return Err(OperatorValidationError::invalid(
                "model must not be blank when specified",
            ));
        }
        if !self.skills.is_empty() {
            for (idx, skill) in self.skills.iter().enumerate() {
                if !is_non_blank(skill) {
                    return Err(OperatorValidationError::invalid(format!(
                        "skills[{idx}] must not be blank"
                    )));
                }
            }
        }
        if let Some(tools) = &self.tools {
            for (idx, tool) in tools.iter().enumerate() {
                if !is_non_blank(tool) {
                    return Err(OperatorValidationError::invalid(format!(
                        "tools[{idx}] must not be blank"
                    )));
                }
            }
        }

        match self.mode {
            OperatorMode::Execute => {
                if self.allowed_side_effects.is_empty() {
                    return Err(OperatorValidationError::invalid(
                        "execute mode requires at least one entry in allowed_side_effects",
                    ));
                }
            }
            OperatorMode::Observe | OperatorMode::ReadOnly => {
                if !self.allowed_side_effects.is_empty() {
                    return Err(OperatorValidationError::invalid(
                        "allowed_side_effects must be empty unless mode is execute",
                    ));
                }
            }
        }

        for (idx, line) in self.allowed_side_effects.iter().enumerate() {
            if !is_non_blank(line) {
                return Err(OperatorValidationError::invalid(format!(
                    "allowed_side_effects[{idx}] must not be blank"
                )));
            }
        }
        for (idx, line) in self.forbidden_actions.iter().enumerate() {
            if !is_non_blank(line) {
                return Err(OperatorValidationError::invalid(format!(
                    "forbidden_actions[{idx}] must not be blank"
                )));
            }
        }

        if let Some(effort) = &self.reasoning_effort {
            let trimmed = effort.trim();
            if !VALID_REASONING_EFFORTS.contains(&trimmed) {
                return Err(OperatorValidationError::invalid(format!(
                    "invalid reasoning_effort '{trimmed}'"
                )));
            }
        }

        if let Some(budget) = &self.budget {
            if let Some(ms) = budget.timeout_ms
                && ms > MAX_SAFE_JSON_INT
            {
                return Err(OperatorValidationError::invalid(
                    "budget.timeout_ms exceeds safe integer range",
                ));
            }
            if let Some(cost) = budget.max_cost_micro_usd
                && cost > MAX_SAFE_JSON_INT
            {
                return Err(OperatorValidationError::invalid(
                    "budget.max_cost_micro_usd exceeds safe integer range",
                ));
            }
        }

        // Validate target when specified.
        match &self.target {
            Some(None) => {
                // Explicit `target: null` -> pure-tools task; requires BYOK-compatible selection and at least one capability.
                if self.engine == OperatorEnginePreference::Skydive {
                    return Err(OperatorValidationError::new(
                        "incompatible_selection",
                        "target=null pure-tools tasks are not supported on engine=skydive; use engine=byok or auto",
                    ));
                }
                let has_tools = self.tools.as_ref().is_some_and(|t| !t.is_empty());
                let has_skills = !self.skills.is_empty();
                if !has_tools && !has_skills {
                    return Err(OperatorValidationError::invalid(
                        "target=null pure-tools contract requires at least one capability in tools or skills",
                    ));
                }
            }
            Some(Some(target)) => {
                let trimmed = target.trim();
                if !is_non_blank(trimmed) {
                    return Err(OperatorValidationError::invalid("target must not be blank"));
                }
                if strip_prefix_ascii_ci(trimmed, "local:window:").is_some() {
                    return Err(OperatorValidationError::unsupported_target(
                        "local:window:<hwnd> is not supported by Operator contracts; use atomic windows/observe/act tools",
                    ));
                }
                if strip_prefix_ascii_ci(trimmed, "local:").is_some() && !is_local_target_ref(trimmed)
                {
                    return Err(OperatorValidationError::unsupported_target(format!(
                        "unsupported local target '{trimmed}'"
                    )));
                }
            }
            None => {}
        }

        // Validate surfaces when specified.
        let mut tile_refs_by_id: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        if let Some(surfaces) = &self.surfaces {
            if self.engine == OperatorEnginePreference::Byok {
                return Err(OperatorValidationError::new(
                    "incompatible_selection",
                    "engine=byok does not synthesize multi-surface realtime mosaic streams; use engine=skydive or auto",
                ));
            }
            if surfaces.tiles.is_empty() {
                return Err(OperatorValidationError::invalid(
                    "surfaces.tiles must contain at least one tile",
                ));
            }
            let mut seen_lower = HashSet::new();
            for tile in &surfaces.tiles {
                if !is_non_blank(&tile.id) {
                    return Err(OperatorValidationError::invalid(
                        "surfaces.tiles[].id must not be blank",
                    ));
                }
                if !is_non_blank(&tile.tile_ref) {
                    return Err(OperatorValidationError::invalid(format!(
                        "tile '{}' ref must not be blank",
                        tile.id
                    )));
                }
                if !valid_surface_ref_prefix(&tile.tile_ref) {
                    return Err(OperatorValidationError::unsupported_target(format!(
                        "tile '{}' ref '{}' must start with display:, phone:, remote:, or camera:",
                        tile.id, tile.tile_ref
                    )));
                }
                let lower = tile.id.trim().to_ascii_lowercase();
                if !seen_lower.insert(lower) {
                    return Err(OperatorValidationError::invalid(format!(
                        "duplicate tile id '{}' (case-insensitive)",
                        tile.id
                    )));
                }
                if strip_prefix_ascii_ci(tile.tile_ref.trim(), "camera:").is_some()
                    && tile.mode != SurfaceTileMode::Observe
                {
                    return Err(OperatorValidationError::invalid(format!(
                        "camera tile '{}' must use mode=observe",
                        tile.id
                    )));
                }
                if self.mode == OperatorMode::Observe && tile.mode == SurfaceTileMode::Direct {
                    return Err(OperatorValidationError::invalid(format!(
                        "observe contract rejects direct tile '{}'",
                        tile.id
                    )));
                }
                tile_refs_by_id.insert(tile.id.as_str(), tile.tile_ref.trim());
            }
            if let Some(main) = &surfaces.main {
                if !is_non_blank(main) || !tile_refs_by_id.contains_key(main.as_str()) {
                    return Err(OperatorValidationError::invalid(format!(
                        "surfaces.main '{main}' does not match any tile id"
                    )));
                }
            }
        }

        // Validate acceptance criteria.
        let mut seen_criteria = HashSet::new();
        for criterion in &self.acceptance_criteria {
            if !is_non_blank(&criterion.id) {
                return Err(OperatorValidationError::invalid(
                    "acceptance_criteria[].id must not be blank",
                ));
            }
            if !seen_criteria.insert(criterion.id.as_str()) {
                return Err(OperatorValidationError::invalid(format!(
                    "duplicate acceptance criterion id '{}'",
                    criterion.id
                )));
            }
            if !is_non_blank(&criterion.description) {
                return Err(OperatorValidationError::invalid(format!(
                    "criterion '{}' description must not be blank",
                    criterion.id
                )));
            }

            let resolved_is_pure_tools = self.is_pure_tools();
            let resolved_is_local = if let Some(surfaces) = &self.surfaces {
                if surfaces.tiles.len() > 1 {
                    let Some(tile_id) = criterion.tile.as_deref() else {
                        return Err(OperatorValidationError::invalid(format!(
                            "criterion '{}' must specify tile when multiple tiles are present",
                            criterion.id
                        )));
                    };
                    let Some(tile_ref) = tile_refs_by_id.get(tile_id) else {
                        return Err(OperatorValidationError::invalid(format!(
                            "criterion '{}' references unknown tile '{tile_id}'",
                            criterion.id
                        )));
                    };
                    is_local_surface_ref(tile_ref)
                } else {
                    let only_tile = &surfaces.tiles[0];
                    if let Some(tile_id) = criterion.tile.as_deref()
                        && tile_id != only_tile.id
                    {
                        return Err(OperatorValidationError::invalid(format!(
                            "criterion '{}' references unknown tile '{tile_id}'",
                            criterion.id
                        )));
                    }
                    is_local_surface_ref(&only_tile.tile_ref)
                }
            } else {
                if criterion.tile.is_some() {
                    return Err(OperatorValidationError::invalid(format!(
                        "criterion '{}' must not specify tile when surfaces is omitted",
                        criterion.id
                    )));
                }
                if resolved_is_pure_tools {
                    false
                } else {
                    self.target_str().map_or(true, is_local_target_ref)
                }
            };

            if let Some(check) = &criterion.check {
                validate_criterion_check(
                    &criterion.id,
                    check,
                    resolved_is_local,
                    resolved_is_pure_tools,
                )?;
            }
            if let Some(wait_for) = &criterion.wait_for {
                validate_criterion_check(
                    &criterion.id,
                    &wait_for.check,
                    resolved_is_local,
                    resolved_is_pure_tools,
                )?;
                if let Some(ms) = wait_for.timeout_ms
                    && ms > MAX_SAFE_JSON_INT
                {
                    return Err(OperatorValidationError::invalid(format!(
                        "criterion '{}' wait_for.timeout_ms exceeds safe integer range",
                        criterion.id
                    )));
                }
            }
        }

        Ok(())
    }

    /// Normalize `reasoning_effort` (`off` -> `none`).
    #[must_use]
    pub fn normalized_reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref().map(|raw| match raw.trim() {
            "off" => "none",
            other => other,
        })
    }

    /// Whether this contract touches the local desktop at all (false for pure phone/remote/camera/pure-tools).
    #[must_use]
    pub fn uses_local_desktop(&self) -> bool {
        if let Some(surfaces) = &self.surfaces {
            return surfaces
                .tiles
                .iter()
                .any(|tile| is_local_surface_ref(&tile.tile_ref));
        }
        if self.is_pure_tools() {
            return false;
        }
        self.target_str().map_or(true, is_local_target_ref)
    }

    /// Whether this contract structurally requires SkyDive's realtime mosaic compositor.
    /// Single phone/remote targets are NO LONGER forced to SkyDive (blueprint §二).
    #[must_use]
    pub fn requires_skydive(&self) -> bool {
        if self.engine == OperatorEnginePreference::Skydive {
            return true;
        }
        self.surfaces.is_some()
    }

    /// Static physical resource reservations derived directly from the contract before async alias resolution.
    #[must_use]
    pub fn static_resource_reservations(&self) -> Vec<ResourceReservation> {
        let mut raw = Vec::new();
        let allow_passive_share = self.schema_version >= OPERATOR_SCHEMA_VERSION_V2;
        if let Some(surfaces) = &self.surfaces {
            for tile in &surfaces.tiles {
                let is_observe_tile = self.mode == OperatorMode::Observe
                    || tile.mode == SurfaceTileMode::Observe
                    || strip_prefix_ascii_ci(tile.tile_ref.trim(), "camera:").is_some();
                let access = if allow_passive_share && is_observe_tile {
                    ResourceAccess::PassiveRead
                } else {
                    ResourceAccess::Write
                };
                for key in canonical_resource_keys_for_ref(&tile.tile_ref) {
                    raw.push(ResourceReservation { key, access });
                }
            }
        } else if !self.is_pure_tools() {
            let target = self.effective_target_or_default().unwrap_or("local:desktop");
            let access = if allow_passive_share && self.mode == OperatorMode::Observe {
                ResourceAccess::PassiveRead
            } else {
                ResourceAccess::Write
            };
            for key in canonical_resource_keys_for_ref(target) {
                raw.push(ResourceReservation { key, access });
            }
        }
        if let Some(tools) = &self.tools {
            for tool in tools {
                if let Some(key) = OperatorResourceKey::for_browser_tool(tool) {
                    let access = if allow_passive_share && self.mode == OperatorMode::Observe {
                        ResourceAccess::PassiveRead
                    } else {
                        ResourceAccess::Write
                    };
                    raw.push(ResourceReservation { key, access });
                }
            }
        }
        normalize_resource_reservations(raw)
    }

    /// Whether this contract carries mutating intent — either by reserving a physical/browser
    /// write domain OR by authorizing `OperatorMode::Execute` on software/MCP tools (`target: null`).
    ///
    /// Pure-tools (`target: null`) Execute contracts intentionally do not take physical domain
    /// locks, yet still authorize non-idempotent side effects that must not be auto-replayed
    /// after a predecessor turn settles with `has_unknown_delivery == true` (R4-06).
    #[must_use]
    pub fn has_mutating_intent(&self) -> bool {
        if self.mode == OperatorMode::Execute {
            return true;
        }
        self.static_resource_reservations()
            .iter()
            .any(|r| r.access == ResourceAccess::Write)
    }

    /// True when this contract references a possible target alias (`phone:*`, `remote:*`,
    /// `uu-device:*`, `uuyc:*`) that must be resolved to a concrete hardware identity at queue
    /// admission so write-domain epochs and templates bind to the real physical domain (R4-08 / D5).
    #[must_use]
    pub fn needs_dynamic_target_resolution(&self) -> bool {
        if let Some(ref surfaces) = self.surfaces {
            return surfaces
                .tiles
                .iter()
                .any(|t| ref_needs_dynamic_resolution(&t.tile_ref));
        }
        self.effective_target_or_default()
            .is_some_and(ref_needs_dynamic_resolution)
    }

    /// Canonical target signature used to enforce `resume_from` target identity match.
    #[must_use]
    pub fn target_signature(&self) -> String {
        if let Some(surfaces) = &self.surfaces {
            let mut parts: Vec<String> = surfaces
                .tiles
                .iter()
                .map(|t| format!("{}={}", t.id.trim().to_ascii_lowercase(), t.tile_ref.trim()))
                .collect();
            parts.sort();
            return format!("surfaces:{}", parts.join(","));
        }
        if self.is_pure_tools() {
            return "target:null".to_owned();
        }
        let target = self
            .target_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local:desktop");
        format!("target:{target}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TargetBinding {
    pub tile: Option<String>,
    pub target: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorStatus {
    Completed,
    NeedsHuman,
    Blocked,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationKind {
    WindowTitleEq,
    AxValueEq,
    WindowPresent,
    AxPresent,
    TextContains,
    Visual,
}

impl VerificationKind {
    /// True when this evidence kind is a deterministic machine-verifiable check (not descriptive `Visual`).
    #[must_use]
    pub fn is_machine_check(self) -> bool {
        matches!(
            self,
            Self::WindowTitleEq
                | Self::AxValueEq
                | Self::WindowPresent
                | Self::AxPresent
                | Self::TextContains
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationResult {
    Matched,
    Mismatch,
    Review,
    Missing,
    Unknown,
}

/// Per-action physical delivery status (blueprint §六).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionDeliveryStatus {
    NotDelivered,
    DeliveredVerified,
    DeliveredUnverified,
    DeliveryUncertain,
    Unknown,
}

impl ActionDeliveryStatus {
    /// True when the action's physical delivery outcome is unresolved (`delivery_uncertain` or `unknown`).
    #[must_use]
    pub fn is_uncertain_or_unknown(self) -> bool {
        matches!(self, Self::DeliveryUncertain | Self::Unknown)
    }
}

/// Whether repeating an action is mechanically safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionRetrySafety {
    Safe,
    Unsafe,
}

/// Per-action delivery evidence anchored by `call_id + action_index`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ActionDeliveryRecord {
    pub call_id: String,
    pub action_index: usize,
    pub target: String,
    pub delivery: ActionDeliveryStatus,
    pub retry: ActionRetrySafety,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Caller's requested 3-axis selection (before resolution).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestedBinding {
    pub engine: OperatorEnginePreference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_mode: Option<OperatorContextMode>,
}

/// Host-resolved concrete engine/provider/model/effort binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ResolvedBinding {
    pub engine: OperatorEngine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Where this binding came from (`explicit`, `config_default`, `fallback_route`, `auto_preference`).
    pub source: String,
}

/// Actual wire-level parameters emitted to the upstream model/realtime protocol.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WireBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Upstream server-confirmed parameters (populated ONLY when the server echoed/confirmed them).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfirmedBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Context fidelity carried into a turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContextFidelity {
    Full,
    Summary,
    #[default]
    None,
}

/// Complete binding provenance reported on each v2 turn (blueprint §二).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BindingReport {
    pub requested: RequestedBinding,
    pub resolved: ResolvedBinding,
    pub wire: WireBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<ConfirmedBinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adjustments: Vec<String>,
    #[serde(default)]
    pub context_fidelity: ContextFidelity,
}

/// Scope for read-only `control({ op: "discover" })` drill-down (blueprint §二).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverScope {
    #[default]
    Summary,
    Models,
    Targets,
    Tools,
    Schema,
}

/// Parameters for `discover` (shared by `OperatorControl::Discover` and IPC).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverRequest {
    #[serde(default)]
    pub scope: DiscoverScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<OperatorEnginePreference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub refresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// Explicit distinction between local config, listed models, credential presence, and confirmed inference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ModelAvailabilityStatus {
    Configured,
    Listed,
    CredentialPresent,
    LastConfirmed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverEngineSummary {
    pub engine: OperatorEngine,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    pub model_list_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverModelEntry {
    pub engine: OperatorEngine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    pub status: ModelAvailabilityStatus,
    pub credential_present: bool,
    pub supports_vision: bool,
    pub has_tariff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverTargetEntry {
    pub id: String,
    pub kind: String,
    pub display_name: String,
    pub supported: bool,
    pub available: bool,
    pub enabled: bool,
    pub engines: Vec<OperatorEngine>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifiable_predicates: Vec<String>,
    pub can_parallel: bool,
    pub can_screenshot: bool,
    pub resource_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverToolEntry {
    pub id: String,
    pub group: String,
    pub display_name: String,
    pub supported: bool,
    pub available: bool,
    pub enabled: bool,
    pub engines: Vec<OperatorEngine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

/// Sanitized allowlist response from `control({ op: "discover" })`.
/// Never contains raw config objects, file paths, URLs, credential refs, env var names, or upstream bodies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoverResponse {
    pub protocol_version: u32,
    pub supported_versions: Vec<u32>,
    pub scope: DiscoverScope,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub engines: Vec<DiscoverEngineSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_counts: Option<std::collections::BTreeMap<String, usize>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<DiscoverModelEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<DiscoverTargetEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<DiscoverToolEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_list_complete: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_examples: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VerificationEvidence {
    pub criterion_id: String,
    pub target: String,
    pub kind: VerificationKind,
    pub result: VerificationResult,
    pub observed: String,
    pub observation_id: Option<String>,
    pub at_ms: u64,
    pub artifact_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorBlocker {
    pub code: String,
    pub detail: String,
    pub next_step: String,
    pub screenshot_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Screenshot,
    File,
    Report,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorArtifact {
    pub id: String,
    pub kind: ArtifactKind,
    pub path: String,
    pub target: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SideFindCategory {
    Benefit,
    Shortcut,
    Status,
    Risk,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SideFind {
    pub category: SideFindCategory,
    pub title: String,
    pub detail: String,
    pub anchor: String,
    pub trusted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorReceipt {
    pub schema_version: u32,
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub session_id: Option<String>,
    pub engine: OperatorEngine,
    pub targets: Vec<TargetBinding>,
    pub rev: u64,
    pub status: OperatorStatus,
    pub completed: bool,
    pub verified: bool,
    pub summary: String,
    pub verification_evidence: Vec<VerificationEvidence>,
    pub blocker: Option<OperatorBlocker>,
    pub artifacts: Vec<OperatorArtifact>,
    pub side_finds: Vec<SideFind>,
    pub actions_planned: u64,
    pub actions_executed: u64,
    pub cost_micro_usd: Option<u64>,
    pub elapsed_ms: u64,
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub action_deliveries: Vec<ActionDeliveryRecord>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_unknown_delivery: bool,
}

impl OperatorReceipt {
    /// Enforce design §3 / blueprint §六 receipt invariants before returning to any caller.
    pub fn validate_invariants(&self) -> Result<(), String> {
        if self.schema_version != OPERATOR_SCHEMA_VERSION
            && self.schema_version != OPERATOR_SCHEMA_VERSION_V2
        {
            return Err("schema_version must be 1 or 2".into());
        }
        if !is_non_blank(&self.summary) {
            return Err("summary must be non-blank".into());
        }
        if self.side_finds.len() > 3 {
            return Err("side_finds must contain at most 3 items".into());
        }
        if self.side_finds.iter().any(|s| s.trusted) {
            return Err("side_finds[].trusted must always be false".into());
        }
        if self.status == OperatorStatus::Completed {
            if !self.completed || self.blocker.is_some() {
                return Err("completed receipt must have completed=true and blocker=null".into());
            }
            if self.verification_evidence.is_empty() {
                return Err("completed receipt must have non-empty verification_evidence".into());
            }
            for ev in &self.verification_evidence {
                if !matches!(
                    ev.result,
                    VerificationResult::Matched | VerificationResult::Review
                ) {
                    return Err("completed receipt cannot contain missing/mismatch/unknown evidence".into());
                }
                if ev
                    .observation_id
                    .as_deref()
                    .is_none_or(|id| id.is_empty())
                {
                    return Err("completed receipt evidence must include observation_id".into());
                }
            }
        } else {
            if self.completed || self.verified || self.blocker.is_none() {
                return Err(
                    "non-completed receipt must have completed=false, verified=false, and blocker!=null"
                        .into(),
                );
            }
        }
        if self.verified {
            if self.has_unknown_delivery
                || self
                    .action_deliveries
                    .iter()
                    .any(|a| a.delivery.is_uncertain_or_unknown())
            {
                return Err(
                    "verified=true is forbidden while any action delivery is uncertain or unknown"
                        .into(),
                );
            }
            if self.verification_evidence.is_empty() {
                return Err("verified=true requires non-empty verification_evidence".into());
            }
            for ev in &self.verification_evidence {
                if ev.result != VerificationResult::Matched
                    || !ev.kind.is_machine_check()
                    || ev.observation_id.as_deref().is_none_or(|id| id.is_empty())
                {
                    return Err(
                        "verified=true requires every evidence item to be matched via machine check with observation_id"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Project a finished receipt into the sanitized `resume_from` summary (design §2.7).
    /// Strips permissions, leases, raw coordinates, unconsumed steers, and untrusted `side_finds`.
    #[must_use]
    pub fn to_resume_summary(&self, target_signature: String) -> OperatorResumeSummary {
        OperatorResumeSummary {
            task_id: self.task_id,
            engine: self.engine,
            targets: self.targets.clone(),
            target_signature,
            status: self.status,
            completed: self.completed,
            verified: self.verified,
            summary: self.summary.clone(),
            verification_evidence: self.verification_evidence.clone(),
            blocker: self.blocker.clone(),
            artifacts: self.artifacts.clone(),
            actions_executed: self.actions_executed,
            warnings: self.warnings.clone(),
        }
    }
}

/// Sanitized snapshot of a finished Operator task carried into a follow-up `resume_from` task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorResumeSummary {
    pub task_id: Uuid,
    pub engine: OperatorEngine,
    pub targets: Vec<TargetBinding>,
    pub target_signature: String,
    pub status: OperatorStatus,
    pub completed: bool,
    pub verified: bool,
    pub summary: String,
    pub verification_evidence: Vec<VerificationEvidence>,
    pub blocker: Option<OperatorBlocker>,
    pub artifacts: Vec<OperatorArtifact>,
    pub actions_executed: u64,
    pub warnings: Vec<String>,
}

/// Unified control request shared by CLI (`operator status/steer/cancel/discover`), daemon IPC, and MCP `operator_control`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OperatorControl {
    Discover {
        #[serde(default)]
        scope: DiscoverScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<OperatorEnginePreference>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default)]
        refresh: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Status {
        #[schemars(with = "String")]
        task_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Steer {
        #[schemars(with = "String")]
        task_id: Uuid,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        submission_id: Option<Uuid>,
    },
    Cancel {
        #[schemars(with = "String")]
        task_id: Uuid,
    },
}

impl OperatorControl {
    #[must_use]
    pub fn task_id(&self) -> Option<Uuid> {
        match self {
            Self::Discover { .. } => None,
            Self::Status { task_id, .. }
            | Self::Steer { task_id, .. }
            | Self::Cancel { task_id } => Some(*task_id),
        }
    }

    pub fn validate(&self) -> Result<(), OperatorValidationError> {
        match self {
            Self::Discover { limit, .. } => {
                if let Some(lim) = limit
                    && (*lim == 0 || (*lim as u64) > MAX_SAFE_JSON_INT)
                {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Status {
                after_seq, limit, ..
            } => {
                if let Some(seq) = after_seq
                    && *seq > MAX_SAFE_JSON_INT
                {
                    return Err(OperatorValidationError::new(
                        "invalid_cursor",
                        "after_seq exceeds safe integer range",
                    ));
                }
                if let Some(lim) = limit
                    && (*lim == 0 || (*lim as u64) > MAX_SAFE_JSON_INT)
                {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Steer { text, .. } => {
                if !is_non_blank(text) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "steer text must contain non-whitespace characters",
                    ));
                }
                Ok(())
            }
            Self::Cancel { .. } => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Running,
    Cancelling,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TaskView {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub state: TaskState,
    pub rev: u64,
    pub events: Vec<TaskEvent>,
    pub next_cursor: u64,
    pub last_seq: u64,
    pub gap: bool,
    pub receipt: Option<OperatorReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<ResourceReservation>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SteerAck {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    #[schemars(with = "String")]
    pub submission_id: Uuid,
    pub rev: u64,
    pub delivery: SteerDelivery,
}

/// Maximum raw bytes returned in a single chunked `artifact` read (4 MiB raw -> ~5.33 MiB base64,
/// allowing <= 4 MiB screenshots to return in one single chunk for multimodal attachment while
/// staying well below the 16 MiB CLI stdout buffer and 64 MiB IPC frame limit).
pub const MAX_OPERATOR_ARTIFACT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Default chunk length when caller omits or asks for a larger chunk.
pub const DEFAULT_OPERATOR_ARTIFACT_CHUNK_BYTES: usize = 64 * 1024;
/// Default artifact retention TTL in milliseconds (24 hours).
pub const DEFAULT_OPERATOR_ARTIFACT_TTL_MS: u64 = 24 * 60 * 60 * 1000;

/// Persistent logical Operator v2 session lifecycle state (blueprint §三, §四).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatorSessionState {
    #[default]
    Idle,
    Running,
    PausedHuman,
    AwaitingInput,
}

/// Delivery policy for sending input to an Operator v2 session (blueprint §四).
/// Defaults to `queue` so GUI corrections never unexpectedly invalidate in-flight steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryMode {
    #[default]
    Queue,
    Steer,
}

/// Scheduler disposition returned when admitting a v2 submission (blueprint §四).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionDisposition {
    Started,
    Queued,
    Steered,
    Rejected,
}

/// Transport/durability state of a v2 submission (blueprint §四).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SubmissionDelivery {
    Stored,
    Forwarded,
    Applied,
    Unknown,
    Rejected,
}

/// Pending human action or question held across a paused session (`paused_human` / `awaiting_input`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingHumanInput {
    pub pending_id: String,
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub kind: String,
    pub detail: String,
    pub next_step: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_summary: Option<String>,
    pub created_at_ms: u64,
}

/// Summary of one queued follow-up turn waiting behind the active turn of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueuedTurnSummary {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    #[schemars(with = "String")]
    pub submission_id: Uuid,
    pub goal: String,
    pub mode: OperatorMode,
    pub position: usize,
    pub created_at_ms: u64,
}

/// Durable session snapshot projected by `list`, `status`, and `operator status --active`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorSessionSummary {
    #[schemars(with = "String")]
    pub session_id: Uuid,
    pub state: OperatorSessionState,
    pub engine: OperatorEngine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub target_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub head_task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub active_task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_input: Option<PendingHumanInput>,
    pub queued_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedTurnSummary>,
    pub last_activity_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_receipt: Option<OperatorReceipt>,
}

/// Host-controlled marker on a CLI/MCP child. Never infer origin from which
/// client happened to start the shared resident process.
pub fn kiki_managed_caller() -> bool {
    matches!(std::env::var("KIKI_DIVE_FORBID_STANDALONE_EGO").as_deref(), Ok("1" | "true"))
}

/// Public CLI/MCP input. A managed submission uses a distinct IPC method so an
/// older server cannot silently discard the policy and run the browser.
#[derive(Deserialize)]
pub struct OperatorRunInput {
    #[serde(default)]
    pub forbid_standalone_ego: bool,
    #[serde(flatten)]
    pub request: OperatorRunRequest,
}

impl OperatorRunInput {
    pub fn request_mut(&mut self) -> &mut OperatorRunRequest {
        self.forbid_standalone_ego |= kiki_managed_caller();
        if let Some(contract) = &mut self.request.contract {
            contract.forbid_standalone_ego |= self.forbid_standalone_ego;
        }
        &mut self.request
    }

    pub fn into_ipc(self) -> super::IpcRequest {
        if self.forbid_standalone_ego || self.request.contract.as_ref().is_some_and(|c| c.forbid_standalone_ego) {
            super::IpcRequest::OperatorRunManagedV2(self.request)
        } else {
            super::IpcRequest::OperatorRunV2(self.request)
        }
    }
}

/// Unified v2 `run` request envelope (blueprint §七).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorRunRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub submission_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub delivery_mode: DeliveryMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub expected_task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub handoff_from: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<OperatorTaskContract>,
}

impl OperatorRunRequest {
    pub fn validate(&self) -> Result<(), OperatorValidationError> {
        let has_contract = self.contract.is_some();
        let has_message = self.message.is_some();
        if has_contract && has_message {
            return Err(OperatorValidationError::new(
                "invalid_request",
                "contract and message are mutually exclusive",
            ));
        }
        if !has_contract && !has_message {
            return Err(OperatorValidationError::new(
                "invalid_request",
                "run requires either contract or (session_id + message)",
            ));
        }
        if self.session_id.is_some() && self.handoff_from.is_some() {
            return Err(OperatorValidationError::new(
                "invalid_request",
                "session_id and handoff_from are mutually exclusive",
            ));
        }
        if has_message {
            if self.session_id.is_none() {
                return Err(OperatorValidationError::new(
                    "invalid_request",
                    "message requires an existing session_id",
                ));
            }
            if self
                .message
                .as_deref()
                .is_none_or(|m| !is_non_blank(m))
            {
                return Err(OperatorValidationError::new(
                    "invalid_request",
                    "message must contain non-whitespace characters",
                ));
            }
        }
        if has_contract {
            if self.delivery_mode == DeliveryMode::Steer {
                return Err(OperatorValidationError::new(
                    "invalid_request",
                    "new contract submissions must use delivery_mode=queue, not steer",
                ));
            }
            if let Some(ref c) = self.contract {
                c.validate()?;
            }
        }
        if self.expected_task_id.is_some() && self.delivery_mode != DeliveryMode::Steer {
            return Err(OperatorValidationError::new(
                "invalid_request",
                "expected_task_id is only valid with delivery_mode=steer",
            ));
        }
        if let Some(ref reply_to) = self.reply_to {
            if !is_non_blank(reply_to) {
                return Err(OperatorValidationError::new(
                    "invalid_request",
                    "reply_to must be non-empty",
                ));
            }
            if self.session_id.is_none() {
                return Err(OperatorValidationError::new(
                    "invalid_request",
                    "reply_to requires session_id",
                ));
            }
        }
        if self.handoff_from.is_some() && !has_contract {
            return Err(OperatorValidationError::new(
                "invalid_request",
                "handoff_from requires a new contract",
            ));
        }
        Ok(())
    }
}

/// Immediate acknowledgement returned when admitting an [`OperatorRunRequest`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorRunAck {
    #[schemars(with = "String")]
    pub session_id: Uuid,
    #[schemars(with = "String")]
    pub task_id: Uuid,
    #[schemars(with = "String")]
    pub submission_id: Uuid,
    pub disposition: SubmissionDisposition,
    pub delivery: SubmissionDelivery,
    pub state: OperatorSessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_position: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<BindingReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<ResourceReservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_view: Option<TaskView>,
}

/// Durable submission lookup view (`status` by `submission_id`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SubmissionRecordView {
    #[schemars(with = "String")]
    pub submission_id: Uuid,
    #[schemars(with = "String")]
    pub session_id: Uuid,
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub delivery_mode: DeliveryMode,
    pub disposition: SubmissionDisposition,
    pub delivery: SubmissionDelivery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    pub created_at_ms: u64,
}

/// Paginated session directory returned by `control({ op: "list" })`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorSessionListPage {
    pub sessions: Vec<OperatorSessionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub total: usize,
}

/// Structured trace event stored in SQLite and returned by `control({ op: "inspect" })` (blueprint §六).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorTraceEvent {
    pub seq: u64,
    #[schemars(with = "String")]
    pub session_id: Uuid,
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub rev: u64,
    pub kind: String,
    pub timestamp_ms: u64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<ActionDeliveryStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_ids: Vec<String>,
}

/// Input submitted by runners to append one durable trace event into the SQLite index.
#[derive(Clone, Debug, Default)]
pub struct OperatorTraceEventInput {
    pub task_id: Uuid,
    pub rev: u64,
    pub kind: String,
    pub summary: String,
    pub tool: Option<String>,
    pub call_id: Option<String>,
    pub target: Option<String>,
    pub tile: Option<String>,
    pub observation_id: Option<String>,
    pub delivery: Option<ActionDeliveryStatus>,
    pub elapsed_ms: Option<u64>,
    pub artifact_ids: Vec<String>,
}

/// Host artifact registration submitted when a screenshot or redacted text artifact is created.
#[derive(Clone, Debug)]
pub struct OperatorArtifactRegistration {
    pub artifact_id: String,
    pub task_id: Uuid,
    pub session_id: Option<Uuid>,
    pub kind: ArtifactKind,
    pub target: String,
    pub source_path: PathBuf,
    pub mime: String,
    pub redact_text: bool,
    pub ttl_ms: Option<u64>,
}

/// Coverage metadata for cursor-paged `inspect` reads (blueprint §六).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InspectCoverage {
    pub earliest_seq: u64,
    pub latest_seq: u64,
    pub gap: bool,
    pub store_epoch: u64,
}

/// Paginated trace page returned by `control({ op: "inspect" })`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorInspectPage {
    #[schemars(with = "String")]
    pub session_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub task_id: Option<Uuid>,
    pub events: Vec<OperatorTraceEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    pub has_more: bool,
    pub coverage: InspectCoverage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

/// One integrity-verified chunk returned by `control({ op: "artifact" })` (blueprint §六).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorArtifactChunk {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    pub artifact_id: String,
    pub mime: String,
    pub size: u64,
    pub offset: u64,
    pub next_offset: u64,
    pub eof: bool,
    pub sha256: String,
    pub data_base64: String,
}

/// Per-task snapshot inside `control({ op: "wait" })` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WaitTaskState {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub session_id: Option<Uuid>,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_state: Option<OperatorSessionState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_input: Option<PendingHumanInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<OperatorReceipt>,
}

/// Result of `control({ op: "wait" })` (blueprint §七).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorWaitResponse {
    pub ready: Vec<WaitTaskState>,
    pub pending: Vec<WaitTaskState>,
    pub timed_out: bool,
}

/// Result of `control({ op: "status" })` in v2 (supports session, task, submission, or active list).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorStatusResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<OperatorSessionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<SubmissionRecordView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_sessions: Vec<OperatorSessionSummary>,
}

/// Result of `control({ op: "cancel" })` in v2 (including frozen queued follow-ups).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OperatorCancelResponse {
    #[schemars(with = "String")]
    pub task_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub session_id: Option<Uuid>,
    pub state: TaskState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<String>")]
    pub frozen_queued_tasks: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<OperatorReceipt>,
}

/// Unified v2 `control` request (blueprint §七).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OperatorControlV2 {
    Discover {
        #[serde(default)]
        scope: DiscoverScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        topic: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine: Option<OperatorEnginePreference>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default)]
        refresh: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default)]
        active_only: bool,
    },
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        session_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        task_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        submission_id: Option<Uuid>,
        #[serde(default)]
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Inspect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        session_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "Option<String>")]
        task_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    Artifact {
        #[schemars(with = "String")]
        task_id: Uuid,
        artifact_id: String,
        #[serde(default)]
        offset: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        length: Option<usize>,
    },
    Wait {
        #[schemars(with = "Vec<String>")]
        tasks: Vec<Uuid>,
        #[serde(default)]
        wait_ms: u64,
    },
    Cancel {
        #[schemars(with = "String")]
        task_id: Uuid,
    },
}

impl OperatorControlV2 {
    pub fn validate(&self) -> Result<(), OperatorValidationError> {
        match self {
            Self::Discover { limit, .. } => {
                if limit.is_some_and(|l| l == 0) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::List { limit, .. } => {
                if limit.is_some_and(|l| l == 0) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Status {
                session_id,
                task_id,
                submission_id,
                active,
                limit,
                ..
            } => {
                if !active && session_id.is_none() && task_id.is_none() && submission_id.is_none() {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "status requires session_id, task_id, submission_id, or active=true",
                    ));
                }
                if limit.is_some_and(|l| l == 0) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Inspect {
                session_id,
                task_id,
                limit,
                ..
            } => {
                if session_id.is_none() && task_id.is_none() {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "inspect requires session_id or task_id",
                    ));
                }
                if limit.is_some_and(|l| l == 0) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "limit must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Artifact {
                artifact_id,
                length,
                ..
            } => {
                if !is_non_blank(artifact_id) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "artifact_id must be non-empty",
                    ));
                }
                if length.is_some_and(|l| l == 0) {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "length must be a positive integer",
                    ));
                }
                Ok(())
            }
            Self::Wait { tasks, .. } => {
                if tasks.is_empty() {
                    return Err(OperatorValidationError::new(
                        "invalid_request",
                        "wait requires at least one task_id in tasks",
                    ));
                }
                Ok(())
            }
            Self::Cancel { .. } => Ok(()),
        }
    }
}

/// Response union returned by [`IpcRequest::OperatorControlV2`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum OperatorControlV2Response {
    Discover(DiscoverResponse),
    List(OperatorSessionListPage),
    Status(OperatorStatusResponse),
    Inspect(OperatorInspectPage),
    Artifact(OperatorArtifactChunk),
    Wait(OperatorWaitResponse),
    Cancel(OperatorCancelResponse),
}

/// Host-verified BYOK journal resumption & optional same-connection model swap directive (blueprint §三).
#[derive(Clone, Debug)]
pub struct OperatorJournalResume {
    pub path: PathBuf,
    pub journal_session_id: String,
    pub previous_provider: Option<String>,
    pub previous_model: String,
    pub previous_reasoning_effort: Option<String>,
    pub context_mode: Option<OperatorContextMode>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestError {
    pub ok: bool,
    pub error: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted: Option<bool>,
}

impl RequestError {
    #[must_use]
    pub fn new(error: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: error.into(),
            detail: detail.into(),
            task_id: None,
            submission_id: None,
            admitted: None,
        }
    }

    #[must_use]
    pub fn with_task_id(mut self, task_id: Uuid) -> Self {
        self.task_id = Some(task_id);
        self
    }

    #[must_use]
    pub fn with_submission_id(mut self, submission_id: Uuid) -> Self {
        self.submission_id = Some(submission_id);
        self
    }

    #[must_use]
    pub fn with_admitted(mut self, admitted: bool) -> Self {
        self.admitted = Some(admitted);
        self
    }
}

/// Why an Operator task was cancelled by the host or caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorCancelReason {
    CallerCancelled,
    Timeout,
    HumanTakeover,
    EmergencyStop,
    SessionStopped,
}

impl OperatorCancelReason {
    #[must_use]
    pub fn status(self) -> OperatorStatus {
        match self {
            Self::Timeout => OperatorStatus::Blocked,
            Self::HumanTakeover => OperatorStatus::NeedsHuman,
            Self::CallerCancelled | Self::EmergencyStop | Self::SessionStopped => {
                OperatorStatus::Cancelled
            }
        }
    }

    #[must_use]
    pub fn blocker_code(self) -> &'static str {
        match self {
            Self::CallerCancelled => "caller_cancelled",
            Self::Timeout => "timeout",
            Self::HumanTakeover => "human_takeover_active",
            Self::EmergencyStop => "emergency_stop",
            Self::SessionStopped => "session_stopped",
        }
    }
}

#[derive(Clone, Debug)]
pub struct OperatorSteerCommand {
    pub submission_id: Uuid,
    pub rev: u64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct OperatorSteerError {
    pub code: &'static str,
    pub message: String,
}

impl OperatorSteerError {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub trait OperatorSteerSink: Send + Sync {
    fn steer(
        &self,
        cmd: OperatorSteerCommand,
    ) -> BoxFuture<'_, Result<SteerDelivery, OperatorSteerError>>;
}

#[derive(Clone, Debug)]
pub struct OperatorStartError {
    pub code: &'static str,
    pub message: String,
}

impl OperatorStartError {
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Authoritative read-only action delivery snapshot exposed by the execution backend
/// (`OperatorActionDeliveryTracker`) to the daemon supervisor on cleanup-grace timeout
/// so SkyDive and BYOK share one source of truth without trace-log inference (R4-06 / D-03).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperatorDeliverySnapshot {
    pub action_deliveries: Vec<ActionDeliveryRecord>,
    pub actions_planned: u64,
    pub actions_executed: u64,
    pub has_unknown_delivery: bool,
}

impl OperatorDeliverySnapshot {
    #[must_use]
    pub fn from_records(action_deliveries: Vec<ActionDeliveryRecord>) -> Self {
        let actions_planned = action_deliveries.len() as u64;
        let actions_executed = action_deliveries
            .iter()
            .filter(|r| {
                matches!(
                    r.delivery,
                    ActionDeliveryStatus::DeliveredVerified
                        | ActionDeliveryStatus::DeliveredUnverified
                )
            })
            .count() as u64;
        let has_unknown_delivery = action_deliveries
            .iter()
            .any(|r| r.delivery.is_uncertain_or_unknown());
        Self {
            action_deliveries,
            actions_planned,
            actions_executed,
            has_unknown_delivery,
        }
    }
}

/// Closure returning the current authoritative [`OperatorDeliverySnapshot`] for a running turn.
pub type OperatorDeliverySnapshotProvider =
    Arc<dyn Fn() -> OperatorDeliverySnapshot + Send + Sync>;

/// Shared registration slot passed via [`OperatorRunContext::delivery_snapshot`] so
/// `OperatorRunner::prepare` can attach its live `OperatorActionDeliveryTracker` reader
/// for both BYOK and SkyDive without duplicating delivery accounting.
#[derive(Clone, Default)]
pub struct DeliverySnapshotSlot {
    provider: Arc<Mutex<Option<OperatorDeliverySnapshotProvider>>>,
}

impl DeliverySnapshotSlot {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, provider: OperatorDeliverySnapshotProvider) {
        *self.provider.lock().unwrap_or_else(|e| e.into_inner()) = Some(provider);
    }

    #[must_use]
    pub fn snapshot(&self) -> Option<OperatorDeliverySnapshot> {
        let provider = self
            .provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        Some(provider())
    }
}

/// Concrete hardware-pinned contract + canonical resource reservations produced when resolving
/// dynamic target/tile aliases (`phone:auto`, remote device aliases, etc.) (R4-08 / D5).
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedContractTargets {
    pub contract: OperatorTaskContract,
    pub resources: Vec<ResourceReservation>,
}

pub struct OperatorRunContext {
    pub task_id: JobRef,
    pub session_id: Option<Uuid>,
    pub contract: OperatorTaskContract,
    pub resume_summary: Option<OperatorResumeSummary>,
    pub resume_journal: Option<OperatorJournalResume>,
    pub handoff_summary: Option<String>,
    pub resolved_resources: Vec<ResourceReservation>,
    pub ipc_endpoint: PathBuf,
    pub config_path: PathBuf,
    pub config: AppConfig,
    /// Set once after engine selection and queue accounting, before `run` is polled. Zero is unlimited.
    pub timeout_ms: Arc<std::sync::OnceLock<u64>>,
    /// Upstream binding observations shared with the supervisor even if cleanup stalls.
    pub binding_snapshot: tokio::sync::watch::Sender<Option<BindingReport>>,
    pub cancel: CancellationToken,
    pub cancel_reason: Arc<Mutex<Option<OperatorCancelReason>>>,
    pub progress: Arc<dyn Fn(String) + Send + Sync>,
    pub on_journal_bound: Option<Arc<dyn Fn(PathBuf, String) + Send + Sync>>,
    pub trace_sink: Option<Arc<dyn Fn(OperatorTraceEventInput) + Send + Sync>>,
    pub artifact_sink: Option<Arc<dyn Fn(OperatorArtifactRegistration) + Send + Sync>>,
    /// Registration slot for the runner's authoritative action delivery snapshot reader (R4-06 / D-03).
    pub delivery_snapshot: DeliverySnapshotSlot,
}

pub struct OperatorPreparedRun {
    /// Concrete resolved engine (never guessed from target in daemon supervisor).
    pub engine: OperatorEngine,
    /// Optional resolved binding provenance advertised in TaskView & Receipt.
    pub binding: Option<BindingReport>,
    pub steer_sink: Arc<dyn OperatorSteerSink>,
    pub run: BoxFuture<'static, OperatorReceipt>,
    /// Override resolved timeout_ms if the engine had its own positive task timeout.
    pub effective_timeout_ms: Option<u64>,
}

/// Narrow execution hook injected into [`crate::daemon::DaemonServer`] by Form B (`apps/kiki-dive-cli`).
pub trait OperatorRunner: Send + Sync {
    /// Resolve dynamic target aliases (such as `phone:auto` -> concrete online serial)
    /// outside the daemon concurrency lock before atomic multi-resource reservation.
    fn resolve_resources(
        &self,
        contract: &OperatorTaskContract,
        _config: &AppConfig,
    ) -> BoxFuture<'static, Result<Vec<ResourceReservation>, OperatorStartError>> {
        let reservations = contract.static_resource_reservations();
        Box::pin(async move { Ok(reservations) })
    }

    /// Resolve dynamic target/tile aliases into BOTH a concrete hardware-pinned
    /// [`OperatorTaskContract`] (per tile / single target) AND canonical [`ResourceReservation`]s
    /// so session templates, queued write-domain epochs, mosaic tiles, and receipts all bind to
    /// the exact same physical device. The contract retains routable `remote:` tile references;
    /// only `resources` identifies the physical domains, including routes behind directory keys.
    fn resolve_contract_targets(
        &self,
        contract: &OperatorTaskContract,
        config: &AppConfig,
    ) -> BoxFuture<'static, Result<ResolvedContractTargets, OperatorStartError>> {
        let orig = contract.clone();
        let fut = self.resolve_resources(contract, config);
        Box::pin(async move {
            let resources = normalize_resource_reservations(fut.await?);
            let pinned_contract = pin_contract_targets_from_resources(&orig, &resources);
            Ok(ResolvedContractTargets {
                contract: pinned_contract,
                resources,
            })
        })
    }

    fn prepare(&self, ctx: OperatorRunContext) -> Result<OperatorPreparedRun, OperatorStartError>;

    /// Unified read-only discovery for engines, models, targets, tools, and schema topics.
    fn discover(
        &self,
        _config: AppConfig,
        _config_path: PathBuf,
        _ipc_endpoint: PathBuf,
        _req: DiscoverRequest,
    ) -> BoxFuture<'static, Result<DiscoverResponse, OperatorStartError>> {
        Box::pin(async {
            Err(OperatorStartError::new(
                "discover_unsupported",
                "OperatorRunner does not support discover",
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// Canonical JSON Schema 2020-12 definitions (design §2, §3, §4)
// ---------------------------------------------------------------------------

fn text_schema() -> Value {
    json!({"type": "string", "pattern": "\\S"})
}

fn safe_uint_schema() -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": MAX_SAFE_JSON_INT})
}

fn lines_schema() -> Value {
    json!({"type": "array", "items": text_schema(), "default": []})
}

fn criterion_check_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "title"],
                "properties": {
                    "kind": {"const": "window_title_eq"},
                    "title": text_schema()
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "window_title", "role", "label", "value"],
                "properties": {
                    "kind": {"const": "ax_value_eq"},
                    "window_title": text_schema(),
                    "role": text_schema(),
                    "label": text_schema(),
                    "value": text_schema()
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "title"],
                "properties": {
                    "kind": {"const": "window_present"},
                    "title": text_schema(),
                    "exists": {"type": "boolean", "default": true}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "window_title", "role", "label"],
                "properties": {
                    "kind": {"const": "ax_present"},
                    "window_title": text_schema(),
                    "role": text_schema(),
                    "label": text_schema(),
                    "exists": {"type": "boolean", "default": true}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "text"],
                "properties": {
                    "kind": {"const": "text_contains"},
                    "text": text_schema(),
                    "window_title": text_schema()
                }
            }
        ]
    })
}

fn criterion_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "description"],
        "properties": {
            "id": text_schema(),
            "description": text_schema(),
            "tile": text_schema(),
            "when": {"enum": ["final", "checkpoint"], "default": "final"},
            "check": criterion_check_schema(),
            "wait_for": {
                "type": "object",
                "additionalProperties": false,
                "required": ["check"],
                "properties": {
                    "check": criterion_check_schema(),
                    "timeout_ms": safe_uint_schema(),
                    "poll_interval_ms": safe_uint_schema(),
                    "stable_samples": {"type": "integer", "minimum": 1, "maximum": 100}
                }
            }
        }
    })
}

/// Canonical JSON Schema 2020-12 for `OperatorTaskContract` (design §2).
/// Uses self-contained inline definitions so embedding into outer tool schemas never leaves broken `$ref`s.
#[must_use]
pub fn operator_task_contract_schema_inline() -> Value {
    json!({
        "title": "OperatorTaskContract",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema_version", "goal", "mode", "acceptance_criteria"],
        "properties": {
            "schema_version": {"enum": [1, 2]},
            "forbid_standalone_ego": {"type": "boolean"},
            "goal": text_schema(),
            "mode": {"enum": ["observe", "read_only", "execute"]},
            "acceptance_criteria": {
                "type": "array",
                "minItems": 1,
                "items": criterion_schema()
            },
            "allowed_side_effects": lines_schema(),
            "forbidden_actions": lines_schema(),
            "target": {"oneOf": [text_schema(), {"type": "null"}]},
            "surfaces": {
                "type": "object",
                "additionalProperties": false,
                "required": ["tiles"],
                "properties": {
                    "layout": {"enum": ["auto", "single", "split", "grid", "strip"], "default": "auto"},
                    "main": text_schema(),
                    "tiles": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["id", "ref", "mode"],
                            "properties": {
                                "id": text_schema(),
                                "ref": text_schema(),
                                "mode": {"enum": ["direct", "observe", "select_only", "proposal_only"]}
                            }
                        }
                    }
                }
            },
            "engine": {"enum": ["auto", "byok", "skydive"], "default": "auto"},
            "provider": text_schema(),
            "model": text_schema(),
            "reasoning_effort": text_schema(),
            "context_mode": {"enum": ["direct", "summary"]},
            "tools": {"type": "array", "items": text_schema()},
            "skills": lines_schema(),
            "budget": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "timeout_ms": safe_uint_schema(),
                    "max_cost_micro_usd": safe_uint_schema()
                }
            },
            "caller_context": {"type": "string"},
            "resume_from": {"type": "string", "format": "uuid"},
            "evidence_mode": {"enum": ["metadata", "screenshot"], "default": "metadata"}
        },
        "allOf": [
            {"not": {"required": ["target", "surfaces"]}},
            {
                "if": {"properties": {"mode": {"const": "execute"}}},
                "then": {
                    "required": ["allowed_side_effects"],
                    "properties": {"allowed_side_effects": {"minItems": 1}}
                },
                "else": {
                    "properties": {"allowed_side_effects": {"maxItems": 0}}
                }
            }
        ]
    })
}

/// Standalone JSON Schema 2020-12 document for `OperatorTaskContract`.
#[must_use]
pub fn operator_task_contract_schema() -> Value {
    let mut schema = operator_task_contract_schema_inline();
    if let Some(obj) = schema.as_object_mut() {
        obj.insert(
            "$schema".to_owned(),
            json!("https://json-schema.org/draft/2020-12/schema"),
        );
    }
    schema
}

/// Standalone JSON Schema 2020-12 document for `OperatorReceipt` (design §3).
#[must_use]
pub fn operator_receipt_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "OperatorReceipt",
        "type": "object",
        "additionalProperties": false,
        "required": [
            "schema_version", "task_id", "session_id", "engine", "targets", "rev",
            "status", "completed", "verified", "summary", "verification_evidence",
            "blocker", "artifacts", "side_finds", "actions_planned", "actions_executed",
            "cost_micro_usd", "elapsed_ms", "warnings"
        ],
        "properties": {
            "schema_version": {"const": 1},
            "task_id": {"type": "string", "format": "uuid"},
            "session_id": {"type": ["string", "null"]},
            "engine": {"enum": ["byok", "skydive"]},
            "targets": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["tile", "target"],
                    "properties": {
                        "tile": {"type": ["string", "null"]},
                        "target": {"type": "string"}
                    }
                }
            },
            "rev": safe_uint_schema(),
            "status": {"enum": ["completed", "needs_human", "blocked", "cancelled", "failed"]},
            "completed": {"type": "boolean"},
            "verified": {"type": "boolean"},
            "summary": text_schema(),
            "verification_evidence": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": [
                        "criterion_id", "target", "kind", "result",
                        "observed", "observation_id", "at_ms", "artifact_id"
                    ],
                    "properties": {
                        "criterion_id": {"type": "string"},
                        "target": {"type": "string"},
                        "kind": {"enum": ["window_title_eq", "ax_value_eq", "visual"]},
                        "result": {"enum": ["matched", "mismatch", "review", "missing"]},
                        "observed": {"type": "string"},
                        "observation_id": {"type": ["string", "null"]},
                        "at_ms": safe_uint_schema(),
                        "artifact_id": {"type": ["string", "null"]}
                    }
                }
            },
            "blocker": {
                "oneOf": [
                    {"type": "null"},
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["code", "detail", "next_step", "screenshot_path"],
                        "properties": {
                            "code": {"type": "string"},
                            "detail": {"type": "string"},
                            "next_step": {"type": "string"},
                            "screenshot_path": {"type": ["string", "null"]}
                        }
                    }
                ]
            },
            "artifacts": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "kind", "path", "target"],
                    "properties": {
                        "id": {"type": "string"},
                        "kind": {"enum": ["screenshot", "file", "report"]},
                        "path": {"type": "string"},
                        "target": {"type": "string"}
                    }
                }
            },
            "side_finds": {
                "type": "array",
                "maxItems": 3,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["category", "title", "detail", "anchor", "trusted"],
                    "properties": {
                        "category": {"enum": ["benefit", "shortcut", "status", "risk", "other"]},
                        "title": {"type": "string"},
                        "detail": {"type": "string"},
                        "anchor": {"type": "string"},
                        "trusted": {"const": false}
                    }
                }
            },
            "actions_planned": safe_uint_schema(),
            "actions_executed": safe_uint_schema(),
            "cost_micro_usd": {"oneOf": [safe_uint_schema(), {"type": "null"}]},
            "elapsed_ms": safe_uint_schema(),
            "warnings": {"type": "array", "items": {"type": "string"}}
        },
        "allOf": [
            {
                "if": {"properties": {"status": {"const": "completed"}}},
                "then": {
                    "properties": {
                        "completed": {"const": true},
                        "blocker": {"type": "null"},
                        "verification_evidence": {
                            "minItems": 1,
                            "items": {
                                "properties": {
                                    "result": {"enum": ["matched", "review"]},
                                    "observation_id": {"type": "string", "minLength": 1}
                                }
                            }
                        }
                    }
                },
                "else": {
                    "properties": {
                        "completed": {"const": false},
                        "verified": {"const": false},
                        "blocker": {"type": "object"}
                    }
                }
            },
            {
                "if": {"properties": {"verified": {"const": true}}},
                "then": {
                    "properties": {
                        "verification_evidence": {
                            "minItems": 1,
                            "items": {
                                "properties": {
                                    "result": {"const": "matched"},
                                    "observation_id": {"type": "string"},
                                    "kind": {"enum": ["window_title_eq", "ax_value_eq"]}
                                }
                            }
                        }
                    }
                }
            }
        ]
    })
}

/// Standalone JSON Schema 2020-12 document for `OperatorControl` (design §4).
/// Preserves top-level `properties` so clients inspecting top-level keys list all control parameters.
#[must_use]
pub fn operator_control_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Control",
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": {"enum": ["discover", "status", "steer", "cancel"]},
            "scope": {"enum": ["summary", "models", "targets", "tools", "schema"]},
            "topic": text_schema(),
            "engine": {"enum": ["auto", "byok", "skydive"]},
            "provider": text_schema(),
            "target": text_schema(),
            "refresh": {"type": "boolean"},
            "cursor": {"type": "string"},
            "task_id": {"type": "string", "format": "uuid"},
            "after_seq": safe_uint_schema(),
            "limit": {"type": "integer", "minimum": 1, "maximum": MAX_SAFE_JSON_INT},
            "text": text_schema(),
            "submission_id": {"type": "string", "format": "uuid"}
        },
        "oneOf": [
            {"properties": {"op": {"const": "discover"}, "task_id": false, "after_seq": false, "text": false, "submission_id": false}},
            {"properties": {"op": {"const": "status"}, "scope": false, "topic": false, "engine": false, "provider": false, "target": false, "refresh": false, "cursor": false, "text": false, "submission_id": false}, "required": ["task_id"]},
            {"properties": {"op": {"const": "steer"}, "scope": false, "topic": false, "engine": false, "provider": false, "target": false, "refresh": false, "cursor": false, "after_seq": false, "limit": false}, "required": ["task_id", "text"]},
            {"properties": {"op": {"const": "cancel"}, "scope": false, "topic": false, "engine": false, "provider": false, "target": false, "refresh": false, "cursor": false, "after_seq": false, "limit": false, "text": false, "submission_id": false}, "required": ["task_id"]}
        ]
    })
}

/// Slim inline `OperatorTaskContract` schema for MCP `tools/list` (~2 KiB, zero `$ref`, matching
/// plugin `dive_run` lean schema; call `operator_control({ op: "discover", scope: "schema", topic: "contract" | "criteria" })`
/// for detailed nested `check`/`wait_for` variants).
#[must_use]
fn operator_task_contract_slim_schema() -> Value {
    let s = json!({"type": "string"});
    let str_list = json!({"type": "array", "items": {"type": "string"}});
    let uint = json!({"type": "integer", "minimum": 0});
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["schema_version", "goal", "mode", "acceptance_criteria"],
        "description": "Task contract (v1/v2). Call operator_control(op='discover', scope='schema', topic='criteria') for check/wait_for details.",
        "properties": {
            "schema_version": {"enum": [1, 2]},
            "forbid_standalone_ego": {"type": "boolean"},
            "goal": s,
            "mode": {"enum": ["observe", "read_only", "execute"]},
            "acceptance_criteria": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "description"],
                    "properties": {
                        "id": s,
                        "description": s,
                        "tile": s,
                        "when": {"enum": ["checkpoint", "final"]},
                        "check": {"type": "object"},
                        "wait_for": {"type": "object"}
                    }
                }
            },
            "allowed_side_effects": str_list,
            "forbidden_actions": str_list,
            "target": {"oneOf": [s, {"type": "null"}]},
            "surfaces": {
                "type": "object",
                "additionalProperties": false,
                "required": ["tiles"],
                "properties": {
                    "layout": {"enum": ["auto", "single", "split", "grid", "strip"]},
                    "main": s,
                    "tiles": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["id", "ref", "mode"],
                            "properties": {
                                "id": s,
                                "ref": s,
                                "mode": {"enum": ["direct", "observe", "select_only", "proposal_only"]}
                            }
                        }
                    }
                }
            },
            "engine": {"enum": ["auto", "byok", "skydive"]},
            "provider": s,
            "model": s,
            "reasoning_effort": s,
            "context_mode": {"enum": ["direct", "summary"]},
            "tools": str_list,
            "skills": str_list,
            "budget": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "timeout_ms": uint,
                    "max_cost_micro_usd": uint
                }
            },
            "caller_context": s,
            "resume_from": {"type": "string", "format": "uuid"},
            "evidence_mode": {"enum": ["metadata", "screenshot"]}
        }
    })
}

/// MCP `operator_run` input schema (v1 + v2 unified, slim top-level, zero dangling `$ref`, no `detach`).
#[must_use]
pub fn operator_run_tool_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "session_id": {"type": "string", "format": "uuid"},
            "submission_id": {"type": "string", "format": "uuid"},
            "task_id": {"type": "string", "format": "uuid"},
            "message": text_schema(),
            "forbid_standalone_ego": {"type": "boolean"},
            "delivery_mode": {"enum": ["queue", "steer"], "default": "queue"},
            "expected_task_id": {"type": "string", "format": "uuid"},
            "reply_to": text_schema(),
            "handoff_from": {"type": "string", "format": "uuid"},
            "contract": operator_task_contract_slim_schema()
        }
    })
}

/// MCP `operator_control` input schema (v1 + v2 unified: discover/list/status/inspect/artifact/wait/cancel + v1 steer).
#[must_use]
pub fn operator_control_tool_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["op"],
        "properties": {
            "op": {"enum": ["discover", "list", "status", "inspect", "artifact", "wait", "cancel", "steer"]},
            "scope": {"enum": ["summary", "models", "targets", "tools", "schema"]},
            "topic": text_schema(),
            "engine": {"enum": ["auto", "byok", "skydive"]},
            "provider": text_schema(),
            "target": text_schema(),
            "refresh": {"type": "boolean"},
            "session_id": {"type": "string", "format": "uuid"},
            "task_id": {"type": "string", "format": "uuid"},
            "submission_id": {"type": "string", "format": "uuid"},
            "active": {"type": "boolean"},
            "active_only": {"type": "boolean"},
            "cursor": {"type": "string"},
            "after_seq": safe_uint_schema(),
            "limit": {"type": "integer", "minimum": 1, "maximum": MAX_SAFE_JSON_INT},
            "artifact_id": text_schema(),
            "offset": safe_uint_schema(),
            "length": {"type": "integer", "minimum": 1, "maximum": MAX_OPERATOR_ARTIFACT_CHUNK_BYTES},
            "tasks": {"type": "array", "minItems": 1, "items": {"type": "string", "format": "uuid"}},
            "wait_ms": safe_uint_schema(),
            "text": text_schema()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_observe_contract() -> OperatorTaskContract {
        serde_json::from_value(json!({
            "schema_version": 1,
            "mode": "observe",
            "goal": "Check current version field.",
            "acceptance_criteria": [{
                "id": "version",
                "description": "Verify version field is v3",
                "check": {
                    "kind": "ax_value_eq",
                    "window_title": "Report Details",
                    "role": "TextField",
                    "label": "Version",
                    "value": "v3"
                }
            }]
        }))
        .expect("parse sample observe contract")
    }

    #[test]
    fn operator_contract_validation_rules() {
        let valid = sample_observe_contract();
        assert!(valid.validate().is_ok());

        // Execute requires non-empty allowed_side_effects.
        let mut exec_missing_effects = valid.clone();
        exec_missing_effects.mode = OperatorMode::Execute;
        assert_eq!(
            exec_missing_effects.validate().unwrap_err().code,
            "invalid_contract"
        );

        // ReadOnly rejects non-empty allowed_side_effects.
        let mut ro_with_effects = valid.clone();
        ro_with_effects.mode = OperatorMode::ReadOnly;
        ro_with_effects.allowed_side_effects = vec!["submit form".into()];
        assert_eq!(
            ro_with_effects.validate().unwrap_err().code,
            "invalid_contract"
        );

        // target and surfaces mutually exclusive.
        let mut both = valid.clone();
        both.target = Some(Some("local:primary".into()));
        both.surfaces = Some(OperatorSurfaces {
            layout: SurfaceLayoutPreference::Auto,
            main: None,
            tiles: vec![OperatorSurfaceTile {
                id: "S1".into(),
                tile_ref: "display:primary".into(),
                mode: SurfaceTileMode::Observe,
            }],
        });
        assert!(both.validate().is_err());

        // local:window:<hwnd> rejected with unsupported_target.
        let mut win = valid.clone();
        win.target = Some(Some("local:window:0x1234".into()));
        assert_eq!(win.validate().unwrap_err().code, "unsupported_target");

        // v2: explicit byok with phone target (descriptive criterion) is now allowed!
        let byok_phone: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 2,
            "engine": "byok",
            "provider": "vision-lab",
            "model": "reader",
            "target": "phone:abc123",
            "mode": "read_only",
            "goal": "Read receipt on phone",
            "acceptance_criteria": [{"id": "c1", "description": "receipt number"}]
        }))
        .expect("parse byok phone");
        assert!(byok_phone.validate().is_ok());
        assert!(!byok_phone.uses_local_desktop());
        assert!(!byok_phone.requires_skydive());

        // explicit byok with multi-surface mosaic rejected with incompatible_selection.
        let mut byok_mosaic = valid.clone();
        byok_mosaic.engine = OperatorEnginePreference::Byok;
        byok_mosaic.surfaces = Some(OperatorSurfaces {
            layout: SurfaceLayoutPreference::Split,
            main: Some("S1".into()),
            tiles: vec![OperatorSurfaceTile {
                id: "S1".into(),
                tile_ref: "display:primary".into(),
                mode: SurfaceTileMode::Observe,
            }],
        });
        assert_eq!(
            byok_mosaic.validate().unwrap_err().code,
            "incompatible_selection"
        );

        // explicit skydive with BYOK provider rejected with incompatible_selection.
        let mut sky_prov = valid.clone();
        sky_prov.engine = OperatorEnginePreference::Skydive;
        sky_prov.provider = Some("openai".into());
        assert_eq!(
            sky_prov.validate().unwrap_err().code,
            "incompatible_selection"
        );

        // target: null pure-tools requires tools or skills; rejects skydive.
        let pure_ok: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 2,
            "target": null,
            "tools": ["ego_browser"],
            "mode": "read_only",
            "goal": "Query browser tab",
            "acceptance_criteria": [{"id": "c1", "description": "tab title"}]
        }))
        .expect("parse pure tools");
        assert!(pure_ok.is_pure_tools());
        assert!(!pure_ok.uses_local_desktop());
        assert!(pure_ok.validate().is_ok());

        let pure_empty: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 2,
            "target": null,
            "mode": "read_only",
            "goal": "No tools provided",
            "acceptance_criteria": [{"id": "c1", "description": "nothing"}]
        }))
        .expect("parse empty pure tools");
        assert!(pure_empty.is_pure_tools());
        assert_eq!(
            pure_empty.validate().unwrap_err().code,
            "invalid_contract"
        );

        // observe contract rejects direct tile.
        let mut observe_direct = valid.clone();
        observe_direct.surfaces = Some(OperatorSurfaces {
            layout: SurfaceLayoutPreference::Single,
            main: Some("S1".into()),
            tiles: vec![OperatorSurfaceTile {
                id: "S1".into(),
                tile_ref: "display:primary".into(),
                mode: SurfaceTileMode::Direct,
            }],
        });
        assert!(observe_direct.validate().is_err());

        // non-local target rejects local AX check before execution.
        let mut remote_check = valid.clone();
        remote_check.target = Some(Some("phone:device-1".into()));
        assert_eq!(
            remote_check.validate().unwrap_err().code,
            "unsupported_check"
        );

        // duplicate tile ids (case-insensitive) rejected.
        let dup_tiles: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 1,
            "mode": "read_only",
            "goal": "Compare",
            "surfaces": {
                "tiles": [
                    {"id": "S1", "ref": "display:primary", "mode": "direct"},
                    {"id": "s1", "ref": "phone:dev1", "mode": "observe"}
                ]
            },
            "acceptance_criteria": [{"id": "c1", "tile": "S1", "description": "check"}]
        }))
        .expect("parse dup tiles");
        assert!(dup_tiles.validate().is_err());

        // multi-tile requires criterion.tile.
        let missing_tile: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 1,
            "mode": "read_only",
            "goal": "Compare",
            "surfaces": {
                "tiles": [
                    {"id": "S1", "ref": "display:primary", "mode": "direct"},
                    {"id": "P1", "ref": "phone:dev1", "mode": "observe"}
                ]
            },
            "acceptance_criteria": [{"id": "c1", "description": "check"}]
        }))
        .expect("parse missing tile");
        assert!(missing_tile.validate().is_err());
    }

    #[test]
    fn operator_schema_has_no_dangling_refs_in_mcp_tool() {
        let run_schema = operator_run_tool_schema();
        let serialized = run_schema.to_string();
        assert!(
            !serialized.contains("\"$ref\""),
            "embedded operator_run schema must not leave dangling $ref: {serialized}"
        );
        assert!(
            serialized.len() < 2_600,
            "MCP operator_run schema should stay lean (< 2600 B, got {} B)",
            serialized.len()
        );
        assert!(
            run_schema["properties"]["contract"]["properties"]["reasoning_effort"]
                .get("enum")
                .is_none(),
            "reasoning_effort must accept arbitrary non-empty strings without hardcoded enum lock"
        );
        assert!(
            run_schema["properties"].get("detach").is_none(),
            "MCP operator_run must not expose detach"
        );
        let ctrl_schema = operator_control_tool_schema();
        assert!(ctrl_schema["properties"].get("op").is_some());
        assert!(ctrl_schema["properties"].get("task_id").is_some());
        assert_eq!(
            ctrl_schema["properties"]["length"]["maximum"],
            json!(MAX_OPERATOR_ARTIFACT_CHUNK_BYTES)
        );
        assert_eq!(MAX_OPERATOR_ARTIFACT_CHUNK_BYTES, 4 * 1024 * 1024);
    }

    #[test]
    fn operator_control_serde_matches_schema_branches() {
        let tid = Uuid::new_v4();
        let status: OperatorControl =
            serde_json::from_value(json!({"op": "status", "task_id": tid, "after_seq": 2}))
                .expect("status");
        assert!(status.validate().is_ok());

        // Unknown fields on known control ops are tolerated for forward compatibility.
        let forward_status: OperatorControl = serde_json::from_value(
            json!({"op": "status", "task_id": tid, "text": "future_field"}),
        )
        .expect("unknown field on a known control op must deserialize");
        assert!(forward_status.validate().is_ok());

        // A genuinely invalid value for a known field is still rejected.
        let invalid_status: Result<OperatorControl, _> = serde_json::from_value(
            json!({"op": "status", "task_id": tid, "after_seq": "not-a-number"}),
        );
        assert!(invalid_status.is_err());

        let steer: OperatorControl =
            serde_json::from_value(json!({"op": "steer", "task_id": tid, "text": "narrow scope"}))
                .expect("steer");
        assert!(steer.validate().is_ok());

        let blank_steer: OperatorControl =
            serde_json::from_value(json!({"op": "steer", "task_id": tid, "text": "   "}))
                .expect("parse blank steer");
        assert!(blank_steer.validate().is_err());

        let cancel: OperatorControl =
            serde_json::from_value(json!({"op": "cancel", "task_id": tid})).expect("cancel");
        assert!(cancel.validate().is_ok());
    }

    #[test]
    fn operator_target_case_insensitive_single_tile_rejection_and_request_error_admitted() {
        let base = sample_observe_contract();

        // OP-RUST-5: ASCII case-insensitive local targets must resolve uses_local_desktop() == true.
        let mut mixed_primary = base.clone();
        mixed_primary.target = Some(Some("Local:Primary".into()));
        assert!(mixed_primary.validate().is_ok());
        assert!(mixed_primary.uses_local_desktop());

        let mut upper_mon = base.clone();
        upper_mon.target = Some(Some("LOCAL:MONITOR-1".into()));
        assert!(upper_mon.validate().is_ok());
        assert!(upper_mon.uses_local_desktop());

        // Mixed-case local:window:<hwnd> must still be rejected with unsupported_target.
        let mut upper_win = base.clone();
        upper_win.target = Some(Some("LOCAL:WINDOW:0x1234".into()));
        assert_eq!(
            upper_win.validate().unwrap_err().code,
            "unsupported_target"
        );

        // Mixed-case display surface tile must resolve uses_local_desktop() == true,
        // and mixed-case camera direct tile must still be rejected.
        let mut mixed_surface: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 1,
            "mode": "read_only",
            "goal": "Inspect primary display.",
            "surfaces": {
                "tiles": [{"id": "S1", "ref": "Display:Primary", "mode": "observe"}]
            },
            "acceptance_criteria": [{"id": "c1", "tile": "S1", "description": "check"}]
        }))
        .expect("parse mixed surface");
        assert!(mixed_surface.validate().is_ok());
        assert!(mixed_surface.uses_local_desktop());

        mixed_surface.surfaces.as_mut().unwrap().tiles[0] = OperatorSurfaceTile {
            id: "C1".into(),
            tile_ref: "CAMERA:test:sim".into(),
            mode: SurfaceTileMode::Direct,
        };
        assert_eq!(
            mixed_surface.validate().unwrap_err().code,
            "invalid_contract"
        );

        // OP-RUST-5: surfaces: None must reject criterion.tile.
        let mut single_with_tile = base.clone();
        single_with_tile.acceptance_criteria[0].tile = Some("S1".into());
        assert_eq!(
            single_with_tile.validate().unwrap_err().code,
            "invalid_contract"
        );

        // OP-RUST-2: RequestError.admitted serializes explicitly when set and omits when unknown.
        let err_false = RequestError::new("busy", "slot occupied").with_admitted(false);
        let v_false = serde_json::to_value(&err_false).unwrap();
        assert_eq!(v_false["admitted"], json!(false));

        let err_unknown = RequestError::new("admission_unknown", "pipe broken");
        let v_unknown = serde_json::to_value(&err_unknown).unwrap();
        assert!(v_unknown.get("admitted").is_none());
    }

    #[test]
    fn operator_protocol_tolerates_unknown_fields() {
        let contract: OperatorTaskContract = serde_json::from_value(json!({
            "schema_version": 1,
            "mode": "observe",
            "goal": "Check current version field.",
            "future_field": "tolerated",
            "budget": {"timeout_ms": 5000, "future_field": "tolerated"},
            "acceptance_criteria": [{
                "id": "version",
                "description": "Verify version field is v3",
                "future_field": "tolerated",
                "check": {
                    "kind": "ax_value_eq",
                    "window_title": "Report Details",
                    "role": "TextField",
                    "label": "Version",
                    "value": "v3",
                    "future_field": "tolerated"
                }
            }]
        }))
        .expect("contract with unknown fields deserializes");
        assert!(contract.validate().is_ok());
        assert_eq!(
            contract.budget.as_ref().and_then(|b| b.timeout_ms),
            Some(5000)
        );

        let run: OperatorRunRequest = serde_json::from_value(json!({
            "contract": contract,
            "future_field": "tolerated"
        }))
        .expect("run request with unknown fields deserializes");
        assert!(run.validate().is_ok());

        let tid = Uuid::new_v4();
        let control: OperatorControl = serde_json::from_value(json!({
            "op": "cancel",
            "task_id": tid,
            "future_field": "tolerated"
        }))
        .expect("control with unknown fields deserializes");
        assert_eq!(control, OperatorControl::Cancel { task_id: tid });
        assert!(control.validate().is_ok());

        let control_v2: OperatorControlV2 = serde_json::from_value(json!({
            "op": "cancel",
            "task_id": tid,
            "future_field": "tolerated"
        }))
        .expect("v2 control with unknown fields deserializes");
        assert_eq!(control_v2, OperatorControlV2::Cancel { task_id: tid });
        assert!(control_v2.validate().is_ok());

        let discover: DiscoverResponse = serde_json::from_value(json!({
            "protocol_version": 2,
            "supported_versions": [1, 2],
            "scope": "summary",
            "future_field": "tolerated"
        }))
        .expect("discover response with unknown fields deserializes");
        assert_eq!(discover.protocol_version, 2);

        let receipt: OperatorReceipt = serde_json::from_value(json!({
            "schema_version": 2,
            "task_id": tid,
            "session_id": null,
            "engine": "byok",
            "targets": [{
                "tile": null,
                "target": "local:primary",
                "future_field": "tolerated"
            }],
            "rev": 1,
            "status": "needs_human",
            "completed": false,
            "verified": false,
            "summary": "needs confirmation",
            "verification_evidence": [],
            "blocker": {
                "code": "approval_required",
                "detail": "step needs approval",
                "next_step": "approve",
                "screenshot_path": null,
                "future_field": "tolerated"
            },
            "artifacts": [{
                "id": "a1",
                "kind": "report",
                "path": "/tmp/report.txt",
                "target": "local:primary",
                "future_field": "tolerated"
            }],
            "side_finds": [],
            "actions_planned": 0,
            "actions_executed": 0,
            "cost_micro_usd": null,
            "elapsed_ms": 12,
            "warnings": [],
            "future_field": "tolerated"
        }))
        .expect("receipt with unknown fields deserializes");
        assert!(receipt.validate_invariants().is_ok());
    }
}
