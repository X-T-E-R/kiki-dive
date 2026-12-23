// Ported from upstream vercel-labs/agent-desktop (crates/core/src/actions/delivery_chain.rs:11-47)
//!
//! The one engine that runs an action's mechanisms in order until one of them
//! settles the action.
//!
//! Only a rung that sent nothing (`NotDelivered`) hands over to the next rung.
//! A rung that finds the element already in state, or that sent the action,
//! ends the chain whatever it read back: an acknowledged send whose effect is
//! not seen yet may still land, so no later rung may act on top of it. An error
//! stops the chain. A rung whose effects the interaction policy does not permit
//! is held back and records no step; when nothing was delivered and a rung was
//! held back, the chain is `PolicyDenied` naming the held-back mechanisms.

use std::fmt;
use std::time::{Duration, Instant};

use cua_contract::OperationMode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A shared-desktop side effect a delivery rung can require.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionEffect {
    /// Takes keyboard focus or raises a window over the user's window.
    FocusSteal,
    /// Moves the desktop pointer (real or shared synthetic pointer).
    PointerMove,
    /// Reads or replaces the user's global clipboard.
    GlobalClipboard,
}

impl InteractionEffect {
    /// Snake-case label used in errors and policy details.
    pub const fn label(self) -> &'static str {
        match self {
            Self::FocusSteal => "focus_steal",
            Self::PointerMove => "pointer_move",
            Self::GlobalClipboard => "global_clipboard",
        }
    }

    const fn description(self) -> &'static str {
        match self {
            Self::FocusSteal => "takes key focus or raises a window",
            Self::PointerMove => "moves the pointer",
            Self::GlobalClipboard => "uses the global clipboard",
        }
    }
}

/// What the operation mode allows a delivery rung to do to the shared desktop.
///
/// - `BackgroundStrict`: prohibits `FocusSteal`, `PointerMove` and
///   `GlobalClipboard`. Only semantic, non-activating rungs may run.
/// - `Preferred`: semantic background rungs are tried first; foreground and
///   pointer effects stay available for the fallback rungs an explicit
///   authorisation path reaches.
/// - `Foreground`: the shared foreground may be taken.
/// - `Isolated`: fail-closed on this host Win32 desktop. An isolated seat uses
///   its own driver/input domain and never authorises host-desktop effects
///   through this policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionPolicy {
    operation_mode: OperationMode,
}

impl InteractionPolicy {
    /// Builds the policy for an operation mode.
    pub const fn from_operation_mode(mode: OperationMode) -> Self {
        Self { operation_mode: mode }
    }

    /// The operation mode this policy was built from.
    pub const fn operation_mode(self) -> OperationMode {
        self.operation_mode
    }

    /// Whether `effect` is allowed under this policy.
    pub const fn allows(self, effect: InteractionEffect) -> bool {
        match self.operation_mode {
            OperationMode::BackgroundStrict | OperationMode::Isolated => false,
            OperationMode::Preferred | OperationMode::Foreground => match effect {
                InteractionEffect::FocusSteal | InteractionEffect::PointerMove | InteractionEffect::GlobalClipboard => {
                    true
                }
            },
        }
    }

    /// Refuses `operation` with `PolicyDenied` when `effect` is not allowed.
    pub fn require(self, effect: InteractionEffect, operation: &str) -> Result<(), ActionError> {
        if self.allows(effect) {
            return Ok(());
        }
        Err(ActionError::new(
            ActionErrorCode::PolicyDenied,
            format!(
                "{operation} {}, which the interaction policy does not allow",
                effect.description()
            ),
        )
        .with_suggestion("Switch operation_mode to preferred or foreground to authorise this shared-desktop effect")
        .with_details(json!({
            "effect": effect,
            "effect_label": effect.label(),
            "operation_mode": self.operation_mode,
            "operation": operation,
        })))
    }
}

impl Default for InteractionPolicy {
    fn default() -> Self {
        Self::from_operation_mode(OperationMode::Preferred)
    }
}

/// How one rung of a delivery chain ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryOutcome {
    /// Nothing was sent; the chain tries the next rung.
    NotDelivered,
    /// The action was sent and the effect was read back.
    DeliveredVerified,
    /// The action was sent (or acknowledged) without a read-back proving the
    /// effect; it may still land, so no later rung may act on top of it.
    DeliveredUnverified,
    /// The element was already in the wanted state; nothing was sent.
    AlreadyInState,
}

impl DeliveryOutcome {
    /// The outcome of a rung that sent the action when `delivered` and saw its
    /// effect when `verified`.
    pub const fn from_delivery(delivered: bool, verified: bool) -> Self {
        match (delivered, verified) {
            (false, _) => Self::NotDelivered,
            (true, true) => Self::DeliveredVerified,
            (true, false) => Self::DeliveredUnverified,
        }
    }

    /// The outcome of a rung that sent the action and read back `read`:
    /// `Some(true)` verified, `Some(false)` unverified, `None` unreadable
    /// (withheld by the `IsPassword` gate or no read-back), also unverified.
    pub const fn from_read(read: Option<bool>) -> Self {
        match read {
            Some(true) => Self::DeliveredVerified,
            Some(false) | None => Self::DeliveredUnverified,
        }
    }

    /// Whether this outcome ends the chain.
    pub const fn settles(self) -> bool {
        !matches!(self, Self::NotDelivered)
    }
}

/// Error code of a failed action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionErrorCode {
    PolicyDenied,
    PermissionDenied,
    ActionFailed,
    Covered,
    DeadlineExceeded,
    InvalidArgs,
    Backend,
}

impl ActionErrorCode {
    /// Snake-case label used in serialized errors.
    pub const fn label(self) -> &'static str {
        match self {
            Self::PolicyDenied => "policy_denied",
            Self::PermissionDenied => "permission_denied",
            Self::ActionFailed => "action_failed",
            Self::Covered => "covered",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::InvalidArgs => "invalid_args",
            Self::Backend => "backend",
        }
    }
}

/// What is known about whether an action reached the target before it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryDisposition {
    /// Nothing was sent; the action may be retried on a new route.
    NotDelivered,
    /// The action was sent (or the target was mutated) without verified
    /// effect. Never retried automatically.
    DeliveredUnverified,
    /// The outcome of the send is unknown; inspect state before retrying.
    Unknown,
}

/// Structured action failure shared by the delivery chain and its rungs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionError {
    pub code: ActionErrorCode,
    pub delivery: DeliveryDisposition,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
    pub details: Value,
}

impl ActionError {
    /// A `NotDelivered` error with the given code and message.
    pub fn new(code: ActionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            delivery: DeliveryDisposition::NotDelivered,
            message: message.into(),
            suggestion: None,
            details: json!({}),
        }
    }

    /// Sets the delivery disposition.
    pub fn with_delivery(mut self, delivery: DeliveryDisposition) -> Self {
        self.delivery = delivery;
        self
    }

    /// Sets the operator-facing suggestion.
    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    /// Replaces the details JSON.
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = details;
        self
    }

    /// Inserts one key into the details JSON object.
    pub fn with_detail(mut self, key: &str, value: Value) -> Self {
        if !self.details.is_object() {
            let previous = std::mem::replace(&mut self.details, json!({}));
            self.details = json!({ "details": previous });
        }
        if let Some(object) = self.details.as_object_mut() {
            object.insert(key.to_string(), value);
        }
        self
    }

    /// Marks the error as `NotDelivered`.
    pub fn not_delivered(self) -> Self {
        self.with_delivery(DeliveryDisposition::NotDelivered)
    }

    /// Marks the error as `DeliveredUnverified`.
    pub fn delivered_unverified(self) -> Self {
        self.with_delivery(DeliveryDisposition::DeliveredUnverified)
    }

    /// Marks the error as `Unknown`.
    pub fn unknown_delivery(self) -> Self {
        self.with_delivery(DeliveryDisposition::Unknown)
    }

    /// A `DeadlineExceeded` / `NotDelivered` error.
    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::new(ActionErrorCode::DeadlineExceeded, message)
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.label(), self.message)
    }
}

impl std::error::Error for ActionError {}

/// A monotonic wall-clock deadline for one action.
#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    at: Instant,
}

impl Deadline {
    /// A deadline `duration` from now.
    pub fn after(duration: Duration) -> Self {
        Self {
            at: Instant::now() + duration,
        }
    }

    /// A deadline at an explicit instant.
    pub const fn from_instant(at: Instant) -> Self {
        Self { at }
    }

    /// Whether the deadline has passed.
    pub fn is_expired(self) -> bool {
        Instant::now() >= self.at
    }

    /// Time left before the deadline, saturating at zero.
    pub fn remaining(self) -> Duration {
        self.at.saturating_duration_since(Instant::now())
    }

    /// Fails with `DeadlineExceeded` / `NotDelivered` when no time remains.
    pub fn ensure_remaining(self) -> Result<(), ActionError> {
        if self.is_expired() {
            Err(ActionError::deadline_exceeded(
                "the action deadline passed before the next step could run",
            ))
        } else {
            Ok(())
        }
    }
}

/// Checks `deadline`, returning a `DeadlineExceeded` / `NotDelivered` error
/// carrying `operation` when the budget is spent.
pub fn enforce_deadline(deadline: Deadline, operation: &str) -> Result<(), ActionError> {
    deadline
        .ensure_remaining()
        .map_err(|error| error.with_detail("operation", json!(operation)))
}

/// How a rung delivers the action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepMechanism {
    /// Accessibility pattern or control message delivered to the target.
    SemanticApi,
    /// Shared synthetic input (pointer/keyboard) on the foreground desktop.
    PhysicalSynthetic,
}

/// One recorded step of a chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionStep {
    pub label: &'static str,
    pub mechanism: StepMechanism,
    pub outcome: DeliveryOutcome,
}

impl ActionStep {
    /// The rung label.
    pub const fn label(&self) -> &'static str {
        self.label
    }

    /// The mechanism the rung used.
    pub const fn mechanism(&self) -> StepMechanism {
        self.mechanism
    }

    /// The outcome the rung reported.
    pub const fn outcome(&self) -> DeliveryOutcome {
        self.outcome
    }
}

/// One mechanism a delivery chain may try: its label, the shared-desktop
/// effects it declares, how it delivers, and its run closure.
pub struct ChainRung<'a> {
    pub label: &'static str,
    pub effects: &'static [InteractionEffect],
    pub mechanism: StepMechanism,
    pub run: Box<dyn FnMut() -> Result<DeliveryOutcome, ActionError> + 'a>,
}

/// Runs `rungs` in order and returns the steps it recorded.
///
/// A rung whose effects `policy` does not permit is held back and records no
/// step. A rung that sends nothing hands over to the next one. A rung that
/// finds the element already in state, or that sends the action, ends the
/// chain whatever it read back: an acknowledged send whose effect is not seen
/// yet may still land, so no later rung may act on top of it. An error stops
/// the chain and names the prior rungs that sent nothing.
///
/// When a rung was held back and nothing settled the action, the chain is
/// `POLICY_DENIED` naming the held-back mechanisms and their effects, so the
/// caller learns which authorisation would let them act; otherwise an
/// exhausted chain is `ACTION_FAILED` with `suggestion` and the rungs tried.
pub fn execute_chain(
    rungs: &mut [ChainRung<'_>],
    policy: InteractionPolicy,
    deadline: Deadline,
    suggestion: &str,
) -> Result<Vec<ActionStep>, ActionError> {
    let mut steps = Vec::new();
    let mut withheld: Vec<(&'static str, &'static [InteractionEffect])> = Vec::new();
    for rung in rungs.iter_mut() {
        if let Err(expired) = deadline.ensure_remaining() {
            return Err(with_prior_rungs(
                expired.with_delivery(DeliveryDisposition::NotDelivered),
                &steps,
            ));
        }
        if !permitted(rung, policy) {
            withheld.push((rung.label, rung.effects));
            continue;
        }
        let outcome = (rung.run)().map_err(|error| with_prior_rungs(error, &steps))?;
        steps.push(ActionStep {
            label: rung.label,
            mechanism: rung.mechanism,
            outcome,
        });
        if outcome.settles() {
            return Ok(steps);
        }
    }
    if !withheld.is_empty() {
        return Err(mechanisms_denied(&withheld, policy, &steps));
    }
    Err(exhausted(&steps, suggestion))
}

/// An error stops the chain, so the rungs that already sent nothing are named
/// on it; otherwise the last rung's error reads as the only mechanism tried.
fn with_prior_rungs(error: ActionError, steps: &[ActionStep]) -> ActionError {
    if steps.is_empty() {
        return error;
    }
    error.with_detail(
        "prior_rungs_not_delivered",
        Value::Array(steps.iter().map(|step| Value::String(step.label.to_string())).collect()),
    )
}

fn permitted(rung: &ChainRung<'_>, policy: InteractionPolicy) -> bool {
    rung.effects.iter().all(|effect| policy.allows(*effect))
}

fn mechanisms_denied(
    withheld: &[(&'static str, &'static [InteractionEffect])],
    policy: InteractionPolicy,
    steps: &[ActionStep],
) -> ActionError {
    let labels: Vec<Value> = withheld
        .iter()
        .map(|(label, _)| Value::String((*label).to_string()))
        .collect();
    let mechanisms: Vec<Value> = withheld
        .iter()
        .map(|(label, effects)| {
            json!({
                "label": label,
                "effects": effects.iter().map(|effect| effect.label()).collect::<Vec<_>>(),
            })
        })
        .collect();
    let foreground_effect = withheld
        .iter()
        .any(|(_, effects)| effects.contains(&InteractionEffect::FocusSteal));
    let joined = withheld
        .iter()
        .map(|(label, _)| *label)
        .collect::<Vec<_>>()
        .join(" and ");
    ActionError::new(
        ActionErrorCode::PolicyDenied,
        format!("{joined} requires shared-desktop effects that the interaction policy does not allow"),
    )
    .with_suggestion("Switch operation_mode to preferred or foreground to authorise the withheld mechanisms")
    .with_details(json!({
        "operation_mode": policy.operation_mode(),
        "foreground_effect": foreground_effect,
        "mechanisms": labels,
        "withheld_mechanisms": mechanisms,
        "steps_tried": steps.iter().map(|step| step.label).collect::<Vec<_>>(),
    }))
}

fn exhausted(steps: &[ActionStep], suggestion: &str) -> ActionError {
    let tried: Vec<Value> = steps
        .iter()
        .map(|step| {
            json!({
                "label": step.label,
                "outcome": "not_delivered",
                "cause": "affordance_absent",
            })
        })
        .collect();
    ActionError::new(
        ActionErrorCode::ActionFailed,
        "No step delivered the action: every step answered false or named an affordance the element does not carry",
    )
    .with_suggestion(suggestion)
    .with_details(json!({
        "steps_tried": steps.iter().map(|step| step.label).collect::<Vec<_>>(),
        "rungs": tried,
    }))
    .not_delivered()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    const SUGGESTION: &str = "Refresh the snapshot and retry.";

    type RungShape = (&'static [InteractionEffect], StepMechanism);

    const SEMANTIC: RungShape = (&[], StepMechanism::SemanticApi);
    const FOCUS: RungShape = (&[InteractionEffect::FocusSteal], StepMechanism::PhysicalSynthetic);
    const SHARED: RungShape = (
        &[InteractionEffect::FocusSteal, InteractionEffect::PointerMove],
        StepMechanism::PhysicalSynthetic,
    );
    const CLIPBOARD: RungShape = (&[InteractionEffect::GlobalClipboard], StepMechanism::SemanticApi);

    fn strict() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict)
    }

    fn preferred() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::Preferred)
    }

    fn foreground() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::Foreground)
    }

    fn run(
        outcomes: &[Result<DeliveryOutcome, ActionError>],
        shapes: &[RungShape],
        policy: InteractionPolicy,
    ) -> (Result<Vec<ActionStep>, ActionError>, Vec<u32>) {
        let calls: Vec<Cell<u32>> = outcomes.iter().map(|_| Cell::new(0)).collect();
        let mut closures: Vec<_> = outcomes
            .iter()
            .zip(&calls)
            .map(|(outcome, calls)| {
                let outcome = outcome.clone();
                move || {
                    calls.set(calls.get() + 1);
                    outcome.clone()
                }
            })
            .collect();
        let labels = ["first", "second", "third"];
        let mut rungs: Vec<ChainRung<'_>> = closures
            .iter_mut()
            .enumerate()
            .map(|(index, run)| {
                let (effects, mechanism) = shapes.get(index).copied().unwrap_or(SEMANTIC);
                ChainRung {
                    label: labels[index],
                    effects,
                    mechanism,
                    run: Box::new(run),
                }
            })
            .collect();
        let result = execute_chain(&mut rungs, policy, Deadline::after(Duration::from_secs(5)), SUGGESTION);
        (result, calls.iter().map(Cell::get).collect())
    }

    #[test]
    fn background_strict_denies_every_shared_desktop_effect() {
        let policy = strict();
        for effect in [
            InteractionEffect::FocusSteal,
            InteractionEffect::PointerMove,
            InteractionEffect::GlobalClipboard,
        ] {
            assert!(!policy.allows(effect), "{effect:?}");
            let error = policy
                .require(effect, "test operation")
                .expect_err("strict must refuse");
            assert_eq!(error.code, ActionErrorCode::PolicyDenied);
            assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
            assert_eq!(error.details["effect_label"], json!(effect.label()));
            assert_eq!(error.details["operation_mode"], json!("background_strict"));
        }
    }

    #[test]
    fn preferred_and_foreground_allow_shared_effects_and_isolated_fails_closed() {
        for policy in [preferred(), foreground()] {
            for effect in [
                InteractionEffect::FocusSteal,
                InteractionEffect::PointerMove,
                InteractionEffect::GlobalClipboard,
            ] {
                assert!(policy.allows(effect), "{policy:?} {effect:?}");
                policy.require(effect, "test").expect("allowed");
            }
        }
        let isolated = InteractionPolicy::from_operation_mode(OperationMode::Isolated);
        for effect in [
            InteractionEffect::FocusSteal,
            InteractionEffect::PointerMove,
            InteractionEffect::GlobalClipboard,
        ] {
            assert!(!isolated.allows(effect), "isolated {effect:?}");
        }
        assert_eq!(InteractionPolicy::default().operation_mode(), OperationMode::Preferred);
    }

    #[test]
    fn the_chain_stops_at_the_first_rung_that_settles_the_action() {
        let (steps, calls) = run(
            &[
                Ok(DeliveryOutcome::NotDelivered),
                Ok(DeliveryOutcome::DeliveredVerified),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[],
            strict(),
        );
        let steps = steps.expect("chain result");
        assert_eq!(calls, [1, 1, 0]);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].outcome, DeliveryOutcome::NotDelivered);
        assert_eq!(steps[1].outcome, DeliveryOutcome::DeliveredVerified);
        assert_eq!(steps[1].mechanism, StepMechanism::SemanticApi);
    }

    #[test]
    fn a_delivered_rung_ends_the_chain_whatever_it_read_back() {
        for outcome in [
            DeliveryOutcome::DeliveredVerified,
            DeliveryOutcome::DeliveredUnverified,
            DeliveryOutcome::AlreadyInState,
        ] {
            let (steps, calls) = run(&[Ok(outcome), Ok(DeliveryOutcome::DeliveredVerified)], &[], strict());
            assert_eq!(calls[1], 0, "{outcome:?}");
            let steps = steps.expect("chain result");
            assert_eq!(steps[0].outcome, outcome, "{outcome:?}");
        }
    }

    #[test]
    fn an_element_already_in_state_ends_the_chain_without_delivery() {
        let (steps, calls) = run(
            &[
                Ok(DeliveryOutcome::AlreadyInState),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[],
            strict(),
        );
        let steps = steps.expect("chain result");
        assert_eq!(calls, [1, 0]);
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].outcome, DeliveryOutcome::AlreadyInState);
    }

    #[test]
    fn a_rung_error_stops_the_chain_and_keeps_its_own_disposition() {
        let failure = || {
            Err(ActionError::new(ActionErrorCode::ActionFailed, "provider failed")
                .with_delivery(DeliveryDisposition::Unknown))
        };
        let (error, calls) = run(
            &[
                Ok(DeliveryOutcome::NotDelivered),
                failure(),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[],
            strict(),
        );
        let error = error.expect_err("chain error");
        assert_eq!(calls, [1, 1, 0]);
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::Unknown);
        assert_eq!(error.details["prior_rungs_not_delivered"], json!(["first"]));
    }

    #[test]
    fn a_rung_the_policy_denies_is_held_back_and_named_when_nothing_was_delivered() {
        let (steps, calls) = run(
            &[
                Ok(DeliveryOutcome::DeliveredVerified),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[SHARED, SEMANTIC],
            strict(),
        );
        assert_eq!(calls, [0, 1]);
        assert_eq!(steps.expect("chain result").len(), 1);

        let (denied, calls) = run(
            &[
                Ok(DeliveryOutcome::NotDelivered),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[SEMANTIC, SHARED],
            strict(),
        );
        assert_eq!(calls, [1, 0]);
        let denied = denied.expect_err("policy denied");
        assert_eq!(denied.code, ActionErrorCode::PolicyDenied);
        assert_eq!(denied.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(denied.details["foreground_effect"], json!(true));
        assert_eq!(denied.details["mechanisms"], json!(["second"]));
        assert_eq!(denied.details["steps_tried"], json!(["first"]));
        assert_eq!(
            denied.details["withheld_mechanisms"][0]["effects"],
            json!(["focus_steal", "pointer_move"])
        );
        assert_eq!(denied.details["operation_mode"], json!("background_strict"));

        let (headed, calls) = run(&[Ok(DeliveryOutcome::DeliveredVerified)], &[SHARED], foreground());
        assert_eq!(calls, [1]);
        assert_eq!(
            headed.expect("headed chain")[0].mechanism,
            StepMechanism::PhysicalSynthetic
        );
    }

    #[test]
    fn globally_clipboard_only_rungs_are_withheld_in_strict_and_run_in_preferred() {
        let (denied, calls) = run(&[Ok(DeliveryOutcome::DeliveredVerified)], &[CLIPBOARD], strict());
        assert_eq!(calls, [0]);
        let error = denied.expect_err("strict denies clipboard");
        assert_eq!(error.code, ActionErrorCode::PolicyDenied);
        assert_eq!(
            error.details["withheld_mechanisms"][0]["effects"],
            json!(["global_clipboard"])
        );
        assert_eq!(error.details["foreground_effect"], json!(false));

        let (allowed, calls) = run(&[Ok(DeliveryOutcome::DeliveredVerified)], &[CLIPBOARD], preferred());
        assert_eq!(calls, [1]);
        assert_eq!(allowed.expect("preferred runs clipboard")[0].label, "first");
    }

    #[test]
    fn a_foreground_only_route_is_withheld_under_strict_even_when_before_a_semantic_rung() {
        let (steps, calls) = run(
            &[
                Ok(DeliveryOutcome::DeliveredVerified),
                Ok(DeliveryOutcome::DeliveredVerified),
            ],
            &[FOCUS, SEMANTIC],
            strict(),
        );
        assert_eq!(calls, [0, 1]);
        assert_eq!(steps.expect("chain result")[0].label, "second");
    }

    #[test]
    fn an_exhausted_chain_names_the_rungs_it_tried() {
        let (result, _) = run(
            &[Ok(DeliveryOutcome::NotDelivered), Ok(DeliveryOutcome::NotDelivered)],
            &[],
            strict(),
        );
        let error = result.expect_err("exhausted");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.suggestion.as_deref(), Some(SUGGESTION));
        assert_eq!(error.details["steps_tried"], json!(["first", "second"]));
    }

    #[test]
    fn an_expired_budget_stops_before_the_next_rung() {
        let deadline = Deadline::from_instant(Instant::now() - Duration::from_millis(1));
        let calls = Cell::new(0u32);
        let mut first = || {
            calls.set(calls.get() + 1);
            Ok(DeliveryOutcome::NotDelivered)
        };
        let mut second = || -> Result<DeliveryOutcome, ActionError> {
            calls.set(calls.get() + 100);
            Ok(DeliveryOutcome::DeliveredVerified)
        };
        let error = execute_chain(
            &mut [
                ChainRung {
                    label: "first",
                    effects: &[],
                    mechanism: StepMechanism::SemanticApi,
                    run: Box::new(&mut first),
                },
                ChainRung {
                    label: "second",
                    effects: &[],
                    mechanism: StepMechanism::SemanticApi,
                    run: Box::new(&mut second),
                },
            ],
            strict(),
            deadline,
            SUGGESTION,
        )
        .expect_err("expired");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn a_rung_that_sent_nothing_is_not_delivered_whatever_it_read() {
        assert_eq!(
            DeliveryOutcome::from_delivery(false, true),
            DeliveryOutcome::NotDelivered
        );
        assert_eq!(
            DeliveryOutcome::from_delivery(true, false),
            DeliveryOutcome::DeliveredUnverified
        );
        assert_eq!(
            DeliveryOutcome::from_delivery(true, true),
            DeliveryOutcome::DeliveredVerified
        );
        assert_eq!(
            DeliveryOutcome::from_read(Some(true)),
            DeliveryOutcome::DeliveredVerified
        );
        assert_eq!(
            DeliveryOutcome::from_read(Some(false)),
            DeliveryOutcome::DeliveredUnverified
        );
        assert_eq!(DeliveryOutcome::from_read(None), DeliveryOutcome::DeliveredUnverified);
        assert!(!DeliveryOutcome::NotDelivered.settles());
        assert!(DeliveryOutcome::AlreadyInState.settles());
    }

    #[test]
    fn action_error_details_merge_without_losing_keys() {
        let error = ActionError::new(ActionErrorCode::ActionFailed, "failed")
            .with_details(json!({"a": 1}))
            .with_detail("b", json!(2))
            .with_detail("c", json!(3));
        assert_eq!(error.details["a"], json!(1));
        assert_eq!(error.details["b"], json!(2));
        assert_eq!(error.details["c"], json!(3));
        let non_object = ActionError::new(ActionErrorCode::ActionFailed, "failed")
            .with_details(json!("raw"))
            .with_detail("k", json!("v"));
        assert_eq!(non_object.details["k"], json!("v"));
        assert_eq!(non_object.details["details"], json!("raw"));
    }

    #[test]
    fn deadline_enforcement_reports_operation() {
        let live = Deadline::after(Duration::from_secs(1));
        enforce_deadline(live, "test").expect("live deadline");
        let expired = Deadline::from_instant(Instant::now() - Duration::from_millis(1));
        let error = enforce_deadline(expired, "test").expect_err("expired");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(error.details["operation"], json!("test"));
        assert!(expired.is_expired());
        assert_eq!(expired.remaining(), Duration::ZERO);
    }
}
