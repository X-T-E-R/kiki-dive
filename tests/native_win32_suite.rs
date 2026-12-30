use kiki_dive_runtime::{i18n, overlay, tray};
#[path = "../src/tray/win32.rs"]
pub mod win32;
use tray::TrayAvailability::{Available, Unavailable};

use divekit_desktop::desktop::{
    Rect,
    win32_plan::{self, Keys},
};

#[test]
fn failed_modifier_rollback_retries_only_outstanding_strokes() {
    let mut keys = Keys::default();
    let mut attempts = Vec::new();
    let result = keys.press("@", [0x11, 0xa5, 0x10, 0x51], |vk, down| {
        attempts.push((vk, down));
        match (vk, down) {
            (0x51, true) => Err("press"),
            (0xa5 | 0x11, false) => Err("rollback"),
            _ => Ok(()),
        }
    });
    assert_eq!(result, Err("press"));
    assert_eq!(
        &attempts[4..],
        &[(0x10, false), (0xa5, false), (0x11, false)]
    );
    assert!(keys.held("@"));
    let mut retry = Vec::new();
    assert_eq!(
        keys.release("@", |vk| {
            retry.push(vk);
            if vk == 0x11 { Err("busy") } else { Ok(()) }
        }),
        Err("busy")
    );
    assert_eq!(retry, [0xa5, 0x11]);
    assert!(keys.held("@"));
    keys.release("@", |vk| {
        assert_eq!(vk, 0x11);
        Ok::<_, &str>(())
    })
    .unwrap();
    assert!(!keys.held("@"));
}

fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[tokio::test(start_paused = true)]
async fn cropped_mixed_dpi_actions_land_on_the_observed_monitor_after_sendinput_scaling() {
    use divekit_desktop::desktop::{
        CaptureRequest, DesktopBackend, FakeDesktop, InputKind, MonitorInfo, MouseButton,
        NormPoint, Primitive,
    };
    use futures::{StreamExt, poll};
    use tokio_util::sync::CancellationToken;

    let d = FakeDesktop::with_monitors(vec![
        MonitorInfo {
            id: "main".into(),
            bounds: rect(0, 0, 192, 108),
            scale_factor: 1.0,
            primary: true,
            work_area: None,
        },
        MonitorInfo {
            id: "left".into(),
            bounds: rect(-256, -36, 256, 144),
            scale_factor: 1.5,
            primary: false,
            work_area: None,
        },
    ])
    .unwrap();
    let desk = d.observe(Default::default()).await.unwrap().bounds;
    assert_eq!(desk, rect(-256, -36, 448, 144));
    let decode = |v, origin, extent| {
        let absolute = win32_plan::absolute(v, origin, extent).unwrap();
        origin + ((absolute as u32 * extent) >> 16) as i32
    };
    let mut cursor = (desk.x, desk.y);
    let mut events = d.events();
    let start = NormPoint { x: 0., y: 0. };
    let center = NormPoint { x: 0.5, y: 0.5 };
    let end = NormPoint { x: 1., y: 1. };
    let button = MouseButton::Left;
    for (id, first, mid, last) in [
        ("left", (-256, -36), (-128, 36), (-1, 107)),
        ("main", (0, 0), (96, 54), (191, 107)),
    ] {
        let crop = d
            .observe(CaptureRequest {
                monitor_id: Some(id.into()),
                max_size: Some((48, 27)),
            })
            .await
            .unwrap();
        assert_eq!(crop.frame.dimensions(), (48, 27));
        // Replay the shared driver's physical motions through the Win32 16-bit
        // virtual desktop axis. Check the pointer at each press, release and wheel.
        for (action, expected) in [
            (Primitive::Move { point: center }, vec![mid]),
            (
                Primitive::Click {
                    point: end,
                    button,
                    count: 1,
                },
                vec![last, last],
            ),
            (
                Primitive::Drag {
                    from: start,
                    to: center,
                    button,
                },
                vec![first, mid],
            ),
            (
                Primitive::Scroll {
                    target: end,
                    delta: 1,
                },
                vec![last],
            ),
        ] {
            let moving = matches!(action, Primitive::Move { .. });
            d.apply(crop.observation_id, action, CancellationToken::new())
                .await
                .unwrap();
            let mut actual = Vec::new();
            while let std::task::Poll::Ready(Some(event)) = poll!(events.next()) {
                match event.unwrap().kind {
                    InputKind::Motion { dx, dy } => {
                        cursor.0 = decode(cursor.0 + dx as i32, desk.x, desk.width);
                        cursor.1 = decode(cursor.1 + dy as i32, desk.y, desk.height);
                    }
                    InputKind::Button { .. } | InputKind::Scroll { .. } => actual.push(cursor),
                    _ => unreachable!(),
                }
            }
            if moving {
                actual.push(cursor);
            }
            assert_eq!(actual, expected, "{id}");
        }
    }
}

#[test]
fn dirty_union_clips_before_merging_and_upload_skips_gaps() {
    let damage = [
        rect(-1, -2, 3, 3),
        rect(3, 2, 9, 4),
        rect(1, 1, 0, 1),
        rect(8, 1, 1, 1),
    ];
    let mut dst = [0xaa; 48];
    let src = [1, 2, 3, 4].repeat(12);
    let union = win32_plan::dirty_union(4, 3, &damage, |r| {
        win32_plan::copy_bgra(&mut dst, &src, 4, r);
    });
    assert_eq!(union, Some(rect(0, 0, 4, 3)));
    assert_eq!(&dst[..8], &[3, 2, 1, 4, 3, 2, 1, 4]);
    assert_eq!(&dst[8..44], &[0xaa; 36]);
    assert_eq!(&dst[44..], &[3, 2, 1, 4]);
    assert_eq!(
        win32_plan::dirty_union(4, 3, &damage[2..], |_| panic!()),
        None
    );
    assert_eq!(
        win32_plan::dirty_union(4, 3, &[rect(2, 1, 1, 1)], |_| {}),
        Some(rect(2, 1, 1, 1))
    );
}

#[test]
fn pill_hits_only_the_local_interactive_region() {
    let region = Some(rect(7, 5, 20, 12));
    for (x, y) in [(7, 5), (26, 16), (12, 10)] {
        assert!(win32_plan::pill_hit(region, x, y));
        assert!(!win32_plan::pill_hit(None, x, y));
    }
    for (x, y) in [(-1, 5), (6, 5), (7, 4), (27, 5), (7, 17)] {
        assert!(!win32_plan::pill_hit(region, x, y));
    }
}

#[test]
fn explorer_restart_republishes_registration_and_menu_uses_latest_locale() {
    let (status, rx) = tokio::sync::watch::channel(Unavailable);
    let mut registrations = 0;
    for (ok, expected) in [(true, Available), (false, Unavailable), (true, Available)] {
        win32::taskbar_created(&status, || {
            registrations += 1;
            ok
        });
        assert_eq!(*rx.borrow(), expected);
    }
    assert_eq!(registrations, 3);
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = i18n::Locale::En;
    assert_eq!(
        win32::labels(&panel),
        ["Quick controls", "Open console", "Quit"]
    );
    panel.settings.locale = i18n::Locale::ZhCn;
    assert_eq!(win32::labels(&panel), ["快捷控制", "打开控制台", "退出"]);
    assert!(win32::replay_label(&panel).is_none());
    let id = uuid::Uuid::new_v4();
    panel.last_trace = Some((id, 42));
    assert_eq!(win32::replay_label(&panel), Some(("回放上次轨迹", id, 42)));
    panel.permission_pending = true;
    assert!(win32::replay_label(&panel).is_none());
}

#[test]
fn tray_recording_entry_tracks_the_acknowledged_snapshot() {
    use kiki_dive_runtime::recording::RecordingState::*;
    use overlay::PanelAction::*;
    let mut panel = overlay::panel::QuickPanel::default();
    panel.settings.locale = i18n::Locale::Ru;
    let catalog = i18n::I18nCatalog::new(panel.settings.locale);
    for (state, label, action) in [
        (Idle, i18n::MsgKey::RecStart, StartRecording),
        (Failed, i18n::MsgKey::RecStart, StartRecording),
        (Recording, i18n::MsgKey::RecStop, StopRecording),
        (ProtectedPaused, i18n::MsgKey::RecStop, StopRecording),
    ] {
        panel.recording.state = state;
        let items = win32::menu_items(&panel);
        assert_eq!(items.last(), Some(&(catalog.text(label), action)));
        assert_eq!(items.len(), 4);
    }
    panel.recording.state = Unavailable;
    assert_eq!(win32::menu_items(&panel).len(), 3);
}

#[test]
fn helmet_has_a_vermilion_shell_dark_port_and_matching_msb_first_mask() {
    for size in [16, 24, 32, 48] {
        let (pixels, mask) = win32::helmet(size);
        let stride = size.div_ceil(16) * 2;
        assert_eq!(pixels.len(), size * size);
        assert_eq!(mask.len(), stride * size);
        assert_eq!(pixels[0], [0; 4]);
        assert_eq!(
            pixels[(size * 3 / 16) * size + size / 2],
            [40, 78, 217, 255]
        );
        assert_eq!(pixels[(size / 2) * size + size / 2], [24, 21, 20, 255]);
        assert!(pixels.iter().any(|p| (1..255).contains(&p[3])));
        for (i, pixel) in pixels.iter().enumerate() {
            let x = i % size;
            let transparent = mask[(i / size) * stride + x / 8] & (0x80 >> (x % 8)) != 0;
            assert_eq!(transparent, pixel[3] == 0);
            assert!(pixel[..3].iter().all(|c| *c <= pixel[3]));
        }
    }
}

#[test]
fn successful_rollback_leaves_the_surrounding_chord_intact() {
    let mut keys = Keys::default();
    keys.press("Ctrl", [0x11], |_, _| Ok::<_, ()>(())).unwrap();
    assert_eq!(
        keys.press("!", [0x10, 0x31], |vk, down| {
            if down && vk == 0x31 {
                Err("failed")
            } else {
                Ok(())
            }
        }),
        Err("failed")
    );
    assert!(!keys.held("!"));
    assert!(keys.held("Ctrl"));
    assert_eq!(keys.strokes().copied().collect::<Vec<_>>(), [0x11]);
}

#[test]
fn partial_rows_use_full_source_stride_and_preserve_alpha() {
    let mut dst = [0; 64];
    let src: Vec<u8> = (0..64).collect();
    let union = win32_plan::dirty_union(4, 4, &[rect(1, 1, 1, 2), rect(3, 2, 8, 1)], |r| {
        win32_plan::copy_bgra(&mut dst, &src, 4, r);
    });
    assert_eq!(union, Some(rect(1, 1, 3, 2)));
    assert_eq!(&dst[20..24], &[22, 21, 20, 23]);
    assert_eq!(&dst[36..48], &[38, 37, 36, 39, 0, 0, 0, 0, 46, 45, 44, 47]);
    assert_eq!(&dst[48..], &[0; 16]);
}

#[test]
fn known_folder_start_id_only_matches_the_registered_id() {
    use win32_plan::{AppTarget, StartApp, app_target, executable, start_app};
    let id = r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\notepad.exe";
    assert_eq!(app_target(id).unwrap(), AppTarget::Name(id));
    assert_eq!(executable(id, &[], |_| panic!("not an App Path")), None);
    let mut apps = vec![StartApp {
        name: id.into(),
        id: "Other!App".into(),
    }];
    assert_eq!(start_app(id, &apps), None);
    apps.push(StartApp {
        name: "Notepad".into(),
        id: id.into(),
    });
    assert_eq!(start_app(&id.to_lowercase(), &apps), Some(id));
    for invalid in [r"{bad}\notepad.exe", &format!(r"{id}\..\other.exe")] {
        assert!(app_target(invalid).is_err());
    }
}

#[test]
fn layered_window_swaps_red_blue_once_and_preserves_coverage() {
    let mut dst = [0xff; 8];
    win32_plan::copy_bgra(&mut dst, &[128, 0, 0, 128, 0, 0, 0, 0], 2, rect(0, 0, 2, 1));
    assert_eq!(dst, [0, 0, 128, 128, 0, 0, 0, 0]);
}
