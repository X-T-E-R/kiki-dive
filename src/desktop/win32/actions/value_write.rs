// Ported from upstream vercel-labs/agent-desktop (crates/windows/src/actions/value_write.rs:55-116)
//!
//! Native `EM_REPLACESEL`, ValuePattern, RangeValuePattern and
//! LegacyIAccessible `SetValue` writes for `SetValue` and `Clear`.
//!
//! Every rung is background: none takes the foreground with the single UIA
//! instance's `SetAutoSetFocus(false)`. Verification re-reads through the
//! `IsPassword` gate so a secure field never has its value read. Error echoes
//! carry `value_chars` counts, never the written text.

use std::time::Duration;

use serde_json::json;

use super::chain::{after_delivery, offered, poll_until, rung};
use super::delivery_chain::{ActionError, ActionStep, Deadline, DeliveryOutcome, InteractionPolicy, execute_chain};
use super::edit_replace::{NativeEditWindow, replace_text};

use super::UiaTarget;

pub const VALUE_LABEL: &str = "ValuePattern.SetValue";
pub const RANGE_LABEL: &str = "RangeValuePattern.SetValue";
pub const LEGACY_VALUE_LABEL: &str = "LegacyIAccessible.SetValue";
pub const EDIT_REPLACE_LABEL: &str = "Win32.EM_REPLACESEL";

const VALUE_WRITE_SUGGESTION: &str =
    "Refresh the snapshot and retry, or target a writable Value or RangeValue control.";

/// How long a Legacy `SetValue` gets to show the value before the write counts
/// as acknowledged with no observed effect and ends the chain unverified.
const LEGACY_SETTLE: Duration = Duration::from_millis(600);

/// Value access the write ladder needs, backed by the single UI Automation
/// instance (`cua_a11y::win32_uia_bridge::Win32UiaBridge`).
///
/// Every method is read-only on the desktop except the four `set_*` calls;
/// none of them takes the foreground, moves the pointer or touches the
/// clipboard.
pub trait UiaValueBackend {
    /// Fail-closed UIPI target integrity check run before any write attempt.
    /// Defaults to the production Win32 UIPI pre-flight on `target.window_hwnd`.
    fn verify_target_uipi(&self, target: &UiaTarget, operation: &str) -> Result<(), ActionError> {
        crate::desktop::win32::uipi::check_target_integrity(target.window_hwnd, operation)
    }

    /// The element's native Edit/RichEdit window when it is one of the
    /// element's verified process, else `None`.
    fn native_edit_window(&self, target: &UiaTarget) -> Result<Option<NativeEditWindow>, ActionError>;

    /// The element's window class name, when it has one.
    fn class_name(&self, target: &UiaTarget) -> Result<Option<String>, ActionError>;

    /// UIA `IsPassword`; when true (or unreadable/unknown) the value must not
    /// be read back.
    fn is_password_element(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// Whether a writable ValuePattern is advertised.
    fn value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// Whether a writable RangeValuePattern is advertised.
    fn range_value_pattern_writable(&self, target: &UiaTarget) -> Result<bool, ActionError>;

    /// `ValuePattern.SetValue`. `Ok(true)` delivered, `Ok(false)` affordance
    /// absent (try the next rung), `Err` stops the chain.
    fn set_value_pattern(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError>;

    /// `RangeValuePattern.SetValue`.
    fn set_range_value_pattern(&self, target: &UiaTarget, value: f64) -> Result<bool, ActionError>;

    /// `LegacyIAccessible.SetValue`.
    fn set_legacy_value(&self, target: &UiaTarget, value: &str) -> Result<bool, ActionError>;

    /// `IsPassword`-gated ValuePattern read back. `Ok(None)` means the value
    /// was withheld (secure or unreadable); never call an ungated read.
    fn read_value_gated(&self, target: &UiaTarget) -> Result<Option<String>, ActionError>;

    /// `IsPassword`-gated RangeValuePattern read back.
    fn read_numeric_value(&self, target: &UiaTarget) -> Result<Option<f64>, ActionError>;
}

/// Clears the element's value through the same ladder as [`set_value_steps`].
pub fn clear_steps(
    backend: &dyn UiaValueBackend,
    target: &UiaTarget,
    policy: InteractionPolicy,
    deadline: Deadline,
) -> Result<Vec<ActionStep>, ActionError> {
    set_value_steps(backend, target, "", policy, deadline)
}

/// Writes `value` into a native edit control as an edit first, so the
/// control's owner sees a change, then through ValuePattern or
/// RangeValuePattern, then LegacyIAccessible `SetValue` as the fallback. None
/// of them takes the foreground, so every policy runs the same order. Every
/// delivery is verified by re-reading the value through the `IsPassword` gate.
pub fn set_value_steps(
    backend: &dyn UiaValueBackend,
    target: &UiaTarget,
    value: &str,
    policy: InteractionPolicy,
    deadline: Deadline,
) -> Result<Vec<ActionStep>, ActionError> {
    backend
        .verify_target_uipi(target, "set_value")
        .map_err(|error| attach_value_chars(error, value))?;
    let parsed = parse_finite_f64(value);
    let text_ok = backend.value_pattern_writable(target)?;
    let range_ok = backend.range_value_pattern_writable(target)? && parsed.is_some();
    let observe = |delivered: bool| -> Result<DeliveryOutcome, ActionError> {
        if !delivered {
            return Ok(DeliveryOutcome::NotDelivered);
        }
        let verified = match parsed.filter(|_| !text_ok) {
            Some(target_value) => gated_pattern_range_equals(backend, target, target_value),
            None => gated_pattern_value_equals(backend, target, value),
        }
        .map_err(after_delivery)?;
        Ok(DeliveryOutcome::from_read(verified))
    };
    let mut legacy = || {
        if !backend.set_legacy_value(target, value)? {
            return Ok(DeliveryOutcome::NotDelivered);
        }
        let mut last: Result<Option<bool>, ActionError> = Ok(None);
        poll_until(deadline, LEGACY_SETTLE, || {
            last = match parsed.filter(|_| !text_ok) {
                Some(target_value) => gated_pattern_range_equals(backend, target, target_value),
                None => gated_pattern_value_equals(backend, target, value),
            };
            !matches!(last, Ok(Some(false)))
        });
        Ok(DeliveryOutcome::from_read(last.map_err(after_delivery)?))
    };
    let edit = if text_ok {
        backend.native_edit_window(target)?
    } else {
        None
    };
    let mut replace = || match &edit {
        Some(window) => observe(replace_text(window, value, deadline)?),
        None => Ok(DeliveryOutcome::NotDelivered),
    };
    let mut text = || observe(backend.set_value_pattern(target, value)?);
    let mut range = || match parsed {
        Some(target_value) => observe(backend.set_range_value_pattern(target, target_value)?),
        None => Ok(DeliveryOutcome::NotDelivered),
    };
    execute_chain(
        &mut offered([
            rung(EDIT_REPLACE_LABEL, edit.is_some(), false, &mut replace),
            rung(VALUE_LABEL, text_ok, false, &mut text),
            rung(RANGE_LABEL, range_ok, false, &mut range),
            rung(LEGACY_VALUE_LABEL, text_ok || range_ok, false, &mut legacy),
        ]),
        policy,
        deadline,
        VALUE_WRITE_SUGGESTION,
    )
    .map_err(|error| attach_value_chars(error, value))
}

/// Parses a finite `f64`, rejecting NaN and infinities.
pub fn parse_finite_f64(value: &str) -> Option<f64> {
    value.parse::<f64>().ok().filter(|number| number.is_finite())
}

/// A RichEdit control always ends its text with a paragraph mark, so writing
/// `abc` reads back `abc\r`; the mark is not part of the written value.
pub fn without_terminal_paragraph(text: String, expected: &str) -> String {
    match text.strip_suffix('\r') {
        Some(stripped) if !expected.ends_with('\r') => stripped.to_string(),
        _ => text,
    }
}

/// `IsPassword`-gated ValuePattern read back comparison. The only place the
/// ladder compares a written string with a read-back value.
pub fn gated_pattern_value_equals(
    backend: &dyn UiaValueBackend,
    target: &UiaTarget,
    expected: &str,
) -> Result<Option<bool>, ActionError> {
    if backend.is_password_element(target)? {
        return Ok(None);
    }
    let Some(observed) = backend.read_value_gated(target)? else {
        return Ok(None);
    };
    let rich_edit = backend
        .class_name(target)?
        .is_some_and(|class| is_rich_edit_class(&class));
    let observed = if rich_edit {
        without_terminal_paragraph(observed, expected)
    } else {
        observed
    };
    Ok(Some(observed == expected))
}

/// `IsPassword`-gated RangeValuePattern read back comparison.
pub fn gated_pattern_range_equals(
    backend: &dyn UiaValueBackend,
    target: &UiaTarget,
    expected: f64,
) -> Result<Option<bool>, ActionError> {
    if backend.is_password_element(target)? {
        return Ok(None);
    }
    Ok(backend.read_numeric_value(target)?.map(|observed| observed == expected))
}

fn is_rich_edit_class(class: &str) -> bool {
    class
        .split('.')
        .any(|token| token.to_ascii_lowercase().starts_with("richedit"))
}

fn attach_value_chars(error: ActionError, value: &str) -> ActionError {
    error.with_detail("value_chars", json!(value.chars().count()))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::*;
    use crate::desktop::win32::actions::delivery_chain::{ActionErrorCode, DeliveryDisposition};
    use crate::desktop::win32::actions::edit_replace::test_support::EditFixture;
    use cua_contract::OperationMode;

    #[derive(Default)]
    struct FakeBackend {
        uipi_error: Option<ActionError>,
        class_name: Option<String>,
        native_edit: Option<NativeEditWindow>,
        password: bool,
        value_writable: bool,
        range_writable: bool,
        value_set: Option<Result<bool, ActionError>>,
        range_set: Option<Result<bool, ActionError>>,
        legacy_set: Option<Result<bool, ActionError>>,
        value_read: RefCell<Option<Result<Option<String>, ActionError>>>,
        numeric_read: RefCell<Option<Result<Option<f64>, ActionError>>>,
        calls: RefCell<Vec<&'static str>>,
    }

    impl FakeBackend {
        fn record(&self, call: &'static str) {
            self.calls.borrow_mut().push(call);
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.borrow().clone()
        }
    }

    impl UiaValueBackend for FakeBackend {
        fn verify_target_uipi(&self, _target: &UiaTarget, _operation: &str) -> Result<(), ActionError> {
            match &self.uipi_error {
                Some(error) => Err(error.clone()),
                None => Ok(()),
            }
        }

        fn native_edit_window(&self, _target: &UiaTarget) -> Result<Option<NativeEditWindow>, ActionError> {
            self.record("native_edit_window");
            Ok(self.native_edit)
        }

        fn class_name(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
            Ok(self.class_name.clone())
        }

        fn is_password_element(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            self.record("is_password");
            Ok(self.password)
        }

        fn value_pattern_writable(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            self.record("value_pattern_writable");
            Ok(self.value_writable)
        }

        fn range_value_pattern_writable(&self, _target: &UiaTarget) -> Result<bool, ActionError> {
            self.record("range_value_pattern_writable");
            Ok(self.range_writable)
        }

        fn set_value_pattern(&self, _target: &UiaTarget, _value: &str) -> Result<bool, ActionError> {
            self.record("set_value_pattern");
            self.value_set.clone().unwrap_or(Ok(false))
        }

        fn set_range_value_pattern(&self, _target: &UiaTarget, _value: f64) -> Result<bool, ActionError> {
            self.record("set_range_value_pattern");
            self.range_set.clone().unwrap_or(Ok(false))
        }

        fn set_legacy_value(&self, _target: &UiaTarget, _value: &str) -> Result<bool, ActionError> {
            self.record("set_legacy_value");
            self.legacy_set.clone().unwrap_or(Ok(false))
        }

        fn read_value_gated(&self, _target: &UiaTarget) -> Result<Option<String>, ActionError> {
            self.record("read_value_gated");
            self.value_read.borrow().clone().unwrap_or(Ok(None))
        }

        fn read_numeric_value(&self, _target: &UiaTarget) -> Result<Option<f64>, ActionError> {
            self.record("read_numeric_value");
            self.numeric_read.borrow().clone().unwrap_or(Ok(None))
        }
    }

    fn target() -> UiaTarget {
        UiaTarget {
            window_hwnd: 0x100,
            pid: 42,
            handle: 7,
        }
    }

    fn strict() -> InteractionPolicy {
        InteractionPolicy::from_operation_mode(OperationMode::BackgroundStrict)
    }

    fn deadline() -> Deadline {
        Deadline::after(Duration::from_secs(5))
    }

    #[test]
    fn parse_finite_rejects_nan_and_non_numeric() {
        assert_eq!(parse_finite_f64("77"), Some(77.0));
        assert!(parse_finite_f64("abc").is_none());
        assert!(parse_finite_f64("NaN").is_none());
        assert!(parse_finite_f64("inf").is_none());
    }

    #[test]
    fn a_rich_edit_terminal_paragraph_mark_is_not_part_of_the_read_value() {
        assert_eq!(without_terminal_paragraph("abc\r".into(), "abc"), "abc");
        assert_eq!(without_terminal_paragraph("\r".into(), ""), "");
        assert_eq!(without_terminal_paragraph("abc\r".into(), "abc\r"), "abc\r");
        assert_eq!(without_terminal_paragraph("abc".into(), "abc"), "abc");
    }

    #[test]
    fn value_pattern_is_the_first_rung_without_a_native_edit_and_stops_the_chain() {
        let backend = FakeBackend {
            value_writable: true,
            range_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("hello".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "hello", strict(), deadline()).expect("value write");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].label, VALUE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredVerified);
        let calls = backend.calls();
        assert!(calls.contains(&"set_value_pattern"));
        assert!(!calls.contains(&"set_range_value_pattern"));
        assert!(!calls.contains(&"set_legacy_value"));
    }

    #[test]
    fn value_that_reads_back_differently_is_delivered_unverified_and_stops() {
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("other".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "hello", strict(), deadline()).expect("value write");
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredUnverified);
        assert!(!backend.calls().contains(&"set_legacy_value"));
    }

    #[test]
    fn range_value_is_used_for_a_finite_number_when_value_pattern_is_not_writable() {
        let backend = FakeBackend {
            value_writable: false,
            range_writable: true,
            range_set: Some(Ok(true)),
            numeric_read: RefCell::new(Some(Ok(Some(42.0)))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "42", strict(), deadline()).expect("range write");
        assert_eq!(steps[0].label, RANGE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredVerified);
        assert!(backend.calls().contains(&"set_range_value_pattern"));
        assert!(!backend.calls().contains(&"set_value_pattern"));
    }

    #[test]
    fn non_numeric_value_never_offers_the_range_rung_and_falls_back_to_legacy() {
        let backend = FakeBackend {
            value_writable: true,
            range_writable: true,
            value_set: Some(Ok(false)),
            legacy_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("abc".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "abc", strict(), deadline()).expect("legacy write");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].label, VALUE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::NotDelivered);
        assert_eq!(steps[1].label, LEGACY_VALUE_LABEL);
        assert_eq!(steps[1].outcome, DeliveryOutcome::DeliveredVerified);
        assert!(!backend.calls().contains(&"set_range_value_pattern"));
        assert!(!backend.calls().contains(&"read_numeric_value"));
    }

    #[test]
    fn legacy_fallback_runs_after_value_pattern_reports_affordance_absent() {
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(false)),
            legacy_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("fallback".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "fallback", strict(), deadline()).expect("legacy fallback");
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].label, VALUE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::NotDelivered);
        assert_eq!(steps[1].label, LEGACY_VALUE_LABEL);
        assert_eq!(steps[1].outcome, DeliveryOutcome::DeliveredVerified);
    }

    #[test]
    fn rich_edit_terminal_paragraph_is_normalized_during_verification() {
        let backend = FakeBackend {
            class_name: Some("RichEdit20W".into()),
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("abc\r".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "abc", strict(), deadline()).expect("rich edit write");
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredVerified);
    }

    #[test]
    fn password_field_withholds_the_read_and_reports_unverified() {
        let backend = FakeBackend {
            password: true,
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("secret-marker-zz".into())))),
            ..Default::default()
        };
        let steps =
            set_value_steps(&backend, &target(), "secret-marker-zz", strict(), deadline()).expect("password write");
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredUnverified);
        assert!(
            !backend.calls().contains(&"read_value_gated"),
            "IsPassword gate must prevent any readback call"
        );
    }

    #[test]
    fn readback_returning_none_is_unverified_not_verified() {
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(None))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "hidden", strict(), deadline()).expect("write");
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredUnverified);
    }

    #[test]
    fn a_readback_failure_after_delivery_is_unverified_and_echoes_only_value_chars() {
        let secret = "sentinel-plaintext-marker-9182";
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Err(ActionError::new(
                ActionErrorCode::Backend,
                "ValuePattern.CurrentValue failed",
            )))),
            ..Default::default()
        };
        let error = set_value_steps(&backend, &target(), secret, strict(), deadline()).expect_err("readback failure");
        assert_eq!(error.code, ActionErrorCode::Backend);
        assert_eq!(error.delivery, DeliveryDisposition::DeliveredUnverified);
        assert_eq!(error.details["value_chars"], json!(secret.chars().count()));
        let rendered = serde_json::to_string(&error).expect("serialize error");
        assert!(!rendered.contains(secret), "{rendered}");
    }

    #[test]
    fn exhausted_write_ladder_echoes_only_value_chars_never_the_written_text() {
        let secret = "pw-sentinel-31337";
        let backend = FakeBackend {
            value_writable: false,
            range_writable: false,
            ..Default::default()
        };
        let error = set_value_steps(&backend, &target(), secret, strict(), deadline()).expect_err("no rung available");
        assert_eq!(error.code, ActionErrorCode::ActionFailed);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["value_chars"], json!(secret.chars().count()));
        assert!(!serde_json::to_string(&error).unwrap().contains(secret));
    }

    #[test]
    fn a_failing_setter_stops_the_chain_immediately_and_keeps_its_details() {
        let backend = FakeBackend {
            value_writable: true,
            legacy_set: Some(Ok(true)),
            value_set: Some(Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                "ValuePattern.SetValue denied",
            )
            .unknown_delivery())),
            value_read: RefCell::new(Some(Ok(Some("abc".into())))),
            ..Default::default()
        };
        let error = set_value_steps(&backend, &target(), "abc", strict(), deadline()).expect_err("setter error");
        assert_eq!(error.delivery, DeliveryDisposition::Unknown);
        assert_eq!(error.details["value_chars"], json!(3));
        assert!(!backend.calls().contains(&"set_legacy_value"));
    }

    #[test]
    fn native_edit_rung_runs_first_and_replaces_the_control_in_place() {
        let fixture = EditFixture::new("initial");
        fixture.set_text("old value");
        let hwnd = fixture.edit as isize;
        let backend = FakeBackend {
            class_name: Some("Edit".into()),
            native_edit: Some(NativeEditWindow {
                hwnd,
                expected_pid: std::process::id(),
                expected_root_hwnd: fixture.parent as isize,
            }),
            value_writable: true,
            value_set: Some(Err(ActionError::new(
                ActionErrorCode::ActionFailed,
                "ValuePattern must not be reached after EM_REPLACESEL succeeds",
            ))),
            value_read: RefCell::new(Some(Ok(Some("new value".into())))),
            ..Default::default()
        };
        let steps = set_value_steps(&backend, &target(), "new value", strict(), deadline()).expect("native edit write");
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].label, EDIT_REPLACE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredVerified);
        assert_eq!(fixture.text(), "new value");
        let calls = backend.calls();
        assert!(calls.contains(&"read_value_gated"));
        assert!(!calls.contains(&"set_value_pattern"));
    }

    #[test]
    fn a_native_edit_error_stops_before_value_pattern() {
        let backend = FakeBackend {
            native_edit: Some(NativeEditWindow {
                hwnd: 0,
                expected_pid: 42,
                expected_root_hwnd: 0,
            }),
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("abc".into())))),
            ..Default::default()
        };
        let error = set_value_steps(&backend, &target(), "abc", strict(), deadline()).expect_err("invalid edit window");
        assert_eq!(error.code, ActionErrorCode::InvalidArgs);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert!(!backend.calls().contains(&"set_value_pattern"));
        assert_eq!(error.details["value_chars"], json!(3));
    }

    #[test]
    fn clear_steps_writes_the_empty_string_through_the_same_ladder() {
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some(String::new())))),
            ..Default::default()
        };
        let steps = clear_steps(&backend, &target(), strict(), deadline()).expect("clear");
        assert_eq!(steps[0].label, VALUE_LABEL);
        assert_eq!(steps[0].outcome, DeliveryOutcome::DeliveredVerified);
        assert_eq!(
            backend.calls(),
            vec![
                "value_pattern_writable",
                "range_value_pattern_writable",
                "native_edit_window",
                "set_value_pattern",
                "is_password",
                "read_value_gated",
            ]
        );
    }

    #[test]
    fn expired_deadline_is_refused_before_any_rung_runs() {
        let backend = FakeBackend {
            value_writable: true,
            value_set: Some(Ok(true)),
            value_read: RefCell::new(Some(Ok(Some("abc".into())))),
            ..Default::default()
        };
        let expired = Deadline::from_instant(Instant::now() - Duration::from_millis(1));
        let error = set_value_steps(&backend, &target(), "abc", strict(), expired).expect_err("expired deadline");
        assert_eq!(error.code, ActionErrorCode::DeadlineExceeded);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert!(!backend.calls().contains(&"set_value_pattern"));
    }

    #[test]
    fn error_details_keep_existing_keys_when_value_chars_is_attached() {
        let error =
            ActionError::new(ActionErrorCode::ActionFailed, "failed").with_details(json!({"steps_tried": ["a"]}));
        let error = attach_value_chars(error, "héllo");
        assert_eq!(error.details["steps_tried"], json!(["a"]));
        assert_eq!(error.details["value_chars"], Value::from(5));
    }

    #[test]
    fn unreadable_uipi_target_refuses_set_value_with_zero_writes() {
        use crate::desktop::win32::uipi::{TargetIntegrity, UIPI_ELEVATED_WINDOW_CODE, evaluate_target_integrity};

        let fixture = EditFixture::new("untouched");
        let uipi_err = evaluate_target_integrity(0x2000, false, TargetIntegrity::Unreadable(5), 0x10, 99, "set_value")
            .expect_err("unreadable token must fail closed");
        let backend = FakeBackend {
            uipi_error: Some(uipi_err),
            native_edit: Some(fixture.window()),
            value_writable: true,
            value_set: Some(Ok(true)),
            ..Default::default()
        };
        let error = set_value_steps(&backend, &target(), "blocked", strict(), deadline())
            .expect_err("UIPI failure must block set_value");
        assert_eq!(error.code, ActionErrorCode::PermissionDenied);
        assert_eq!(error.delivery, DeliveryDisposition::NotDelivered);
        assert_eq!(error.details["code"], json!(UIPI_ELEVATED_WINDOW_CODE));
        assert!(backend.calls().is_empty(), "zero probes or writes after UIPI refusal");
        assert_eq!(fixture.text(), "untouched");
    }
}
