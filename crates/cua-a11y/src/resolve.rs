// Ported from upstream vercel-labs/agent-desktop (crates/core/src/refs/resolve_saved_ref.rs:28-78)
//!
//! Saved-ref resolution with explicit landing provenance.
//!
//! A genuine retained element identity resolves strictly through the platform
//! resolver and lands on [`RefLanding::Original`]. When the adapter reports the
//! retained object destroyed ([`ResolveError::StaleRef`]), the ref may be
//! re-identified by its capture proof over one complete observation of the
//! window it was captured from; a unique match lands on
//! [`RefLanding::Replacement`] and **must not inherit any approval granted to
//! the original object**. A proof that records only the role, or a ref that was
//! not unique at capture, is never used for re-identification.
//!
//! There is deliberately no outer `resolve_saved_ref` that discards the
//! landing: callers must observe whether they landed on a replacement and call
//! [`enforce_approval_continuity`] before acting under a saved approval.

use serde::{Deserialize, Serialize};

/// How a saved ref reached its element.
///
/// `Replacement` means the platform resolver reported the retained element
/// destroyed and the ref re-identified by its capture proof, so the element
/// acted on may be a new instance of the one that was captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefLanding {
    Original,
    Replacement,
}

impl RefLanding {
    /// Whether the ref landed on a new object after the retained one died.
    pub const fn is_replacement(self) -> bool {
        matches!(self, Self::Replacement)
    }
}

/// A saved reference to one element, captured from one window of one process.
#[derive(Clone, Debug)]
pub struct SavedRef {
    /// Top-level (or host) window the element was captured from.
    pub window_hwnd: isize,
    /// Owning process id of the captured window.
    pub pid: u32,
    /// Opaque provider handle minted at capture time, when the provider keeps one.
    pub element_handle: Option<u64>,
    /// Platform identity retained from capture; `None` for a tokenless capture.
    pub retained_identity: Option<xa11y_core::NodeIdentity>,
    /// Captured role.
    pub role: xa11y_core::Role,
    /// Captured accessible name (stable field).
    pub name: Option<String>,
    /// Captured automation id / platform identifier (stable field).
    pub automation_id: Option<String>,
    /// Captured window class name (stable field).
    pub class_name: Option<String>,
    /// Whether the capture proof was unique within its window at capture.
    pub capture_proof_unique: bool,
    /// Interactive approval token saved for the original object, if any.
    pub approval_token: Option<String>,
}

impl SavedRef {
    /// The full capture predicate of this saved ref.
    pub fn predicate(&self) -> FullPredicate {
        FullPredicate {
            role: self.role,
            name: self.name.clone(),
            automation_id: self.automation_id.clone(),
            class_name: self.class_name.clone(),
        }
    }
}

/// The identity fields capture and resolution both compare: role plus whichever
/// of name, automation_id and class_name the capture recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FullPredicate {
    pub role: xa11y_core::Role,
    pub name: Option<String>,
    pub automation_id: Option<String>,
    pub class_name: Option<String>,
}

impl FullPredicate {
    /// Builds the predicate recorded on `entry`.
    pub fn of_saved_ref(entry: &SavedRef) -> Self {
        entry.predicate()
    }

    /// How many stable, non-role fields the predicate records.
    ///
    /// A blank field is not a stable field. When this is zero the predicate is
    /// the role alone, which cannot tell a rebuilt row from a differently
    /// labelled replacement; callers refuse to re-match instead of guessing.
    pub fn non_role_field_count(&self) -> usize {
        [
            self.name.as_deref(),
            self.automation_id.as_deref(),
            self.class_name.as_deref(),
        ]
        .into_iter()
        .filter(|field| field.is_some_and(|value| !value.trim().is_empty()))
        .count()
    }

    /// Whether `element` matches every recorded field of this predicate.
    ///
    /// A recorded field must be present and equal on the live element; a field
    /// the live read did not answer is not a match.
    pub fn matches(&self, element: &xa11y_core::ElementData) -> bool {
        if element.role != self.role {
            return false;
        }
        if let Some(expected) = meaningful(self.name.as_deref())
            && element.name.as_deref() != Some(expected)
        {
            return false;
        }
        if let Some(expected) = meaningful(self.automation_id.as_deref()) {
            let live = element.raw.get("automation_id").and_then(serde_json::Value::as_str);
            if live != Some(expected) {
                return false;
            }
        }
        if let Some(expected) = meaningful(self.class_name.as_deref()) {
            let live = element.raw.get("class_name").and_then(serde_json::Value::as_str);
            if live != Some(expected) {
                return false;
            }
        }
        true
    }

    /// Human-readable summary of the recorded fields, for diagnostics.
    fn describe(&self) -> String {
        let mut fields = Vec::new();
        for (label, value) in [
            ("name", self.name.as_deref()),
            ("automation_id", self.automation_id.as_deref()),
            ("class_name", self.class_name.as_deref()),
        ] {
            if let Some(value) = meaningful(value) {
                fields.push(format!("{label}={value:?}"));
            }
        }
        if fields.is_empty() {
            "role only".to_string()
        } else {
            fields.join(", ")
        }
    }
}

fn meaningful(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

/// An element a saved ref landed on, with the provenance of the landing.
#[derive(Clone, Debug)]
pub struct ResolvedRef {
    pub element: xa11y_core::ElementData,
    pub identity: xa11y_core::NodeIdentity,
    pub landing: RefLanding,
}

/// Failures of saved-ref resolution and approval continuity.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ResolveError {
    /// No live element matches the ref, or the retained object is gone and the
    /// capture proof no longer matches anything.
    #[error("saved ref is stale: {0}")]
    StaleRef(String),
    /// Two or more live elements match the capture proof; refusing to guess.
    #[error("ambiguous target: {count} elements matched ({detail})")]
    AmbiguousTarget { count: usize, detail: String },
    /// The capture proof is not usable for re-identification: it was not
    /// unique at capture, or it records only the role.
    #[error("capture proof is unproven: {0}")]
    UnprovenCapture(String),
    /// The ref landed on a replacement object while an approval saved for the
    /// original was supplied; the old approval is invalid.
    #[error("approval invalidated on replacement: {detail}")]
    ApprovalInvalidatedOnReplacement { detail: String },
    /// The platform backend failed.
    #[error("backend error: {0}")]
    Backend(String),
}

/// Platform access needed to resolve a saved ref.
pub trait SavedRefResolver {
    /// Strict resolution of the retained identity: succeeds only while the
    /// retained element is alive and still carries that identity. A destroyed
    /// retained object must be reported as [`ResolveError::StaleRef`].
    fn resolve_strict(
        &self,
        entry: &SavedRef,
    ) -> Result<(xa11y_core::ElementData, xa11y_core::NodeIdentity), ResolveError>;

    /// Enumerates the elements of the saved window owned by `pid` in one
    /// complete observation, each paired with its platform identity.
    fn enumerate_window_elements(
        &self,
        window_hwnd: isize,
        pid: u32,
    ) -> Result<Vec<(xa11y_core::ElementData, xa11y_core::NodeIdentity)>, ResolveError>;
}

/// Resolves a saved ref and reports whether it landed on the original object
/// or on a capture-proof replacement.
///
/// - With a retained identity, strict resolution first; a live match with the
///   same identity lands on [`RefLanding::Original`].
/// - When strict resolution reports [`ResolveError::StaleRef`] (or the live
///   identity no longer matches the retained one), the ref is re-identified
///   within its window only if the capture proof was unique at capture and
///   records at least one stable non-role field. One match with a new identity
///   lands on [`RefLanding::Replacement`]; zero matches is `StaleRef`, two or
///   more is `AmbiguousTarget`, and an unusable proof is `UnprovenCapture`.
/// - Without a retained identity, only a unique, non-role-only capture proof
///   can land, and it lands on [`RefLanding::Original`].
pub fn resolve_saved_ref_landing(
    resolver: &dyn SavedRefResolver,
    entry: &SavedRef,
) -> Result<ResolvedRef, ResolveError> {
    let Some(retained) = entry.retained_identity.as_ref() else {
        return resolve_by_proof(resolver, entry, None, RefLanding::Original);
    };
    match resolver.resolve_strict(entry) {
        Ok((element, identity)) => {
            if &identity == retained {
                return Ok(ResolvedRef {
                    element,
                    identity,
                    landing: RefLanding::Original,
                });
            }
            // The retained object no longer names this node; re-identify by proof.
            resolve_by_proof(resolver, entry, Some(retained), RefLanding::Replacement)
        }
        Err(ResolveError::StaleRef(_)) => resolve_by_proof(resolver, entry, Some(retained), RefLanding::Replacement),
        Err(error) => Err(error),
    }
}

/// Refuses any saved approval when the ref landed on a replacement object.
///
/// The approval granted for the original element never carries over to a new
/// instance that merely shares its capture proof.
pub fn enforce_approval_continuity(landing: RefLanding, saved_approval: Option<&str>) -> Result<(), ResolveError> {
    if landing == RefLanding::Replacement && saved_approval.is_some() {
        return Err(ResolveError::ApprovalInvalidatedOnReplacement {
            detail: "the retained element was destroyed and the ref re-landed on a capture-proof \
                     replacement; an approval saved for the original element does not carry over"
                .to_string(),
        });
    }
    Ok(())
}

/// A saved ref that has passed both identity resolution and mandatory
/// approval-continuity enforcement.
///
/// Production action dispatchers accept `AuthorizedRef` (obtained only via
/// [`resolve_saved_ref_for_action`]) so a caller can never silently drop
/// [`RefLanding::Replacement`] and carry a prior approval onto a rebuilt control.
#[derive(Clone, Debug)]
pub struct AuthorizedRef {
    resolved: ResolvedRef,
}

impl AuthorizedRef {
    pub fn resolved(&self) -> &ResolvedRef {
        &self.resolved
    }

    pub fn element(&self) -> &xa11y_core::ElementData {
        &self.resolved.element
    }

    pub fn identity(&self) -> &xa11y_core::NodeIdentity {
        &self.resolved.identity
    }

    pub const fn landing(&self) -> RefLanding {
        self.resolved.landing
    }

    pub fn into_resolved(self) -> ResolvedRef {
        self.resolved
    }
}

/// Resolves `entry` and unconditionally enforces [`enforce_approval_continuity`]
/// before returning an [`AuthorizedRef`].
pub fn resolve_saved_ref_for_action(
    resolver: &dyn SavedRefResolver,
    entry: &SavedRef,
) -> Result<AuthorizedRef, ResolveError> {
    let resolved = resolve_saved_ref_landing(resolver, entry)?;
    enforce_approval_continuity(resolved.landing, entry.approval_token.as_deref())?;
    Ok(AuthorizedRef { resolved })
}

fn resolve_by_proof(
    resolver: &dyn SavedRefResolver,
    entry: &SavedRef,
    old_identity: Option<&xa11y_core::NodeIdentity>,
    landing: RefLanding,
) -> Result<ResolvedRef, ResolveError> {
    let window = format!("{:#x}", entry.window_hwnd);
    if !entry.capture_proof_unique {
        return Err(ResolveError::UnprovenCapture(format!(
            "saved ref on window {window} was not proven unique at capture; refusing to re-match by proof"
        )));
    }
    let predicate = entry.predicate();
    if predicate.non_role_field_count() == 0 {
        return Err(ResolveError::UnprovenCapture(format!(
            "saved ref on window {window} records only its role ({}) and no stable name, \
             automation_id or class_name; refusing to re-match by role alone",
            entry.role
        )));
    }
    let mut matches: Vec<(xa11y_core::ElementData, xa11y_core::NodeIdentity)> = resolver
        .enumerate_window_elements(entry.window_hwnd, entry.pid)?
        .into_iter()
        .filter(|(element, _)| predicate.matches(element))
        .collect();
    match matches.len() {
        0 => Err(ResolveError::StaleRef(format!(
            "no element in window {window} matches the saved capture proof (role {}, {})",
            entry.role,
            predicate.describe()
        ))),
        1 => {
            let (element, identity) = matches.remove(0);
            if old_identity.is_some_and(|old| &identity == old) {
                return Err(ResolveError::StaleRef(format!(
                    "the retained element in window {window} was reported dead, and the only \
                     capture-proof match still carries its identity; not a confirmed new object"
                )));
            }
            Ok(ResolvedRef {
                element,
                identity,
                landing,
            })
        }
        count => {
            let detail = format!(
                "window {window} has {count} live elements matching the saved capture proof \
                 (role {}, {})",
                entry.role,
                predicate.describe()
            );
            Err(ResolveError::AmbiguousTarget { count, detail })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use serde_json::json;
    use xa11y_core::{ElementData, NodeIdentity, Role};

    use super::*;

    fn element(role: Role, name: Option<&str>, automation_id: Option<&str>, class_name: Option<&str>) -> ElementData {
        let mut data = ElementData::for_role(role);
        data.name = name.map(str::to_string);
        if let Some(id) = automation_id {
            data.raw.insert("automation_id".into(), json!(id));
        }
        if let Some(class) = class_name {
            data.raw.insert("class_name".into(), json!(class));
        }
        data
    }

    fn identity(key: &str) -> NodeIdentity {
        NodeIdentity::from_key("uia", "42:100", key)
    }

    struct FakeResolver {
        strict: RefCell<Option<Result<(ElementData, NodeIdentity), ResolveError>>>,
        window: RefCell<Result<Vec<(ElementData, NodeIdentity)>, ResolveError>>,
        strict_calls: Cell<usize>,
        enumerate_calls: Cell<usize>,
    }

    impl FakeResolver {
        fn new(window: Vec<(ElementData, NodeIdentity)>) -> Self {
            Self {
                strict: RefCell::new(None),
                window: RefCell::new(Ok(window)),
                strict_calls: Cell::new(0),
                enumerate_calls: Cell::new(0),
            }
        }

        fn with_strict(self, strict: Result<(ElementData, NodeIdentity), ResolveError>) -> Self {
            *self.strict.borrow_mut() = Some(strict);
            self
        }
    }

    impl SavedRefResolver for FakeResolver {
        fn resolve_strict(&self, _entry: &SavedRef) -> Result<(ElementData, NodeIdentity), ResolveError> {
            self.strict_calls.set(self.strict_calls.get() + 1);
            self.strict
                .borrow()
                .clone()
                .unwrap_or_else(|| Err(ResolveError::StaleRef("no strict result".into())))
        }

        fn enumerate_window_elements(
            &self,
            _window_hwnd: isize,
            _pid: u32,
        ) -> Result<Vec<(ElementData, NodeIdentity)>, ResolveError> {
            self.enumerate_calls.set(self.enumerate_calls.get() + 1);
            self.window.borrow().clone()
        }
    }

    fn saved_ref() -> SavedRef {
        SavedRef {
            window_hwnd: 0x100,
            pid: 4242,
            element_handle: Some(7),
            retained_identity: Some(identity("1.2")),
            role: Role::Button,
            name: Some("Save".into()),
            automation_id: Some("saveButton".into()),
            class_name: Some("Button".into()),
            capture_proof_unique: true,
            approval_token: None,
        }
    }

    #[test]
    fn live_retained_element_lands_on_original() {
        let element = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let id = identity("1.2");
        let resolver =
            FakeResolver::new(vec![(element.clone(), identity("9.9"))]).with_strict(Ok((element.clone(), id.clone())));
        let entry = saved_ref();
        let resolved = resolve_saved_ref_landing(&resolver, &entry).expect("original landing");
        assert_eq!(resolved.landing, RefLanding::Original);
        assert_eq!(resolved.identity, id);
        assert_eq!(resolved.element.name.as_deref(), Some("Save"));
        assert_eq!(resolver.strict_calls.get(), 1);
        assert_eq!(resolver.enumerate_calls.get(), 0);
    }

    #[test]
    fn destroyed_element_rebuilt_with_new_identity_lands_on_replacement() {
        let rebuilt = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let new_identity = identity("3.4");
        let resolver = FakeResolver::new(vec![(rebuilt.clone(), new_identity.clone())])
            .with_strict(Err(ResolveError::StaleRef("retained object destroyed".into())));
        let entry = saved_ref();
        let resolved = resolve_saved_ref_landing(&resolver, &entry).expect("replacement landing");
        assert_eq!(resolved.landing, RefLanding::Replacement);
        assert_eq!(resolved.identity, new_identity);
        assert_ne!(resolved.identity, *entry.retained_identity.as_ref().unwrap());
        assert_eq!(resolved.element.name.as_deref(), Some("Save"));
        assert_eq!(resolver.strict_calls.get(), 1);
        assert_eq!(resolver.enumerate_calls.get(), 1);
    }

    #[test]
    fn replacement_landing_invalidates_a_saved_approval() {
        let rebuilt = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let resolver =
            FakeResolver::new(vec![(rebuilt, identity("3.4"))]).with_strict(Err(ResolveError::StaleRef("dead".into())));
        let mut entry = saved_ref();
        entry.approval_token = Some("approval-abc".into());
        let resolved = resolve_saved_ref_landing(&resolver, &entry).expect("replacement landing");
        assert_eq!(resolved.landing, RefLanding::Replacement);
        let error = enforce_approval_continuity(resolved.landing, entry.approval_token.as_deref())
            .expect_err("old approval must be rejected on replacement");
        assert!(matches!(error, ResolveError::ApprovalInvalidatedOnReplacement { .. }));
        // Without an approval a replacement landing carries no approval to invalidate.
        enforce_approval_continuity(RefLanding::Replacement, None).expect("no approval");
        // An original landing keeps its approval.
        enforce_approval_continuity(RefLanding::Original, Some("approval-abc")).expect("original approval survives");
        enforce_approval_continuity(RefLanding::Original, None).expect("no approval on original");
    }

    #[test]
    fn role_only_predicate_never_rematches_by_role_alone() {
        let candidate = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let resolver = FakeResolver::new(vec![(candidate, identity("3.4"))])
            .with_strict(Err(ResolveError::StaleRef("dead".into())));
        let mut entry = saved_ref();
        entry.name = None;
        entry.automation_id = Some("   ".into());
        entry.class_name = Some(String::new());
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("role-only predicate must be refused");
        assert!(
            matches!(error, ResolveError::UnprovenCapture(_)),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            resolver.enumerate_calls.get(),
            0,
            "role-only proof must never enumerate for a fallback match"
        );
        assert_eq!(entry.predicate().non_role_field_count(), 0);
    }

    #[test]
    fn tokenless_ref_with_role_only_predicate_is_refused() {
        let candidate = element(Role::Button, None, None, None);
        let resolver = FakeResolver::new(vec![(candidate, identity("3.4"))]);
        let mut entry = saved_ref();
        entry.retained_identity = None;
        entry.element_handle = None;
        entry.name = None;
        entry.automation_id = None;
        entry.class_name = None;
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("role-only");
        assert!(matches!(error, ResolveError::UnprovenCapture(_)));
        assert_eq!(resolver.enumerate_calls.get(), 0);
    }

    #[test]
    fn multiple_identical_candidates_report_ambiguous_target() {
        let first = element(Role::Button, Some("Save"), None, Some("Button"));
        let second = element(Role::Button, Some("Save"), None, Some("Button"));
        let resolver = FakeResolver::new(vec![(first, identity("3.4")), (second, identity("5.6"))])
            .with_strict(Err(ResolveError::StaleRef("dead".into())));
        let mut entry = saved_ref();
        entry.automation_id = None;
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("two candidates must be ambiguous");
        match error {
            ResolveError::AmbiguousTarget { count, detail } => {
                assert_eq!(count, 2);
                assert!(detail.contains("Save"), "{detail}");
            }
            other => panic!("expected AmbiguousTarget, got {other:?}"),
        }

        let tokenless = FakeResolver::new(vec![
            (
                element(Role::Button, Some("Save"), None, Some("Button")),
                identity("3.4"),
            ),
            (
                element(Role::Button, Some("Save"), None, Some("Button")),
                identity("5.6"),
            ),
        ]);
        let mut entry = saved_ref();
        entry.retained_identity = None;
        entry.automation_id = None;
        let error = resolve_saved_ref_landing(&tokenless, &entry).expect_err("ambiguous");
        assert!(matches!(error, ResolveError::AmbiguousTarget { count: 2, .. }));
    }

    #[test]
    fn capture_that_was_not_proven_unique_is_refused_before_reading_the_app() {
        let candidate = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let resolver = FakeResolver::new(vec![(candidate, identity("3.4"))])
            .with_strict(Err(ResolveError::StaleRef("dead".into())));
        let mut entry = saved_ref();
        entry.capture_proof_unique = false;
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("unproven capture must be refused");
        assert!(matches!(error, ResolveError::UnprovenCapture(_)));
        assert_eq!(resolver.enumerate_calls.get(), 0);

        let mut tokenless = saved_ref();
        tokenless.retained_identity = None;
        tokenless.capture_proof_unique = false;
        let resolver = FakeResolver::new(vec![(
            element(Role::Button, Some("Save"), Some("saveButton"), Some("Button")),
            identity("3.4"),
        )]);
        let error = resolve_saved_ref_landing(&resolver, &tokenless).expect_err("unproven");
        assert!(matches!(error, ResolveError::UnprovenCapture(_)));
        assert_eq!(resolver.enumerate_calls.get(), 0);
    }

    #[test]
    fn zero_proof_matches_report_stale_ref() {
        let other = element(Role::Button, Some("Cancel"), Some("cancelButton"), Some("Button"));
        let resolver =
            FakeResolver::new(vec![(other, identity("3.4"))]).with_strict(Err(ResolveError::StaleRef("dead".into())));
        let error = resolve_saved_ref_landing(&resolver, &saved_ref()).expect_err("stale");
        assert!(matches!(error, ResolveError::StaleRef(_)));
        assert_eq!(resolver.enumerate_calls.get(), 1);

        let tokenless_resolver = FakeResolver::new(Vec::new());
        let mut entry = saved_ref();
        entry.retained_identity = None;
        let error = resolve_saved_ref_landing(&tokenless_resolver, &entry).expect_err("stale");
        assert!(matches!(error, ResolveError::StaleRef(_)));
    }

    #[test]
    fn tokenless_unique_proof_lands_on_original() {
        let target = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let id = identity("8.9");
        let resolver = FakeResolver::new(vec![
            (
                element(Role::Button, Some("Cancel"), None, Some("Button")),
                identity("1.1"),
            ),
            (target.clone(), id.clone()),
        ]);
        let mut entry = saved_ref();
        entry.retained_identity = None;
        entry.element_handle = None;
        let resolved = resolve_saved_ref_landing(&resolver, &entry).expect("original proof landing");
        assert_eq!(resolved.landing, RefLanding::Original);
        assert_eq!(resolved.identity, id);
        assert_eq!(resolver.strict_calls.get(), 0);
        assert_eq!(resolver.enumerate_calls.get(), 1);
    }

    #[test]
    fn every_recorded_stable_field_must_match() {
        // Same role and name, different automation_id: not the captured element.
        let drifted = element(Role::Button, Some("Save"), Some("saveButton_v2"), Some("Button"));
        let resolver = FakeResolver::new(vec![(drifted, identity("3.4"))]);
        let mut entry = saved_ref();
        entry.retained_identity = None;
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("field drift");
        assert!(matches!(error, ResolveError::StaleRef(_)));

        // Missing class_name on the live element is a mismatch, not a wildcard.
        let no_class = element(Role::Button, Some("Save"), Some("saveButton"), None);
        let resolver = FakeResolver::new(vec![(no_class, identity("3.4"))]);
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("missing class");
        assert!(matches!(error, ResolveError::StaleRef(_)));
    }

    #[test]
    fn only_the_old_identity_surviving_is_not_a_confirmed_replacement() {
        let candidate = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let resolver = FakeResolver::new(vec![(candidate, identity("1.2"))])
            .with_strict(Err(ResolveError::StaleRef("dead".into())));
        let error = resolve_saved_ref_landing(&resolver, &saved_ref()).expect_err("same identity");
        assert!(matches!(error, ResolveError::StaleRef(_)));
    }

    #[test]
    fn backend_error_from_strict_resolution_is_propagated_without_proof_fallback() {
        let resolver = FakeResolver::new(Vec::new()).with_strict(Err(ResolveError::Backend("UIA disconnected".into())));
        let error = resolve_saved_ref_landing(&resolver, &saved_ref()).expect_err("backend error");
        assert!(matches!(error, ResolveError::Backend(ref message) if message == "UIA disconnected"));
        assert_eq!(resolver.enumerate_calls.get(), 0);
    }

    #[test]
    fn strict_identity_mismatch_falls_through_to_proof_replacement() {
        let superseded = element(Role::Button, Some("Old"), None, None);
        let replacement = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let new_identity = identity("4.5");
        let resolver =
            FakeResolver::new(vec![(replacement, new_identity.clone())]).with_strict(Ok((superseded, identity("1.9"))));
        let resolved = resolve_saved_ref_landing(&resolver, &saved_ref()).expect("replacement via proof");
        assert_eq!(resolved.landing, RefLanding::Replacement);
        assert_eq!(resolved.identity, new_identity);
    }

    #[test]
    fn full_predicate_counts_only_meaningful_stable_fields() {
        let empty = FullPredicate {
            role: Role::Button,
            name: None,
            automation_id: None,
            class_name: None,
        };
        assert_eq!(empty.non_role_field_count(), 0);
        let blank = FullPredicate {
            role: Role::Button,
            name: Some("  ".into()),
            automation_id: Some(String::new()),
            class_name: Some("\t".into()),
        };
        assert_eq!(blank.non_role_field_count(), 0);
        let mixed = FullPredicate {
            role: Role::Button,
            name: Some("Save".into()),
            automation_id: Some(" ".into()),
            class_name: Some("Button".into()),
        };
        assert_eq!(mixed.non_role_field_count(), 2);
        let full = saved_ref().predicate();
        assert_eq!(full.non_role_field_count(), 3);
    }

    #[test]
    fn ref_landing_serializes_snake_case() {
        assert_eq!(serde_json::to_string(&RefLanding::Original).unwrap(), "\"original\"");
        assert_eq!(
            serde_json::to_string(&RefLanding::Replacement).unwrap(),
            "\"replacement\""
        );
        let round_trip: RefLanding = serde_json::from_str("\"replacement\"").unwrap();
        assert_eq!(round_trip, RefLanding::Replacement);
        assert!(RefLanding::Replacement.is_replacement());
        assert!(!RefLanding::Original.is_replacement());
    }

    #[test]
    fn enumeration_backend_errors_propagate() {
        let resolver = FakeResolver::new(Vec::new());
        *resolver.window.borrow_mut() = Err(ResolveError::Backend("enumeration failed".into()));
        let mut entry = saved_ref();
        entry.retained_identity = None;
        let error = resolve_saved_ref_landing(&resolver, &entry).expect_err("backend");
        assert!(matches!(error, ResolveError::Backend(_)));
    }

    #[test]
    fn resolve_saved_ref_for_action_enforces_approval_invalidation_automatically() {
        let rebuilt = element(Role::Button, Some("Save"), Some("saveButton"), Some("Button"));
        let new_id = identity("9.1");
        let resolver = FakeResolver::new(vec![(rebuilt, new_id)])
            .with_strict(Err(ResolveError::StaleRef("original destroyed".into())));

        let mut with_approval = saved_ref();
        with_approval.approval_token = Some("consent-v1".into());
        let error = resolve_saved_ref_for_action(&resolver, &with_approval)
            .expect_err("replacement with prior approval must be rejected automatically");
        assert!(matches!(error, ResolveError::ApprovalInvalidatedOnReplacement { .. }));

        let mut without_approval = saved_ref();
        without_approval.approval_token = None;
        let authorized = resolve_saved_ref_for_action(&resolver, &without_approval)
            .expect("replacement without stale approval succeeds");
        assert_eq!(authorized.landing(), RefLanding::Replacement);
    }
}
