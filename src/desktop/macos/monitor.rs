use super::*;
use core_graphics::event::{CGEventTap, CGEventTapOptions, CGEventTapPlacement, CallbackResult};
use std::{cell::Cell, ffi::c_void, sync::OnceLock, time::Duration};

unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, once: u8) -> i32;
}

const MIN_TAP_LIFETIME: Duration = Duration::from_millis(250);
static HOVER_WAKE_HOOK: OnceLock<fn()> = OnceLock::new();

#[expect(
    dead_code,
    reason = "Form B overlay wiring may register this hook; Form A stays free of crate::overlay"
)]
pub(crate) fn register_hover_wake_hook(hook: fn()) {
    let _ = HOVER_WAKE_HOOK.set(hook);
}

fn invoke_hover_wake() {
    if let Some(hook) = HOVER_WAKE_HOOK.get() {
        hook();
    } else {
        #[cfg(all(feature = "byok", feature = "i18n"))]
        crate::overlay::NativeOverlay::wake_hover();
    }
}

const UNNAMED_KEY: &str = "Key";
const HOTKEY_MODIFIERS: [(Flags, &str); 4] = [
    (Flags::CGEventFlagControl, "Ctrl"),
    (Flags::CGEventFlagAlternate, "Alt"),
    (Flags::CGEventFlagShift, "Shift"),
    (Flags::CGEventFlagCommand, "Meta"),
];

/// Names a key the way the hotkey tracker expects: a bare modifier, a full
/// chord, or a lone non-printable key. Plain typing stays anonymous.
fn reported_key(code: u16, flags: Flags) -> String {
    let own = modifier(code);
    if let Some((_, name)) = HOTKEY_MODIFIERS.iter().find(|(flag, _)| *flag == own) {
        return (*name).into();
    }
    let Some(name) = key_name(code) else {
        return UNNAMED_KEY.into();
    };
    let mut parts: Vec<&str> = HOTKEY_MODIFIERS
        .iter()
        .filter(|(flag, _)| flags.contains(*flag))
        .map(|(_, name)| *name)
        .collect();
    if parts.is_empty() && name.len() == 1 {
        return UNNAMED_KEY.into();
    }
    parts.push(name);
    parts.join("+")
}

fn classify(event: &CGEvent, kind: Event, screens: &[Screen]) -> Option<InputEvent> {
    use Event::*;
    let source = if event.get_integer_value_field(Field::EVENT_SOURCE_USER_DATA) == marker() {
        InputSource::Synthetic
    } else {
        InputSource::Physical
    };
    let kind = match kind {
        MouseMoved | LeftMouseDragged | RightMouseDragged | OtherMouseDragged => {
            let loc = event.location();
            let wake_hover = HUD.lock().unwrap_or_else(|e| e.into_inner()).visible.is_some_and(|h| {
                h.pill_surface.is_some_and(|s| s.contains(&loc))
                    && h.pill_ignoring != !h.pill.is_some_and(|p| p.contains(&loc))
            });
            if wake_hover {
                invoke_hover_wake();
            }
            let scale = screens
                .iter()
                .find(|s| s.points.contains(&loc))
                .map_or(1., |s| s.scale);
            InputKind::Motion {
                dx: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_X) as f64 * scale,
                dy: event.get_integer_value_field(Field::MOUSE_EVENT_DELTA_Y) as f64 * scale,
            }
        }
        LeftMouseDown | LeftMouseUp | RightMouseDown | RightMouseUp | OtherMouseDown
        | OtherMouseUp => {
            let button = match kind {
                LeftMouseDown | LeftMouseUp => MouseButton::Left,
                RightMouseDown | RightMouseUp => MouseButton::Right,
                _ => MouseButton::Middle,
            };
            let target = event.get_integer_value_field(
                Field::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER_THAT_CAN_HANDLE_THIS_EVENT,
            );
            let on_overlay = HUD.lock().unwrap_or_else(|e| e.into_inner()).visible.is_some_and(|h| {
                let inside = target == 0
                    && [h.pill, h.panel]
                        .into_iter()
                        .flatten()
                        .any(|p| p.contains(&event.location()));
                filter::on_overlay(h.ids, target, inside)
            });
            InputKind::Button {
                button,
                pressed: matches!(kind, LeftMouseDown | RightMouseDown | OtherMouseDown),
                on_overlay,
            }
        }
        ScrollWheel => InputKind::Scroll {
            delta: event.get_integer_value_field(Field::SCROLL_WHEEL_EVENT_DELTA_AXIS_1) as i32,
        },
        KeyDown | KeyUp | FlagsChanged => {
            let code = event.get_integer_value_field(Field::KEYBOARD_EVENT_KEYCODE) as u16;
            if code == KeyCode::ESCAPE
                && matches!(kind, KeyDown)
                && event.get_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT) != 0
            {
                return None;
            }
            let flags = event.get_flags();
            let pressed = matches!(kind, KeyDown)
                || (matches!(kind, FlagsChanged) && flags.intersects(modifier(code)));
            // A held shortcut repeats, but it was pressed only once.
            let repeat = matches!(kind, KeyDown)
                && event.get_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT) != 0;
            let key = if repeat { UNNAMED_KEY.into() } else { reported_key(code, flags) };
            InputKind::Key { key, pressed }
        }
        _ => return None,
    };
    Some(InputEvent {
        server_time_ms: None,
        at: Instant::now(),
        kind,
        source,
    })
}

pub(super) fn events(
    screens: Arc<RwLock<Vec<Screen>>>,
) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
    use Event::*;
    if let Err(error) = require_permission(
        unsafe { CGPreflightListenEventAccess() },
        "Input Monitoring",
    ) {
        return Box::pin(futures::stream::once(async move { Err(error) }));
    }
    let (tx, stream) = input_queue::channel();
    let (ready, installed) = std::sync::mpsc::channel();
    let result = std::thread::Builder::new()
        .name("Quartz input".into())
        .spawn(move || {
            while !tx.is_closed() {
                let disabled = Cell::new(false);
                let mut ran_for = Duration::ZERO;
                let result = CGEventTap::with_enabled(
                    Tap::AnnotatedSession,
                    CGEventTapPlacement::HeadInsertEventTap,
                    CGEventTapOptions::ListenOnly,
                    vec![
                        MouseMoved,
                        LeftMouseDragged,
                        RightMouseDragged,
                        OtherMouseDragged,
                        LeftMouseDown,
                        LeftMouseUp,
                        RightMouseDown,
                        RightMouseUp,
                        OtherMouseDown,
                        OtherMouseUp,
                        ScrollWheel,
                        KeyDown,
                        KeyUp,
                        FlagsChanged,
                    ],
                    |_, kind, event| {
                        if matches!(kind, TapDisabledByTimeout | TapDisabledByUserInput) {
                            disabled.set(true);
                        } else if let Some(event) =
                            classify(event, kind, &screens.read().unwrap_or_else(|e| e.into_inner()))
                        {
                            tx.send(event);
                        }
                        CallbackResult::Keep
                    },
                    || {
                        let _ = ready.send(());
                        let started = std::time::Instant::now();
                        // Deliver each event immediately, bounding shutdown time when idle.
                        while !tx.is_closed() && !disabled.get() {
                            unsafe {
                                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 1);
                            }
                        }
                        ran_for = started.elapsed();
                    },
                );
                if result.is_err() {
                    tx.fail(DesktopError::Unavailable("CGEventTapCreate".into()));
                    return;
                }
                // Quartz disables a slow tap for good, so install a new one at
                // once. One that never stays enabled is a real failure.
                if disabled.get() && ran_for < MIN_TAP_LIFETIME {
                    tx.fail(DesktopError::Backend("CGEventTap disabled".into()));
                    return;
                }
            }
        });
    if let Err(error) = result {
        return Box::pin(futures::stream::once(async move {
            Err(DesktopError::Backend(error.to_string()))
        }));
    }
    // Install the tap before the first action can post an event.
    let _ = installed.recv();
    stream
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_return_names_the_chord_but_never_confirms_a_review() {
        assert!(!MacDesktop::initial_capabilities().keyboard_confirmation);
        for code in [KeyCode::RETURN, KeyCode::ANSI_KEYPAD_ENTER] {
            for (tag, source) in [
                (0, InputSource::Physical),
                (marker(), InputSource::Synthetic),
            ] {
                // Quartz can retain the first user-data value on a reused event.
                let device = CGEventSource::new(Source::Private).unwrap();
                let event = CGEvent::new_keyboard_event(device, code, true).unwrap();
                event.set_flags(Flags::CGEventFlagControl);
                event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, tag);
                let press = classify(&event, Event::KeyDown, &[]).unwrap();
                assert_eq!(press.source, source);
                assert_eq!(
                    press.kind,
                    InputKind::Key {
                        key: "Ctrl+Enter".into(),
                        pressed: true
                    }
                );
            }
        }
    }

    fn key_event(code: u16, down: bool, flags: Flags) -> CGEvent {
        let source = CGEventSource::new(Source::Private).unwrap();
        let event = CGEvent::new_keyboard_event(source, code, down).unwrap();
        event.set_flags(flags);
        event
    }

    fn feed(
        tracker: &mut crate::control::PhysicalInputTracker,
        event: &CGEvent,
        kind: Event,
    ) -> Option<crate::control::GlobalHotkeyEvent> {
        let event = classify(event, kind, &[])?;
        tracker
            .evaluate_with_hotkeys(
                &Default::default(),
                None,
                &event,
                crate::control::SessionState::Ready,
                false,
                true,
                false,
            )
            .1
    }

    #[test]
    fn quartz_chords_match_configured_hotkeys_on_press_and_release() {
        use crate::control::GlobalHotkeyEvent as Hotkey;
        let mut tracker = crate::control::PhysicalInputTracker::default();
        tracker.set_hotkeys_config(
            Some("Meta+Shift+K"),
            Some("Ctrl+Alt+F9"),
            Some("Ctrl+Alt+Space"),
            Some("Ctrl+Alt+Shift+Backspace"),
            Duration::ZERO,
        );
        let (ctrl, alt, shift, cmd) = (
            Flags::CGEventFlagControl,
            Flags::CGEventFlagAlternate,
            Flags::CGEventFlagShift,
            Flags::CGEventFlagCommand,
        );
        const K_KEY: u16 = 40;
        let mut press = |code, flags| feed(&mut tracker, &key_event(code, true, flags), Event::KeyDown);
        assert_eq!(press(K_KEY, cmd | shift), Some(Hotkey::Summon));
        assert_eq!(press(K_KEY, cmd), None);
        assert_eq!(press(KeyCode::F9, ctrl | alt), Some(Hotkey::Takeover));
        assert_eq!(press(KeyCode::DELETE, ctrl | alt | shift), Some(Hotkey::Estop));

        // Letting go of either half of the chord ends push-to-talk.
        assert_eq!(press(KeyCode::SPACE, ctrl | alt), Some(Hotkey::PttPressed));
        let held = key_event(KeyCode::SPACE, true, ctrl | alt);
        held.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 1);
        assert_eq!(feed(&mut tracker, &held, Event::KeyDown), None);
        assert_eq!(
            feed(&mut tracker, &key_event(KeyCode::SPACE, false, ctrl | alt), Event::KeyUp),
            Some(Hotkey::PttReleased)
        );
        assert_eq!(
            feed(&mut tracker, &key_event(KeyCode::SPACE, true, ctrl | alt), Event::KeyDown),
            Some(Hotkey::PttPressed)
        );
        assert_eq!(
            feed(&mut tracker, &key_event(KeyCode::CONTROL, false, alt), Event::FlagsChanged),
            Some(Hotkey::PttReleased)
        );
    }

    #[test]
    fn plain_typing_stays_anonymous() {
        for code in [0, 18, 40, KeyCode::ANSI_GRAVE] {
            assert_eq!(reported_key(code, Flags::empty()), "Key");
        }
        assert_eq!(reported_key(KeyCode::F5, Flags::empty()), "F5");
        assert_eq!(reported_key(KeyCode::RIGHT_SHIFT, Flags::CGEventFlagShift), "Shift");
        assert_eq!(reported_key(KeyCode::CAPS_LOCK, Flags::empty()), "Key");
    }

    #[test]
    fn escape_repeat_and_own_marker_do_not_count_as_two_physical_presses() {
        // Construct in memory only. No tap installation or system event posting.
        let source = CGEventSource::new(Source::Private).unwrap();
        let event = CGEvent::new_keyboard_event(source, KeyCode::ESCAPE, true).unwrap();
        let press = classify(&event, Event::KeyDown, &[]).unwrap();
        assert_eq!(press.source, InputSource::Physical);
        assert_eq!(
            press.kind,
            InputKind::Key {
                key: "Escape".into(),
                pressed: true
            }
        );
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 1);
        assert!(classify(&event, Event::KeyDown, &[]).is_none());
        event.set_integer_value_field(Field::KEYBOARD_EVENT_AUTOREPEAT, 0);
        event.set_integer_value_field(Field::EVENT_SOURCE_USER_DATA, marker());
        assert_eq!(
            classify(&event, Event::KeyDown, &[]).unwrap().source,
            InputSource::Synthetic
        );
    }
}
