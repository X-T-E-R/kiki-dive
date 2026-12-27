//! Offscreen deterministic visual verification renderer for `cua-hud-overlay`.
//!
//! Renders the default non-intrusive HUD (`edge_glow: false`, soft frosted cursor,
//! whisper silk trail, low-saturation mist ripple, 1px hairline ROI frame, and a
//! single translucent frosted-glass Ambient Action Pill at bottom-center) over a
//! realistic light desktop workspace so visual restraint is immediately verifiable.

use std::path::PathBuf;

use cua_contract::{
    CursorSemantic, DragPhase, InputFeedbackConfig, MouseButton, NormPoint, NormRect, ObserveKind,
    OverlaySessionState, PointerButtonPhase, RuntimeEvent, RuntimeEventPayload,
};
use cua_hud_overlay::{HudOverlayEngine, save_pixmap_png};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

fn draw_rrect_fill(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_rrect_stroke(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    color: Color,
    width: f32,
) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.anti_alias = true;
        paint.set_color(color);
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

fn make_clean_desktop_backdrop(width: u32, height: u32) -> Pixmap {
    let mut pixmap = Pixmap::new(width, height).expect("backdrop pixmap");
    let w = width as f32;
    let h = height as f32;

    // Quiet Apple-inspired alabaster desktop canvas (100% untouched true color)
    pixmap.fill(Color::from_rgba8(243, 243, 246, 255));

    // Clean mock native desktop app window in center with soft shadow
    let wx = w * 0.10;
    let wy = h * 0.08;
    let ww = w * 0.80;
    let wh = h * 0.78;
    for (dy, alpha) in [(16.0, 12u8), (8.0, 14u8), (3.0, 16u8)] {
        draw_rrect_fill(
            &mut pixmap,
            wx - 2.0,
            wy + dy,
            ww + 4.0,
            wh,
            16.0,
            Color::from_rgba8(15, 23, 42, alpha),
        );
    }
    draw_rrect_fill(&mut pixmap, wx, wy, ww, wh, 14.0, Color::from_rgba8(255, 255, 255, 255));
    draw_rrect_stroke(
        &mut pixmap,
        wx,
        wy,
        ww,
        wh,
        14.0,
        Color::from_rgba8(24, 24, 27, 22),
        1.0,
    );

    // Subtle top window chrome bar + neutral window dots
    draw_rrect_fill(&mut pixmap, wx, wy, ww, 42.0, 14.0, Color::from_rgba8(249, 249, 251, 255));
    for (i, c) in [
        Color::from_rgba8(212, 212, 216, 255),
        Color::from_rgba8(212, 212, 216, 255),
        Color::from_rgba8(212, 212, 216, 255),
    ]
    .iter()
    .enumerate()
    {
        let mut dot = PathBuilder::new();
        dot.push_circle(wx + 22.0 + (i as f32) * 16.0, wy + 21.0, 4.8);
        if let Some(p) = dot.finish() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            paint.set_color(*c);
            pixmap.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }

    // Left muted sidebar + placeholder document items
    draw_rrect_fill(
        &mut pixmap,
        wx + 1.0,
        wy + 42.0,
        196.0,
        wh - 43.0,
        0.0,
        Color::from_rgba8(250, 250, 252, 255),
    );
    for i in 0..5 {
        let ry = wy + 68.0 + (i as f32) * 32.0;
        let fill = if i == 1 {
            Color::from_rgba8(236, 236, 240, 255)
        } else {
            Color::from_rgba8(244, 244, 247, 255)
        };
        draw_rrect_fill(&mut pixmap, wx + 18.0, ry, 156.0, 20.0, 6.0, fill);
    }

    // Center quiet design canvas area
    draw_rrect_fill(
        &mut pixmap,
        wx + 228.0,
        wy + 72.0,
        490.0,
        360.0,
        10.0,
        Color::from_rgba8(248, 248, 250, 255),
    );
    draw_rrect_stroke(
        &mut pixmap,
        wx + 228.0,
        wy + 72.0,
        490.0,
        360.0,
        10.0,
        Color::from_rgba8(24, 24, 27, 16),
        1.0,
    );
    // Artboard content skeleton
    draw_rrect_fill(
        &mut pixmap,
        wx + 266.0,
        wy + 114.0,
        240.0,
        18.0,
        5.0,
        Color::from_rgba8(228, 228, 232, 255),
    );
    draw_rrect_fill(
        &mut pixmap,
        wx + 266.0,
        wy + 148.0,
        380.0,
        12.0,
        4.0,
        Color::from_rgba8(238, 238, 242, 255),
    );
    draw_rrect_fill(
        &mut pixmap,
        wx + 266.0,
        wy + 170.0,
        320.0,
        12.0,
        4.0,
        Color::from_rgba8(238, 238, 242, 255),
    );
    draw_rrect_fill(
        &mut pixmap,
        wx + 266.0,
        wy + 206.0,
        414.0,
        180.0,
        8.0,
        Color::from_rgba8(255, 255, 255, 255),
    );
    draw_rrect_stroke(
        &mut pixmap,
        wx + 266.0,
        wy + 206.0,
        414.0,
        180.0,
        8.0,
        Color::from_rgba8(24, 24, 27, 16),
        1.0,
    );

    // Right inspector panel with a subtle target card
    let rx = wx + ww - 264.0;
    draw_rrect_fill(
        &mut pixmap,
        rx,
        wy + 72.0,
        232.0,
        146.0,
        10.0,
        Color::from_rgba8(250, 250, 252, 255),
    );
    draw_rrect_stroke(
        &mut pixmap,
        rx,
        wy + 72.0,
        232.0,
        146.0,
        10.0,
        Color::from_rgba8(24, 24, 27, 18),
        1.0,
    );
    draw_rrect_fill(
        &mut pixmap,
        rx + 18.0,
        wy + 94.0,
        118.0,
        12.0,
        4.0,
        Color::from_rgba8(224, 224, 230, 255),
    );
    draw_rrect_fill(
        &mut pixmap,
        rx + 18.0,
        wy + 122.0,
        196.0,
        32.0,
        7.0,
        Color::from_rgba8(241, 241, 245, 255),
    );
    // Subtle dark charcoal primary action button in target app
    draw_rrect_fill(
        &mut pixmap,
        rx + 18.0,
        wy + 168.0,
        196.0,
        32.0,
        8.0,
        Color::from_rgba8(32, 32, 36, 255),
    );

    pixmap
}

fn main() {
    let out_dir = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:/Programs/AI/RustCUA/evidence/stage3-ui"));
    std::fs::create_dir_all(&out_dir).expect("create evidence dir");

    let (w, h) = (1280u32, 720u32);
    // Default non-intrusive configuration (`edge_glow: false`, single frosted pill)
    let mut cfg = InputFeedbackConfig::default();
    cfg.hold_ms = 3_000;
    let mut engine = HudOverlayEngine::new(cfg);

    let events = vec![
        RuntimeEvent {
            seq: 1,
            ts_ms: 1000,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::SessionState {
                state: OverlaySessionState::Working,
                reason: None,
            },
        },
        RuntimeEvent {
            seq: 2,
            ts_ms: 1010,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::Observe {
                kind: ObserveKind::Zoom,
                roi_norm: Some(NormRect {
                    x: 0.28,
                    y: 0.18,
                    width: 0.38,
                    height: 0.50,
                }),
            },
        },
        RuntimeEvent {
            seq: 3,
            ts_ms: 1020,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::PointerDrag {
                from: NormPoint { x: 0.42, y: 0.54 },
                to: NormPoint { x: 0.61, y: 0.36 },
                button: MouseButton::Left,
                phase: DragPhase::Move,
            },
        },
        RuntimeEvent {
            seq: 4,
            ts_ms: 1030,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::PointerMove {
                point: NormPoint { x: 0.58, y: 0.42 },
                vx: 620.0,
                vy: -240.0,
                semantic: CursorSemantic::Arrow,
            },
        },
        RuntimeEvent {
            seq: 5,
            ts_ms: 1040,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::PointerMove {
                point: NormPoint { x: 0.76, y: 0.34 },
                vx: 760.0,
                vy: -280.0,
                semantic: CursorSemantic::Pointer,
            },
        },
        RuntimeEvent {
            seq: 6,
            ts_ms: 1050,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::PointerButton {
                point: NormPoint { x: 0.76, y: 0.34 },
                button: MouseButton::Left,
                phase: PointerButtonPhase::Click,
                count: 1,
            },
        },
        RuntimeEvent {
            seq: 7,
            ts_ms: 1070,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::Hotkey {
                chord: vec!["Ctrl".into(), "S".into()],
                repeat: 2,
                anchor_norm: None,
                hold_ms: None,
                app_name: Some("Export Layer".into()),
            },
        },
        RuntimeEvent {
            seq: 8,
            ts_ms: 1100,
            session_id: "preview".into(),
            monitor_id: Some("local:monitor-0".into()),
            payload: RuntimeEventPayload::AnnotationDraw {
                command: serde_json::json!({
                    "kind": "box",
                    "rect": { "x": 0.695, "y": 0.18, "width": 0.18, "height": 0.20 },
                    "label": "Export Layer"
                }),
            },
        },
    ];

    for ev in &events {
        engine.ingest_event(ev, w, h);
        engine.step(0.016);
    }
    for _ in 0..5 {
        engine.step(0.016);
    }

    let mut backdrop = make_clean_desktop_backdrop(w, h);
    engine.render_into(&mut backdrop);
    let out_path = out_dir.join("native-hud-offscreen-1280x720.png");
    save_pixmap_png(&backdrop, &out_path).expect("save hud preview png");
    println!("saved {}", out_path.display());
}
