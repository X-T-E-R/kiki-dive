//! Adaptive frame-pacing scheduler for the native runtime HUD.
//!
//! - When idle (no active animations and no dirty state), the HUD drops to
//!   **0 Hz on-demand dirty frames** (zero redraws, zero idle CPU burn).
//! - When animations are active, `RefreshMode::Auto` follows the target
//!   monitor's actual hardware refresh rate / OS VSync (`DwmFlush` on Windows).
//! - `RefreshMode::Fixed { hz }` applies an explicit user/layer cap (`1..=1000 Hz`).

use std::time::Duration;

use divekit_contract::{MAX_FIXED_REFRESH_HZ, MIN_FIXED_REFRESH_HZ, RefreshMode};

/// Concrete pacing decision returned by [`RefreshScheduler::next_pacing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FramePacing {
    /// No active animation and no pending dirty state: sleep until next event (0 Hz).
    Idle,
    /// Immediate dirty-frame repaint without continuous animation loop.
    ImmediateDirty,
    /// Active animation synced to OS VSync (`DwmFlush`) / target monitor refresh rate.
    AutoVsync { monitor_hz: u16 },
    /// Active animation capped to an explicit configured interval.
    FixedCap { hz: u16, interval: Duration },
}

impl FramePacing {
    /// Effective frame delta clamp for animation physics integration.
    #[must_use]
    pub fn target_dt_secs(self) -> f32 {
        match self {
            Self::Idle | Self::ImmediateDirty => 0.0,
            Self::AutoVsync { monitor_hz } => 1.0 / f32::from(monitor_hz.max(30)),
            Self::FixedCap { hz, .. } => 1.0 / f32::from(hz.clamp(MIN_FIXED_REFRESH_HZ, MAX_FIXED_REFRESH_HZ)),
        }
    }
}

/// Adaptive refresh rate tracker bound to the target display.
#[derive(Clone, Copy, Debug)]
pub struct RefreshScheduler {
    mode: RefreshMode,
    detected_monitor_hz: u16,
}

impl RefreshScheduler {
    #[must_use]
    pub fn new(mode: RefreshMode, detected_monitor_hz: Option<u16>) -> Self {
        let hz = detected_monitor_hz
            .unwrap_or_else(detect_primary_monitor_hz)
            .clamp(30, 480);
        Self {
            mode,
            detected_monitor_hz: hz,
        }
    }

    pub fn set_mode(&mut self, mode: RefreshMode) {
        self.mode = mode;
    }

    pub fn set_monitor_hz(&mut self, hz: u16) {
        self.detected_monitor_hz = hz.clamp(30, 480);
    }

    #[must_use]
    pub const fn mode(&self) -> RefreshMode {
        self.mode
    }

    #[must_use]
    pub const fn detected_monitor_hz(&self) -> u16 {
        self.detected_monitor_hz
    }

    /// Minimum inter-frame render interval implied by the configured refresh mode.
    #[must_use]
    pub fn min_frame_interval(&self) -> Duration {
        let hz = match self.mode {
            RefreshMode::Auto => self.detected_monitor_hz.max(30),
            RefreshMode::Fixed { hz } => hz.clamp(MIN_FIXED_REFRESH_HZ, MAX_FIXED_REFRESH_HZ),
        };
        Duration::from_secs_f64(1.0 / f64::from(hz)).max(Duration::from_millis(1))
    }

    /// Decide how the overlay loop should wait before the next frame.
    #[must_use]
    pub fn next_pacing(&self, has_active_animations: bool, dirty: bool) -> FramePacing {
        if !has_active_animations {
            return if dirty {
                FramePacing::ImmediateDirty
            } else {
                FramePacing::Idle
            };
        }
        match self.mode {
            RefreshMode::Auto => FramePacing::AutoVsync {
                monitor_hz: self.detected_monitor_hz,
            },
            RefreshMode::Fixed { hz } => {
                let clamped = hz.clamp(MIN_FIXED_REFRESH_HZ, MAX_FIXED_REFRESH_HZ);
                FramePacing::FixedCap {
                    hz: clamped,
                    interval: Duration::from_secs_f64(1.0 / f64::from(clamped)),
                }
            }
        }
    }
}

/// Query the primary display's actual refresh rate from Windows GDI.
/// Falls back to 60 Hz only when running headless or when OS display metadata is unavailable.
#[cfg(target_os = "windows")]
#[must_use]
pub fn detect_primary_monitor_hz() -> u16 {
    use std::mem::zeroed;
    use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};

    // SAFETY: `DEVMODEW` is a plain C struct; setting `dmSize` before calling
    // `EnumDisplaySettingsW(null, ENUM_CURRENT_SETTINGS, ...)` queries the current primary display mode.
    unsafe {
        let mut mode: DEVMODEW = zeroed();
        mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        if EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) != 0
            && mode.dmDisplayFrequency >= 24
            && mode.dmDisplayFrequency <= 480
        {
            return mode.dmDisplayFrequency as u16;
        }
    }
    60
}

#[cfg(not(target_os = "windows"))]
#[must_use]
pub fn detect_primary_monitor_hz() -> u16 {
    60
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_drops_to_zero_hz_and_dirty_triggers_single_frame() {
        let scheduler = RefreshScheduler::new(RefreshMode::Auto, Some(144));
        assert_eq!(scheduler.next_pacing(false, false), FramePacing::Idle);
        assert_eq!(scheduler.next_pacing(false, true), FramePacing::ImmediateDirty);
    }

    #[test]
    fn auto_follows_detected_monitor_hz_and_fixed_overrides() {
        let mut scheduler = RefreshScheduler::new(RefreshMode::Auto, Some(165));
        assert_eq!(
            scheduler.next_pacing(true, false),
            FramePacing::AutoVsync { monitor_hz: 165 }
        );

        scheduler.set_mode(RefreshMode::Fixed { hz: 90 });
        match scheduler.next_pacing(true, false) {
            FramePacing::FixedCap { hz, interval } => {
                assert_eq!(hz, 90);
                assert!((interval.as_secs_f64() - (1.0 / 90.0)).abs() < 1e-4);
            }
            other => panic!("expected FixedCap, got {other:?}"),
        }
        scheduler.set_mode(RefreshMode::Fixed { hz: 1000 });
        assert_eq!(scheduler.min_frame_interval(), Duration::from_millis(1));
    }
}
