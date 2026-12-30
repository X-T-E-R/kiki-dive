//! Dynamic 7-item system tray icon, tooltip, and menu synchronized with `AssistantSnapshot`
//! and authoritative capsule visibility (`63A §5.4`).
//!
//! The UI owns the native tray: it shows what [`derive_tray`] says and sends
//! menu choices to [`run_tray_action`].

use crate::{
    assistant_power::{AssistantControlState, AssistantPowerState, AssistantSnapshot},
    commands::{self, DaemonLifecycleState},
    host::{DesktopApp, SettingsTarget},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuItemSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayDerivedState {
    pub menu: Vec<TrayMenuItemSpec>,
    pub tooltip: String,
    pub visual: TrayVisualState,
    pub light_taskbar: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayVisualState {
    Off,
    Transitioning,
    Active,
    Takeover,
    Alert,
}

/// Returns `true` when the Windows taskbar uses a light theme
/// (`HKCU\...\Personalize\SystemUsesLightTheme != 0`), so the tray should pick
/// dark foreground artwork (`tray-light.png`). Defaults to `false` (dark taskbar
/// -> light foreground `tray-dark.png`) if unavailable.
#[cfg(target_os = "windows")]
pub fn system_uses_light_taskbar() -> bool {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW,
    };
    let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let value_name: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
    let mut data: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub_key.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && data != 0
}

#[cfg(not(target_os = "windows"))]
pub fn system_uses_light_taskbar() -> bool {
    false
}

fn select_tray_icon_bytes(light_taskbar: bool) -> &'static [u8] {
    if light_taskbar {
        include_bytes!("../icons/tray-light.png")
    } else {
        include_bytes!("../icons/tray-dark.png")
    }
}

/// How the tray and the orb show the assistant at a glance.
#[must_use]
pub fn classify_tray_visual(snapshot: &AssistantSnapshot) -> TrayVisualState {
    let failed_to_start = snapshot.power == AssistantPowerState::Off && snapshot.error.is_some();
    if !snapshot.confirmed || snapshot.control == AssistantControlState::EstopLatched || failed_to_start {
        return TrayVisualState::Alert;
    }
    match snapshot.power {
        AssistantPowerState::Off => TrayVisualState::Off,
        AssistantPowerState::Starting | AssistantPowerState::Stopping => {
            TrayVisualState::Transitioning
        }
        AssistantPowerState::On => {
            if snapshot.control == AssistantControlState::Takeover {
                TrayVisualState::Takeover
            } else {
                TrayVisualState::Active
            }
        }
    }
}

#[must_use]
pub fn tray_capsule_visibility_label(visible: bool) -> &'static str {
    if visible {
        "隐藏悬浮块"
    } else {
        "显示悬浮块"
    }
}

#[must_use]
pub fn tray_power_label_for_snapshot(snapshot: &AssistantSnapshot) -> (&'static str, bool) {
    if !snapshot.confirmed {
        return ("核实状态", true);
    }
    if snapshot.control == AssistantControlState::EstopLatched {
        return ("恢复助手", true);
    }
    match snapshot.power {
        AssistantPowerState::Off => ("开启助手", true),
        AssistantPowerState::Starting => ("取消开启", true),
        AssistantPowerState::On => ("停止助手", true),
        AssistantPowerState::Stopping => ("停止中…", false),
    }
}

#[must_use]
pub fn tray_takeover_label(snapshot: &AssistantSnapshot) -> (&'static str, bool) {
    let enabled = snapshot.confirmed
        && snapshot.power == AssistantPowerState::On
        && snapshot.control != AssistantControlState::EstopLatched;
    if snapshot.control == AssistantControlState::Takeover {
        ("交还控制", enabled)
    } else {
        ("接管", enabled)
    }
}

/// Pure, deterministic 7-item tray menu specification (`63A §5.4`).
#[must_use]
pub fn build_tray_menu_spec(
    snapshot: &AssistantSnapshot,
    capsule_visible: bool,
) -> Vec<TrayMenuItemSpec> {
    let (power_label, power_enabled) = tray_power_label_for_snapshot(snapshot);
    let (takeover_label, takeover_enabled) = tray_takeover_label(snapshot);
    let new_session_enabled = snapshot.power != AssistantPowerState::Stopping;
    vec![
        TrayMenuItemSpec {
            id: "toggle_capsule",
            label: tray_capsule_visibility_label(capsule_visible),
            enabled: true,
        },
        TrayMenuItemSpec {
            id: "power_toggle",
            label: power_label,
            enabled: power_enabled,
        },
        TrayMenuItemSpec {
            id: "new_session",
            label: "新会话",
            enabled: new_session_enabled,
        },
        TrayMenuItemSpec {
            id: "takeover",
            label: takeover_label,
            enabled: takeover_enabled,
        },
        TrayMenuItemSpec {
            id: "sessions",
            label: "会话记录",
            enabled: true,
        },
        TrayMenuItemSpec {
            id: "settings",
            label: "设置…",
            enabled: true,
        },
        TrayMenuItemSpec {
            id: "quit",
            label: "退出 Kiki Dive",
            enabled: true,
        },
    ]
}

#[must_use]
pub fn tray_tooltip_for_snapshot(snapshot: &AssistantSnapshot) -> String {
    let status = format!("Kiki Dive · {}", snapshot.activity_label);
    match snapshot.problem() {
        // Windows shows 127 characters.
        Some(problem) => format!("{status}\n{problem}").chars().take(120).collect(),
        None => status,
    }
}

/// A tray icon's pixels: RGBA, row by row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Draws the tray icon: the mark for the taskbar's theme, grey when off, else
/// with a dot in the state's color.
///
/// # Errors
/// The bundled artwork does not decode.
pub fn render_tray_icon(visual: TrayVisualState, light_taskbar: bool) -> Result<TrayImage, String> {
    let mut rgba = image::load_from_memory(select_tray_icon_bytes(light_taskbar))
        .map_err(|err| format!("托盘图标无法解码：{err}"))?
        .to_rgba8();
    let (w, h) = rgba.dimensions();
    let dot = match visual {
        TrayVisualState::Off => {
            for px in rgba.pixels_mut() {
                let luma = ((u16::from(px[0]) * 77 + u16::from(px[1]) * 150 + u16::from(px[2]) * 29)
                    >> 8) as u8;
                *px = image::Rgba([luma, luma, luma, ((u16::from(px[3]) * 165) / 255) as u8]);
            }
            return Ok(TrayImage {
                width: w,
                height: h,
                rgba: rgba.into_raw(),
            });
        }
        TrayVisualState::Active => [16, 185, 129, 255],
        TrayVisualState::Transitioning => [56, 189, 248, 255],
        TrayVisualState::Takeover => [245, 158, 11, 255],
        TrayVisualState::Alert => [239, 68, 68, 255],
    };
    let radius = ((w.min(h) as f32) * 0.22).clamp(3.0, 9.0);
    let (cx, cy) = (w as f32 - radius - 1.5, h as f32 - radius - 1.5);
    for (x, y, px) in rgba.enumerate_pixels_mut() {
        let distance = (x as f32 - cx).hypot(y as f32 - cy);
        if distance <= radius {
            *px = image::Rgba(dot);
        } else if distance <= radius + 1.0 {
            *px = image::Rgba([15, 23, 42, 235]);
        }
    }
    Ok(TrayImage {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
    })
}

/// The tooltip: what the service is doing while it is not simply running, else
/// what the assistant is doing.
#[must_use]
pub fn tray_tooltip(snapshot: &AssistantSnapshot, lifecycle: DaemonLifecycleState) -> String {
    match lifecycle {
        DaemonLifecycleState::Starting => "Kiki Dive · 服务启动中…".to_owned(),
        DaemonLifecycleState::Stopping => "Kiki Dive · 正在关闭…".to_owned(),
        DaemonLifecycleState::WaitingForDesktop => "Kiki Dive · 等待桌面恢复…".to_owned(),
        DaemonLifecycleState::Error => "Kiki Dive · 服务启动失败".to_owned(),
        DaemonLifecycleState::Stopped
        | DaemonLifecycleState::Ready
        | DaemonLifecycleState::Takeover
        | DaemonLifecycleState::Terminated => tray_tooltip_for_snapshot(snapshot),
    }
}

/// Everything the tray shows.
#[must_use]
pub fn derive_tray(
    snapshot: &AssistantSnapshot,
    lifecycle: DaemonLifecycleState,
    capsule_visible: bool,
    light_taskbar: bool,
) -> TrayDerivedState {
    TrayDerivedState {
        menu: build_tray_menu_spec(snapshot, capsule_visible),
        tooltip: tray_tooltip(snapshot, lifecycle),
        visual: if lifecycle == DaemonLifecycleState::Error {
            TrayVisualState::Alert
        } else {
            classify_tray_visual(snapshot)
        },
        light_taskbar,
    }
}

/// Runs the menu item `id`. What goes wrong shows on the assistant.
pub async fn run_tray_action(app: &DesktopApp, id: &str) {
    let result = match id {
        "toggle_capsule" => commands::toggle_capsule_visible(app).await.map(|_| ()),
        "power_toggle" => commands::toggle_assistant_power(app).await.map(|_| ()),
        "new_session" => commands::new_assistant_session(app)
            .await
            .and_then(|receipt| {
                if receipt.ok {
                    Ok(())
                } else {
                    Err(receipt.error.unwrap_or_else(|| "开启新会话失败。".to_owned()))
                }
            }),
        "takeover" => commands::toggle_takeover(app)
            .await
            .and_then(commands::undelivered),
        "sessions" => open(app, Some("sessions")),
        "settings" => open(app, None),
        "quit" => {
            commands::quit_application(app).await;
            Ok(())
        }
        _ => Err(format!("未知的托盘菜单项：{id}")),
    };
    if let Err(err) = result {
        commands::surface_action_error(app, &err);
    }
}

fn open(app: &DesktopApp, tab: Option<&str>) -> Result<(), String> {
    app.windows()?.open_settings(SettingsTarget {
        tab: tab.map(ToOwned::to_owned),
        field: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant_power::AssistantEngineKind;

    #[test]
    fn tray_icon_matches_the_theme_and_draws_the_state() {
        assert_ne!(
            select_tray_icon_bytes(true),
            select_tray_icon_bytes(false),
            "light and dark taskbar icons must differ"
        );
        for light in [true, false] {
            let off = render_tray_icon(TrayVisualState::Off, light).expect("off icon");
            assert!(off.width >= 32 && off.height >= 32);
            assert_eq!(off.rgba.len(), (off.width * off.height * 4) as usize);
            assert!(off.rgba.chunks(4).all(|px| px[0] == px[1] && px[1] == px[2]));
            let alert = render_tray_icon(TrayVisualState::Alert, light).expect("alert icon");
            assert!(alert.rgba.chunks(4).any(|px| px == [239, 68, 68, 255]));
        }

        // Probe current host registry theme without spawning any subprocess.
        let _ = system_uses_light_taskbar();
    }

    #[test]
    fn tray_menu_has_exact_seven_items_and_dynamic_labels_for_all_states() {
        let mut snap = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, kiki_dive_contract::MicMode::Ptt);

        // 1. Off + visible
        let off_vis = build_tray_menu_spec(&snap, true);
        assert_eq!(off_vis.len(), 7);
        assert_eq!(
            off_vis.iter().map(|i| i.id).collect::<Vec<_>>(),
            [
                "toggle_capsule",
                "power_toggle",
                "new_session",
                "takeover",
                "sessions",
                "settings",
                "quit",
            ]
        );
        assert_eq!(
            off_vis.iter().map(|i| i.label).collect::<Vec<_>>(),
            vec![
                "隐藏悬浮块",
                "开启助手",
                "新会话",
                "接管",
                "会话记录",
                "设置…",
                "退出 Kiki Dive",
            ]
        );
        assert!(!off_vis[3].enabled, "takeover disabled while Off");

        // 2. On + hidden + takeover
        snap.power = AssistantPowerState::On;
        snap.control = AssistantControlState::Takeover;
        let on_hidden_takeover = build_tray_menu_spec(&snap, false);
        assert_eq!(on_hidden_takeover.len(), 7);
        assert_eq!(on_hidden_takeover[0].label, "显示悬浮块");
        assert_eq!(on_hidden_takeover[1].label, "停止助手");
        assert_eq!(on_hidden_takeover[3].label, "交还控制");
        assert!(on_hidden_takeover[3].enabled);

        // 3. Physical E-stop latched -> "恢复助手"
        snap.power = AssistantPowerState::Off;
        snap.control = AssistantControlState::EstopLatched;
        let estop = build_tray_menu_spec(&snap, true);
        assert_eq!(estop[1].label, "恢复助手");
        assert!(estop[1].enabled);
        assert!(!estop[3].enabled);

        // 4. Unconfirmed -> "核实状态"
        snap.confirmed = false;
        let unconfirmed = build_tray_menu_spec(&snap, true);
        assert_eq!(unconfirmed[1].label, "核实状态");
        assert!(unconfirmed[1].enabled);
        assert!(!unconfirmed[3].enabled);
    }

    #[test]
    fn a_failed_start_shows_why_on_the_tray() {
        let mut snap = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, kiki_dive_contract::MicMode::Off);
        assert_eq!(classify_tray_visual(&snap), TrayVisualState::Off);
        snap.error = Some("SkyDive 握手失败".to_owned());
        let tray = derive_tray(&snap, DaemonLifecycleState::Ready, true, false);
        assert_eq!(tray.visual, TrayVisualState::Alert);
        assert_eq!(tray.tooltip, "Kiki Dive · 已关闭\nSkyDive 握手失败");
    }

    #[test]
    fn a_service_that_comes_back_by_itself_is_no_alarm() {
        let snap = AssistantSnapshot::initial_off(AssistantEngineKind::Chat, kiki_dive_contract::MicMode::Off);
        let shown = |lifecycle| {
            let tray = derive_tray(&snap, lifecycle, true, false);
            (tray.visual, tray.tooltip)
        };
        assert_eq!(
            shown(DaemonLifecycleState::WaitingForDesktop),
            (TrayVisualState::Off, "Kiki Dive · 等待桌面恢复…".to_owned())
        );
        assert_eq!(shown(DaemonLifecycleState::Error).0, TrayVisualState::Alert);
    }
}
