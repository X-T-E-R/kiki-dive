//! Skydive `session.tools` RTC wire validation, negotiation, live revocation,
//! `call_id` deduplication, escaped UTF-8 result fitting (with structured list
//! item truncation), `input.accepted` correlation, and thin [`SkydiveToolExecutor`]
//! + [`ToolRouter`] runtime port.
//!
//! Schema projection itself belongs strictly to B1's `FrozenToolView::project_for_skydive`
//! (wired in D-wave). This module accepts already-projected flat Skydive wire tool
//! declarations paired 1:1 with their backing executors — never fabricating
//! declarations for unbacked tools or duplicating canonical schema projection.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::protocol::{
    CommandKind, DEFAULT_TOOL_RESULT_BYTES, ProtocolError, ToolResultStatus,
    build_tool_result_with_budget, new_uuid_event_id,
};
use super::session::SessionFuture;

/// Additional native command aliases that must never be registered as custom
/// Skydive function tools.
const EXTRA_NATIVE_RESERVED_NAMES: &[&str] = &[
    "type",
    "type_text",
    "key",
    "key_down",
    "key_up",
    "mouse_move",
    "mouse_click",
    "mouse_down",
    "mouse_up",
    "mouse_drag",
    "mouse_scroll",
    "left_click",
    "triple_click",
    "screenshot",
    "draw",
];

/// Returns `true` when `name` collides with a native Skydive keyboard, mouse,
/// control, or drawing command that already travels over `computer.commands`.
#[must_use]
pub fn is_native_reserved_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("computer.")
        || lower.starts_with("mouse.")
        || lower.starts_with("keyboard.")
        || lower.starts_with("annotations.")
        || lower.starts_with("canvas.")
    {
        return true;
    }
    if CommandKind::parse(trimmed).is_some() || CommandKind::parse(&lower).is_some() {
        return true;
    }
    EXTRA_NATIVE_RESERVED_NAMES.contains(&lower.as_str())
}

/// Validates an already-projected flat Skydive wire tool object
/// (`{ "type": "function", "name": "...", "description": "...", "parameters": {...} }`)
/// and returns its exact wire name.
pub fn validate_projected_wire_tool(tool: &Value) -> Result<String, String> {
    let Some(obj) = tool.as_object() else {
        return Err("Skydive wire tool declaration must be a JSON object.".to_owned());
    };
    if obj.get("type").and_then(Value::as_str) != Some("function") {
        return Err("Skydive wire tool declaration must set type=\"function\".".to_owned());
    }
    let Some(name) = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.trim().is_empty())
    else {
        return Err("Skydive wire tool declaration is missing a non-empty name.".to_owned());
    };
    if is_native_reserved_tool_name(name) {
        return Err(format!(
            "Tool {name:?} collides with a native Skydive command."
        ));
    }
    if !obj
        .get("description")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(format!(
            "Skydive wire tool {name:?} is missing a non-empty description."
        ));
    }
    let Some(params) = obj.get("parameters").and_then(Value::as_object) else {
        return Err(format!(
            "Skydive wire tool {name:?} must include an object parameters schema."
        ));
    };
    if params
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|ty| ty != "object")
    {
        return Err(format!(
            "Skydive wire tool {name:?} root parameters type must be \"object\"."
        ));
    }
    for key in params.keys() {
        if !matches!(key.as_str(), "type" | "properties" | "required") {
            return Err(format!(
                "Skydive wire tool {name:?} root parameters contains unsupported field {key:?}."
            ));
        }
    }
    Ok(name.to_owned())
}

/// Intersection of client-requested `session.tools` and server-confirmed
/// `session.created.session.tools`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedToolSet {
    pub requested: Vec<String>,
    pub confirmed: Vec<String>,
    /// `requested ∩ confirmed`, excluding duplicates, native-reserved names, and revoked tools.
    pub active: Vec<String>,
    /// Requested tools absent from `session.created.session.tools` or rejected due to duplicates.
    pub unconfirmed: Vec<String>,
    /// Tool names echoed by the server that the client never requested (never authorized).
    pub unexpected_server_tools: Vec<String>,
    /// Tool names echoed more than once by the server (strictly excluded from `active`).
    #[serde(default)]
    pub duplicate_server_tools: Vec<String>,
}

impl NegotiatedToolSet {
    /// Reconciles requested tool names against server-confirmed tool names.
    ///
    /// Security invariants (`B3-F6`):
    /// - Any tool name appearing more than once in `requested` or `confirmed` is
    ///   rejected rather than silently deduplicated into a valid authorization.
    /// - Native-reserved command names are never authorized.
    /// - Unexpected server-echoed names are never authorized.
    #[must_use]
    pub fn reconcile(requested: &[String], confirmed: &[String]) -> Self {
        let mut req_counts: HashMap<&str, usize> = HashMap::new();
        for name in requested {
            if !name.is_empty() && !name.trim().is_empty() {
                *req_counts.entry(name.as_str()).or_insert(0) += 1;
            }
        }
        let mut req_unique = Vec::new();
        let mut req_set = HashSet::new();
        for name in requested {
            if !name.is_empty()
                && !is_native_reserved_tool_name(name)
                && req_counts.get(name.as_str()).copied().unwrap_or(0) == 1
                && req_set.insert(name.clone())
            {
                req_unique.push(name.clone());
            }
        }

        let mut conf_counts: HashMap<&str, usize> = HashMap::new();
        for name in confirmed {
            if !name.is_empty() && !name.trim().is_empty() {
                *conf_counts.entry(name.as_str()).or_insert(0) += 1;
            }
        }
        let mut conf_unique = Vec::new();
        let mut conf_seen = HashSet::new();
        let mut duplicate_server_tools = Vec::new();
        let mut dup_set = HashSet::new();
        for name in confirmed {
            if name.is_empty() || name.trim().is_empty() {
                continue;
            }
            if conf_counts.get(name.as_str()).copied().unwrap_or(0) > 1 {
                if dup_set.insert(name.clone()) {
                    duplicate_server_tools.push(name.clone());
                }
            } else if conf_seen.insert(name.clone()) {
                conf_unique.push(name.clone());
            }
        }

        let mut active = Vec::new();
        let mut unconfirmed = Vec::new();
        for name in &req_unique {
            if conf_seen.contains(name) && !dup_set.contains(name) {
                active.push(name.clone());
            } else {
                unconfirmed.push(name.clone());
            }
        }

        let mut unexpected_server_tools = Vec::new();
        for name in &conf_unique {
            if !req_set.contains(name) {
                unexpected_server_tools.push(name.clone());
            }
        }

        Self {
            requested: req_unique,
            confirmed: conf_unique,
            active,
            unconfirmed,
            unexpected_server_tools,
            duplicate_server_tools,
        }
    }

    /// True only when `name` was uniquely requested, uniquely confirmed, and not revoked.
    #[must_use]
    pub fn is_active(&self, name: &str) -> bool {
        self.active.iter().any(|item| item == name)
    }

    /// Immediately revokes authorization for `name`.
    pub fn revoke(&mut self, name: &str) -> bool {
        let before = self.active.len();
        self.active.retain(|item| item != name);
        self.active.len() != before
    }

    /// Revokes all active tool authorizations.
    pub fn revoke_all(&mut self) {
        self.active.clear();
    }
}

/// Live shared authorization handle observed by both ingress admission and
/// pre-execution re-checks so mid-session revocations take effect immediately.
#[derive(Clone, Debug)]
pub struct SharedToolAuthorization {
    inner: Arc<RwLock<SharedToolAuthInner>>,
}

#[derive(Clone, Debug)]
struct SharedToolAuthInner {
    negotiated: NegotiatedToolSet,
    enforce_negotiated: bool,
    revoked: HashSet<String>,
    all_revoked: bool,
}

impl SharedToolAuthorization {
    #[must_use]
    pub fn new(negotiated: NegotiatedToolSet) -> Self {
        let enforce = !negotiated.requested.is_empty()
            || !negotiated.confirmed.is_empty()
            || !negotiated.duplicate_server_tools.is_empty();
        Self {
            inner: Arc::new(RwLock::new(SharedToolAuthInner {
                negotiated,
                enforce_negotiated: enforce,
                revoked: HashSet::new(),
                all_revoked: false,
            })),
        }
    }

    /// Always enforces the negotiated set even when active is empty (fail-closed).
    #[must_use]
    pub fn strict(negotiated: NegotiatedToolSet) -> Self {
        Self {
            inner: Arc::new(RwLock::new(SharedToolAuthInner {
                negotiated,
                enforce_negotiated: true,
                revoked: HashSet::new(),
                all_revoked: false,
            })),
        }
    }

    /// Binds a freshly reconciled `session.created` negotiation set into this
    /// live authorization handle while preserving any prior revocations.
    ///
    /// When no explicit tool allowlist was negotiated (`requested`, `confirmed`,
    /// and `duplicate_server_tools` are all empty), keeps non-enforcing default
    /// mode so registered non-reserved tools are not blanket-rejected while
    /// explicit `revoke_tool` / `revoke_all` blocks remain strictly enforced.
    pub fn bind_negotiated(&self, mut negotiated: NegotiatedToolSet) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.all_revoked {
            negotiated.revoke_all();
        } else {
            for name in &guard.revoked {
                negotiated.revoke(name);
            }
        }
        let has_explicit_negotiation = !negotiated.requested.is_empty()
            || !negotiated.confirmed.is_empty()
            || !negotiated.duplicate_server_tools.is_empty();
        guard.negotiated = negotiated;
        guard.enforce_negotiated = has_explicit_negotiation;
    }

    #[must_use]
    pub fn is_authorized(&self, name: &str) -> bool {
        if is_native_reserved_tool_name(name) {
            return false;
        }
        let guard = self
            .inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.all_revoked || guard.revoked.contains(name) {
            return false;
        }
        if !guard.enforce_negotiated {
            return true;
        }
        guard.negotiated.is_active(name)
    }

    /// Immediately revokes `name` for all subsequent admissions and in-flight
    /// pre-execution checks sharing this handle.
    pub fn revoke_tool(&self, name: &str) -> bool {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let newly_revoked = guard.revoked.insert(name.to_owned());
        let removed_active = guard.negotiated.revoke(name);
        removed_active || newly_revoked
    }

    /// Immediately revokes every tool in the live session.
    pub fn revoke_all(&self) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.enforce_negotiated = true;
        guard.all_revoked = true;
        guard.negotiated.revoke_all();
    }

    #[must_use]
    pub fn snapshot(&self) -> NegotiatedToolSet {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .negotiated
            .clone()
    }
}

/// Parsed inbound Skydive `tool.call` handed to [`SkydiveToolExecutor`].
#[derive(Clone, Debug, PartialEq)]
pub struct SkydiveToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
    pub input_video_capture_ntp_ms: Option<i64>,
}

/// Serialized execution outcome returned by [`SkydiveToolExecutor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkydiveToolExecOutcome {
    Succeeded {
        /// Serialized JSON/text string to place in `tool.result.submit.output`.
        output: String,
        /// Whether `output` may be structurally truncated with metadata if the
        /// serialized event exceeds the tool-result budget.
        truncatable: bool,
    },
    Failed {
        code: String,
        message: String,
        /// Distinguishes whether side effects may already have happened.
        executed: bool,
    },
}

impl SkydiveToolExecOutcome {
    #[must_use]
    pub fn succeeded_json(value: &Value, truncatable: bool) -> Self {
        Self::Succeeded {
            output: serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned()),
            truncatable,
        }
    }

    #[must_use]
    pub fn succeeded_text(output: impl Into<String>, truncatable: bool) -> Self {
        Self::Succeeded {
            output: output.into(),
            truncatable,
        }
    }

    #[must_use]
    pub fn failed(code: impl Into<String>, message: impl Into<String>, executed: bool) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
            executed,
        }
    }
}

/// Thin async tool execution port injected into Skydive sessions.
///
/// Each executor owns BOTH its already-projected flat Skydive wire declarations
/// ([`Self::wire_tools`]) and its execution handler so unbacked declarations can
/// never enter P1 bootstrap. B1's `FrozenToolView` plugs straight in here in D-wave.
pub trait SkydiveToolExecutor: Send + Sync {
    /// Already-projected flat Skydive `session.tools` declarations actually backed
    /// by this executor. Returns empty when no tools are bound.
    fn wire_tools(&self) -> Vec<Value> {
        Vec::new()
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome>;
}

/// Thin 1:1 router combining one or more [`SkydiveToolExecutor`] instances.
///
/// Unlike a parallel declaration-array + fallback registry, `ToolRouter` derives
/// `wire_tools()` exclusively from bound executors' `wire_tools()`, guarantees
/// unique non-reserved tool names, and never carries an unbacked fallback.
#[derive(Default)]
pub struct ToolRouter {
    wire_tools: BTreeMap<String, Value>,
    handlers: HashMap<String, Arc<dyn SkydiveToolExecutor>>,
}

impl ToolRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers every already-projected flat tool exposed by `executor`.
    /// Rejects duplicate names, malformed wire declarations, and native-reserved names.
    pub fn register_executor(
        &mut self,
        executor: Arc<dyn SkydiveToolExecutor>,
    ) -> Result<(), String> {
        let declared = executor.wire_tools();
        let mut staged = Vec::with_capacity(declared.len());
        let mut local_seen = HashSet::with_capacity(declared.len());
        for tool in declared {
            let name = validate_projected_wire_tool(&tool)?;
            if !local_seen.insert(name.clone()) || self.handlers.contains_key(&name) {
                return Err(format!("Duplicate Skydive tool registration for {name:?}."));
            }
            staged.push((name, tool));
        }
        for (name, tool) in staged {
            self.wire_tools.insert(name.clone(), tool);
            self.handlers.insert(name, Arc::clone(&executor));
        }
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        self.tool_names_for_profile(crate::tool_catalog::SkydiveToolProfile::DesktopDefault)
    }

    #[must_use]
    pub fn tool_names_for_profile(
        &self,
        profile: crate::tool_catalog::SkydiveToolProfile,
    ) -> Vec<String> {
        let mut names: Vec<String> = self.wire_tools.keys().cloned().collect();
        names.sort_by(|a, b| {
            crate::tool_catalog::skydive_tool_priority_for_profile(a, profile)
                .cmp(&crate::tool_catalog::skydive_tool_priority_for_profile(b, profile))
        });
        names
    }

    /// Trims registered tools to at most `max_tools` in deterministic
    /// [`crate::tool_catalog::skydive_tool_priority`] order, removing excess
    /// entries from both `wire_tools` and `handlers` to preserve 1:1 backing.
    /// Returns the trimmed tool names in priority order.
    pub fn apply_wire_budget(&mut self, max_tools: usize) -> Vec<String> {
        self.apply_wire_budget_with_profile(
            max_tools,
            crate::tool_catalog::SkydiveToolProfile::DesktopDefault,
        )
    }

    /// Scene-aware variant of [`Self::apply_wire_budget`] using the same
    /// [`crate::tool_catalog::SkydiveToolProfile`] as initial catalog projection.
    pub fn apply_wire_budget_with_profile(
        &mut self,
        max_tools: usize,
        profile: crate::tool_catalog::SkydiveToolProfile,
    ) -> Vec<String> {
        let ordered = self.tool_names_for_profile(profile);
        if ordered.len() <= max_tools {
            return Vec::new();
        }
        let mut trimmed = Vec::with_capacity(ordered.len() - max_tools);
        for name in ordered.into_iter().skip(max_tools) {
            self.wire_tools.remove(&name);
            self.handlers.remove(&name);
            trimmed.push(name);
        }
        trimmed
    }
}

impl SkydiveToolExecutor for ToolRouter {
    fn wire_tools(&self) -> Vec<Value> {
        self.tool_names()
            .into_iter()
            .filter_map(|name| self.wire_tools.get(&name).cloned())
            .collect()
    }

    fn execute_tool<'a>(
        &'a self,
        call: SkydiveToolCallRequest,
    ) -> SessionFuture<'a, SkydiveToolExecOutcome> {
        if let Some(handler) = self.handlers.get(&call.name).cloned() {
            Box::pin(async move { handler.execute_tool(call).await })
        } else {
            let name = call.name;
            Box::pin(async move {
                SkydiveToolExecOutcome::failed(
                    "tool_not_registered",
                    format!("No Skydive tool executor is registered for {name:?}."),
                    false,
                )
            })
        }
    }
}

/// Parses inbound `tool.call.arguments` strictly: accepts a JSON object or a
/// single JSON-encoded string that decodes to a JSON object; rejects null,
/// arrays, scalars, and double-encoded JSON strings.
pub fn parse_tool_call_arguments(raw: Option<&Value>) -> Result<Value, String> {
    match raw {
        None => Ok(Value::Object(Map::new())),
        Some(Value::Object(map)) => Ok(Value::Object(map.clone())),
        Some(Value::String(encoded)) => {
            let decoded: Value = serde_json::from_str(encoded)
                .map_err(|err| format!("tool.call arguments JSON string is invalid: {err}"))?;
            match decoded {
                Value::Object(map) => Ok(Value::Object(map)),
                Value::String(_) => Err(
                    "tool.call arguments must not be double-encoded as a JSON string.".to_owned(),
                ),
                _ => Err("tool.call arguments must decode to a JSON object.".to_owned()),
            }
        }
        Some(_) => Err("tool.call arguments must be a JSON object.".to_owned()),
    }
}

/// Canonicalizes a JSON value with sorted object keys so argument equality
/// checks for duplicate `call_id` detection are order-independent.
#[must_use]
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Outbound `tool.result.submit` frame within the computer-profile wire budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FittedToolResultFrame {
    pub event_id: String,
    pub call_id: String,
    pub status: ToolResultStatus,
    pub frame: String,
    pub truncated: bool,
    pub original_output_bytes: usize,
}

/// Worst-case minimal terminal error payload used by BOTH [`call_id_fits_minimal_result`]
/// and fallback serialization so EVERY admitted `call_id` is mathematically guaranteed
/// to fit a terminal `tool.result.submit` frame (`B3-F7`).
const WORST_CASE_MINIMAL_ERROR_OUTPUT: &str =
    r#"{"code":"native_command_not_tool","executed":false,"truncated":true}"#;

/// Checks whether a worst-case minimal terminal error frame for `call_id` fits in
/// the wire budget with a full 36-byte UUIDv4 `event_id`.
#[must_use]
pub fn call_id_fits_minimal_result(call_id: &str) -> bool {
    call_id_fits_budget(DEFAULT_TOOL_RESULT_BYTES, call_id)
}

fn call_id_fits_budget(budget: usize, call_id: &str) -> bool {
    if call_id.is_empty() || call_id.trim().is_empty() {
        return false;
    }
    let probe_id = "00000000-0000-4000-8000-000000000000";
    build_tool_result_with_budget(
        budget,
        probe_id,
        call_id,
        ToolResultStatus::Failed,
        WORST_CASE_MINIMAL_ERROR_OUTPUT,
    )
    .is_ok()
}

/// Attempts item-level structured truncation for JSON outputs containing a list
/// (either a top-level JSON array or an object whose largest array field holds
/// structured items such as `windows` or `displays`). Never emits cut JSON fragments.
fn try_truncate_structured_json(
    budget: usize,
    event_id: &str,
    call_id: &str,
    output: &str,
) -> Result<Option<String>, ProtocolError> {
    let Ok(parsed) = serde_json::from_str::<Value>(output) else {
        return Ok(None);
    };
    match parsed {
        Value::Array(items) => {
            let total = items.len();
            let mut lo = 0usize;
            let mut hi = total;
            let mut best: Option<String> = None;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let candidate = json!({
                    "items": &items[..mid],
                    "truncated": true,
                    "total_items": total,
                    "returned_items": mid,
                })
                .to_string();
                match build_tool_result_with_budget(
                    budget,
                    event_id,
                    call_id,
                    ToolResultStatus::Succeeded,
                    &candidate,
                ) {
                    Ok(frame) => {
                        best = Some(frame);
                        lo = mid.saturating_add(1);
                    }
                    Err(ProtocolError::EventTooLarge { .. }) => {
                        if mid == 0 {
                            break;
                        }
                        hi = mid - 1;
                    }
                    Err(other) => return Err(other),
                }
            }
            Ok(best)
        }
        Value::Object(map) => {
            // Find the largest array field in the structured object to trim by whole items.
            let target_key = map
                .iter()
                .filter_map(|(k, v)| v.as_array().map(|a| (k.clone(), a.len())))
                .max_by_key(|(_, len)| *len)
                .map(|(k, _)| k);
            let Some(list_key) = target_key else {
                return Ok(None);
            };
            let Some(items) = map.get(&list_key).and_then(Value::as_array) else {
                return Ok(None);
            };
            let total = items.len();
            let mut lo = 0usize;
            let mut hi = total;
            let mut best: Option<String> = None;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let mut trimmed = map.clone();
                trimmed.insert(list_key.clone(), Value::Array(items[..mid].to_vec()));
                if trimmed.contains_key("count") {
                    trimmed.insert("count".to_owned(), Value::from(mid));
                }
                trimmed.insert("truncated".to_owned(), Value::Bool(true));
                trimmed.insert("total_items".to_owned(), Value::from(total));
                trimmed.insert("returned_items".to_owned(), Value::from(mid));
                let candidate = Value::Object(trimmed).to_string();
                match build_tool_result_with_budget(
                    budget,
                    event_id,
                    call_id,
                    ToolResultStatus::Succeeded,
                    &candidate,
                ) {
                    Ok(frame) => {
                        best = Some(frame);
                        lo = mid.saturating_add(1);
                    }
                    Err(ProtocolError::EventTooLarge { .. }) => {
                        if mid == 0 {
                            break;
                        }
                        hi = mid - 1;
                    }
                    Err(other) => return Err(other),
                }
            }
            Ok(best)
        }
        _ => Ok(None),
    }
}

/// Builds the guaranteed-fitting minimal terminal error frame for `call_id`,
/// trying progressively shorter JSON error envelopes down to
/// `{"code":"result_too_large","executed":<bool>,"truncated":true}` (smaller than
/// [`WORST_CASE_MINIMAL_ERROR_OUTPUT`]).
fn build_minimal_terminal_error_frame(
    budget: usize,
    event_id: &str,
    call_id: &str,
    preferred_code: &str,
    executed: bool,
    original_bytes: usize,
) -> Result<FittedToolResultFrame, ProtocolError> {
    let candidates = [
        json!({
            "code": preferred_code,
            "executed": executed,
            "truncated": true,
            "original_bytes": original_bytes,
        })
        .to_string(),
        json!({
            "code": preferred_code,
            "executed": executed,
            "truncated": true,
        })
        .to_string(),
        json!({
            "code": "result_too_large",
            "executed": executed,
            "truncated": true,
        })
        .to_string(),
    ];
    let mut last_err = None;
    for candidate in &candidates {
        match build_tool_result_with_budget(
            budget,
            event_id,
            call_id,
            ToolResultStatus::Failed,
            candidate,
        ) {
            Ok(frame) => {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Failed,
                    frame,
                    truncated: true,
                    original_output_bytes: original_bytes,
                });
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or(ProtocolError::EventTooLarge { len: 0 }))
}

/// Serializes and fits a [`SkydiveToolExecOutcome`] into an outbound
/// `tool.result.submit` frame, counting the complete escaped UTF-8 wire JSON.
pub fn fit_tool_result_submit_frame(
    call_id: &str,
    outcome: &SkydiveToolExecOutcome,
) -> Result<FittedToolResultFrame, ProtocolError> {
    let event_id = new_uuid_event_id();
    fit_tool_result_submit_frame_with_id(&event_id, call_id, outcome)
}

/// Deterministic variant of [`fit_tool_result_submit_frame`] with an explicit
/// `event_id` (useful for exact wire-size boundary tests).
pub fn fit_tool_result_submit_frame_with_id(
    event_id: &str,
    call_id: &str,
    outcome: &SkydiveToolExecOutcome,
) -> Result<FittedToolResultFrame, ProtocolError> {
    fit_with_budget(DEFAULT_TOOL_RESULT_BYTES, event_id, call_id, outcome)
}

fn fit_with_budget(
    budget: usize,
    event_id: &str,
    call_id: &str,
    outcome: &SkydiveToolExecOutcome,
) -> Result<FittedToolResultFrame, ProtocolError> {
    match outcome {
        SkydiveToolExecOutcome::Succeeded {
            output,
            truncatable,
        } => {
            let original_bytes = output.len();
            if let Ok(frame) = build_tool_result_with_budget(
                budget,
                event_id,
                call_id,
                ToolResultStatus::Succeeded,
                output,
            ) {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Succeeded,
                    frame,
                    truncated: false,
                    original_output_bytes: original_bytes,
                });
            }

            if !*truncatable {
                let descriptive = json!({
                    "code": "result_too_large",
                    "message": "Tool output exceeds the Skydive result budget and cannot be split.",
                    "truncated": true,
                    "executed": true,
                    "original_bytes": original_bytes,
                })
                .to_string();
                if let Ok(frame) = build_tool_result_with_budget(
                    budget,
                    event_id,
                    call_id,
                    ToolResultStatus::Failed,
                    &descriptive,
                ) {
                    return Ok(FittedToolResultFrame {
                        event_id: event_id.to_owned(),
                        call_id: call_id.to_owned(),
                        status: ToolResultStatus::Failed,
                        frame,
                        truncated: true,
                        original_output_bytes: original_bytes,
                    });
                }
                return build_minimal_terminal_error_frame(
                    budget,
                    event_id,
                    call_id,
                    "result_too_large",
                    true,
                    original_bytes,
                );
            }

            // First try whole-item structured JSON truncation so structured list
            // responses stay valid JSON instead of sliced string fragments.
            if let Some(frame) = try_truncate_structured_json(budget, event_id, call_id, output)? {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Succeeded,
                    frame,
                    truncated: true,
                    original_output_bytes: original_bytes,
                });
            }

            // If the output was structured JSON without a reducible array (e.g. a
            // giant atomic JSON object), do NOT pretend a cut JSON string is valid
            // structured output; emit a clean `result_too_large` error frame.
            if serde_json::from_str::<Value>(output)
                .is_ok_and(|val| matches!(val, Value::Object(_) | Value::Array(_)))
            {
                return build_minimal_terminal_error_frame(
                    budget,
                    event_id,
                    call_id,
                    "result_too_large",
                    true,
                    original_bytes,
                );
            }

            // Plain text output: binary search over UTF-8 char boundaries for the
            // longest prefix whose wrapper + outer wire JSON fits the result budget.
            let boundaries: Vec<usize> = output
                .char_indices()
                .map(|(idx, _)| idx)
                .chain(std::iter::once(output.len()))
                .collect();
            let mut lo = 0usize;
            let mut hi = boundaries.len().saturating_sub(1);
            let mut best_frame: Option<String> = None;

            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let cut = boundaries[mid];
                let prefix = &output[..cut];
                let wrapped = json!({
                    "truncated": true,
                    "original_bytes": original_bytes,
                    "truncated_bytes": prefix.len(),
                    "output": prefix,
                })
                .to_string();
                match build_tool_result_with_budget(
                    budget,
                    event_id,
                    call_id,
                    ToolResultStatus::Succeeded,
                    &wrapped,
                ) {
                    Ok(frame) => {
                        best_frame = Some(frame);
                        lo = mid.saturating_add(1);
                    }
                    Err(ProtocolError::EventTooLarge { .. }) => {
                        if mid == 0 {
                            break;
                        }
                        hi = mid - 1;
                    }
                    Err(other) => return Err(other),
                }
            }

            if let Some(frame) = best_frame {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Succeeded,
                    frame,
                    truncated: true,
                    original_output_bytes: original_bytes,
                });
            }

            build_minimal_terminal_error_frame(
                budget,
                event_id,
                call_id,
                "result_too_large",
                true,
                original_bytes,
            )
        }
        SkydiveToolExecOutcome::Failed {
            code,
            message,
            executed,
        } => {
            let full_output = json!({
                "code": code,
                "message": message,
                "executed": executed,
            })
            .to_string();
            let original_bytes = full_output.len();
            if let Ok(frame) = build_tool_result_with_budget(
                budget,
                event_id,
                call_id,
                ToolResultStatus::Failed,
                &full_output,
            ) {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Failed,
                    frame,
                    truncated: false,
                    original_output_bytes: original_bytes,
                });
            }

            let boundaries: Vec<usize> = message
                .char_indices()
                .map(|(idx, _)| idx)
                .chain(std::iter::once(message.len()))
                .collect();
            let mut lo = 0usize;
            let mut hi = boundaries.len().saturating_sub(1);
            let mut best_frame: Option<String> = None;

            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let prefix = &message[..boundaries[mid]];
                let wrapped = json!({
                    "code": code,
                    "message": prefix,
                    "executed": executed,
                    "truncated": true,
                })
                .to_string();
                match build_tool_result_with_budget(
                    budget,
                    event_id,
                    call_id,
                    ToolResultStatus::Failed,
                    &wrapped,
                ) {
                    Ok(frame) => {
                        best_frame = Some(frame);
                        lo = mid.saturating_add(1);
                    }
                    Err(ProtocolError::EventTooLarge { .. }) => {
                        if mid == 0 {
                            break;
                        }
                        hi = mid - 1;
                    }
                    Err(other) => return Err(other),
                }
            }

            if let Some(frame) = best_frame {
                return Ok(FittedToolResultFrame {
                    event_id: event_id.to_owned(),
                    call_id: call_id.to_owned(),
                    status: ToolResultStatus::Failed,
                    frame,
                    truncated: true,
                    original_output_bytes: original_bytes,
                });
            }

            build_minimal_terminal_error_frame(
                budget,
                event_id,
                call_id,
                code,
                *executed,
                original_bytes,
            )
        }
    }
}

/// Decision produced by [`ToolCallTracker::admit`] for an inbound `tool.call`.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolCallAdmission {
    /// First time seeing this `call_id`; execute.
    Execute(SkydiveToolCallRequest),
    /// Duplicate `call_id` with identical arguments is still running; coalesce.
    CoalesceInFlight { call_id: String },
    /// Duplicate `call_id` with identical arguments already finished; replay decided frame.
    ReplayFrame(FittedToolResultFrame),
    /// Immediately send a failure result frame (conflict, unconfirmed tool, invalid args)
    /// without invoking any tool handler.
    RejectFrame(FittedToolResultFrame),
    /// Unassociable protocol error (missing or overlong `call_id` that cannot fit a result frame).
    ProtocolError(String),
}

/// Non-sensitive diagnostic summary of one tracked tool call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallReceiptSummary {
    pub call_id: String,
    pub name: String,
    pub status: String,
    pub event_id: Option<String>,
    pub acked: bool,
    pub delivery: Option<String>,
    pub truncated: bool,
    #[serde(default)]
    pub delivery_undetermined: bool,
}

#[derive(Clone, Debug)]
enum TrackedCallState {
    InFlight,
    Decided {
        frame: FittedToolResultFrame,
        acked: bool,
        delivery: Option<String>,
        delivery_undetermined: bool,
    },
}

#[derive(Clone, Debug)]
struct TrackedCallRecord {
    name: String,
    canonical_args: Value,
    state: TrackedCallState,
}

/// Session-scoped deduplication and `input.accepted` ACK correlation table.
#[derive(Clone, Debug)]
pub struct ToolCallTracker {
    auth: SharedToolAuthorization,
    pub(super) max_tool_result_bytes: usize,
    calls: HashMap<String, TrackedCallRecord>,
    event_to_call: HashMap<String, String>,
    accepted_acks: usize,
    ignored_acks: usize,
}

impl Default for ToolCallTracker {
    fn default() -> Self {
        Self::new(NegotiatedToolSet::default())
    }
}

impl ToolCallTracker {
    #[must_use]
    pub fn new(negotiated: NegotiatedToolSet) -> Self {
        Self::with_shared_auth(SharedToolAuthorization::new(negotiated))
    }

    /// Creates a tracker that strictly enforces the provided [`NegotiatedToolSet`]
    /// even when its active list is empty (fail-closed).
    #[must_use]
    pub fn strict(negotiated: NegotiatedToolSet) -> Self {
        Self::with_shared_auth(SharedToolAuthorization::strict(negotiated))
    }

    /// Creates a tracker backed by an externally shared [`SharedToolAuthorization`]
    /// handle so live revocations take effect immediately across the running session.
    #[must_use]
    pub fn with_shared_auth(auth: SharedToolAuthorization) -> Self {
        Self {
            auth,
            max_tool_result_bytes: DEFAULT_TOOL_RESULT_BYTES,
            calls: HashMap::new(),
            event_to_call: HashMap::new(),
            accepted_acks: 0,
            ignored_acks: 0,
        }
    }

    #[must_use]
    pub fn with_max_tool_result_bytes(mut self, bytes: usize) -> Self {
        self.max_tool_result_bytes = bytes;
        self
    }

    fn fit(
        &self,
        call_id: &str,
        outcome: &SkydiveToolExecOutcome,
    ) -> Result<FittedToolResultFrame, ProtocolError> {
        fit_with_budget(
            self.max_tool_result_bytes,
            &new_uuid_event_id(),
            call_id,
            outcome,
        )
    }

    #[must_use]
    pub fn authorization(&self) -> SharedToolAuthorization {
        self.auth.clone()
    }

    #[must_use]
    pub fn negotiated(&self) -> NegotiatedToolSet {
        self.auth.snapshot()
    }

    pub fn revoke_tool(&mut self, name: &str) -> bool {
        self.auth.revoke_tool(name)
    }

    /// Admits one inbound `tool.call`, enforcing `call_id` budget, duplicate
    /// preservation, argument parsing, live negotiated authorization, and dedup.
    pub fn admit(
        &mut self,
        call_id: Option<&str>,
        name: Option<&str>,
        raw_arguments: Option<&Value>,
        input_video_capture_ntp_ms: Option<i64>,
    ) -> ToolCallAdmission {
        let Some(call_id) = call_id.filter(|s| !s.is_empty() && !s.trim().is_empty()) else {
            return ToolCallAdmission::ProtocolError(
                "tool.call is missing a non-empty call_id.".to_owned(),
            );
        };
        if !call_id_fits_budget(self.max_tool_result_bytes, call_id) {
            return ToolCallAdmission::ProtocolError(format!(
                "tool.call call_id ({} bytes) exceeds maximum Skydive result envelope.",
                call_id.len()
            ));
        }

        // B3-F7: Check for an existing record BEFORE validating name/arguments so
        // a malformed duplicate (missing name or invalid args) NEVER overwrites the
        // original in-flight/decided record or its outbound `event_id` ACK mapping!
        if let Some(existing) = self.calls.get(call_id) {
            let Some(name) = name.filter(|s| !s.is_empty() && !s.trim().is_empty()) else {
                let conflict = SkydiveToolExecOutcome::failed(
                    "call_id_conflict",
                    format!(
                        "Duplicate call_id {call_id:?} arrived without a tool name (original call: {:?}).",
                        existing.name
                    ),
                    false,
                );
                return match self.fit(call_id, &conflict) {
                    Ok(frame) => ToolCallAdmission::RejectFrame(frame),
                    Err(err) => ToolCallAdmission::ProtocolError(err.to_string()),
                };
            };
            let parsed_args = match parse_tool_call_arguments(raw_arguments) {
                Ok(args) => args,
                Err(_) => {
                    let conflict = SkydiveToolExecOutcome::failed(
                        "call_id_conflict",
                        format!(
                            "Duplicate call_id {call_id:?} arrived with conflicting invalid arguments for {:?}.",
                            existing.name
                        ),
                        false,
                    );
                    return match self.fit(call_id, &conflict) {
                        Ok(frame) => ToolCallAdmission::RejectFrame(frame),
                        Err(err) => ToolCallAdmission::ProtocolError(err.to_string()),
                    };
                }
            };
            let canonical = canonicalize_json(&parsed_args);
            if existing.name == name && existing.canonical_args == canonical {
                return match &existing.state {
                    TrackedCallState::InFlight => ToolCallAdmission::CoalesceInFlight {
                        call_id: call_id.to_owned(),
                    },
                    TrackedCallState::Decided { frame, .. } => {
                        ToolCallAdmission::ReplayFrame(frame.clone())
                    }
                };
            }
            let conflict = SkydiveToolExecOutcome::failed(
                "call_id_conflict",
                format!(
                    "Duplicate call_id {call_id:?} received with different name or arguments."
                ),
                false,
            );
            return match self.fit(call_id, &conflict) {
                Ok(frame) => ToolCallAdmission::RejectFrame(frame),
                Err(err) => ToolCallAdmission::ProtocolError(err.to_string()),
            };
        }

        let Some(name) = name.filter(|s| !s.is_empty() && !s.trim().is_empty()) else {
            return self.make_immediate_reject(
                call_id,
                "<missing>",
                Value::Null,
                "invalid_tool_call",
                "tool.call is missing a non-empty tool name.",
            );
        };

        let parsed_args = match parse_tool_call_arguments(raw_arguments) {
            Ok(args) => args,
            Err(reason) => {
                return self.make_immediate_reject(
                    call_id,
                    name,
                    Value::Null,
                    "invalid_arguments",
                    &reason,
                );
            }
        };
        let canonical = canonicalize_json(&parsed_args);

        if is_native_reserved_tool_name(name) {
            return self.make_immediate_reject(
                call_id,
                name,
                canonical,
                "native_command_not_tool",
                &format!(
                    "Tool {name:?} is a native Skydive command and cannot be invoked via tool.call."
                ),
            );
        }

        if !self.auth.is_authorized(name) {
            return self.make_immediate_reject(
                call_id,
                name,
                canonical,
                "tool_not_authorized",
                &format!(
                    "Tool {name:?} is not in the active negotiated session.tools set."
                ),
            );
        }

        self.calls.insert(
            call_id.to_owned(),
            TrackedCallRecord {
                name: name.to_owned(),
                canonical_args: canonical,
                state: TrackedCallState::InFlight,
            },
        );
        ToolCallAdmission::Execute(SkydiveToolCallRequest {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            arguments: parsed_args,
            input_video_capture_ntp_ms,
        })
    }

    fn make_immediate_reject(
        &mut self,
        call_id: &str,
        name: &str,
        canonical_args: Value,
        code: &str,
        message: &str,
    ) -> ToolCallAdmission {
        let outcome = SkydiveToolExecOutcome::failed(code, message, false);
        match self.fit(call_id, &outcome) {
            Ok(frame) => {
                if !self.calls.contains_key(call_id) {
                    self.event_to_call
                        .insert(frame.event_id.clone(), call_id.to_owned());
                    self.calls.insert(
                        call_id.to_owned(),
                        TrackedCallRecord {
                            name: name.to_owned(),
                            canonical_args,
                            state: TrackedCallState::Decided {
                                frame: frame.clone(),
                                acked: false,
                                delivery: None,
                                delivery_undetermined: false,
                            },
                        },
                    );
                }
                ToolCallAdmission::RejectFrame(frame)
            }
            Err(err) => ToolCallAdmission::ProtocolError(err.to_string()),
        }
    }

    /// Records the decided outbound frame for an in-flight `call_id` BEFORE
    /// writing it to the DataChannel so an early `input.accepted` can correlate.
    pub fn record_decided(
        &mut self,
        call_id: &str,
        outcome: &SkydiveToolExecOutcome,
    ) -> Result<FittedToolResultFrame, ProtocolError> {
        let fitted = self.fit(call_id, outcome)?;
        self.record_fitted(fitted.clone());
        Ok(fitted)
    }

    /// Registers an already-fitted outbound frame in the tracker table.
    pub fn record_fitted(&mut self, fitted: FittedToolResultFrame) {
        self.event_to_call
            .insert(fitted.event_id.clone(), fitted.call_id.clone());
        if let Some(entry) = self.calls.get_mut(&fitted.call_id) {
            entry.state = TrackedCallState::Decided {
                frame: fitted,
                acked: false,
                delivery: None,
                delivery_undetermined: false,
            };
        }
    }

    /// A rejected successful result is replaced once, never re-executed. Keep
    /// the call id, rotate the event id, and ignore late errors for stale frames.
    pub(super) fn recover_rejected_result(
        &mut self,
        client_event_id: &str,
    ) -> Result<Option<FittedToolResultFrame>, ProtocolError> {
        let Some(call_id) = self.event_to_call.get(client_event_id) else {
            return Ok(None);
        };
        let Some(TrackedCallState::Decided {
            frame, acked: false, ..
        }) = self.calls.get(call_id).map(|record| &record.state)
        else {
            return Ok(None);
        };
        if frame.event_id != client_event_id {
            return Ok(None);
        }
        if frame.status == ToolResultStatus::Failed {
            return Err(ProtocolError::InvalidProtocol(
                "Skydive rejected the terminal tool error".into(),
            ));
        }
        let replacement = build_minimal_terminal_error_frame(
            self.max_tool_result_bytes,
            &new_uuid_event_id(),
            call_id,
            "result_rejected",
            true,
            frame.original_output_bytes,
        )?;
        self.event_to_call.remove(client_event_id);
        self.record_fitted(replacement.clone());
        Ok(Some(replacement))
    }

    /// Marks a decided call's outbound transport write as failed/undetermined so
    /// no orphaned in-flight or false-delivered state remains (`B3-F7`).
    pub fn mark_send_failed(&mut self, call_id: &str) {
        if let Some(entry) = self.calls.get_mut(call_id) {
            if let TrackedCallState::Decided {
                delivery_undetermined,
                ..
            } = &mut entry.state
            {
                *delivery_undetermined = true;
            }
        }
    }

    /// Correlates an inbound `input.accepted` event by `client_event_id`.
    /// Unknown or duplicate ACKs are ignored without mutating decided state.
    pub fn acknowledge_client_event(
        &mut self,
        client_event_id: &str,
        delivery: Option<&str>,
    ) -> Option<String> {
        let Some(call_id) = self.event_to_call.get(client_event_id).cloned() else {
            self.ignored_acks = self.ignored_acks.saturating_add(1);
            return None;
        };
        let Some(entry) = self.calls.get_mut(&call_id) else {
            self.ignored_acks = self.ignored_acks.saturating_add(1);
            return None;
        };
        match &mut entry.state {
            TrackedCallState::Decided {
                frame,
                acked,
                delivery: stored_delivery,
                ..
            } if frame.event_id == client_event_id && !*acked => {
                *acked = true;
                *stored_delivery = delivery.map(str::to_owned);
                self.accepted_acks = self.accepted_acks.saturating_add(1);
                Some(call_id)
            }
            _ => {
                self.ignored_acks = self.ignored_acks.saturating_add(1);
                None
            }
        }
    }

    #[must_use]
    pub fn is_acked(&self, call_id: &str) -> bool {
        self.calls.get(call_id).is_some_and(|rec| {
            matches!(rec.state, TrackedCallState::Decided { acked: true, .. })
        })
    }

    #[must_use]
    pub fn is_delivery_undetermined(&self, call_id: &str) -> bool {
        self.calls.get(call_id).is_some_and(|rec| {
            matches!(
                rec.state,
                TrackedCallState::Decided {
                    delivery_undetermined: true,
                    ..
                }
            )
        })
    }

    #[must_use]
    pub fn accepted_ack_count(&self) -> usize {
        self.accepted_acks
    }

    #[must_use]
    pub fn ignored_ack_count(&self) -> usize {
        self.ignored_acks
    }

    /// Returns a redacted summary of all tracked tool calls (no arguments or raw outputs).
    #[must_use]
    pub fn summaries(&self) -> Vec<ToolCallReceiptSummary> {
        let mut out: Vec<ToolCallReceiptSummary> = self
            .calls
            .iter()
            .map(|(call_id, rec)| match &rec.state {
                TrackedCallState::InFlight => ToolCallReceiptSummary {
                    call_id: call_id.clone(),
                    name: rec.name.clone(),
                    status: "in_flight".to_owned(),
                    event_id: None,
                    acked: false,
                    delivery: None,
                    truncated: false,
                    delivery_undetermined: false,
                },
                TrackedCallState::Decided {
                    frame,
                    acked,
                    delivery,
                    delivery_undetermined,
                } => ToolCallReceiptSummary {
                    call_id: call_id.clone(),
                    name: rec.name.clone(),
                    status: frame.status.as_str().to_owned(),
                    event_id: Some(frame.event_id.clone()),
                    acked: *acked,
                    delivery: delivery.clone(),
                    truncated: frame.truncated,
                    delivery_undetermined: *delivery_undetermined,
                },
            })
            .collect();
        out.sort_by(|a, b| a.call_id.cmp(&b.call_id));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::protocol::build_tool_result_submit_json;
    use super::*;

    #[test]
    fn duplicate_server_confirmation_is_rejected_and_live_revocation_applies() {
        let req = vec!["focus_app".to_owned(), "list_displays".to_owned()];
        let conf = vec![
            "focus_app".to_owned(),
            "focus_app".to_owned(),
            "list_displays".to_owned(),
        ];
        let negotiated = NegotiatedToolSet::reconcile(&req, &conf);
        assert_eq!(negotiated.active, vec!["list_displays"]);
        assert_eq!(negotiated.duplicate_server_tools, vec!["focus_app"]);
        assert!(!negotiated.is_active("focus_app"));

        let shared = SharedToolAuthorization::strict(negotiated);
        let mut tracker = ToolCallTracker::with_shared_auth(shared.clone());
        assert!(matches!(
            tracker.admit(Some("c_dup"), Some("focus_app"), Some(&json!({})), None),
            ToolCallAdmission::RejectFrame(_)
        ));
        assert!(matches!(
            tracker.admit(Some("c_ok"), Some("list_displays"), Some(&json!({})), None),
            ToolCallAdmission::Execute(_)
        ));
        // Live revocation via shared handle immediately blocks next call.
        assert!(shared.revoke_tool("list_displays"));
        assert!(matches!(
            tracker.admit(Some("c_revoked"), Some("list_displays"), Some(&json!({})), None),
            ToolCallAdmission::RejectFrame(_)
        ));
    }

    #[test]
    fn malformed_duplicate_call_id_preserves_original_record_and_ack_mapping() {
        let negotiated =
            NegotiatedToolSet::reconcile(&["list_displays".to_owned()], &["list_displays".to_owned()]);
        let mut tracker = ToolCallTracker::strict(negotiated);
        let exec = tracker.admit(Some("c1"), Some("list_displays"), Some(&json!({})), None);
        assert!(matches!(exec, ToolCallAdmission::Execute(_)));
        let decided = tracker
            .record_decided("c1", &SkydiveToolExecOutcome::succeeded_text("ok", false))
            .unwrap();

        // Malformed duplicate (missing name) MUST NOT overwrite original record or event_id.
        let malformed = tracker.admit(Some("c1"), None, None, None);
        assert!(matches!(malformed, ToolCallAdmission::RejectFrame(_)));

        // Original ACK still correlates and identical replay still returns original frame.
        assert_eq!(
            tracker.acknowledge_client_event(&decided.event_id, Some("delivered")),
            Some("c1".to_owned())
        );
        match tracker.admit(Some("c1"), Some("list_displays"), Some(&json!({})), None) {
            ToolCallAdmission::ReplayFrame(replayed) => {
                assert_eq!(replayed.event_id, decided.event_id);
                assert_eq!(replayed.frame, decided.frame);
            }
            other => panic!("expected ReplayFrame of original decision, got {other:?}"),
        }
    }

    #[test]
    fn max_admitted_call_id_always_produces_valid_terminal_frame() {
        let probe = build_tool_result_submit_json(
            &new_uuid_event_id(),
            "x",
            ToolResultStatus::Failed,
            WORST_CASE_MINIMAL_ERROR_OUTPUT,
        )
        .unwrap();
        let call_id = "x".repeat(DEFAULT_TOOL_RESULT_BYTES - probe.len() + 1);
        assert!(call_id_fits_minimal_result(&call_id));
        assert!(!call_id_fits_minimal_result(&format!("{call_id}x")));
        let oversized = SkydiveToolExecOutcome::succeeded_text("Z".repeat(70_000), false);
        let fitted = fit_tool_result_submit_frame(&call_id, &oversized).unwrap();
        assert!(fitted.frame.len() <= DEFAULT_TOOL_RESULT_BYTES);
        assert_eq!(fitted.status, ToolResultStatus::Failed);
    }

    #[test]
    fn structured_list_truncation_keeps_whole_valid_json_items() {
        let items: Vec<Value> = (0..1000)
            .map(|i| json!({ "id": i, "title": format!("Window {i} {}", "A".repeat(80)) }))
            .collect();
        let payload = json!({ "count": items.len(), "windows": items });
        let fitted = fit_tool_result_submit_frame(
            "c_list",
            &SkydiveToolExecOutcome::succeeded_json(&payload, true),
        )
        .unwrap();
        assert!(fitted.frame.len() <= DEFAULT_TOOL_RESULT_BYTES);
        assert!(fitted.truncated);
        assert_eq!(fitted.status, ToolResultStatus::Succeeded);
        let outer: Value = serde_json::from_str(&fitted.frame).unwrap();
        let inner: Value = serde_json::from_str(outer["output"].as_str().unwrap()).unwrap();
        assert_eq!(inner["truncated"], true);
        assert_eq!(inner["total_items"], 1000);
        let kept = inner["windows"].as_array().unwrap().len();
        assert!(kept > 0 && kept < 1000);
        assert_eq!(inner["returned_items"], kept);
        assert_eq!(inner["count"], kept);
    }

    #[test]
    fn notepad_18423_byte_output_is_fitted_after_escaping_including_failure_paths() {
        let title = "记事本 \"测试\"\\日志";
        let windows: Vec<_> = (0..200)
            .map(|i| json!({"title": title, "session_token": format!("win_{i}")}))
            .collect();
        let mut payload = json!({"windows": windows, "count": 200, "info": ""});
        payload["info"] = json!("x".repeat(18_423 - payload.to_string().len()));
        let call_id = "call_-dchcl0lLw5mUPjzFvHsETeEZ";
        let fitted = fit_tool_result_submit_frame(
            call_id,
            &SkydiveToolExecOutcome::succeeded_json(&payload, true),
        )
        .unwrap();
        assert_eq!(fitted.original_output_bytes, 18_423);
        assert!(fitted.frame.len() <= 8192, "wire={} B", fitted.frame.len());
        let outer: Value = serde_json::from_str(&fitted.frame).unwrap();
        assert_eq!(outer["call_id"], call_id);
        assert_eq!(outer["status"], "succeeded");
        let inner: Value = serde_json::from_str(outer["output"].as_str().unwrap()).unwrap();
        let kept = inner["windows"].as_array().unwrap().len();
        assert!(kept > 0 && kept < 200);
        assert_eq!(inner["windows"][kept - 1], payload["windows"][kept - 1]);
        assert_eq!(inner["count"], kept);
        assert_eq!(inner["truncated"], true);
        for outcome in [
            SkydiveToolExecOutcome::failed("bad_tool", title.repeat(1000), false),
            SkydiveToolExecOutcome::succeeded_json(&json!({"atom": title.repeat(1000)}), true),
            SkydiveToolExecOutcome::succeeded_text(title.repeat(1000), false),
        ] {
            let failed = fit_tool_result_submit_frame(call_id, &outcome).unwrap();
            assert_eq!(failed.status, ToolResultStatus::Failed);
            assert!(failed.frame.len() <= 8192);
            let outer: Value = serde_json::from_str(&failed.frame).unwrap();
            let inner: Value = serde_json::from_str(outer["output"].as_str().unwrap()).unwrap();
            assert_eq!(inner["truncated"], true);
            assert_eq!(
                inner["executed"],
                !matches!(outcome, SkydiveToolExecOutcome::Failed { .. })
            );
        }
    }

    #[test]
    fn per_session_result_budget_limits_the_escaped_frame_and_call_admission() {
        for (configured, expected) in [
            (None, 8192),
            (Some(16_384), 16_384),
            (Some(0), 65_536),
            (Some(65_536), 65_536),
            (Some(100_000), 65_536),
        ] {
            let names = ["list_displays".into()];
            let mut tracker = ToolCallTracker::strict(NegotiatedToolSet::reconcile(&names, &names));
            if let Some(bytes) = configured {
                tracker = tracker.with_max_tool_result_bytes(bytes);
            }
            let mut admit = |id: &str| {
                tracker.admit(Some(id), Some("list_displays"), Some(&json!({})), None)
            };
            assert_eq!(
                matches!(admit(&"x".repeat(9000)), ToolCallAdmission::Execute(_)),
                expected > 9000
            );
            assert!(matches!(admit("c"), ToolCallAdmission::Execute(_)));
            let long = SkydiveToolExecOutcome::succeeded_text("a".repeat(80_000), true);
            let result = tracker.record_decided("c", &long).unwrap();
            assert_eq!(result.frame.len(), expected);
            let replacement = tracker
                .recover_rejected_result(&result.event_id)
                .unwrap()
                .unwrap();
            assert_eq!(replacement.status, ToolResultStatus::Failed);
            assert!(replacement.frame.len() <= expected);
        }
    }

    #[test]
    fn exact_tool_result_wire_size_boundaries() {
        let event_id = "11111111-2222-4333-8444-555555555555";
        let call_id = "call_boundary_1";
        let empty = build_tool_result_submit_json(
            event_id,
            call_id,
            ToolResultStatus::Succeeded,
            "",
        )
        .unwrap();
        let overhead = empty.len();
        let below = "a".repeat(DEFAULT_TOOL_RESULT_BYTES - 1 - overhead);
        let exact = "a".repeat(DEFAULT_TOOL_RESULT_BYTES - overhead);
        let above = "a".repeat(DEFAULT_TOOL_RESULT_BYTES + 1 - overhead);

        let f_below = fit_tool_result_submit_frame_with_id(
            event_id,
            call_id,
            &SkydiveToolExecOutcome::succeeded_text(below, true),
        )
        .unwrap();
        assert_eq!(f_below.frame.len(), DEFAULT_TOOL_RESULT_BYTES - 1);
        assert!(!f_below.truncated);

        let f_exact = fit_tool_result_submit_frame_with_id(
            event_id,
            call_id,
            &SkydiveToolExecOutcome::succeeded_text(exact, true),
        )
        .unwrap();
        assert_eq!(f_exact.frame.len(), DEFAULT_TOOL_RESULT_BYTES);
        assert!(!f_exact.truncated);

        let f_above = fit_tool_result_submit_frame_with_id(
            event_id,
            call_id,
            &SkydiveToolExecOutcome::succeeded_text(above, true),
        )
        .unwrap();
        assert!(f_above.frame.len() <= DEFAULT_TOOL_RESULT_BYTES);
        assert!(f_above.truncated);
        let outer: Value = serde_json::from_str(&f_above.frame).unwrap();
        let inner: Value = serde_json::from_str(outer["output"].as_str().unwrap()).unwrap();
        assert_eq!(inner["truncated"], true);
        assert_eq!(inner["original_bytes"], DEFAULT_TOOL_RESULT_BYTES + 1 - overhead);
    }

    #[test]
    fn empty_negotiation_allows_registered_tools_while_explicit_revocation_blocks() {
        let auth = SharedToolAuthorization::new(NegotiatedToolSet::default());
        auth.bind_negotiated(NegotiatedToolSet::default());
        assert!(auth.is_authorized("list_displays"));
        assert!(auth.is_authorized("custom_tool"));
        assert!(!auth.is_authorized("click"));

        assert!(auth.revoke_tool("custom_tool"));
        assert!(!auth.is_authorized("custom_tool"));
        assert!(auth.is_authorized("list_displays"));

        auth.revoke_all();
        assert!(!auth.is_authorized("list_displays"));
    }
}
