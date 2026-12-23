// Ported from upstream vercel-labs/agent-desktop (crates/windows/src/actions/chain.rs:47-90)
//!
//! Windows rungs for the core delivery chain (`execute_chain`).
//!
//! Each rung names one mechanism, whether the live element offers it, and
//! which shared-desktop effects it declares. The single UIA instance runs with
//! `SetAutoSetFocus(false)`, so a control pattern call takes no foreground.
//! Only a rung that declares an effect (`FocusSteal`, `PointerMove`,
//! `GlobalClipboard`) is gated by the interaction policy; every other rung
//! runs under every policy, in the order listed. The chain stops at the first
//! rung that delivers or finds the target already satisfied, and refuses with
//! `POLICY_DENIED` when nothing was delivered and a rung was held back.

use std::time::{Duration, Instant};

use super::delivery_chain::{
    ActionError, ActionStep, ChainRung, Deadline, DeliveryDisposition, DeliveryOutcome, InteractionEffect,
    InteractionPolicy, StepMechanism,
};

/// The shared-desktop effect a rung that still takes the foreground declares.
pub const TAKES_FOREGROUND: &[InteractionEffect] = &[InteractionEffect::FocusSteal];

/// The effects of a shared foreground click: it moves the pointer and takes
/// the foreground.
pub const SHARED_FOREGROUND_EFFECTS: &[InteractionEffect] =
    &[InteractionEffect::FocusSteal, InteractionEffect::PointerMove];

/// The effect of touching the user's global clipboard.
pub const GLOBAL_CLIPBOARD_EFFECTS: &[InteractionEffect] = &[InteractionEffect::GlobalClipboard];

const POLL_SLICE: Duration = Duration::from_millis(25);

/// Re-reads until `reached` holds or `cap`, bounded by the deadline, passes.
/// It reads at least once, so an expired deadline still reports what it saw.
pub fn poll_until(deadline: Deadline, cap: Duration, mut reached: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        let observed = reached();
        if observed || deadline.is_expired() {
            return observed;
        }
        let elapsed = start.elapsed();
        if elapsed >= cap {
            return false;
        }
        let slice = POLL_SLICE.min(cap - elapsed).min(deadline.remaining());
        if slice.is_zero() {
            return observed;
        }
        std::thread::sleep(slice);
    }
}

/// Whether `policy` lets a route that takes the foreground run: the check
/// `execute_chain` applies to a rung built with `takes_foreground`, for a
/// caller that gates a route outside a chain.
pub fn foreground_route_allowed(policy: InteractionPolicy) -> bool {
    TAKES_FOREGROUND.iter().all(|effect| policy.allows(*effect))
}

/// One rung of a Windows chain, or none when the live element does not offer
/// the mechanism, so a mechanism the element lacks records no step.
pub fn rung<'a>(
    label: &'static str,
    available: bool,
    takes_foreground: bool,
    run: &'a mut dyn FnMut() -> Result<DeliveryOutcome, ActionError>,
) -> Option<ChainRung<'a>> {
    rung_with_effects(
        label,
        available,
        if takes_foreground { TAKES_FOREGROUND } else { &[] },
        StepMechanism::SemanticApi,
        run,
    )
}

/// One rung of a Windows chain with explicit declared effects and mechanism.
pub fn rung_with_effects<'a>(
    label: &'static str,
    available: bool,
    effects: &'static [InteractionEffect],
    mechanism: StepMechanism,
    run: &'a mut dyn FnMut() -> Result<DeliveryOutcome, ActionError>,
) -> Option<ChainRung<'a>> {
    available.then(|| ChainRung {
        label,
        effects,
        mechanism,
        run: Box::new(run),
    })
}

/// The rungs the element offers, in order, for `execute_chain`.
pub fn offered<const N: usize>(rungs: [Option<ChainRung<'_>>; N]) -> Vec<ChainRung<'_>> {
    rungs.into_iter().flatten().collect()
}

/// Re-dispositions an error raised after a rung already mutated the control.
/// The caller has positive evidence of delivery, so the retry permission the
/// inner error carried no longer describes the world the caller is in.
pub fn after_delivery(error: ActionError) -> ActionError {
    error.with_delivery(DeliveryDisposition::DeliveredUnverified)
}

/// Convenience for callers that keep only steps: whether the recorded chain
/// settled the action.
pub fn chain_settled(steps: &[ActionStep]) -> bool {
    steps.last().is_some_and(|step| step.outcome.settles())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::desktop::win32::actions::delivery_chain::{ActionErrorCode, execute_chain};
    use cua_contract::OperationMode;

    #[test]
    fn foreground_routes_follow_the_policy() {
        let strict = InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict);
        let preferred = InteractionPolicy::from_operation_mode(OperationMode::Preferred);
        let foreground = InteractionPolicy::from_operation_mode(OperationMode::Foreground);
        assert!(!foreground_route_allowed(strict));
        assert!(foreground_route_allowed(preferred));
        assert!(foreground_route_allowed(foreground));
    }

    #[test]
    fn rung_is_offered_only_when_the_element_supports_it() {
        let mut first = || Ok(DeliveryOutcome::DeliveredVerified);
        let mut second = || Ok(DeliveryOutcome::DeliveredVerified);
        let mut third = || Ok(DeliveryOutcome::DeliveredVerified);
        assert!(rung("A", false, false, &mut first).is_none());
        let built = rung("A", true, false, &mut second).expect("offered");
        assert!(built.effects.is_empty());
        assert_eq!(built.mechanism, StepMechanism::SemanticApi);
        let built = rung("A", true, true, &mut third).expect("offered");
        assert_eq!(built.effects, TAKES_FOREGROUND);
        let mut fourth = || Ok(DeliveryOutcome::DeliveredVerified);
        let mut fifth = || Ok(DeliveryOutcome::DeliveredVerified);
        let offered = offered([rung("A", false, false, &mut fourth), rung("B", true, false, &mut fifth)]);
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].label, "B");
    }

    #[test]
    fn after_delivery_marks_the_error_delivered_unverified() {
        let error = ActionError::new(ActionErrorCode::ActionFailed, "send failed");
        let error = after_delivery(error);
        assert_eq!(error.delivery, DeliveryDisposition::DeliveredUnverified);
    }

    #[test]
    fn poll_until_reads_at_least_once_even_on_an_expired_deadline() {
        let expired = Deadline::from_instant(Instant::now() - Duration::from_millis(1));
        let reads = Cell::new(0u32);
        let reached = poll_until(expired, Duration::from_millis(100), || {
            reads.set(reads.get() + 1);
            false
        });
        assert!(!reached);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn poll_until_returns_immediately_when_reached() {
        let live = Deadline::after(Duration::from_secs(5));
        let reads = Cell::new(0u32);
        let reached = poll_until(live, Duration::from_millis(100), || {
            reads.set(reads.get() + 1);
            true
        });
        assert!(reached);
        assert_eq!(reads.get(), 1);
    }

    #[test]
    fn poll_until_retries_until_the_cap_passes() {
        let live = Deadline::after(Duration::from_secs(5));
        let reads = Cell::new(0u32);
        let start = Instant::now();
        let reached = poll_until(live, Duration::from_millis(60), || {
            let next = reads.get() + 1;
            reads.set(next);
            next >= 2
        });
        assert!(reached);
        assert_eq!(reads.get(), 2);
        assert!(start.elapsed() < Duration::from_millis(500));
        let capped = poll_until(live, Duration::from_millis(10), || false);
        assert!(!capped);
    }

    #[test]
    fn a_foreground_rung_is_withheld_under_strict_and_runs_under_foreground() {
        let strict = InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict);
        let foreground = InteractionPolicy::from_operation_mode(OperationMode::Foreground);
        let calls = Cell::new(0u32);
        let mut run = || {
            calls.set(calls.get() + 1);
            Ok(DeliveryOutcome::DeliveredVerified)
        };
        let error = execute_chain(
            &mut offered([rung("Fg", true, true, &mut run)]),
            strict,
            Deadline::after(Duration::from_secs(1)),
            "try headed",
        )
        .expect_err("strict refuses");
        assert_eq!(error.code, ActionErrorCode::PolicyDenied);
        assert_eq!(calls.get(), 0);
        let steps = execute_chain(
            &mut offered([rung("Fg", true, true, &mut run)]),
            foreground,
            Deadline::after(Duration::from_secs(1)),
            "try headed",
        )
        .expect("foreground runs");
        assert_eq!(calls.get(), 1);
        assert_eq!(steps[0].label, "Fg");
        assert!(chain_settled(&steps));
    }
}
