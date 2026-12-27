//! Read-only allowlist migration parser for legacy Kiki plugin ledgers.
//!
//! Implements `unified_dive_design_63a.md` §4.4 and the M1 review fixes:
//! - Each source is deserialized immediately into typed allowlist records
//!   (`serde` visitors ignore unknown/secret keys via `IgnoredAny`), never
//!   exposing raw source text or raw `serde_json::Value` records publicly.
//! - `pve-targets.json`: allowlists `id`/`sshHost`/`vmid`/`label`/`vmName`/
//!   `width`/`height`; dimensions are last-known only and migrated records never
//!   revive a live connection (`connection_phase = Detached`).
//! - `vnc-targets.json`: allowlists `id`/`host`/`port`/`sshHost`/`label`/
//!   `desktopName`/`width`/`height`; NEVER reads or stores `password`/
//!   `vncPassword`/`secret`/`token`.
//! - `runtime-state.json`: `selectedSessionId` becomes a historical selection;
//!   historical bare `uu:<hwnd>` locks are quarantined into
//!   `pending_verification_locks` with `requires_instance_verification = true`;
//!   stable `pve:`/`vnc:` locks preserve holder/reason; legacy short VNC lock
//!   keys resolve to a unique `@ssh:` route or remain pending verification when
//!   ambiguous — never silently dropped to `Free`.
//! - `kiki-v42/state.json`: reads ONLY `desktops` and desktop-scoped `takeovers`;
//!   keeps entries where `pinned == true || connectedByKiki == true`; an active
//!   non-agent takeover (even missing `holder`) is `ControlHolder::Human`;
//!   `seats`, `mobiles`, `forwards`, `tokens` are ignored and never migrated.
//! - Merge reports carry structured non-secret `field_patches` that can be
//!   applied to `ExistingTargetCatalog` so applying a dry-run and re-running it
//!   yields zero delta.
//!
//! This module is always compiled (independent of the `v42-cli` feature), never
//! writes to disk, and isolates corrupt individual records into `skipped`
//! without failing valid siblings.

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::path::Path;

use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RemoteDriverError;
use crate::types::{
    CanonicalRouteIdentity, ConnectionPhase, ControlHolder, RemoteTargetKey,
    validate_ssh_host_alias, validate_vnc_host,
};

/// Legacy ledger that produced a migration record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationSourceKind {
    PveTargets,
    VncTargets,
    UuRuntimeState,
    V42State,
}

enum LoadedSource<T> {
    Missing,
    Parsed(T),
    InvalidJson(String),
}

impl<T: serde::de::DeserializeOwned> LoadedSource<T> {
    fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Missing;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::InvalidJson("invalid_json: empty document".to_owned());
        }
        match serde_json::from_str::<T>(trimmed) {
            Ok(doc) => Self::Parsed(doc),
            Err(err) => Self::InvalidJson(format!("invalid_json: {err}")),
        }
    }

    fn is_present(&self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// Raw legacy ledger inputs loaded read-only before running a dry-run.
///
/// Inputs are parsed immediately into typed allowlist records; raw source text
/// (which may contain VNC passwords, tokens, or seat state) is dropped before
/// construction returns and is never stored on this public structure or cloned.
pub struct MigrationSources {
    pve_targets: LoadedSource<PveTargetsDoc>,
    vnc_targets: LoadedSource<VncTargetsDoc>,
    uu_runtime_state: LoadedSource<RuntimeStateDoc>,
    v42_state: LoadedSource<V42StateDoc>,
}

impl Default for MigrationSources {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for MigrationSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigrationSources")
            .field("pve_targets_present", &self.pve_targets.is_present())
            .field("vnc_targets_present", &self.vnc_targets.is_present())
            .field("runtime_state_present", &self.uu_runtime_state.is_present())
            .field("v42_state_present", &self.v42_state.is_present())
            .finish()
    }
}

impl MigrationSources {
    /// Creates an empty source set (all ledgers absent).
    #[must_use]
    pub fn empty() -> Self {
        Self {
            pve_targets: LoadedSource::Missing,
            vnc_targets: LoadedSource::Missing,
            uu_runtime_state: LoadedSource::Missing,
            v42_state: LoadedSource::Missing,
        }
    }

    /// Parses optional raw JSON documents immediately into typed allowlist
    /// records; raw strings are borrowed for the duration of the call only.
    pub fn from_json(
        pve_targets_json: Option<&str>,
        vnc_targets_json: Option<&str>,
        uu_runtime_state_json: Option<&str>,
        v42_state_json: Option<&str>,
    ) -> Self {
        Self {
            pve_targets: LoadedSource::parse(pve_targets_json),
            vnc_targets: LoadedSource::parse(vnc_targets_json),
            uu_runtime_state: LoadedSource::parse(uu_runtime_state_json),
            v42_state: LoadedSource::parse(v42_state_json),
        }
    }

    /// Like [`Self::from_json`] taking owned strings; drops them immediately
    /// after parsing into typed records.
    pub fn from_owned_json(
        pve_targets_json: Option<String>,
        vnc_targets_json: Option<String>,
        uu_runtime_state_json: Option<String>,
        v42_state_json: Option<String>,
    ) -> Self {
        Self::from_json(
            pve_targets_json.as_deref(),
            vnc_targets_json.as_deref(),
            uu_runtime_state_json.as_deref(),
            v42_state_json.as_deref(),
        )
    }

    /// Loads the four legacy ledgers read-only. Missing files (including optional
    /// ones such as `vnc-targets.json`) become absent; other I/O errors surface.
    pub fn load_from_paths(
        pve_targets_path: impl AsRef<Path>,
        vnc_targets_path: impl AsRef<Path>,
        uu_runtime_state_path: impl AsRef<Path>,
        v42_state_path: impl AsRef<Path>,
    ) -> Result<Self, RemoteDriverError> {
        let pve = read_optional_file(pve_targets_path.as_ref())?;
        let vnc = read_optional_file(vnc_targets_path.as_ref())?;
        let runtime = read_optional_file(uu_runtime_state_path.as_ref())?;
        let v42 = read_optional_file(v42_state_path.as_ref())?;
        Ok(Self::from_owned_json(pve, vnc, runtime, v42))
    }

    /// Convenience loader for `<plugins/data>` containing `kiki-uu-remote/` and `kiki-v42/`.
    pub fn load_legacy_plugins_data_dir(
        plugins_data_dir: impl AsRef<Path>,
    ) -> Result<Self, RemoteDriverError> {
        let root = plugins_data_dir.as_ref();
        Self::load_from_paths(
            root.join("kiki-uu-remote").join("pve-targets.json"),
            root.join("kiki-uu-remote").join("vnc-targets.json"),
            root.join("kiki-uu-remote").join("runtime-state.json"),
            root.join("kiki-v42").join("state.json"),
        )
    }

    #[must_use]
    pub fn has_pve_targets(&self) -> bool {
        self.pve_targets.is_present()
    }

    #[must_use]
    pub fn has_vnc_targets(&self) -> bool {
        self.vnc_targets.is_present()
    }

    #[must_use]
    pub fn has_runtime_state(&self) -> bool {
        self.uu_runtime_state.is_present()
    }

    #[must_use]
    pub fn has_v42_state(&self) -> bool {
        self.v42_state.is_present()
    }

    /// Runs the read-only allowlist dry-run against an existing destination catalog.
    ///
    /// Existing explicit values take priority on conflict; missing fields are
    /// reported as `merged` with structured `field_patches`; identical records
    /// are skipped as `already_present` so re-running against a catalog that had
    /// `added` and `merged.field_patches` applied yields zero delta.
    #[must_use]
    pub fn dry_run(&self, existing: &ExistingTargetCatalog) -> MigrationDryRun {
        let mut out = MigrationDryRun::default();
        let mut added_index: BTreeMap<String, usize> = BTreeMap::new();

        // 1. PVE targets.
        match &self.pve_targets {
            LoadedSource::Missing => {}
            LoadedSource::InvalidJson(reason) => out.skipped.push(skipped(
                MigrationSourceKind::PveTargets,
                "pve-targets.json",
                reason,
            )),
            LoadedSource::Parsed(doc) => match &doc.targets {
                None => out.skipped.push(skipped(
                    MigrationSourceKind::PveTargets,
                    "pve-targets.json",
                    "missing_targets_array",
                )),
                Some(items) => {
                    for (index, item) in items.iter().enumerate() {
                        match item {
                            PveTargetItem::InvalidNotObject => out.skipped.push(skipped(
                                MigrationSourceKind::PveTargets,
                                format!("index:{index}"),
                                "invalid_record_not_object",
                            )),
                            PveTargetItem::Record(raw) => match parse_pve_record(raw) {
                                Ok(record) => {
                                    accept_incoming_record(existing, &mut added_index, &mut out, record)
                                }
                                Err(reason) => {
                                    let record_id = best_effort_pve_id(raw)
                                        .unwrap_or_else(|| format!("index:{index}"));
                                    out.skipped.push(skipped(
                                        MigrationSourceKind::PveTargets,
                                        record_id,
                                        &reason,
                                    ));
                                }
                            },
                        }
                    }
                }
            },
        }

        // 2. VNC targets (collect canonical target ids for legacy short lock resolution).
        let mut known_vnc_ids: Vec<String> = Vec::new();
        for target in &existing.targets {
            if let Ok(
                CanonicalRouteIdentity::DirectVnc { .. }
                | CanonicalRouteIdentity::SshTunnelVnc { .. },
            ) = CanonicalRouteIdentity::parse_target_id(&target.target_id)
            {
                known_vnc_ids.push(target.target_id.clone());
            }
        }
        match &self.vnc_targets {
            LoadedSource::Missing => {}
            LoadedSource::InvalidJson(reason) => out.skipped.push(skipped(
                MigrationSourceKind::VncTargets,
                "vnc-targets.json",
                reason,
            )),
            LoadedSource::Parsed(doc) => match &doc.targets {
                None => out.skipped.push(skipped(
                    MigrationSourceKind::VncTargets,
                    "vnc-targets.json",
                    "missing_targets_array",
                )),
                Some(items) => {
                    for (index, item) in items.iter().enumerate() {
                        match item {
                            VncTargetItem::InvalidNotObject => out.skipped.push(skipped(
                                MigrationSourceKind::VncTargets,
                                format!("index:{index}"),
                                "invalid_record_not_object",
                            )),
                            VncTargetItem::Record(raw) => match parse_vnc_record(raw) {
                                Ok(record) => {
                                    if !known_vnc_ids.contains(&record.target_id) {
                                        known_vnc_ids.push(record.target_id.clone());
                                    }
                                    accept_incoming_record(existing, &mut added_index, &mut out, record)
                                }
                                Err(reason) => {
                                    let record_id = raw
                                        .id
                                        .as_ref()
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|value| !value.is_empty())
                                        .map(str::to_owned)
                                        .unwrap_or_else(|| format!("index:{index}"));
                                    out.skipped.push(skipped(
                                        MigrationSourceKind::VncTargets,
                                        record_id,
                                        &reason,
                                    ));
                                }
                            },
                        }
                    }
                }
            },
        }

        // 3. V42 desktops.
        match &self.v42_state {
            LoadedSource::Missing => {}
            LoadedSource::InvalidJson(reason) => out.skipped.push(skipped(
                MigrationSourceKind::V42State,
                "kiki-v42/state.json",
                reason,
            )),
            LoadedSource::Parsed(doc) => {
                if doc.invalid_root {
                    out.skipped.push(skipped(
                        MigrationSourceKind::V42State,
                        "kiki-v42/state.json",
                        "invalid_root_type",
                    ));
                } else {
                    for (section, count) in [
                        ("seats", doc.non_desktop_counts.seats),
                        ("mobiles", doc.non_desktop_counts.mobiles),
                        ("forwards", doc.non_desktop_counts.forwards),
                        ("tokens", doc.non_desktop_counts.tokens),
                    ] {
                        if count > 0 {
                            out.skipped.push(skipped(
                                MigrationSourceKind::V42State,
                                format!("section:{section}"),
                                &format!("non_desktop_section_ignored (entries={count})"),
                            ));
                        }
                    }
                    match &doc.desktops {
                        DesktopsField::Missing => {}
                        DesktopsField::InvalidContainer => out.skipped.push(skipped(
                            MigrationSourceKind::V42State,
                            "desktops",
                            "invalid_desktops_container",
                        )),
                        DesktopsField::Map(entries) => {
                            for (map_key, item) in entries {
                                let record_id = v42_item_record_id(item, Some(map_key))
                                    .unwrap_or_else(|| format!("desktop[{map_key}]"));
                                match item {
                                    V42DesktopItem::InvalidNotObject => out.skipped.push(skipped(
                                        MigrationSourceKind::V42State,
                                        record_id,
                                        "invalid_desktop_record",
                                    )),
                                    V42DesktopItem::Record(raw) => {
                                        match parse_v42_desktop_record(
                                            raw,
                                            Some(map_key.as_str()),
                                            &doc.desktop_takeovers,
                                        ) {
                                            Ok(record) => accept_incoming_record(
                                                existing,
                                                &mut added_index,
                                                &mut out,
                                                record,
                                            ),
                                            Err(reason) => out.skipped.push(skipped(
                                                MigrationSourceKind::V42State,
                                                record_id,
                                                &reason,
                                            )),
                                        }
                                    }
                                }
                            }
                        }
                        DesktopsField::Array(items) => {
                            for (index, item) in items.iter().enumerate() {
                                let record_id = v42_item_record_id(item, None)
                                    .unwrap_or_else(|| format!("desktops[{index}]"));
                                match item {
                                    V42DesktopItem::InvalidNotObject => out.skipped.push(skipped(
                                        MigrationSourceKind::V42State,
                                        record_id,
                                        "invalid_desktop_record",
                                    )),
                                    V42DesktopItem::Record(raw) => {
                                        match parse_v42_desktop_record(
                                            raw,
                                            None,
                                            &doc.desktop_takeovers,
                                        ) {
                                            Ok(record) => accept_incoming_record(
                                                existing,
                                                &mut added_index,
                                                &mut out,
                                                record,
                                            ),
                                            Err(reason) => out.skipped.push(skipped(
                                                MigrationSourceKind::V42State,
                                                record_id,
                                                &reason,
                                            )),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4. UU runtime state (historical selection + takeover locks).
        let mut stable_locks: Vec<StableLock> = Vec::new();
        match &self.uu_runtime_state {
            LoadedSource::Missing => {}
            LoadedSource::InvalidJson(reason) => out.skipped.push(skipped(
                MigrationSourceKind::UuRuntimeState,
                "runtime-state.json",
                reason,
            )),
            LoadedSource::Parsed(doc) => {
                if doc.invalid_root {
                    out.skipped.push(skipped(
                        MigrationSourceKind::UuRuntimeState,
                        "runtime-state.json",
                        "invalid_root_type",
                    ));
                } else {
                    match &doc.selected_session {
                        SelectedSessionField::Absent => {}
                        SelectedSessionField::Value(session_id) => {
                            out.historical_selections.push(HistoricalSelection {
                                source: MigrationSourceKind::UuRuntimeState,
                                target_id: session_id.clone(),
                            });
                        }
                        SelectedSessionField::Invalid => out.skipped.push(skipped(
                            MigrationSourceKind::UuRuntimeState,
                            "selectedSessionId",
                            "invalid_selected_session_id",
                        )),
                    }
                    match &doc.takeovers {
                        TakeoverContainer::Missing => {}
                        TakeoverContainer::InvalidContainer => out.skipped.push(skipped(
                            MigrationSourceKind::UuRuntimeState,
                            "takeover",
                            "invalid_takeover_container",
                        )),
                        TakeoverContainer::Map(entries) => {
                            for (lock_key, entry) in entries {
                                let TakeoverEntry::Record(raw) = entry else {
                                    out.skipped.push(skipped(
                                        MigrationSourceKind::UuRuntimeState,
                                        lock_key.clone(),
                                        "invalid_takeover_entry",
                                    ));
                                    continue;
                                };
                                let active = raw
                                    .active
                                    .as_ref()
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                if !active {
                                    continue;
                                }
                                let holder = match raw
                                    .controlled_by
                                    .as_ref()
                                    .or(raw.holder.as_ref())
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                {
                                    Some(text) if text.eq_ignore_ascii_case("agent") => {
                                        ControlHolder::Agent
                                    }
                                    _ => ControlHolder::Human,
                                };
                                let reason = raw
                                    .reason
                                    .as_ref()
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|value| !value.is_empty())
                                    .map(str::to_owned);
                                let updated_at_ms = raw
                                    .updated_at_ms
                                    .as_ref()
                                    .and_then(Value::as_u64);
                                if let Some(hwnd) = lock_key.strip_prefix("uu:") {
                                    if hwnd.trim().is_empty() {
                                        out.skipped.push(skipped(
                                            MigrationSourceKind::UuRuntimeState,
                                            lock_key.clone(),
                                            "invalid_uu_lock_key",
                                        ));
                                        continue;
                                    }
                                    // Historical bare uu:<hwnd> locks are NEVER transferred to a
                                    // new/reused window; require live instance verification first.
                                    out.pending_verification_locks.push(PendingVerificationLock {
                                        source: MigrationSourceKind::UuRuntimeState,
                                        lock_key: lock_key.clone(),
                                        holder,
                                        reason,
                                        updated_at_ms,
                                        requires_instance_verification: true,
                                        candidate_targets: Vec::new(),
                                    });
                                } else if lock_key.starts_with("pve:")
                                    || lock_key.starts_with("vnc:")
                                {
                                    stable_locks.push(StableLock {
                                        lock_key: lock_key.clone(),
                                        holder,
                                        reason,
                                        updated_at_ms,
                                    });
                                } else {
                                    out.skipped.push(skipped(
                                        MigrationSourceKind::UuRuntimeState,
                                        lock_key.clone(),
                                        "unsupported_lock_key",
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        // 5. Attach stable locks (resolving legacy short VNC keys uniquely or
        // quarantining ambiguous ones for verification — never turning them Free).
        attach_stable_locks(stable_locks, &known_vnc_ids, existing, &mut out);
        out
    }
}

fn read_optional_file(path: &Path) -> Result<Option<String>, RemoteDriverError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(RemoteDriverError::ExecutionFailed(format!(
            "failed to read migration source {}: {err}",
            path.display()
        ))),
    }
}

/// A non-secret migrated target record.
///
/// Every migrated target is persisted as `connection_phase = Detached`; no live
/// connection, ticket, password, or token is ever revived from legacy ledgers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigratedTargetRecord {
    pub target_id: String,
    pub key: RemoteTargetKey,
    pub source: MigrationSourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_by_kiki: Option<bool>,
    pub control_holder: ControlHolder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_reason: Option<String>,
    pub connection_phase: ConnectionPhase,
}

/// Reconciliation summary for an incoming record that matched an existing target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigratedMergeRecord {
    pub target_id: String,
    pub source: MigrationSourceKind,
    pub filled_fields: Vec<String>,
    pub preserved_fields: Vec<String>,
    pub conflict_count: usize,
    /// Structured non-secret field patches for missing destination fields,
    /// directly applicable via [`ExistingTargetCatalog::apply_dry_run`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub field_patches: BTreeMap<String, Value>,
}

/// Explicit value conflict where the existing destination value wins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationConflict {
    pub source: MigrationSourceKind,
    pub target_id: String,
    pub field: String,
    pub existing_value: String,
    pub incoming_value: String,
    pub kept_existing: bool,
}

/// Individual record (or ignored section) that was not migrated, with a clear reason.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationSkipped {
    pub source: MigrationSourceKind,
    pub record_id: String,
    pub reason: String,
}

/// Historical bare `uu:<hwnd>` lock or ambiguous legacy VNC lock quarantined
/// pending instance/route verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingVerificationLock {
    pub source: MigrationSourceKind,
    pub lock_key: String,
    pub holder: ControlHolder,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    pub requires_instance_verification: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_targets: Vec<String>,
}

/// Historical selection preserved for reference (never auto-applied over a newer explicit choice).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoricalSelection {
    pub source: MigrationSourceKind,
    pub target_id: String,
}

/// Complete read-only migration preview.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationDryRun {
    pub added: Vec<MigratedTargetRecord>,
    pub merged: Vec<MigratedMergeRecord>,
    pub conflicts: Vec<MigrationConflict>,
    pub skipped: Vec<MigrationSkipped>,
    pub pending_verification_locks: Vec<PendingVerificationLock>,
    pub historical_selections: Vec<HistoricalSelection>,
}

impl MigrationDryRun {
    /// Builds the catalog from `added` records only (kept for compatibility).
    #[must_use]
    pub fn to_existing_catalog(&self) -> ExistingTargetCatalog {
        ExistingTargetCatalog::from_records(&self.added)
    }

    /// True when applying this dry-run produces zero target additions/merges/conflicts.
    #[must_use]
    pub fn is_zero_delta(&self) -> bool {
        self.added.is_empty() && self.merged.is_empty() && self.conflicts.is_empty()
    }
}

/// Destination-saved target whose explicit values take priority on conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingTarget {
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vmid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vm_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connected_by_kiki: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_holder: Option<ControlHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_reason: Option<String>,
}

fn parse_patch_opt<T>(value: &Value, field: &str) -> Result<Option<T>, RemoteDriverError>
where
    T: serde::de::DeserializeOwned,
{
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value::<T>(value.clone()).map(Some).map_err(|err| {
        RemoteDriverError::InvalidArguments(format!(
            "invalid value for migration patch field `{field}`: {err}"
        ))
    })
}

impl ExistingTarget {
    /// Projects a migrated record into its saved destination form.
    #[must_use]
    pub fn from_record(record: &MigratedTargetRecord) -> Self {
        Self {
            target_id: record.target_id.clone(),
            ssh_host: record.ssh_host.clone(),
            vmid: record.vmid,
            host: record.host.clone(),
            port: record.port,
            label: record.label.clone(),
            vm_name: record.vm_name.clone(),
            desktop_name: record.desktop_name.clone(),
            width: record.width,
            height: record.height,
            pinned: if matches!(record.key, RemoteTargetKey::V42Desktop { .. }) {
                Some(record.pinned)
            } else {
                None
            },
            connected_by_kiki: record.connected_by_kiki,
            control_holder: Some(record.control_holder),
            control_reason: record.control_reason.clone(),
        }
    }

    /// Applies one allowlisted non-secret migration field patch.
    ///
    /// Secret or unknown field names (`password`, `vncPassword`, `token`,
    /// `secret`, `connectionPhase`, etc.) are rejected with
    /// [`RemoteDriverError::InvalidArguments`].
    pub fn apply_field_patch(
        &mut self,
        field: &str,
        value: &Value,
    ) -> Result<bool, RemoteDriverError> {
        let changed = match field {
            "label" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.label != next;
                self.label = next;
                changed
            }
            "sshHost" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.ssh_host != next;
                self.ssh_host = next;
                changed
            }
            "vmid" => {
                let next = parse_patch_opt::<u64>(value, field)?;
                let changed = self.vmid != next;
                self.vmid = next;
                changed
            }
            "host" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.host != next;
                self.host = next;
                changed
            }
            "port" => {
                let next = parse_patch_opt::<u16>(value, field)?;
                let changed = self.port != next;
                self.port = next;
                changed
            }
            "vmName" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.vm_name != next;
                self.vm_name = next;
                changed
            }
            "desktopName" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.desktop_name != next;
                self.desktop_name = next;
                changed
            }
            "width" => {
                let next = parse_patch_opt::<u32>(value, field)?;
                let changed = self.width != next;
                self.width = next;
                changed
            }
            "height" => {
                let next = parse_patch_opt::<u32>(value, field)?;
                let changed = self.height != next;
                self.height = next;
                changed
            }
            "pinned" => {
                let next = parse_patch_opt::<bool>(value, field)?;
                let changed = self.pinned != next;
                self.pinned = next;
                changed
            }
            "connectedByKiki" => {
                let next = parse_patch_opt::<bool>(value, field)?;
                let changed = self.connected_by_kiki != next;
                self.connected_by_kiki = next;
                changed
            }
            "controlHolder" => {
                let next = parse_patch_opt::<ControlHolder>(value, field)?;
                let changed = self.control_holder != next;
                self.control_holder = next;
                changed
            }
            "controlReason" => {
                let next = parse_patch_opt::<String>(value, field)?;
                let changed = self.control_reason != next;
                self.control_reason = next;
                changed
            }
            _ => {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "migration patch field `{field}` is not allowlisted"
                )));
            }
        };
        Ok(changed)
    }
}

/// Targets already saved in the destination configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExistingTargetCatalog {
    #[serde(default)]
    pub targets: Vec<ExistingTarget>,
}

impl ExistingTargetCatalog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn from_targets(targets: impl IntoIterator<Item = ExistingTarget>) -> Self {
        Self {
            targets: targets.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn from_records<'a>(
        records: impl IntoIterator<Item = &'a MigratedTargetRecord>,
    ) -> Self {
        Self {
            targets: records
                .into_iter()
                .map(ExistingTarget::from_record)
                .collect(),
        }
    }

    pub fn insert(&mut self, target: ExistingTarget) {
        self.targets.push(target);
    }

    #[must_use]
    pub fn get(&self, target_id: &str) -> Option<&ExistingTarget> {
        self.targets.iter().find(|target| target.target_id == target_id)
    }

    pub fn get_mut(&mut self, target_id: &str) -> Option<&mut ExistingTarget> {
        self.targets.iter_mut().find(|target| target.target_id == target_id)
    }

    #[must_use]
    pub fn contains(&self, target_id: &str) -> bool {
        self.get(target_id).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.targets.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Applies a dry-run to this catalog: appends `added` targets and applies
    /// every `merged` record's non-secret `field_patches` to matching targets.
    ///
    /// Returns the number of applied additions/field updates. Fails if a merge
    /// references a target missing from this catalog or contains a non-allowlisted
    /// patch field.
    pub fn apply_dry_run(
        &mut self,
        dry_run: &MigrationDryRun,
    ) -> Result<usize, RemoteDriverError> {
        let mut applied = 0usize;
        for record in &dry_run.added {
            if self.get(&record.target_id).is_none() {
                self.targets.push(ExistingTarget::from_record(record));
                applied += 1;
            }
        }
        for merge in &dry_run.merged {
            let Some(target) = self.get_mut(&merge.target_id) else {
                return Err(RemoteDriverError::InvalidArguments(format!(
                    "merge patch target `{}` is not present in destination catalog",
                    merge.target_id
                )));
            };
            for (field, value) in &merge.field_patches {
                if target.apply_field_patch(field, value)? {
                    applied += 1;
                }
            }
        }
        Ok(applied)
    }
}

fn skipped(
    source: MigrationSourceKind,
    record_id: impl Into<String>,
    reason: &str,
) -> MigrationSkipped {
    MigrationSkipped {
        source,
        record_id: record_id.into(),
        reason: reason.to_owned(),
    }
}

fn string_value(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn u64_value(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    let number = value.as_number()?;
    if let Some(unsigned) = number.as_u64() {
        return Some(unsigned);
    }
    let float = number.as_f64()?;
    if float.is_finite() && float >= 0.0 && float <= u64::MAX as f64 {
        Some(float.trunc() as u64)
    } else {
        None
    }
}

fn positive_u32_value(value: Option<&Value>) -> Option<u32> {
    let value = value?;
    let number = value.as_number()?;
    if let Some(unsigned) = number.as_u64() {
        u32::try_from(unsigned).ok().filter(|parsed| *parsed > 0)
    } else {
        let float = number.as_f64()?;
        if float.is_finite() && float > 0.0 && float <= f64::from(u32::MAX) {
            Some(float.round() as u32).filter(|parsed| *parsed > 0)
        } else {
            None
        }
    }
}

fn holder_label(holder: ControlHolder) -> &'static str {
    match holder {
        ControlHolder::Free => "free",
        ControlHolder::Agent => "agent",
        ControlHolder::Human => "human",
    }
}

struct FieldReconciler<'a> {
    source: MigrationSourceKind,
    target_id: &'a str,
    outcome: ReconcileOutcome,
}

struct ReconcileOutcome {
    filled_fields: Vec<String>,
    preserved_fields: Vec<String>,
    field_patches: BTreeMap<String, Value>,
    conflicts: Vec<MigrationConflict>,
}

impl<'a> FieldReconciler<'a> {
    fn new(source: MigrationSourceKind, target_id: &'a str) -> Self {
        Self {
            source,
            target_id,
            outcome: ReconcileOutcome {
                filled_fields: Vec::new(),
                preserved_fields: Vec::new(),
                field_patches: BTreeMap::new(),
                conflicts: Vec::new(),
            },
        }
    }

    fn claim<T>(&mut self, field: &str, existing: Option<T>, incoming: Option<T>)
    where
        T: PartialEq + fmt::Display + Serialize,
    {
        let Some(incoming_value) = incoming else {
            return;
        };
        match existing {
            Some(existing_value) => {
                if existing_value != incoming_value {
                    self.outcome.preserved_fields.push(field.to_owned());
                    self.outcome.conflicts.push(MigrationConflict {
                        source: self.source,
                        target_id: self.target_id.to_owned(),
                        field: field.to_owned(),
                        existing_value: existing_value.to_string(),
                        incoming_value: incoming_value.to_string(),
                        kept_existing: true,
                    });
                }
            }
            None => {
                self.outcome.filled_fields.push(field.to_owned());
                if let Ok(json_value) = serde_json::to_value(&incoming_value) {
                    self.outcome.field_patches.insert(field.to_owned(), json_value);
                }
            }
        }
    }

    fn claim_str(&mut self, field: &str, existing: Option<&str>, incoming: Option<&str>) {
        self.claim(field, existing, incoming);
    }

    fn claim_u32(&mut self, field: &str, existing: Option<u32>, incoming: Option<u32>) {
        self.claim(field, existing, incoming);
    }

    fn claim_u16(&mut self, field: &str, existing: Option<u16>, incoming: Option<u16>) {
        self.claim(field, existing, incoming);
    }

    fn claim_u64(&mut self, field: &str, existing: Option<u64>, incoming: Option<u64>) {
        self.claim(field, existing, incoming);
    }

    fn claim_bool(&mut self, field: &str, existing: Option<bool>, incoming: Option<bool>) {
        self.claim(field, existing, incoming);
    }

    fn finish(self) -> ReconcileOutcome {
        self.outcome
    }
}

fn reconcile_record(
    existing: &ExistingTarget,
    incoming: &MigratedTargetRecord,
) -> ReconcileOutcome {
    let mut reconciler = FieldReconciler::new(incoming.source, &incoming.target_id);
    reconciler.claim_str("label", existing.label.as_deref(), incoming.label.as_deref());
    reconciler.claim_u32("width", existing.width, incoming.width);
    reconciler.claim_u32("height", existing.height, incoming.height);
    match &incoming.key {
        RemoteTargetKey::PveVm { .. } => {
            reconciler.claim_str(
                "sshHost",
                existing.ssh_host.as_deref(),
                incoming.ssh_host.as_deref(),
            );
            reconciler.claim_u64("vmid", existing.vmid, incoming.vmid);
            reconciler.claim_str("vmName", existing.vm_name.as_deref(), incoming.vm_name.as_deref());
        }
        RemoteTargetKey::Vnc { .. } => {
            reconciler.claim_str("host", existing.host.as_deref(), incoming.host.as_deref());
            reconciler.claim_u16("port", existing.port, incoming.port);
            reconciler.claim_str(
                "sshHost",
                existing.ssh_host.as_deref(),
                incoming.ssh_host.as_deref(),
            );
            reconciler.claim_str(
                "desktopName",
                existing.desktop_name.as_deref(),
                incoming.desktop_name.as_deref(),
            );
        }
        RemoteTargetKey::V42Desktop { .. } => {
            reconciler.claim_bool("pinned", existing.pinned, Some(incoming.pinned));
            reconciler.claim_bool(
                "connectedByKiki",
                existing.connected_by_kiki,
                incoming.connected_by_kiki,
            );
        }
        RemoteTargetKey::UuDevice { .. } | RemoteTargetKey::UuWindow { .. } => {}
    }
    let has_control_claim =
        incoming.control_holder != ControlHolder::Free || incoming.control_reason.is_some();
    if has_control_claim {
        if incoming.control_holder != ControlHolder::Free {
            reconciler.claim_str(
                "controlHolder",
                existing.control_holder.map(holder_label),
                Some(holder_label(incoming.control_holder)),
            );
        }
        reconciler.claim_str(
            "controlReason",
            existing.control_reason.as_deref(),
            incoming.control_reason.as_deref(),
        );
    }
    reconciler.finish()
}

fn accept_incoming_record(
    existing: &ExistingTargetCatalog,
    added_index: &mut BTreeMap<String, usize>,
    out: &mut MigrationDryRun,
    record: MigratedTargetRecord,
) {
    let target_id = record.target_id.clone();
    let source = record.source;
    if added_index.contains_key(&target_id) {
        out.skipped
            .push(skipped(source, target_id, "duplicate_target_in_source"));
        return;
    }
    if let Some(existing_target) = existing.get(&target_id) {
        let outcome = reconcile_record(existing_target, &record);
        if outcome.filled_fields.is_empty() && outcome.conflicts.is_empty() {
            out.skipped
                .push(skipped(source, target_id, "already_present"));
        } else {
            let conflict_count = outcome.conflicts.len();
            out.merged.push(MigratedMergeRecord {
                target_id: target_id.clone(),
                source,
                filled_fields: outcome.filled_fields,
                preserved_fields: outcome.preserved_fields,
                conflict_count,
                field_patches: outcome.field_patches,
            });
            out.conflicts.extend(outcome.conflicts);
        }
    } else {
        let index = out.added.len();
        added_index.insert(target_id, index);
        out.added.push(record);
    }
}

// ---------------------------------------------------------------------------
// Typed allowlist deserialization
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PveTargetRaw {
    id: Option<Value>,
    ssh_host: Option<Value>,
    vmid: Option<Value>,
    label: Option<Value>,
    vm_name: Option<Value>,
    width: Option<Value>,
    height: Option<Value>,
}

enum PveTargetItem {
    Record(PveTargetRaw),
    InvalidNotObject,
}

impl<'de> Deserialize<'de> for PveTargetItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemVisitor;
        impl<'de> Visitor<'de> for ItemVisitor {
            type Value = PveTargetItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a PVE target object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut record = PveTargetRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => record.id = map.next_value::<Option<Value>>()?,
                        "sshHost" => record.ssh_host = map.next_value::<Option<Value>>()?,
                        "vmid" => record.vmid = map.next_value::<Option<Value>>()?,
                        "label" => record.label = map.next_value::<Option<Value>>()?,
                        "vmName" => record.vm_name = map.next_value::<Option<Value>>()?,
                        "width" => record.width = map.next_value::<Option<Value>>()?,
                        "height" => record.height = map.next_value::<Option<Value>>()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(PveTargetItem::Record(record))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(PveTargetItem::InvalidNotObject)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(PveTargetItem::InvalidNotObject)
            }
        }
        deserializer.deserialize_any(ItemVisitor)
    }
}

struct ListField<T> {
    items: Option<Vec<T>>,
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ListField<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for FieldVisitor<T> {
            type Value = ListField<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of migration records")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<T>()? {
                    items.push(item);
                }
                Ok(ListField { items: Some(items) })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(ListField { items: None })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ListField { items: None })
            }
        }
        deserializer.deserialize_any(FieldVisitor(PhantomData))
    }
}

#[derive(Default)]
struct PveTargetsDoc {
    targets: Option<Vec<PveTargetItem>>,
}

impl<'de> Deserialize<'de> for PveTargetsDoc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocVisitor;
        impl<'de> Visitor<'de> for DocVisitor {
            type Value = PveTargetsDoc;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a PVE targets document")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<PveTargetItem>()? {
                    items.push(item);
                }
                Ok(PveTargetsDoc {
                    targets: Some(items),
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut targets = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "targets" {
                        let field = map.next_value::<ListField<PveTargetItem>>()?;
                        targets = field.items;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(PveTargetsDoc { targets })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(PveTargetsDoc::default())
            }
        }
        deserializer.deserialize_any(DocVisitor)
    }
}

#[derive(Default)]
struct VncTargetRaw {
    id: Option<Value>,
    host: Option<Value>,
    port: Option<Value>,
    ssh_host: Option<Value>,
    label: Option<Value>,
    desktop_name: Option<Value>,
    width: Option<Value>,
    height: Option<Value>,
}

enum VncTargetItem {
    Record(VncTargetRaw),
    InvalidNotObject,
}

impl<'de> Deserialize<'de> for VncTargetItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemVisitor;
        impl<'de> Visitor<'de> for ItemVisitor {
            type Value = VncTargetItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a VNC target object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut record = VncTargetRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "id" => record.id = map.next_value::<Option<Value>>()?,
                        "host" => record.host = map.next_value::<Option<Value>>()?,
                        "port" => record.port = map.next_value::<Option<Value>>()?,
                        "sshHost" => record.ssh_host = map.next_value::<Option<Value>>()?,
                        "label" => record.label = map.next_value::<Option<Value>>()?,
                        "desktopName" => record.desktop_name = map.next_value::<Option<Value>>()?,
                        "width" => record.width = map.next_value::<Option<Value>>()?,
                        "height" => record.height = map.next_value::<Option<Value>>()?,
                        _ => {
                            // password / vncPassword / secret / token / etc. are NEVER read.
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(VncTargetItem::Record(record))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(VncTargetItem::InvalidNotObject)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(VncTargetItem::InvalidNotObject)
            }
        }
        deserializer.deserialize_any(ItemVisitor)
    }
}

#[derive(Default)]
struct VncTargetsDoc {
    targets: Option<Vec<VncTargetItem>>,
}

impl<'de> Deserialize<'de> for VncTargetsDoc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocVisitor;
        impl<'de> Visitor<'de> for DocVisitor {
            type Value = VncTargetsDoc;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a VNC targets document")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<VncTargetItem>()? {
                    items.push(item);
                }
                Ok(VncTargetsDoc {
                    targets: Some(items),
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut targets = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "targets" {
                        let field = map.next_value::<ListField<VncTargetItem>>()?;
                        targets = field.items;
                    } else {
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(VncTargetsDoc { targets })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(VncTargetsDoc::default())
            }
        }
        deserializer.deserialize_any(DocVisitor)
    }
}

#[derive(Default)]
struct TakeoverRaw {
    active: Option<Value>,
    controlled_by: Option<Value>,
    holder: Option<Value>,
    reason: Option<Value>,
    updated_at_ms: Option<Value>,
}

enum TakeoverEntry {
    Record(TakeoverRaw),
    InvalidNotObject,
}

impl<'de> Deserialize<'de> for TakeoverEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntryVisitor;
        impl<'de> Visitor<'de> for EntryVisitor {
            type Value = TakeoverEntry;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a takeover entry")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut raw = TakeoverRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "active" => raw.active = map.next_value::<Option<Value>>()?,
                        "controlledBy" => raw.controlled_by = map.next_value::<Option<Value>>()?,
                        "holder" => raw.holder = map.next_value::<Option<Value>>()?,
                        "reason" => raw.reason = map.next_value::<Option<Value>>()?,
                        "updatedAtMs" => raw.updated_at_ms = map.next_value::<Option<Value>>()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(TakeoverEntry::Record(raw))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(TakeoverEntry::InvalidNotObject)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(TakeoverEntry::InvalidNotObject)
            }
        }
        deserializer.deserialize_any(EntryVisitor)
    }
}

enum TakeoverContainer {
    Missing,
    Map(Vec<(String, TakeoverEntry)>),
    InvalidContainer,
}

impl<'de> Deserialize<'de> for TakeoverContainer {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContainerVisitor;
        impl<'de> Visitor<'de> for ContainerVisitor {
            type Value = TakeoverContainer;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a takeover map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let entry = map.next_value::<TakeoverEntry>()?;
                    entries.push((key, entry));
                }
                Ok(TakeoverContainer::Map(entries))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::Missing)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::Missing)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(TakeoverContainer::InvalidContainer)
            }
        }
        deserializer.deserialize_any(ContainerVisitor)
    }
}

enum SelectedSessionField {
    Absent,
    Value(String),
    Invalid,
}

impl<'de> Deserialize<'de> for SelectedSessionField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SessionVisitor;
        impl<'de> Visitor<'de> for SessionVisitor {
            type Value = SelectedSessionField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a selectedSessionId value")
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    Ok(SelectedSessionField::Absent)
                } else {
                    Ok(SelectedSessionField::Value(trimmed.to_owned()))
                }
            }
            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(value)
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Absent)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Absent)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(SelectedSessionField::Invalid)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(SelectedSessionField::Invalid)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Invalid)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Invalid)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Invalid)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(SelectedSessionField::Invalid)
            }
        }
        deserializer.deserialize_any(SessionVisitor)
    }
}

struct RuntimeStateDoc {
    invalid_root: bool,
    selected_session: SelectedSessionField,
    takeovers: TakeoverContainer,
}

impl Default for RuntimeStateDoc {
    fn default() -> Self {
        Self {
            invalid_root: false,
            selected_session: SelectedSessionField::Absent,
            takeovers: TakeoverContainer::Missing,
        }
    }
}

impl<'de> Deserialize<'de> for RuntimeStateDoc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocVisitor;
        impl<'de> Visitor<'de> for DocVisitor {
            type Value = RuntimeStateDoc;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a runtime-state document")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut doc = RuntimeStateDoc::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "selectedSessionId" => {
                            doc.selected_session = map.next_value::<SelectedSessionField>()?;
                        }
                        "takeover" => {
                            doc.takeovers = map.next_value::<TakeoverContainer>()?;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(doc)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(RuntimeStateDoc {
                    invalid_root: true,
                    ..RuntimeStateDoc::default()
                })
            }
        }
        deserializer.deserialize_any(DocVisitor)
    }
}

#[derive(Default)]
struct V42DesktopControlRaw {
    active: Option<Value>,
    holder: Option<Value>,
    reason: Option<Value>,
}

enum ControlField {
    Absent,
    Record(V42DesktopControlRaw),
    Invalid,
}

impl Default for ControlField {
    fn default() -> Self {
        Self::Absent
    }
}

impl<'de> Deserialize<'de> for ControlField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ControlVisitor;
        impl<'de> Visitor<'de> for ControlVisitor {
            type Value = ControlField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a desktop control object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut raw = V42DesktopControlRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "active" => raw.active = map.next_value::<Option<Value>>()?,
                        "holder" => raw.holder = map.next_value::<Option<Value>>()?,
                        "reason" => raw.reason = map.next_value::<Option<Value>>()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(ControlField::Record(raw))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ControlField::Absent)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ControlField::Absent)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ControlField::Invalid)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ControlField::Invalid)
            }
        }
        deserializer.deserialize_any(ControlVisitor)
    }
}

#[derive(Default)]
struct V42DesktopRaw {
    computer_id: Option<Value>,
    computer_id_snake: Option<Value>,
    pinned: Option<Value>,
    connected_by_kiki: Option<Value>,
    connected_by_kiki_snake: Option<Value>,
    width: Option<Value>,
    height: Option<Value>,
    computer_name: Option<Value>,
    name: Option<Value>,
    label: Option<Value>,
    control: ControlField,
    takeover_active: Option<Value>,
    active: Option<Value>,
    holder: Option<Value>,
    control_reason: Option<Value>,
    reason: Option<Value>,
}

enum V42DesktopItem {
    Record(V42DesktopRaw),
    InvalidNotObject,
}

impl<'de> Deserialize<'de> for V42DesktopItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ItemVisitor;
        impl<'de> Visitor<'de> for ItemVisitor {
            type Value = V42DesktopItem;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a V42 desktop entry")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut raw = V42DesktopRaw::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "computerId" => raw.computer_id = map.next_value::<Option<Value>>()?,
                        "computer_id" => raw.computer_id_snake = map.next_value::<Option<Value>>()?,
                        "pinned" => raw.pinned = map.next_value::<Option<Value>>()?,
                        "connectedByKiki" => {
                            raw.connected_by_kiki = map.next_value::<Option<Value>>()?;
                        }
                        "connected_by_kiki" => {
                            raw.connected_by_kiki_snake = map.next_value::<Option<Value>>()?;
                        }
                        "width" => raw.width = map.next_value::<Option<Value>>()?,
                        "height" => raw.height = map.next_value::<Option<Value>>()?,
                        "computerName" => raw.computer_name = map.next_value::<Option<Value>>()?,
                        "name" => raw.name = map.next_value::<Option<Value>>()?,
                        "label" => raw.label = map.next_value::<Option<Value>>()?,
                        "control" => raw.control = map.next_value::<ControlField>()?,
                        "takeoverActive" => {
                            raw.takeover_active = map.next_value::<Option<Value>>()?;
                        }
                        "active" => raw.active = map.next_value::<Option<Value>>()?,
                        "holder" => raw.holder = map.next_value::<Option<Value>>()?,
                        "controlReason" => {
                            raw.control_reason = map.next_value::<Option<Value>>()?;
                        }
                        "reason" => raw.reason = map.next_value::<Option<Value>>()?,
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(V42DesktopItem::Record(raw))
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(V42DesktopItem::InvalidNotObject)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(V42DesktopItem::InvalidNotObject)
            }
        }
        deserializer.deserialize_any(ItemVisitor)
    }
}

enum DesktopsField {
    Missing,
    Map(Vec<(String, V42DesktopItem)>),
    Array(Vec<V42DesktopItem>),
    InvalidContainer,
}

impl Default for DesktopsField {
    fn default() -> Self {
        Self::Missing
    }
}

impl<'de> Deserialize<'de> for DesktopsField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;
        impl<'de> Visitor<'de> for FieldVisitor {
            type Value = DesktopsField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a desktops object or array")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let item = map.next_value::<V42DesktopItem>()?;
                    entries.push((key, item));
                }
                Ok(DesktopsField::Map(entries))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element::<V42DesktopItem>()? {
                    items.push(item);
                }
                Ok(DesktopsField::Array(items))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(DesktopsField::Missing)
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(DesktopsField::Missing)
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(DesktopsField::InvalidContainer)
            }
        }
        deserializer.deserialize_any(FieldVisitor)
    }
}

struct DesktopTakeoversField {
    entries: Vec<(String, TakeoverEntry)>,
}

impl<'de> Deserialize<'de> for DesktopTakeoversField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TakeoversVisitor;
        impl<'de> Visitor<'de> for TakeoversVisitor {
            type Value = DesktopTakeoversField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a takeovers map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.starts_with("desktop:") {
                        let entry = map.next_value::<TakeoverEntry>()?;
                        entries.push((key, entry));
                    } else {
                        // Non-desktop takeovers (seat:*, etc.) are never read.
                        let _: IgnoredAny = map.next_value()?;
                    }
                }
                Ok(DesktopTakeoversField { entries })
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(DesktopTakeoversField {
                    entries: Vec::new(),
                })
            }
        }
        deserializer.deserialize_any(TakeoversVisitor)
    }
}

struct SectionCount(usize);

impl<'de> Deserialize<'de> for SectionCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CountVisitor;
        impl<'de> Visitor<'de> for CountVisitor {
            type Value = SectionCount;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a non-desktop section value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut count = 0usize;
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(SectionCount(count))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut count = 0usize;
                while seq.next_element::<IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(SectionCount(count))
            }
            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(SectionCount(usize::from(!value.is_empty())))
            }
            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(SectionCount(usize::from(!value.is_empty())))
            }
            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(SectionCount(usize::from(!value.is_empty())))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(SectionCount(1))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(SectionCount(1))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(SectionCount(1))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(SectionCount(1))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(SectionCount(0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(SectionCount(0))
            }
        }
        deserializer.deserialize_any(CountVisitor)
    }
}

#[derive(Default)]
struct V42NonDesktopCounts {
    seats: usize,
    mobiles: usize,
    forwards: usize,
    tokens: usize,
}

struct V42StateDoc {
    invalid_root: bool,
    desktops: DesktopsField,
    desktop_takeovers: Vec<(String, TakeoverEntry)>,
    non_desktop_counts: V42NonDesktopCounts,
}

impl Default for V42StateDoc {
    fn default() -> Self {
        Self {
            invalid_root: false,
            desktops: DesktopsField::Missing,
            desktop_takeovers: Vec::new(),
            non_desktop_counts: V42NonDesktopCounts::default(),
        }
    }
}

impl<'de> Deserialize<'de> for V42StateDoc {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DocVisitor;
        impl<'de> Visitor<'de> for DocVisitor {
            type Value = V42StateDoc;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a V42 state document")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut doc = V42StateDoc::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "desktops" => {
                            doc.desktops = map.next_value::<DesktopsField>()?;
                        }
                        "takeovers" => {
                            let field = map.next_value::<DesktopTakeoversField>()?;
                            doc.desktop_takeovers = field.entries;
                        }
                        "seats" => {
                            doc.non_desktop_counts.seats =
                                map.next_value::<SectionCount>()?.0;
                        }
                        "mobiles" => {
                            doc.non_desktop_counts.mobiles =
                                map.next_value::<SectionCount>()?.0;
                        }
                        "forwards" => {
                            doc.non_desktop_counts.forwards =
                                map.next_value::<SectionCount>()?.0;
                        }
                        "tokens" => {
                            doc.non_desktop_counts.tokens =
                                map.next_value::<SectionCount>()?.0;
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(doc)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_borrowed_str<E>(self, _: &'de str) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_string<E>(self, _: String) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(V42StateDoc {
                    invalid_root: true,
                    ..V42StateDoc::default()
                })
            }
        }
        deserializer.deserialize_any(DocVisitor)
    }
}

// ---------------------------------------------------------------------------
// Record parsing helpers
// ---------------------------------------------------------------------------

fn best_effort_pve_id(raw: &PveTargetRaw) -> Option<String> {
    if let Some(id) = string_value(raw.id.as_ref()) {
        return Some(id);
    }
    let host = string_value(raw.ssh_host.as_ref())?;
    let vmid = u64_value(raw.vmid.as_ref()).filter(|value| *value > 0)?;
    Some(format!("pve:{host}:{vmid}"))
}

fn parse_pve_record(raw: &PveTargetRaw) -> Result<MigratedTargetRecord, String> {
    let explicit_host = match raw.ssh_host.as_ref() {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "missing_or_invalid_pve_identity".to_owned())?;
            Some(
                validate_ssh_host_alias(text)
                    .map_err(|_| "missing_or_invalid_pve_identity".to_owned())?,
            )
        }
    };
    let explicit_vmid = u64_value(raw.vmid.as_ref()).filter(|value| *value > 0);
    let (ssh_host, vmid) = match (explicit_host, explicit_vmid) {
        (Some(host), Some(vmid)) => (host, vmid),
        _ => {
            let Some(id) = string_value(raw.id.as_ref()) else {
                return Err("missing_or_invalid_pve_identity".to_owned());
            };
            match CanonicalRouteIdentity::parse_target_id(&id) {
                Ok(CanonicalRouteIdentity::PveVncProxy { ssh_host, vmid }) => (ssh_host, vmid),
                _ => return Err("missing_or_invalid_pve_identity".to_owned()),
            }
        }
    };
    let label = string_value(raw.label.as_ref());
    let vm_name = string_value(raw.vm_name.as_ref());
    let width = positive_u32_value(raw.width.as_ref());
    let height = positive_u32_value(raw.height.as_ref());
    let key = RemoteTargetKey::PveVm {
        ssh_host: ssh_host.clone(),
        vmid,
    };
    let target_id = key.canonical_id();
    Ok(MigratedTargetRecord {
        target_id,
        key,
        source: MigrationSourceKind::PveTargets,
        label,
        ssh_host: Some(ssh_host),
        vmid: Some(vmid),
        vm_name,
        host: None,
        port: None,
        desktop_name: None,
        width,
        height,
        pinned: false,
        connected_by_kiki: None,
        control_holder: ControlHolder::Free,
        control_reason: None,
        connection_phase: ConnectionPhase::Detached,
    })
}

fn parse_vnc_record(raw: &VncTargetRaw) -> Result<MigratedTargetRecord, String> {
    // Explicit allowlist: ONLY id/host/port/sshHost/label/desktopName/width/height
    // are ever read. password/vncPassword/secret/token are never accessed or stored.
    let port_field: Option<u16> = match raw.port.as_ref() {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port > 0)
                .ok_or_else(|| "invalid_vnc_port".to_owned())?,
        ),
    };

    // Parse legacy id through the shared canonical route identity parser.
    let id_parsed: Option<(String, u16, Option<String>)> =
        match string_value(raw.id.as_ref()) {
            Some(id_text) => match CanonicalRouteIdentity::parse_target_id(&id_text) {
                Ok(CanonicalRouteIdentity::DirectVnc { host, port }) => {
                    Some((host, port, None))
                }
                Ok(CanonicalRouteIdentity::SshTunnelVnc {
                    ssh_host,
                    vnc_host,
                    vnc_port,
                }) => Some((vnc_host, vnc_port, Some(ssh_host))),
                Ok(CanonicalRouteIdentity::PveVncProxy { .. }) | Err(_) => None,
            },
            None => None,
        };

    let host_field = match raw.host.as_ref() {
        None | Some(Value::Null) => None,
        Some(value) => {
            let text = value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "missing_vnc_host".to_owned())?;
            Some(validate_vnc_host(text).map_err(|_| "invalid_vnc_host".to_owned())?)
        }
    };

    let (host, port) = match (host_field, id_parsed) {
        (Some(host), Some((_id_host, id_port, _))) => (host, port_field.unwrap_or(id_port)),
        (Some(host), None) => (host, port_field.unwrap_or(5900)),
        (None, Some((id_host, id_port, _))) => (id_host, port_field.unwrap_or(id_port)),
        (None, None) => return Err("missing_vnc_host".to_owned()),
    };

    let explicit_ssh_host = match raw.ssh_host.as_ref() {
        None | Some(Value::Null) => None,
        Some(value) => {
            let Some(text) = value.as_str().map(str::trim) else {
                return Err("invalid_vnc_ssh_host".to_owned());
            };
            if text.is_empty() {
                None
            } else {
                Some(
                    validate_ssh_host_alias(text)
                        .map_err(|_| "invalid_vnc_ssh_host".to_owned())?,
                )
            }
        }
    };
    let id_ssh_host = match CanonicalRouteIdentity::parse_target_id(
        &string_value(raw.id.as_ref())
            .unwrap_or_default(),
    ) {
        Ok(CanonicalRouteIdentity::SshTunnelVnc { ssh_host, .. }) => Some(ssh_host),
        _ => None,
    };
    let ssh_host = explicit_ssh_host.or(id_ssh_host);

    let label = string_value(raw.label.as_ref());
    let desktop_name = string_value(raw.desktop_name.as_ref());
    let width = positive_u32_value(raw.width.as_ref());
    let height = positive_u32_value(raw.height.as_ref());
    let key = RemoteTargetKey::Vnc {
        host: host.clone(),
        port,
        ssh_host: ssh_host.clone(),
    };
    let target_id = key.canonical_id();
    Ok(MigratedTargetRecord {
        target_id,
        key,
        source: MigrationSourceKind::VncTargets,
        label,
        ssh_host,
        vmid: None,
        vm_name: None,
        host: Some(host),
        port: Some(port),
        desktop_name,
        width,
        height,
        pinned: false,
        connected_by_kiki: None,
        control_holder: ControlHolder::Free,
        control_reason: None,
        connection_phase: ConnectionPhase::Detached,
    })
}

fn v42_item_record_id(item: &V42DesktopItem, map_key: Option<&str>) -> Option<String> {
    match item {
        V42DesktopItem::Record(raw) => string_value(raw.computer_id.as_ref())
            .or_else(|| string_value(raw.computer_id_snake.as_ref()))
            .or_else(|| {
                map_key
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            }),
        V42DesktopItem::InvalidNotObject => Some(
            map_key
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "desktops".to_owned()),
        ),
    }
}

fn active_v42_holder(holder: Option<&Value>) -> ControlHolder {
    // Strict `lease-store.mjs:358-375`: only exact `holder === 'agent'` is Agent;
    // a missing or any other holder on an active lock is ALWAYS Human.
    if holder.and_then(Value::as_str) == Some("agent") {
        ControlHolder::Agent
    } else {
        ControlHolder::Human
    }
}

fn extract_desktop_control(
    entry: &V42DesktopRaw,
    desktop_takeovers: &[(String, TakeoverEntry)],
    computer_id: &str,
) -> (ControlHolder, Option<String>) {
    let desktop_key = format!("desktop:{computer_id}");
    if let Some((_, TakeoverEntry::Record(takeover))) = desktop_takeovers
        .iter()
        .find(|(key, _)| key == &desktop_key)
    {
        let active = takeover
            .active
            .as_ref()
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !active {
            return (ControlHolder::Free, None);
        }
        // Mirror `lease-store.mjs:358-375` exactly: only `holder === 'agent'` is
        // Agent; a missing holder (even with legacy `controlledBy: 'agent'`) is Human.
        let holder = active_v42_holder(takeover.holder.as_ref());
        let reason = takeover
            .reason
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned);
        return (holder, reason);
    }
    if let ControlField::Record(control) = &entry.control {
        let active = control
            .active
            .as_ref()
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if active {
            let holder = active_v42_holder(control.holder.as_ref());
            let reason = control
                .reason
                .as_ref()
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned);
            return (holder, reason);
        }
    }
    let active_flag = entry
        .takeover_active
        .as_ref()
        .or(entry.active.as_ref())
        .and_then(Value::as_bool);
    let explicit_holder = match entry.holder.as_ref().and_then(Value::as_str) {
        Some("agent") => Some(ControlHolder::Agent),
        Some("human") => Some(ControlHolder::Human),
        _ => None,
    };
    let reason = entry
        .control_reason
        .as_ref()
        .or(entry.reason.as_ref())
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned);
    match (explicit_holder, active_flag) {
        (Some(_), Some(false)) => (ControlHolder::Free, None),
        (Some(holder), _) => (holder, reason),
        // Active takeover without a recognized holder is still human (never Free).
        (None, Some(true)) => (ControlHolder::Human, reason),
        (None, _) => (ControlHolder::Free, None),
    }
}

fn parse_v42_desktop_record(
    raw: &V42DesktopRaw,
    map_key: Option<&str>,
    desktop_takeovers: &[(String, TakeoverEntry)],
) -> Result<MigratedTargetRecord, String> {
    let computer_id = string_value(raw.computer_id.as_ref())
        .or_else(|| string_value(raw.computer_id_snake.as_ref()))
        .or_else(|| {
            map_key
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .ok_or_else(|| "missing_computer_id".to_owned())?;
    let pinned = raw
        .pinned
        .as_ref()
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let connected_by_kiki = raw
        .connected_by_kiki
        .as_ref()
        .or(raw.connected_by_kiki_snake.as_ref())
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !pinned && !connected_by_kiki {
        return Err("not_managed_desktop".to_owned());
    }
    let width = positive_u32_value(raw.width.as_ref());
    let height = positive_u32_value(raw.height.as_ref());
    let label = string_value(raw.computer_name.as_ref())
        .or_else(|| string_value(raw.name.as_ref()))
        .or_else(|| string_value(raw.label.as_ref()));
    let (control_holder, control_reason) =
        extract_desktop_control(raw, desktop_takeovers, &computer_id);
    let key = RemoteTargetKey::V42Desktop {
        namespace: String::new(),
        computer_id: computer_id.clone(),
    };
    let target_id = key.canonical_id();
    Ok(MigratedTargetRecord {
        target_id,
        key,
        source: MigrationSourceKind::V42State,
        label,
        ssh_host: None,
        vmid: None,
        vm_name: None,
        host: None,
        port: None,
        desktop_name: None,
        width,
        height,
        pinned,
        connected_by_kiki: Some(connected_by_kiki),
        control_holder,
        control_reason,
        connection_phase: ConnectionPhase::Detached,
    })
}

// ---------------------------------------------------------------------------
// Stable lock resolution and attachment
// ---------------------------------------------------------------------------

struct StableLock {
    lock_key: String,
    holder: ControlHolder,
    reason: Option<String>,
    updated_at_ms: Option<u64>,
}

enum LockResolution {
    Exact(String),
    Ambiguous(Vec<String>),
    NotFound,
}

fn collect_vnc_candidates(short_id: &str, known_vnc_ids: &[String]) -> Vec<String> {
    let mut candidates: Vec<String> = Vec::new();
    for id in known_vnc_ids {
        let Ok(route) = CanonicalRouteIdentity::parse_target_id(id) else {
            continue;
        };
        if !matches!(
            route,
            CanonicalRouteIdentity::DirectVnc { .. }
                | CanonicalRouteIdentity::SshTunnelVnc { .. }
        ) {
            continue;
        }
        if route.short_id() == short_id && !candidates.iter().any(|existing| existing == id) {
            candidates.push(id.clone());
        }
    }
    candidates
}

fn resolve_stable_lock_target(
    lock_key: &str,
    known_vnc_ids: &[String],
    existing: &ExistingTargetCatalog,
    out: &MigrationDryRun,
) -> LockResolution {
    if let Some(short_parse) = lock_key.strip_prefix("vnc:") {
        if short_parse.contains("@ssh:") {
            // Already canonical tunneled key: require exact target match.
            let exists = existing.contains(lock_key)
                || out.added.iter().any(|record| record.target_id == lock_key)
                || out.merged.iter().any(|merge| merge.target_id == lock_key);
            return if exists {
                LockResolution::Exact(lock_key.to_owned())
            } else {
                LockResolution::NotFound
            };
        }
        // Legacy short key: find all known VNC targets sharing this short id.
        let Ok(parsed) = CanonicalRouteIdentity::parse_target_id(lock_key) else {
            return LockResolution::NotFound;
        };
        let short_id = parsed.short_id();
        let mut candidates = collect_vnc_candidates(&short_id, known_vnc_ids);
        for record in &out.added {
            if record.target_id.starts_with("vnc:")
                && record.target_id != lock_key
                && let Ok(route) = CanonicalRouteIdentity::parse_target_id(&record.target_id)
                && route.short_id() == short_id
                && !candidates.contains(&record.target_id)
            {
                candidates.push(record.target_id.clone());
            }
        }
        match candidates.len() {
            0 => LockResolution::NotFound,
            1 => LockResolution::Exact(
                candidates
                    .into_iter()
                    .next()
                    .unwrap_or_else(|| lock_key.to_owned()),
            ),
            _ => LockResolution::Ambiguous(candidates),
        }
    } else {
        let exists = existing.contains(lock_key)
            || out.added.iter().any(|record| record.target_id == lock_key)
            || out.merged.iter().any(|merge| merge.target_id == lock_key);
        if exists {
            LockResolution::Exact(lock_key.to_owned())
        } else {
            LockResolution::NotFound
        }
    }
}

fn attach_stable_locks(
    stable_locks: Vec<StableLock>,
    known_vnc_ids: &[String],
    existing: &ExistingTargetCatalog,
    out: &mut MigrationDryRun,
) {
    for lock in stable_locks {
        let resolved_target_id = match resolve_stable_lock_target(
            &lock.lock_key,
            known_vnc_ids,
            existing,
            out,
        ) {
            LockResolution::Exact(target_id) => target_id,
            LockResolution::Ambiguous(candidates) => {
                // Ambiguous legacy route: preserve as a pending human lock for
                // verification — NEVER turn it into `Free` or guess a route.
                out.pending_verification_locks.push(PendingVerificationLock {
                    source: MigrationSourceKind::UuRuntimeState,
                    lock_key: lock.lock_key,
                    holder: lock.holder,
                    reason: lock.reason,
                    updated_at_ms: lock.updated_at_ms,
                    requires_instance_verification: true,
                    candidate_targets: candidates,
                });
                continue;
            }
            LockResolution::NotFound => {
                out.skipped.push(skipped(
                    MigrationSourceKind::UuRuntimeState,
                    lock.lock_key.clone(),
                    "lock_target_not_found",
                ));
                continue;
            }
        };
        if let Some(record) = out
            .added
            .iter_mut()
            .find(|record| record.target_id == resolved_target_id)
        {
            if record.control_holder == ControlHolder::Free
                || record.control_holder == lock.holder
            {
                record.control_holder = lock.holder;
                if lock.reason.is_some() {
                    record.control_reason = lock.reason;
                }
            } else {
                out.conflicts.push(MigrationConflict {
                    source: MigrationSourceKind::UuRuntimeState,
                    target_id: resolved_target_id,
                    field: "controlHolder".to_owned(),
                    existing_value: holder_label(record.control_holder).to_owned(),
                    incoming_value: holder_label(lock.holder).to_owned(),
                    kept_existing: true,
                });
            }
            continue;
        }
        if let Some(existing_target) = existing.get(&resolved_target_id) {
            let mut reconciler =
                FieldReconciler::new(MigrationSourceKind::UuRuntimeState, &resolved_target_id);
            if lock.holder != ControlHolder::Free {
                reconciler.claim_str(
                    "controlHolder",
                    existing_target.control_holder.map(holder_label),
                    Some(holder_label(lock.holder)),
                );
            }
            reconciler.claim_str(
                "controlReason",
                existing_target.control_reason.as_deref(),
                lock.reason.as_deref(),
            );
            let outcome = reconciler.finish();
            if outcome.filled_fields.is_empty() && outcome.conflicts.is_empty() {
                out.skipped.push(skipped(
                    MigrationSourceKind::UuRuntimeState,
                    resolved_target_id,
                    "lock_already_present",
                ));
            } else if let Some(merge) = out
                .merged
                .iter_mut()
                .find(|merge| merge.target_id == resolved_target_id)
            {
                for field in outcome.filled_fields {
                    if !merge.filled_fields.contains(&field) {
                        merge.filled_fields.push(field);
                    }
                }
                for field in outcome.preserved_fields {
                    if !merge.preserved_fields.contains(&field) {
                        merge.preserved_fields.push(field);
                    }
                }
                merge.field_patches.extend(outcome.field_patches);
                merge.conflict_count += outcome.conflicts.len();
                out.conflicts.extend(outcome.conflicts);
            } else {
                let conflict_count = outcome.conflicts.len();
                out.merged.push(MigratedMergeRecord {
                    target_id: resolved_target_id,
                    source: MigrationSourceKind::UuRuntimeState,
                    filled_fields: outcome.filled_fields,
                    preserved_fields: outcome.preserved_fields,
                    conflict_count,
                    field_patches: outcome.field_patches,
                });
                out.conflicts.extend(outcome.conflicts);
            }
            continue;
        }
        out.skipped.push(skipped(
            MigrationSourceKind::UuRuntimeState,
            resolved_target_id,
            "lock_target_not_found",
        ));
    }
}
