use divekit_contract::{CoexistencePolicy, SessionState};
use divekit_desktop::{
    control::{PhysicalInputAction, PhysicalInputTracker, coexistence::PHYSICAL_KEY_ESTOP},
    desktop::{InputEvent, InputKind, InputSource},
};
use tokio::time::Instant;

fn phys(kind: InputKind, at: Instant) -> InputEvent {
    InputEvent {
        source: InputSource::Physical,
        at,
        server_time_ms: None,
        kind,
    }
}

#[test]
fn control_config_preserves_custom_coexistence_deadband_and_double_escape_setting() {
    let mut app = crate::config::AppConfig::default();
    app.control.coexistence = CoexistencePolicy {
        operation_mode: divekit_contract::OperationMode::Foreground,
        auto_yield: true,
        deadband_px: 150,
    };
    app.ui.hotkeys.double_escape_estop = false;

    let cfg = crate::control::ControlConfig::from(&app);
    assert_eq!(cfg.coexistence.deadband_px, 150);
    assert!(cfg.coexistence.auto_yield);
    assert!((cfg.deadband_px - 150.0).abs() < f64::EPSILON);
    assert!(cfg.double_escape_window.is_zero());

    let mut tracker = PhysicalInputTracker::with_double_escape_window(cfg.double_escape_window);
    assert!(!tracker.double_escape_estop_enabled());
    let now = Instant::now();
    // 149px is below custom 150px deadband (not overwritten by hardcoded 6.0).
    assert_eq!(
        tracker.evaluate_with_deadband(
            &cfg.coexistence,
            Some(cfg.deadband_px),
            &phys(InputKind::Motion { dx: 149.0, dy: 0.0 }, now),
            SessionState::Running,
            true,
            true,
            false,
        ),
        PhysicalInputAction::Ignore
    );
    // 151px exceeds custom 150px deadband.
    assert_eq!(
        tracker.evaluate_with_deadband(
            &cfg.coexistence,
            Some(cfg.deadband_px),
            &phys(InputKind::Motion { dx: 151.0, dy: 0.0 }, now),
            SessionState::Running,
            true,
            true,
            false,
        ),
        PhysicalInputAction::Pause
    );
}

#[test]
fn custom_rebound_estop_hotkey_triggers_stop_even_when_auto_yield_disabled() {
    let mut app = crate::config::AppConfig::default();
    app.control.coexistence.auto_yield = false;
    app.ui.hotkeys.estop = "Alt+Ctrl+F12".to_owned();
    app.ui.hotkeys.double_escape_estop = false;

    let cfg = crate::control::ControlConfig::from(&app);
    assert_eq!(cfg.estop_hotkey.as_deref(), Some("Alt+Ctrl+F12"));
    let mut tracker = PhysicalInputTracker::with_estop_config(cfg.estop_hotkey.as_deref(), cfg.double_escape_window);
    let now = Instant::now();

    // Default chord no longer stops after rebind.
    assert_eq!(
        tracker.evaluate(
            &cfg.coexistence,
            &phys(
                InputKind::Key {
                    key: PHYSICAL_KEY_ESTOP.into(),
                    pressed: true
                },
                now
            ),
            SessionState::Running,
            true,
            false,
            false,
        ),
        PhysicalInputAction::Ignore
    );

    // Rebound chord triggers Stop regardless of modifier ordering.
    assert_eq!(
        tracker.evaluate(
            &cfg.coexistence,
            &phys(
                InputKind::Key {
                    key: "Ctrl+Alt+F12".into(),
                    pressed: true
                },
                now
            ),
            SessionState::Running,
            true,
            false,
            false,
        ),
        PhysicalInputAction::Stop
    );

    // Synthetic event never triggers Stop.
    let synth = InputEvent {
        server_time_ms: None,
        source: InputSource::Synthetic,
        at: now,
        kind: InputKind::Key {
            key: "Ctrl+Alt+F12".into(),
            pressed: true,
        },
    };
    assert_eq!(
        tracker.evaluate(&cfg.coexistence, &synth, SessionState::Running, true, false, false),
        PhysicalInputAction::Ignore
    );
}
