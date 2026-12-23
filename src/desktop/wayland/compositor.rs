//! Compositor detection and honest input-capability classification for Linux
//! desktop sessions.
//!
//! The pure logic in this module has no platform or async dependencies and
//! compiles on every host. Only the real `wl_registry` layer-shell probe is
//! gated to Linux with the `wayland` feature, and it never references the
//! overlay module, so the capture backend can answer overlay questions
//! without closing an ownership loop through the overlay crate path.

/// The compositor family that owns the session's seat and output layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositorKind {
    X11,
    Gnome,
    Kde,
    Sway,
    Hyprland,
    Cosmic,
    Unknown,
}

/// Which windows receive synthetic input delivered through a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDomainClass {
    /// Input goes through the shared seat: whatever window is focused receives
    /// it. This is never strict background input.
    SharedForeground,
    /// Input is delivered only to an explicitly targeted window without
    /// granting the shared foreground seat.
    TargetedBackground,
    /// No authorized or implemented input channel is currently available.
    Unavailable,
}

/// The coordinate space a point is expressed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoordSpace {
    /// Global desktop screen coordinates.
    GlobalScreen,
    /// Coordinates relative to one window's origin.
    WindowLocal,
}

/// A point in the compositor's global screen coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalCoord {
    pub x: i32,
    pub y: i32,
}

impl GlobalCoord {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    pub fn coord_space(&self) -> CoordSpace {
        CoordSpace::GlobalScreen
    }
}

/// A point relative to a specific window's origin.
///
/// There is intentionally no `From<LocalCoord> for GlobalCoord` conversion:
/// AT-SPI reports window-local coordinates on Wayland compositors, and treating
/// them as global screen points would silently click the wrong place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCoord {
    pub window_id: String,
    pub x: i32,
    pub y: i32,
}

/// Alias for callers that spell the coordinate space in the type name.
pub type WindowLocalCoord = LocalCoord;

impl LocalCoord {
    pub fn new(window_id: impl Into<String>, x: i32, y: i32) -> Self {
        Self {
            window_id: window_id.into(),
            x,
            y,
        }
    }

    pub fn coord_space(&self) -> CoordSpace {
        CoordSpace::WindowLocal
    }

    /// Translate a window-local point into global screen coordinates using the
    /// window's origin. The caller must supply the origin observed for this
    /// specific window; it is never inferred from surrounding state.
    pub fn to_global(&self, window_origin: GlobalCoord) -> GlobalCoord {
        GlobalCoord {
            x: window_origin.x.saturating_add(self.x),
            y: window_origin.y.saturating_add(self.y),
        }
    }
}

/// The session environment variables relevant to compositor detection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionEnv<'a> {
    pub xdg_session_type: Option<&'a str>,
    pub wayland_display: Option<&'a str>,
    pub display: Option<&'a str>,
    pub xdg_current_desktop: Option<&'a str>,
    pub desktop_session: Option<&'a str>,
    pub kde_full_session: Option<&'a str>,
    pub hyprland_signature: Option<&'a str>,
    pub sway_sock: Option<&'a str>,
    pub hyprland_background_opt_in: bool,
}

/// Honest capability declaration for the detected compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompositorCapabilities {
    pub compositor: CompositorKind,
    pub capture_route: &'static str,
    pub pointer_keyboard_route: &'static str,
    pub pointer_keyboard_domain: InputDomainClass,
    pub targeted_background_keyboard: bool,
    pub supports_portal_remote_desktop: bool,
    pub supports_eis_pointer: bool,
    pub supports_layer_shell_probe: bool,
    pub atspi_coords_are_global: bool,
    pub strict_background_allowed: bool,
}

fn active(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn any_desktop_token(value: Option<&str>, check: impl Fn(&str) -> bool) -> bool {
    value.is_some_and(|raw| {
        raw.split([':', ';', ','])
            .map(|part| part.trim().to_ascii_lowercase())
            .any(|part| !part.is_empty() && check(&part))
    })
}

fn mentions_kde(value: Option<&str>) -> bool {
    any_desktop_token(value, |part| part == "kde" || part.contains("plasma"))
}

fn mentions_gnome(value: Option<&str>) -> bool {
    any_desktop_token(value, |part| part.contains("gnome") || part == "ubuntu")
}

fn mentions_sway(value: Option<&str>) -> bool {
    any_desktop_token(value, |part| part.contains("sway"))
}

fn mentions_hyprland(value: Option<&str>) -> bool {
    any_desktop_token(value, |part| part.contains("hyprland"))
}

fn mentions_cosmic(value: Option<&str>) -> bool {
    any_desktop_token(value, |part| part.contains("cosmic"))
}

fn session_is_explicitly_x11(env: &SessionEnv<'_>) -> bool {
    active(env.xdg_session_type).is_some_and(|value| value.eq_ignore_ascii_case("x11"))
}

fn wayland_session_evidence(env: &SessionEnv<'_>) -> bool {
    active(env.xdg_session_type).is_some_and(|value| value.eq_ignore_ascii_case("wayland"))
        || active(env.wayland_display).is_some()
        || active(env.hyprland_signature).is_some()
        || active(env.sway_sock).is_some()
}

/// Detect the compositor from session environment variables.
///
/// Explicit `XDG_SESSION_TYPE=x11` always selects X11: its input route is
/// XTest and AT-SPI coordinates are global screen coordinates even when the
/// desktop happens to be GNOME or KDE. On Wayland, the per-compositor runtime
/// signatures (`HYPRLAND_INSTANCE_SIGNATURE`, `SWAYSOCK`) outrank leaked
/// parent-session variables such as `KDE_FULL_SESSION` or a stale
/// `XDG_CURRENT_DESKTOP`.
pub fn detect_compositor(env: &SessionEnv<'_>) -> CompositorKind {
    if session_is_explicitly_x11(env) {
        return CompositorKind::X11;
    }
    let wayland = wayland_session_evidence(env);
    let desktop = active(env.xdg_current_desktop);
    let session_desktop = active(env.desktop_session);
    let desktop_mentions_wayland_compositor = mentions_hyprland(desktop)
        || mentions_sway(desktop)
        || mentions_hyprland(session_desktop)
        || mentions_sway(session_desktop);
    // `DISPLAY` is also exported for XWayland on Wayland desktops. Only treat
    // it as an X11 session when nothing points at a Wayland compositor.
    if !wayland && !desktop_mentions_wayland_compositor && active(env.display).is_some() {
        return CompositorKind::X11;
    }
    // Strong runtime signatures outrank leaked KDE_FULL_SESSION and stale
    // XDG_CURRENT_DESKTOP from a parent desktop.
    if active(env.hyprland_signature).is_some() || mentions_hyprland(desktop) || mentions_hyprland(session_desktop) {
        return CompositorKind::Hyprland;
    }
    if active(env.sway_sock).is_some() || mentions_sway(desktop) || mentions_sway(session_desktop) {
        return CompositorKind::Sway;
    }
    if let Some(current) = desktop {
        if mentions_kde(Some(current)) {
            return CompositorKind::Kde;
        }
        if mentions_gnome(Some(current)) {
            return CompositorKind::Gnome;
        }
        if mentions_cosmic(Some(current)) {
            return CompositorKind::Cosmic;
        }
    }
    // DESKTOP_SESSION and KDE_FULL_SESSION leak from a parent Plasma session
    // when a nested compositor starts, so they only decide when
    // XDG_CURRENT_DESKTOP is absent or empty.
    if desktop.is_none() {
        if mentions_gnome(session_desktop) {
            return CompositorKind::Gnome;
        }
        if mentions_kde(session_desktop) {
            return CompositorKind::Kde;
        }
        if mentions_cosmic(session_desktop) {
            return CompositorKind::Cosmic;
        }
    }
    if active(env.kde_full_session).is_some_and(|value| value.eq_ignore_ascii_case("true")) {
        return CompositorKind::Kde;
    }
    CompositorKind::Unknown
}

/// Capability profile for `env` with the current portal input authorization
/// state.
///
/// Iron rules enforced here:
/// 1. Every implemented pointer/keyboard route (XTest, portal RemoteDesktop,
///    KWin fake input, wlr virtual input, Hyprland virtual devices) drives the
///    shared foreground seat. It is reported as `SharedForeground` when
///    usable and `Unavailable` when no channel is authorized, never as
///    `TargetedBackground`.
/// 2. `atspi_coords_are_global` is true only for X11. On every Wayland
///    compositor AT-SPI coordinates are window-local.
/// 3. `strict_background_allowed` can only be true with a genuinely targeted
///    background channel. Hyprland's opt-in marks
///    `targeted_background_keyboard`, but its pointer path still shares the
///    seat, so strict background stays disallowed.
pub fn capabilities_for(env: &SessionEnv<'_>, portal_input_granted: bool) -> CompositorCapabilities {
    let compositor = detect_compositor(env);
    let wayland_session = compositor != CompositorKind::X11
        && (wayland_session_evidence(env)
            || matches!(
                compositor,
                CompositorKind::Gnome
                    | CompositorKind::Kde
                    | CompositorKind::Sway
                    | CompositorKind::Hyprland
                    | CompositorKind::Cosmic
            ));
    let (
        capture_route,
        pointer_keyboard_route,
        supports_portal_remote_desktop,
        supports_eis_pointer,
        supports_layer_shell_probe,
    ) = match compositor {
        CompositorKind::X11 => ("x11-composite", "xtest", false, false, false),
        CompositorKind::Gnome => (
            "portal-screencast",
            "portal-remote-desktop + eis pointer",
            true,
            true,
            true,
        ),
        CompositorKind::Kde => (
            "kwin-screenshot2",
            "portal-remote-desktop (kwin fake_input)",
            true,
            false,
            true,
        ),
        CompositorKind::Sway => (
            "grim wlr-screencopy",
            "wlr virtual input / portal-remote-desktop",
            true,
            false,
            true,
        ),
        CompositorKind::Hyprland => (
            "grim wlr-screencopy",
            "hyprland virtual keyboard/mouse / portal-remote-desktop",
            true,
            false,
            true,
        ),
        CompositorKind::Cosmic => ("portal-screencast", "portal-remote-desktop + eis", true, true, true),
        CompositorKind::Unknown => (
            "portal-screencast",
            "portal-remote-desktop",
            wayland_session,
            false,
            wayland_session,
        ),
    };
    let has_shared_input_channel = compositor == CompositorKind::X11 || portal_input_granted;
    let pointer_keyboard_domain = if has_shared_input_channel {
        InputDomainClass::SharedForeground
    } else {
        InputDomainClass::Unavailable
    };
    let targeted_background_keyboard = compositor == CompositorKind::Hyprland && env.hyprland_background_opt_in;
    let strict_background_allowed = pointer_keyboard_domain == InputDomainClass::TargetedBackground;
    CompositorCapabilities {
        compositor,
        capture_route,
        pointer_keyboard_route,
        pointer_keyboard_domain,
        targeted_background_keyboard,
        supports_portal_remote_desktop,
        supports_eis_pointer,
        supports_layer_shell_probe,
        atspi_coords_are_global: compositor == CompositorKind::X11,
        strict_background_allowed,
    }
}

/// Whether strict background input is permitted for this capability profile.
pub fn allows_strict_background(caps: &CompositorCapabilities) -> bool {
    caps.strict_background_allowed && caps.pointer_keyboard_domain == InputDomainClass::TargetedBackground
}

/// Run a layer-shell probe closure. Exists so callers and tests can inject a
/// probe result without touching the compositor connection.
pub fn probe_layer_shell_with<F: FnOnce() -> Option<bool>>(probe: F) -> Option<bool> {
    probe()
}

/// Probe whether the connected Wayland compositor advertises
/// `zwlr_layer_shell_v1`, with a 300 ms deadline.
///
/// Returns `None` when no Wayland connection can be made or the compositor
/// does not answer in time, and `Some(false)` when the registry answered
/// without that global.
///
/// UNTESTED: requires a live Wayland compositor; only the pure decision path
/// is covered on non-Wayland hosts.
#[cfg(all(target_os = "linux", feature = "wayland"))]
pub fn probe_layer_shell() -> Option<bool> {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        backend::WaylandError,
        protocol::{wl_callback, wl_registry},
    };

    #[derive(Default)]
    struct ProbeState {
        layer_shell: bool,
        synced: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for ProbeState {
        fn event(
            state: &mut Self,
            _: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { interface, .. } = event
                && interface == "zwlr_layer_shell_v1"
            {
                state.layer_shell = true;
            }
        }
    }

    impl Dispatch<wl_callback::WlCallback, ()> for ProbeState {
        fn event(
            state: &mut Self,
            _: &wl_callback::WlCallback,
            event: wl_callback::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_callback::Event::Done { .. } = event {
                state.synced = true;
            }
        }
    }

    let connection = Connection::connect_to_env().ok()?;
    let mut queue = connection.new_event_queue();
    let queue_handle = queue.handle();
    let _registry = connection.display().get_registry(&queue_handle, ());
    let _sync = connection.display().sync(&queue_handle, ());
    let mut state = ProbeState::default();
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        queue.dispatch_pending(&mut state).ok()?;
        if state.synced {
            return Some(state.layer_shell);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if let Err(WaylandError::Io(error)) = connection.flush()
            && error.kind() != std::io::ErrorKind::WouldBlock
        {
            return None;
        }
        let Some(guard) = connection.prepare_read() else {
            std::thread::yield_now();
            continue;
        };
        let mut poll_fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let millis = remaining.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        // SAFETY: poll borrows the single pollfd entry for the duration of this call.
        let ready = unsafe { libc::poll(&mut poll_fd as *mut libc::pollfd, 1, millis) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            return None;
        }
        if poll_fd.revents & libc::POLLIN != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>() -> SessionEnv<'a> {
        SessionEnv::default()
    }

    #[test]
    fn detects_each_compositor_family() {
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("x11"),
                display: Some(":0"),
                xdg_current_desktop: Some("GNOME"),
                ..env()
            }),
            CompositorKind::X11
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-0"),
                xdg_current_desktop: Some("ubuntu:GNOME"),
                display: Some(":0"),
                ..env()
            }),
            CompositorKind::Gnome
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("KDE"),
                kde_full_session: Some("true"),
                ..env()
            }),
            CompositorKind::Kde
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                desktop_session: Some("/usr/share/wayland-sessions/plasma.desktop"),
                ..env()
            }),
            CompositorKind::Kde
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("sway"),
                ..env()
            }),
            CompositorKind::Sway
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("Hyprland"),
                ..env()
            }),
            CompositorKind::Hyprland
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("COSMIC"),
                ..env()
            }),
            CompositorKind::Cosmic
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                wayland_display: Some("wayland-1"),
                ..env()
            }),
            CompositorKind::Unknown
        );
        assert_eq!(detect_compositor(&env()), CompositorKind::Unknown);
        assert_eq!(
            detect_compositor(&SessionEnv {
                display: Some(":0"),
                ..env()
            }),
            CompositorKind::X11
        );
    }

    #[test]
    fn runtime_signatures_outrank_leaked_kde_session_variables() {
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("KDE"),
                desktop_session: Some("plasma"),
                kde_full_session: Some("true"),
                hyprland_signature: Some("_abc123"),
                ..env()
            }),
            CompositorKind::Hyprland
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("KDE"),
                kde_full_session: Some("true"),
                sway_sock: Some("/run/user/1000/sway-ipc.1000.1.sock"),
                ..env()
            }),
            CompositorKind::Sway
        );
        assert_eq!(
            detect_compositor(&SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("GNOME"),
                sway_sock: Some("/run/user/1000/sway-ipc.1000.1.sock"),
                ..env()
            }),
            CompositorKind::Sway
        );
    }

    #[test]
    fn only_x11_has_global_atspi_coordinates() {
        let x11 = capabilities_for(
            &SessionEnv {
                xdg_session_type: Some("x11"),
                display: Some(":0"),
                ..env()
            },
            false,
        );
        assert!(x11.atspi_coords_are_global);
        assert_eq!(x11.pointer_keyboard_domain, InputDomainClass::SharedForeground);
        assert!(!allows_strict_background(&x11));
        assert!(!x11.supports_portal_remote_desktop);
        assert!(!x11.supports_eis_pointer);
        assert!(!x11.supports_layer_shell_probe);

        for (env, expected) in [
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    wayland_display: Some("wayland-0"),
                    xdg_current_desktop: Some("GNOME"),
                    ..env()
                },
                CompositorKind::Gnome,
            ),
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    xdg_current_desktop: Some("KDE"),
                    ..env()
                },
                CompositorKind::Kde,
            ),
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    xdg_current_desktop: Some("sway"),
                    ..env()
                },
                CompositorKind::Sway,
            ),
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    xdg_current_desktop: Some("Hyprland"),
                    ..env()
                },
                CompositorKind::Hyprland,
            ),
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    xdg_current_desktop: Some("COSMIC"),
                    ..env()
                },
                CompositorKind::Cosmic,
            ),
            (
                SessionEnv {
                    xdg_session_type: Some("wayland"),
                    wayland_display: Some("wayland-2"),
                    ..env()
                },
                CompositorKind::Unknown,
            ),
        ] {
            for granted in [false, true] {
                let caps = capabilities_for(&env, granted);
                assert_eq!(caps.compositor, expected);
                assert!(!caps.atspi_coords_are_global, "{expected:?}");
                assert!(!caps.strict_background_allowed, "{expected:?}");
                assert!(!allows_strict_background(&caps), "{expected:?}");
                assert!(!caps.targeted_background_keyboard, "{expected:?}");
                assert_ne!(
                    caps.pointer_keyboard_domain,
                    InputDomainClass::TargetedBackground,
                    "{expected:?}"
                );
                if granted {
                    assert_eq!(
                        caps.pointer_keyboard_domain,
                        InputDomainClass::SharedForeground,
                        "{expected:?}"
                    );
                } else {
                    assert_eq!(
                        caps.pointer_keyboard_domain,
                        InputDomainClass::Unavailable,
                        "{expected:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn eis_and_portal_support_are_reported_honestly() {
        let gnome = capabilities_for(
            &SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("GNOME"),
                ..env()
            },
            false,
        );
        assert!(gnome.supports_portal_remote_desktop);
        assert!(gnome.supports_eis_pointer);
        let cosmic = capabilities_for(
            &SessionEnv {
                xdg_session_type: Some("wayland"),
                xdg_current_desktop: Some("COSMIC"),
                ..env()
            },
            false,
        );
        assert!(cosmic.supports_eis_pointer);
        for current in ["KDE", "sway", "Hyprland"] {
            let caps = capabilities_for(
                &SessionEnv {
                    xdg_session_type: Some("wayland"),
                    xdg_current_desktop: Some(current),
                    ..env()
                },
                false,
            );
            assert!(caps.supports_portal_remote_desktop, "{current}");
            assert!(!caps.supports_eis_pointer, "{current}");
        }
    }

    #[test]
    fn hyprland_background_opt_in_never_claims_strict_background() {
        let mut env = SessionEnv {
            xdg_session_type: Some("wayland"),
            hyprland_signature: Some("_abc"),
            ..env()
        };
        let off = capabilities_for(&env, true);
        assert!(!off.targeted_background_keyboard);
        assert!(!off.strict_background_allowed);
        env.hyprland_background_opt_in = true;
        let on = capabilities_for(&env, true);
        assert_eq!(on.compositor, CompositorKind::Hyprland);
        assert!(on.targeted_background_keyboard);
        assert_eq!(on.pointer_keyboard_domain, InputDomainClass::SharedForeground);
        assert!(!on.strict_background_allowed);
        assert!(!allows_strict_background(&on));
    }

    #[test]
    fn local_coordinates_require_an_explicit_window_origin() {
        let local = LocalCoord {
            window_id: "win-7".into(),
            x: 40,
            y: -15,
        };
        assert_eq!(local.coord_space(), CoordSpace::WindowLocal);
        let global = local.to_global(GlobalCoord { x: 100, y: 200 });
        assert_eq!(global, GlobalCoord { x: 140, y: 185 });
        assert_eq!(global.coord_space(), CoordSpace::GlobalScreen);
        let alias: WindowLocalCoord = LocalCoord::new("win-8", 1, 2);
        assert_eq!(alias.window_id, "win-8");
    }

    #[test]
    fn layer_shell_probe_injection_passes_results_through() {
        assert_eq!(probe_layer_shell_with(|| Some(true)), Some(true));
        assert_eq!(probe_layer_shell_with(|| Some(false)), Some(false));
        assert_eq!(probe_layer_shell_with(|| None), None);
    }
}
