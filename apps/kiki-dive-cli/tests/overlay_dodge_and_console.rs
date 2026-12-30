//! WU-2.2 acceptance tests for the Skydive overlay primitives, the status-card
//! occlusion dodge guard, and the opt-in loopback console server.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use divekit_desktop::desktop::Rect;
use kiki_dive_runtime::overlay::{
    InkTool, MAX_CANVASES, SkydiveCanvasError, SkydiveCanvasOutcome, SkydiveCanvasState,
    SkydiveColor, SkydivePrimitive, StatusCardGuard,
};
use kiki_dive_cli::console::{
    ConsoleConfig, ConsoleState, ConsoleStatus, ConsoleToken, start_console_if_enabled, valid_host,
    valid_origin,
};

const RED: SkydiveColor = SkydiveColor::rgb(255, 40, 40);
const GREEN: SkydiveColor = SkydiveColor::rgb(30, 200, 60);
const BLUE: SkydiveColor = SkydiveColor::rgb(40, 90, 255);
const CYAN: SkydiveColor = SkydiveColor::rgb(20, 220, 230);
const AMBER: SkydiveColor = SkydiveColor::rgb(255, 190, 40);
const MAGENTA: SkydiveColor = SkydiveColor::rgb(230, 40, 200);
const WHITE: SkydiveColor = SkydiveColor::rgb(250, 250, 250);
const DARK: SkydiveColor = SkydiveColor::rgba(20, 21, 24, 240);

macro_rules! visible_count {
    ($pixmap:expr) => {{
        let pixmap = &$pixmap;
        let mut count = 0usize;
        for y in 0..pixmap.height() {
            for x in 0..pixmap.width() {
                if pixmap.pixel(x, y).is_some_and(|p| p.alpha() > 0) {
                    count += 1;
                }
            }
        }
        count
    }};
}

macro_rules! is_visible {
    ($pixmap:expr, $x:expr, $y:expr) => {
        $pixmap.pixel($x, $y).is_some_and(|p| p.alpha() > 0)
    };
}

macro_rules! pixel_alpha {
    ($pixmap:expr, $x:expr, $y:expr) => {
        $pixmap.pixel($x, $y).map_or(0, |p| p.alpha())
    };
}

macro_rules! any_visible_near {
    ($pixmap:expr, $cx:expr, $cy:expr, $r:expr) => {{
        let pixmap = &$pixmap;
        let cx: i32 = $cx;
        let cy: i32 = $cy;
        let r: i32 = $r;
        let mut found = false;
        let y0 = (cy - r).max(0);
        let y1 = (cy + r).min(pixmap.height() as i32 - 1);
        let x0 = (cx - r).max(0);
        let x1 = (cx + r).min(pixmap.width() as i32 - 1);
        for y in y0..=y1 {
            for x in x0..=x1 {
                if pixmap
                    .pixel(x as u32, y as u32)
                    .is_some_and(|p| p.alpha() > 0)
                {
                    found = true;
                }
            }
        }
        found
    }};
}

macro_rules! render_one {
    ($primitive:expr) => {{
        let mut state = SkydiveCanvasState::new();
        let outcome = state.apply($primitive)?;
        assert_eq!(outcome, SkydiveCanvasOutcome::Drawn);
        state.render_to_pixmap(160, 120)
    }};
}

#[test]
fn all_skydive_primitives_render_expected_pixels() -> Result<(), Box<dyn std::error::Error>> {
    // 1. box: rounded outline, hollow interior.
    let pix = render_one!(SkydivePrimitive::Box {
        origin: (20.0, 20.0),
        size: (100.0, 60.0),
        radius: 10.0,
        stroke_width: 4.0,
        color: RED,
    });
    assert!(visible_count!(pix) > 0);
    assert!(any_visible_near!(pix, 70, 20, 3), "box top border");
    assert!(!is_visible!(pix, 70, 50), "box interior stays transparent");

    // 2. fill: solid pixels with exact color.
    let pix = render_one!(SkydivePrimitive::Fill {
        origin: (10.0, 10.0),
        size: (60.0, 40.0),
        color: GREEN,
    });
    let center = pix.pixel(40, 30).ok_or("fill center pixel missing")?;
    assert_eq!(
        (center.red(), center.green(), center.blue(), center.alpha()),
        (30, 200, 60, 255)
    );
    assert!(!is_visible!(pix, 90, 30));

    // 3. rect: sharp outline.
    let pix = render_one!(SkydivePrimitive::Rect {
        origin: (25.0, 20.0),
        size: (80.0, 50.0),
        stroke_width: 4.0,
        color: BLUE,
    });
    assert!(any_visible_near!(pix, 65, 20, 3), "rect top border");
    assert!(!is_visible!(pix, 65, 45), "rect interior stays transparent");

    // 4. line.
    let pix = render_one!(SkydivePrimitive::Line {
        from: (10.0, 10.0),
        to: (140.0, 100.0),
        stroke_width: 5.0,
        color: MAGENTA,
    });
    assert!(any_visible_near!(pix, 75, 55, 4), "line midpoint");
    assert!(!is_visible!(pix, 150, 10));

    // 5. platter: filled rounded backing including padding.
    let pix = render_one!(SkydivePrimitive::Platter {
        origin: (50.0, 40.0),
        size: (50.0, 30.0),
        padding: 10.0,
        stroke_width: 2.0,
        color: BLUE,
    });
    assert!(is_visible!(pix, 45, 45), "platter padding area");
    assert!(is_visible!(pix, 75, 55), "platter content area");
    assert!(!is_visible!(pix, 20, 20));

    // 6. circle.
    let pix = render_one!(SkydivePrimitive::Circle {
        center: (80.0, 60.0),
        radius: 30.0,
        stroke_width: 4.0,
        color: CYAN,
    });
    assert!(any_visible_near!(pix, 80, 30, 4), "circle top edge");
    assert!(!is_visible!(pix, 80, 60), "circle interior stays transparent");

    // 7. arc.
    let pix = render_one!(SkydivePrimitive::Arc {
        center: (80.0, 60.0),
        radius: 40.0,
        start_degrees: 0.0,
        end_degrees: 180.0,
        stroke_width: 4.0,
        color: AMBER,
    });
    assert!(any_visible_near!(pix, 120, 60, 4), "arc at 0 degrees");
    assert!(any_visible_near!(pix, 80, 100, 4), "arc at 90 degrees");
    assert!(any_visible_near!(pix, 40, 60, 4), "arc at 180 degrees");
    assert!(
        !any_visible_near!(pix, 80, 20, 4),
        "arc must not draw the unswept top half"
    );

    // 8. polyline.
    let pix = render_one!(SkydivePrimitive::Polyline {
        points: vec![(10.0, 100.0), (60.0, 20.0), (150.0, 90.0)],
        stroke_width: 4.0,
        color: GREEN,
    });
    assert!(any_visible_near!(pix, 35, 60, 4), "first polyline segment");
    assert!(any_visible_near!(pix, 105, 55, 4), "second polyline segment");
    assert!(visible_count!(pix) > 50);

    // 9. label: crisp backing plus glyphs.
    let pix = render_one!(SkydivePrimitive::Label {
        at: (10.0, 20.0),
        text: "Skydive label".into(),
        font_size: 18.0,
        color: WHITE,
        backing: DARK,
    });
    assert!(visible_count!(pix) > 100);
    assert!(pixel_alpha!(pix, 15, 30) > 0, "label backing pixel");
    assert!(!is_visible!(pix, 150, 10));

    // 10. canvas: registers the canvas and renders its named frame.
    let mut state = SkydiveCanvasState::new();
    let outcome = state.apply(SkydivePrimitive::Canvas {
        name: "board".into(),
        origin: (10.0, 10.0),
        size: (130.0, 90.0),
        stroke_width: 3.0,
        color: CYAN,
    })?;
    assert_eq!(
        outcome,
        SkydiveCanvasOutcome::CanvasSelected {
            name: "board".into(),
            created: true,
        }
    );
    assert_eq!(state.active_canvas(), Some("board"));
    assert_eq!(state.canvas_names(), vec!["board".to_owned()]);
    let pix = state.render_to_pixmap(160, 120);
    assert!(any_visible_near!(pix, 75, 10, 3), "canvas frame border");
    assert!(visible_count!(pix) > 200);

    // 11. ink (pen).
    let pix = render_one!(SkydivePrimitive::Ink {
        tool: InkTool::Pen,
        points: vec![(10.0, 90.0), (70.0, 20.0), (140.0, 80.0)],
        stroke_width: 5.0,
        color: MAGENTA,
        text: String::new(),
    });
    assert!(any_visible_near!(pix, 40, 55, 4), "ink midpoint");

    // 12. angle: filled sector with outline.
    let pix = render_one!(SkydivePrimitive::Angle {
        origin: (80.0, 60.0),
        radius: 40.0,
        start_degrees: 0.0,
        end_degrees: 90.0,
        stroke_width: 3.0,
        color: AMBER,
    });
    assert!(is_visible!(pix, 95, 75), "angle sector interior");
    assert!(!is_visible!(pix, 50, 30), "outside angle sector");

    // 13. canvas.list query returns {"canvases":[...]} and 14. clearAnnotations wipes pixels.
    let mut state = SkydiveCanvasState::new();
    state.apply(SkydivePrimitive::Canvas {
        name: "first".into(),
        origin: (10.0, 10.0),
        size: (120.0, 80.0),
        stroke_width: 2.0,
        color: CYAN,
    })?;
    state.apply(SkydivePrimitive::Fill {
        origin: (20.0, 20.0),
        size: (40.0, 40.0),
        color: GREEN,
    })?;
    state.apply(SkydivePrimitive::Canvas {
        name: "second".into(),
        origin: (10.0, 10.0),
        size: (120.0, 80.0),
        stroke_width: 2.0,
        color: BLUE,
    })?;
    let list = state.apply(SkydivePrimitive::CanvasList)?;
    match list {
        SkydiveCanvasOutcome::CanvasList { canvases } => {
            assert_eq!(canvases, vec!["first".to_owned(), "second".to_owned()]);
        }
        other => return Err(format!("unexpected canvas list outcome: {other:?}").into()),
    }
    assert_eq!(
        state.canvas_list_json(),
        serde_json::json!({ "canvases": ["first", "second"] })
    );
    let before = state.render_to_pixmap(160, 120);
    assert!(visible_count!(before) > 100);
    let cleared = state.apply(SkydivePrimitive::ClearAnnotations)?;
    assert_eq!(cleared, SkydiveCanvasOutcome::Cleared);
    let after = state.render_to_pixmap(160, 120);
    assert_eq!(visible_count!(after), 0, "annotations.clear must wipe to transparent");
    state.apply(SkydivePrimitive::Fill {
        origin: (5.0, 5.0),
        size: (20.0, 20.0),
        color: RED,
    })?;
    assert!(visible_count!(state.render_to_pixmap(160, 120)) > 0);
    state.clear_annotations();
    assert_eq!(visible_count!(state.render_to_pixmap(160, 120)), 0);
    Ok(())
}

#[test]
fn all_ink_tools_render_or_erase_as_expected() -> Result<(), Box<dyn std::error::Error>> {
    for tool in [
        InkTool::Pen,
        InkTool::Pen2,
        InkTool::Pen3,
        InkTool::Pen4,
        InkTool::Pen5,
        InkTool::Pen6,
        InkTool::Pen7,
    ] {
        let pix = render_one!(SkydivePrimitive::Ink {
            tool,
            points: vec![(20.0, 60.0), (70.0, 30.0), (130.0, 80.0)],
            stroke_width: 4.0,
            color: RED,
            text: String::new(),
        });
        assert!(visible_count!(pix) > 20, "{tool:?} should draw pixels");
    }

    // Eraser clears existing ink with BlendMode::Clear.
    let mut state = SkydiveCanvasState::new();
    state.apply(SkydivePrimitive::Fill {
        origin: (10.0, 10.0),
        size: (140.0, 100.0),
        color: GREEN,
    })?;
    assert!(is_visible!(state.render_to_pixmap(160, 120), 80, 60));
    state.apply(SkydivePrimitive::Ink {
        tool: InkTool::Eraser,
        points: vec![(30.0, 60.0), (130.0, 60.0)],
        stroke_width: 12.0,
        color: WHITE,
        text: String::new(),
    })?;
    let pix = state.render_to_pixmap(160, 120);
    assert_eq!(pixel_alpha!(pix, 80, 60), 0, "eraser clears the stroke path");
    assert!(is_visible!(pix, 15, 15), "outside the eraser path remains");
    assert!(is_visible!(pix, 80, 15), "above the eraser path remains");

    // Selection highlights the point bounds.
    let pix = render_one!(SkydivePrimitive::Ink {
        tool: InkTool::Selection,
        points: vec![(30.0, 30.0), (110.0, 80.0)],
        stroke_width: 2.0,
        color: CYAN,
        text: String::new(),
    });
    assert!(visible_count!(pix) > 50);
    assert!(any_visible_near!(pix, 25, 25, 6), "selection bounding box");

    // Text1 and Label draw backing and text.
    for tool in [InkTool::Text1, InkTool::Label] {
        let pix = render_one!(SkydivePrimitive::Ink {
            tool,
            points: vec![(20.0, 30.0)],
            stroke_width: 3.0,
            color: WHITE,
            text: "Ink text".into(),
        });
        assert!(visible_count!(pix) > 50, "{tool:?} text pixels");
        assert!(pixel_alpha!(pix, 25, 40) > 0, "{tool:?} backing");
    }

    // Bg fills the covered bounds.
    let pix = render_one!(SkydivePrimitive::Ink {
        tool: InkTool::Bg,
        points: vec![(10.0, 10.0), (150.0, 110.0)],
        stroke_width: 1.0,
        color: BLUE,
        text: String::new(),
    });
    assert!(is_visible!(pix, 30, 30));
    assert_eq!(visible_count!(pix), 140 * 100);
    Ok(())
}

#[test]
fn canvas_list_caps_at_32_and_rejects_the_33rd() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = SkydiveCanvasState::new();
    let empty = state.apply(SkydivePrimitive::CanvasList)?;
    match empty {
        SkydiveCanvasOutcome::CanvasList { canvases } => assert!(canvases.is_empty()),
        other => return Err(format!("unexpected outcome: {other:?}").into()),
    }
    for index in 0..MAX_CANVASES {
        let name = format!("canvas-{index}");
        let outcome = state.apply(SkydivePrimitive::Canvas {
            name: name.clone(),
            origin: (10.0, 10.0),
            size: (100.0, 60.0),
            stroke_width: 2.0,
            color: CYAN,
        })?;
        match outcome {
            SkydiveCanvasOutcome::CanvasSelected {
                name: selected,
                created,
            } => {
                assert_eq!(selected, name);
                assert!(created);
            }
            other => return Err(format!("unexpected outcome: {other:?}").into()),
        }
    }
    assert_eq!(state.canvas_count(), MAX_CANVASES);

    let overflow = state.apply(SkydivePrimitive::Canvas {
        name: "canvas-32".into(),
        origin: (10.0, 10.0),
        size: (100.0, 60.0),
        stroke_width: 2.0,
        color: CYAN,
    });
    match overflow {
        Err(SkydiveCanvasError::CanvasLimitExceeded { max }) => {
            assert_eq!(max, 32);
            assert!(SkydiveCanvasError::CanvasLimitExceeded { max }.to_string().contains("32"));
        }
        Ok(_) => return Err("the 33rd canvas was accepted".into()),
    }
    assert_eq!(state.canvas_count(), MAX_CANVASES);

    // Re-selecting an existing canvas at the cap does not overflow.
    let reselect = state.apply(SkydivePrimitive::Canvas {
        name: "canvas-0".into(),
        origin: (10.0, 10.0),
        size: (100.0, 60.0),
        stroke_width: 2.0,
        color: CYAN,
    })?;
    match reselect {
        SkydiveCanvasOutcome::CanvasSelected { name, created } => {
            assert_eq!(name, "canvas-0");
            assert!(!created);
        }
        other => return Err(format!("unexpected outcome: {other:?}").into()),
    }
    let list = state.canvas_list_json();
    assert_eq!(
        list.get("canvases")
            .and_then(|value| value.as_array())
            .map_or(0, |items| items.len()),
        32
    );
    assert!(visible_count!(state.render_to_pixmap(160, 120)) > 0);
    Ok(())
}

#[test]
fn renderer_helper_wires_skydive_canvas_fonts() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = SkydiveCanvasState::new();
    state.apply(SkydivePrimitive::Label {
        at: (8.0, 8.0),
        text: "Renderer helper".into(),
        font_size: 16.0,
        color: WHITE,
        backing: DARK,
    })?;
    let pixmap = kiki_dive_runtime::overlay::render_skydive_canvas(&state, 220, 80)?;
    assert!(visible_count!(pixmap) > 50);
    Ok(())
}

#[test]
fn status_card_guard_dodges_occluded_points_and_fails_closed()
-> Result<(), Box<dyn std::error::Error>> {
    let screen = Rect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    let card = Rect {
        x: 1540,
        y: 16,
        width: 360,
        height: 120,
    };
    let occluded = (1600, 80);

    let mut guard = StatusCardGuard::new(screen);
    guard.set_card(card);
    // 6 px padded coverage: left/top inclusive, right/bottom exclusive.
    assert!(guard.covers_point((card.x - 6, card.y - 6)));
    assert!(!guard.covers_point((card.x - 7, card.y)));
    assert!(!guard.covers_point((card.x, card.y - 7)));
    assert!(guard.covers_point(occluded));
    assert_eq!(guard.covered_point(&[(10, 10), occluded]), Some(occluded));
    assert!(!guard.covers_any(&[(10, 10), (100, 500)]));
    assert_eq!(
        guard.protected_rect(),
        Some(Rect {
            x: card.x - 6,
            y: card.y - 6,
            width: card.width + 12,
            height: card.height + 12,
        })
    );

    // Clear points never invoke the mover and never block input.
    let mut mover_calls = 0usize;
    let result = guard.clear_of_card(&[(10, 10)], |target| {
        mover_calls += 1;
        Some(target)
    });
    assert!(result.is_ok());
    assert_eq!(mover_calls, 0);
    let result = guard.clear_of_card(&[], |target| {
        mover_calls += 1;
        Some(target)
    });
    assert!(result.is_ok());
    assert_eq!(mover_calls, 0);

    // Occluded point: card dodges to the first clear corner (top-left).
    let mut requested = None;
    let result = guard.clear_of_card(&[occluded], |target| {
        mover_calls += 1;
        requested = Some(target);
        Some(target)
    });
    assert!(result.is_ok());
    assert_eq!(mover_calls, 1);
    let top_left = Rect {
        x: 0,
        y: 0,
        width: card.width,
        height: card.height,
    };
    assert_eq!(requested, Some(top_left));
    let moved = guard.card().ok_or("card disappeared after dodge")?;
    assert_eq!(moved, top_left);
    assert!(!guard.covers_point(occluded));
    assert!(guard.covers_point((10, 10)));
    assert_eq!(guard.dodge_seq(), 1);

    // Polling waits for an asynchronous card acknowledgement.
    let mut attempts = 0usize;
    let mut poll_guard = StatusCardGuard::with_card(screen, card)
        .with_timeout(Duration::from_millis(250))
        .with_poll_interval(Duration::from_millis(5));
    let result = poll_guard.clear_of_card(&[occluded], |target| {
        attempts += 1;
        if attempts >= 2 { Some(target) } else { None }
    });
    assert!(result.is_ok());
    assert_eq!(attempts, 2);
    assert!(!poll_guard.covers_point(occluded));

    // Fail-open non-blocking contract: card refuses to move -> guard tries to dodge,
    // logs warning, and still permits pointer action instead of blocking desktop control.
    let mut refusing = StatusCardGuard::with_card(screen, card).with_timeout(Duration::ZERO);
    let mut fired = 0usize;
    let outcome = refusing.run_point_action(
        &[occluded],
        |_target| None,
        || -> Result<(), &'static str> {
            fired += 1;
            Ok(())
        },
    );
    match outcome {
        Ok(Ok(())) => {}
        other => return Err(format!("expected non-blocking Ok(Ok(())), got {other:?}").into()),
    }
    assert_eq!(fired, 1, "action must still proceed when card refuses to dodge");
    assert_eq!(refusing.dodge_seq(), 1);
    assert_eq!(refusing.card(), Some(card));

    // Card reports a frame still over the target -> guard attempts dodge and still lets action run.
    let mut sticky = StatusCardGuard::with_card(screen, card).with_timeout(Duration::ZERO);
    let mut fired = 0usize;
    let outcome = sticky.run_point_action(
        &[occluded],
        |_target| Some(card),
        || -> Result<(), ()> {
            fired += 1;
            Ok(())
        },
    );
    match outcome {
        Ok(Ok(())) => {}
        other => return Err(format!("expected non-blocking Ok(Ok(())), got {other:?}").into()),
    }
    assert_eq!(fired, 1);
    assert_eq!(sticky.dodge_seq(), 1);

    // Hidden card protects nothing.
    let mut hidden = StatusCardGuard::with_card(screen, card);
    hidden.clear_card();
    assert!(hidden.card().is_none());
    assert!(!hidden.covers_point(occluded));
    let mut fired = 0usize;
    let outcome = hidden.run_point_action(
        &[occluded],
        |_target| None,
        || -> Result<(), ()> {
            fired += 1;
            Ok(())
        },
    );
    match outcome {
        Ok(Ok(())) => assert_eq!(fired, 1),
        other => return Err(format!("hidden card blocked action: {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn console_disabled_binds_zero_sockets() -> Result<(), Box<dyn std::error::Error>> {
    // Occupy a loopback port; a disabled console must return Ok(None) without
    // attempting a bind on that port (otherwise it would fail with AddrInUse).
    let probe = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = probe.local_addr()?.port();
    let config = ConsoleConfig {
        enabled: false,
        port,
        bearer_token: ConsoleToken::new("sentinel-token-must-not-leak"),
        ..Default::default()
    };
    assert!(!config.enabled);
    let handle = start_console_if_enabled(config.clone(), ConsoleState::default()).await?;
    assert!(handle.is_none());
    drop(probe);

    assert!(!ConsoleConfig::default().enabled);
    assert!(!ConsoleConfig::disabled().enabled);
    let debug = format!("{config:?}");
    assert!(!debug.contains("sentinel-token-must-not-leak"));
    assert!(debug.contains("[REDACTED]"));
    let display = format!("{}", config.bearer_token);
    assert_eq!(display, "[REDACTED]");
    assert!(!display.contains("sentinel-token-must-not-leak"));
    Ok(())
}

fn request_text(method: &str, path: &str, headers: &[(&str, &str)]) -> String {
    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n");
    if method == "POST" {
        request.push_str("Content-Length: 0\r\n");
    }
    request.push_str("\r\n");
    request
}

async fn http_request(
    port: u16,
    request: &str,
) -> Result<(u16, HashMap<String, String>, String), Box<dyn std::error::Error>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(request.as_bytes()).await?;
    stream.flush().await?;
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf)).await??;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("response missing header terminator")?;
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("response missing status line")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("response missing status code")?
        .parse::<u16>()?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    Ok((status, headers, body.to_string()))
}

fn assert_security_headers(headers: &HashMap<String, String>) {
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .map(String::as_str),
        Some("nosniff")
    );
    assert_eq!(
        headers.get("x-frame-options").map(String::as_str),
        Some("DENY")
    );
}

#[tokio::test]
async fn console_enabled_enforces_auth_host_origin_and_security_headers()
-> Result<(), Box<dyn std::error::Error>> {
    const TOKEN: &str = "sentinel-console-token-0123456789";
    let stops = Arc::new(AtomicUsize::new(0));
    let stops_for_state = Arc::clone(&stops);
    let state = ConsoleState::new(
        || ConsoleStatus {
            state: "idle".into(),
            active_jobs: 2,
            permission_pending: false,
            recording: false,
            skydive_connected: true,
        },
        move || {
            stops_for_state.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        },
    );
    let config = ConsoleConfig {
        enabled: true,
        port: 0,
        bearer_token: ConsoleToken::new(TOKEN),
        allowed_origins: Vec::new(),
    };
    let handle = start_console_if_enabled(config, state)
        .await?
        .ok_or("enabled console returned None")?;
    assert_eq!(handle.local_addr().ip().to_string(), "127.0.0.1");
    let port = handle.port();
    assert_ne!(port, 0);

    let good_host = format!("127.0.0.1:{port}");
    let good_origin = format!("http://127.0.0.1:{port}");
    let local_host = format!("localhost:{port}");
    let local_origin = format!("http://localhost:{port}");
    let wrong_port = if port == u16::MAX { 1 } else { port + 1 };
    let wrong_host = format!("127.0.0.1:{wrong_port}");
    let wrong_origin = format!("http://127.0.0.1:{wrong_port}");
    let wrong_local_origin = format!("http://localhost:{wrong_port}");
    let auth = format!("Bearer {TOKEN}");
    let bad_auth = format!("Bearer wrong-{TOKEN}");

    // Missing Bearer token -> 401 with security headers and zero token echo.
    let request = request_text("GET", "/api/health", &[("Host", &good_host)]);
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 401);
    assert_security_headers(&headers);
    assert!(!body.contains(TOKEN));
    assert!(!headers.iter().any(|(_, value)| value.contains(TOKEN)));

    // Wrong Bearer token -> 401.
    let request = request_text(
        "GET",
        "/api/health",
        &[("Host", &good_host), ("Authorization", &bad_auth)],
    );
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 401);
    assert_security_headers(&headers);
    assert!(!body.contains(TOKEN));

    // Forged Host -> 403 even with a valid token.
    let request = request_text(
        "GET",
        "/api/status",
        &[("Host", "evil.example"), ("Authorization", &auth)],
    );
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 403);
    assert_security_headers(&headers);
    assert!(!body.contains(TOKEN));

    // Wrong port in Host (DNS rebinding / port confusion) -> 403.
    for host in [wrong_host.as_str(), "localhost:1", "127.0.0.1.evil"] {
        let request = request_text(
            "GET",
            "/api/status",
            &[("Host", host), ("Authorization", &auth)],
        );
        let (status, headers, _) = http_request(port, &request).await?;
        assert_eq!(status, 403, "host {host} must be rejected");
        assert_security_headers(&headers);
    }

    // Bad Origin values -> 403.
    let bad_origins = [
        "http://evil.example".to_owned(),
        wrong_origin.clone(),
        wrong_local_origin.clone(),
        format!("https://127.0.0.1:{port}"),
        format!("http://127.0.0.1:{port}/"),
        "null".to_owned(),
    ];
    for origin in &bad_origins {
        let request = request_text(
            "GET",
            "/api/status",
            &[
                ("Host", &good_host),
                ("Origin", origin),
                ("Authorization", &auth),
            ],
        );
        let (status, headers, body) = http_request(port, &request).await?;
        assert_eq!(status, 403, "origin {origin} must be rejected");
        assert_security_headers(&headers);
        assert!(!body.contains(TOKEN));
    }

    // Exact loopback Host + Origin + Bearer -> 200 on /api/health.
    let request = request_text(
        "GET",
        "/api/health",
        &[
            ("Host", &good_host),
            ("Origin", &good_origin),
            ("Authorization", &auth),
        ],
    );
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 200);
    assert_security_headers(&headers);
    assert!(
        headers
            .get("content-type")
            .is_some_and(|value| value.contains("application/json"))
    );
    let json: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(json.get("status").and_then(|value| value.as_str()), Some("ok"));
    assert!(!body.contains(TOKEN));
    assert!(!headers.iter().any(|(_, value)| value.contains(TOKEN)));

    // /api/status works via localhost and leaks no secrets.
    let request = request_text(
        "GET",
        "/api/status",
        &[
            ("Host", &local_host),
            ("Origin", &local_origin),
            ("Authorization", &auth),
        ],
    );
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 200);
    assert_security_headers(&headers);
    assert!(!body.contains(TOKEN));
    assert!(!body.to_ascii_lowercase().contains("token"));
    assert!(!body.to_ascii_lowercase().contains("authorization"));
    assert!(!headers.iter().any(|(_, value)| value.contains(TOKEN)));
    let json: serde_json::Value = serde_json::from_str(&body)?;
    assert_eq!(json.get("state").and_then(|value| value.as_str()), Some("idle"));
    assert_eq!(json.get("active_jobs").and_then(|value| value.as_u64()), Some(2));
    assert_eq!(
        json.get("skydive_connected").and_then(|value| value.as_bool()),
        Some(true)
    );

    // POST /api/stop requires exact Origin, valid token, and only then fires.
    let request = request_text(
        "POST",
        "/api/stop",
        &[("Host", &good_host), ("Authorization", &auth)],
    );
    let (status, headers, _) = http_request(port, &request).await?;
    assert_eq!(status, 403, "mutating request without Origin is rejected");
    assert_security_headers(&headers);
    assert_eq!(stops.load(Ordering::SeqCst), 0);

    let request = request_text(
        "POST",
        "/api/stop",
        &[
            ("Host", &good_host),
            ("Origin", "http://evil.example"),
            ("Authorization", &auth),
        ],
    );
    let (status, _, _) = http_request(port, &request).await?;
    assert_eq!(status, 403);
    assert_eq!(stops.load(Ordering::SeqCst), 0);

    let request = request_text(
        "POST",
        "/api/stop",
        &[
            ("Host", &good_host),
            ("Origin", &good_origin),
            ("Authorization", &bad_auth),
        ],
    );
    let (status, _, _) = http_request(port, &request).await?;
    assert_eq!(status, 401);
    assert_eq!(stops.load(Ordering::SeqCst), 0);

    let request = request_text(
        "POST",
        "/api/stop",
        &[
            ("Host", &good_host),
            ("Origin", &good_origin),
            ("Authorization", &auth),
        ],
    );
    let (status, headers, body) = http_request(port, &request).await?;
    assert_eq!(status, 200);
    assert_security_headers(&headers);
    assert!(!body.contains(TOKEN));
    assert_eq!(stops.load(Ordering::SeqCst), 1);

    // Unknown routes still pass through the guard and carry security headers.
    let request = request_text(
        "GET",
        "/api/missing",
        &[("Host", &good_host), ("Authorization", &auth)],
    );
    let (status, headers, _) = http_request(port, &request).await?;
    assert_eq!(status, 404);
    assert_security_headers(&headers);

    handle.shutdown().await;
    let closed = tokio::net::TcpStream::connect(("127.0.0.1", port)).await;
    assert!(closed.is_err(), "shutdown must release the loopback port");
    Ok(())
}

#[tokio::test]
async fn console_rejects_insecure_configuration_and_validates_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    let empty_token = ConsoleConfig {
        enabled: true,
        port: 0,
        bearer_token: ConsoleToken::default(),
        ..Default::default()
    };
    assert!(start_console_if_enabled(empty_token, ConsoleState::default()).await.is_err());

    let spaced_token = ConsoleConfig {
        enabled: true,
        port: 0,
        bearer_token: ConsoleToken::new("bad token"),
        ..Default::default()
    };
    assert!(start_console_if_enabled(spaced_token, ConsoleState::default()).await.is_err());

    let cross_origin = ConsoleConfig {
        enabled: true,
        port: 0,
        bearer_token: ConsoleToken::new("token-123"),
        allowed_origins: vec!["http://evil.example".into()],
    };
    assert!(start_console_if_enabled(cross_origin, ConsoleState::default()).await.is_err());

    let token = ConsoleToken::new("correct-horse-battery");
    assert!(token.verify("correct-horse-battery"));
    assert!(!token.verify("correct-horse-batter"));
    assert!(!token.verify("correct-horse-battery-extra"));
    assert!(token.verify_authorization(Some("Bearer correct-horse-battery")));
    assert!(!token.verify_authorization(Some("Bearer wrong")));
    assert!(!token.verify_authorization(None));
    assert_eq!(format!("{token:?}"), "ConsoleToken([REDACTED])");
    assert_eq!(format!("{token}"), "[REDACTED]");
    assert!(!format!("{token:?}").contains("correct-horse-battery"));

    assert!(valid_host(Some("127.0.0.1:80"), 80));
    assert!(valid_host(Some("localhost"), 80));
    assert!(valid_host(Some("127.0.0.1:8080"), 8080));
    assert!(valid_host(Some("localhost:8080"), 8080));
    assert!(!valid_host(Some("127.0.0.1"), 8080));
    assert!(!valid_host(Some("localhost"), 8080));
    assert!(!valid_host(Some("localhost:8081"), 8080));
    assert!(!valid_host(Some("evil.example:8080"), 8080));
    assert!(!valid_host(None, 8080));

    assert!(valid_origin(Some("http://127.0.0.1:8080"), 8080));
    assert!(valid_origin(Some("http://localhost:8080"), 8080));
    assert!(valid_origin(Some("http://localhost"), 80));
    assert!(!valid_origin(Some("http://127.0.0.1:8081"), 8080));
    assert!(!valid_origin(Some("https://127.0.0.1:8080"), 8080));
    assert!(!valid_origin(Some("http://evil.example:8080"), 8080));
    assert!(valid_origin(None, 8080));
    Ok(())
}

#[tokio::test]
async fn runtime_ws_streams_sanitized_events_to_obs_while_keeping_api_authenticated()
-> Result<(), Box<dyn std::error::Error>> {
    use divekit_contract::OverlaySessionState;
    use kiki_dive_contract::RuntimeEventPayload;
    use futures::{SinkExt, StreamExt};
    use kiki_dive_cli::console::runtime_ws::RuntimeEventHub;
    use tokio_tungstenite::tungstenite::{
        Message as WsMessage,
        client::IntoClientRequest,
        http::{HeaderValue, header::ORIGIN},
    };

    const TOKEN: &str = "ws-console-secret-token";
    let hub = RuntimeEventHub::default();
    let state = ConsoleState::with_runtime_events(
        || ConsoleStatus::new("working"),
        || Box::pin(async { Ok(()) }),
        hub.clone(),
    );
    let handle = start_console_if_enabled(
        ConsoleConfig::enabled_on_loopback(0, TOKEN),
        state,
    )
    .await?
    .ok_or("console did not start")?;
    let port = handle.port();
    let good_host = format!("127.0.0.1:{port}");

    // 1. Control API `/api/status` still strictly rejects unauthenticated requests.
    let unauth_api = request_text("GET", "/api/status", &[("Host", &good_host)]);
    let (status, headers, _) = http_request(port, &unauth_api).await?;
    assert_eq!(status, 401);
    assert_security_headers(&headers);

    // 2. `/v1/events/runtime` rejects remote Origin and forged Host (CSWSH / DNS rebinding).
    //    Any app built on Tauri has the origin `tauri.localhost`: it is a stranger too.
    for origin in ["https://evil.example", "http://tauri.localhost", "tauri://localhost"] {
        let evil_origin_req = request_text(
            "GET",
            "/v1/events/runtime",
            &[("Host", &good_host), ("Origin", origin)],
        );
        let (status, headers, _) = http_request(port, &evil_origin_req).await?;
        assert_eq!(status, 403, "{origin}");
        assert_security_headers(&headers);
    }

    let forged_host_req = request_text(
        "GET",
        "/v1/events/runtime",
        &[("Host", "evil.example"), ("Origin", "null")],
    );
    let (status, headers, _) = http_request(port, &forged_host_req).await?;
    assert_eq!(status, 403);
    assert_security_headers(&headers);

    // 3. Real WebSocket client connects WITHOUT Authorization header, as a local file does.
    let ws_url = handle.runtime_ws_url();
    let mut ws_req = ws_url.into_client_request()?;
    ws_req
        .headers_mut()
        .insert(ORIGIN, HeaderValue::from_static("null"));
    let (mut ws_stream, resp) = tokio_tungstenite::connect_async(ws_req).await?;
    assert_eq!(resp.status().as_u16(), 101);

    // Wait briefly until subscriber registers on the broadcast hub.
    tokio::time::timeout(Duration::from_secs(2), async {
        while hub.subscriber_count() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    // Send a rogue client write frame — read-only bus must silently ignore it and stay open.
    ws_stream
        .send(WsMessage::Text(r#"{"cmd":"inject_click"}"#.into()))
        .await?;

    // 4. Publish genuine RuntimeEvent payloads and verify exact wire format & pre-sanitization.
    hub.publish(
        "sess_e2e",
        Some("local:monitor-0".into()),
        RuntimeEventPayload::Hotkey {
            chord: vec!["Ctrl".into(), "S".into()],
            repeat: 2,
            anchor_norm: None,
            hold_ms: None,
            app_name: Some("Photoshop".into()),
        },
    );
    hub.publish(
        "sess_e2e",
        None,
        RuntimeEventPayload::Text {
            preview: Some("Bearer sk-top-secret-key-9999".into()),
            char_count: 28,
            masked: false,
            anchor_norm: None,
            app_name: None,
        },
    );
    hub.publish(
        "sess_e2e",
        None,
        RuntimeEventPayload::BrowserStep {
            op: "goto".into(),
            summary: "https://github.com/settings/tokens?token=secret123".into(),
        },
    );
    hub.publish(
        "sess_e2e",
        None,
        RuntimeEventPayload::SessionState {
            state: OverlaySessionState::Stopped,
            reason: Some("user_estop".into()),
        },
    );

    let mut received = Vec::new();
    for _ in 0..4 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await?
            .ok_or("ws closed early")??;
        let text = msg.into_text()?;
        assert!(!text.contains("sk-top-secret-key-9999"), "raw secret leaked over WS");
        assert!(!text.contains("secret123"), "URL query token leaked over WS");
        let parsed: serde_json::Value = serde_json::from_str(&text)?;
        received.push(parsed);
    }

    // Verify top-level `topic` + `payload` structure matches frontend contract verbatim.
    assert_eq!(received[0]["topic"], "hotkey");
    assert_eq!(received[0]["payload"]["chord"], serde_json::json!(["Ctrl", "S"]));
    assert_eq!(received[0]["payload"]["repeat"], 2);

    assert_eq!(received[1]["topic"], "text");
    assert_eq!(received[1]["payload"]["masked"], true);
    assert!(received[1]["payload"].get("preview").is_none());

    assert_eq!(received[2]["topic"], "browser.step");
    assert_eq!(received[2]["payload"]["op"], "goto");
    assert_eq!(
        received[2]["payload"]["summary"],
        "https://github.com/settings/tokens"
    );

    assert_eq!(received[3]["topic"], "session.state");
    assert_eq!(received[3]["payload"]["state"], "stopped");
    assert_eq!(received[3]["payload"]["reason"], "user_estop");

    let _ = ws_stream.close(None).await;
    handle.shutdown().await;
    Ok(())
}
