//! WU-2.1 V1 Discriminating Acceptance Experiment (EXECUTION_PLAN.md:129).
//!
//! Exercises a real 4K (3840x2160) treeless canvas with:
//! 1. Full-resolution parent capture F7 ("SAVE" button at (1920, 1080)) and two
//!    overlapping local HD zoom crops derived from the exact same source buffer;
//! 2. 0 px bidirectional coordinate inverse transform verification;
//! 3. Passive peek / perception read / preview non-consumption and non-renewal;
//! 4. One-shot sibling consumption (click on crop A succeeds; overlapping sibling
//!    crop B and parent F7 are immediately rejected with `capture_consumed`);
//! 5. Scene revision invalidation when F7 "SAVE" mutates to F8 "DELETE" at the
//!    exact same (1920, 1080) coordinates (`capture_scene_revision_mismatch`);
//! 6. Target resize rejection (`capture_frame_mismatch`), TTL expiry without
//!    passive renewal (`capture_expired`), oversized (>8192 px / >32 Mi px) tiling
//!    coordinate remap, and worker-absent native zoom independence.
//!
//! Saves inspectable 4K and HD crop PNGs plus a structured JSON report under
//! `evidence/wu-2.1/`.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cua_vision::capture_registry::{
    CaptureActionError, CaptureActionRequest, CaptureLookupError, CapturePublication, CaptureRegistryConfig,
    CaptureService, CaptureStoreError, CaptureTarget, DerivedCapturePublication, EncodedScreenshotDimensions,
    MonotonicClock, NativeActionDimensions, ScreenshotToActionTransform,
};
use cua_vision::observation_revision::{CapturedNode, ObservationLineage, ObservationMode};
use cua_vision::perception_client::{PerceptionCancellation, PerceptionClient};
use cua_vision::tiling::{TileConfig, merge_and_deduplicate_regions, plan_tiles, remap_tile_regions};
use cua_vision::visual_contract::{VisualParseErrorCode, VisualRegion, VisualRegionBounds, VisualRegionKind};
use image::{ImageFormat, Rgba, RgbaImage, imageops};
use serde_json::json;
use sha2::{Digest, Sha256};

const CANVAS_W: u32 = 3840;
const CANVAS_H: u32 = 2160;
const BTN_X: u32 = 1760;
const BTN_Y: u32 = 1020;
const BTN_W: u32 = 320;
const BTN_H: u32 = 120;
const BTN_CENTER_X: f64 = 1920.0;
const BTN_CENTER_Y: f64 = 1080.0;

#[derive(Default)]
struct ManualClock(AtomicU64);

impl ManualClock {
    fn advance(&self, duration: Duration) {
        self.0.fetch_add(
            u64::try_from(duration.as_millis()).expect("duration fits u64"),
            Ordering::SeqCst,
        );
    }
}

impl MonotonicClock for ManualClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CanvasState {
    F7Save,
    F8Delete,
}

fn fill_rect(img: &mut RgbaImage, x: u32, y: u32, w: u32, h: u32, color: Rgba<u8>) {
    let x_end = (x + w).min(img.width());
    let y_end = (y + h).min(img.height());
    for py in y..y_end {
        for px in x..x_end {
            img.put_pixel(px, py, color);
        }
    }
}

fn stroke_rect(img: &mut RgbaImage, x: u32, y: u32, w: u32, h: u32, thickness: u32, color: Rgba<u8>) {
    fill_rect(img, x, y, w, thickness, color);
    fill_rect(img, x, y + h.saturating_sub(thickness), w, thickness, color);
    fill_rect(img, x, y, thickness, h, color);
    fill_rect(img, x + w.saturating_sub(thickness), y, thickness, h, color);
}

/// 5x7 crisp bitmap font for readable high-resolution evidence labels.
fn glyph_rows(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '6' => [0x0E, 0x10, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0x00; 7],
    }
}

fn draw_text(img: &mut RgbaImage, x: u32, y: u32, scale: u32, text: &str, color: Rgba<u8>) {
    let mut cursor_x = x;
    for ch in text.chars() {
        let rows = glyph_rows(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    fill_rect(img, cursor_x + rx * scale, y + (ry as u32) * scale, scale, scale, color);
                }
            }
        }
        cursor_x += 6 * scale;
    }
}

/// Synthesizes a realistic 4K (3840x2160) treeless canvas with CAD-like grid,
/// dense icon rail, inspector panel, and a central action button that changes
/// meaning at the exact same pixel coordinates between F7 ("SAVE") and F8 ("DELETE").
fn render_4k_canvas(state: CanvasState) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(CANVAS_W, CANVAS_H, Rgba([18, 22, 28, 255]));

    // Subtle 120px engineering grid across the main viewport.
    for gx in (160..3200).step_by(120) {
        fill_rect(&mut img, gx, 96, 1, CANVAS_H - 96, Rgba([30, 37, 46, 255]));
    }
    for gy in (96..CANVAS_H).step_by(120) {
        fill_rect(&mut img, 160, gy, 3040, 1, Rgba([30, 37, 46, 255]));
    }

    // Top bar.
    fill_rect(&mut img, 0, 0, CANVAS_W, 96, Rgba([26, 31, 40, 255]));
    fill_rect(&mut img, 0, 95, CANVAS_W, 2, Rgba([58, 69, 86, 255]));
    let header = match state {
        CanvasState::F7Save => "RUSTCUA 4K CANVAS F7 - REV 7 - 3840X2160",
        CanvasState::F8Delete => "RUSTCUA 4K CANVAS F8 - REV 8 - 3840X2160",
    };
    draw_text(&mut img, 48, 28, 5, header, Rgba([226, 232, 240, 255]));

    // Left dense icon toolbar (14 small 36x36 icons simulating treeless CAD tools).
    fill_rect(&mut img, 0, 96, 160, CANVAS_H - 96, Rgba([22, 27, 35, 255]));
    fill_rect(&mut img, 159, 96, 2, CANVAS_H - 96, Rgba([52, 62, 78, 255]));
    for idx in 0..14u32 {
        let iy = 140 + idx * 132;
        fill_rect(&mut img, 34, iy, 92, 92, Rgba([35, 43, 55, 255]));
        stroke_rect(&mut img, 34, iy, 92, 92, 2, Rgba([82, 97, 120, 255]));
        let accent = if idx % 3 == 0 {
            Rgba([74, 173, 255, 255])
        } else if idx % 3 == 1 {
            Rgba([245, 184, 65, 255])
        } else {
            Rgba([148, 163, 184, 255])
        };
        fill_rect(&mut img, 62, iy + 28, 36, 36, accent);
    }

    // Right inspector panel.
    fill_rect(&mut img, 3200, 96, 640, CANVAS_H - 96, Rgba([22, 27, 35, 255]));
    fill_rect(&mut img, 3200, 96, 2, CANVAS_H - 96, Rgba([52, 62, 78, 255]));
    draw_text(&mut img, 3248, 148, 4, "INSPECTOR", Rgba([180, 194, 212, 255]));
    for row in 0..8u32 {
        let ry = 240 + row * 110;
        fill_rect(&mut img, 3248, ry, 540, 68, Rgba([31, 38, 49, 255]));
        stroke_rect(&mut img, 3248, ry, 540, 68, 2, Rgba([60, 72, 90, 255]));
    }

    // Center modal card containing two distinct action buttons and precision fiducials.
    let card_x = 1320;
    let card_y = 720;
    let card_w = 1200;
    let card_h = 720;
    fill_rect(&mut img, card_x, card_y, card_w, card_h, Rgba([28, 34, 44, 255]));
    stroke_rect(&mut img, card_x, card_y, card_w, card_h, 4, Rgba([94, 110, 134, 255]));

    // Modal title & state banner.
    let banner = match state {
        CanvasState::F7Save => "FRAME F7: CONFIRM SAVE",
        CanvasState::F8Delete => "FRAME F8: CONFIRM DELETE",
    };
    draw_text(
        &mut img,
        card_x + 70,
        card_y + 70,
        5,
        banner,
        Rgba([241, 245, 249, 255]),
    );

    // Secondary neutral button on the left (unchanged between F7 and F8).
    fill_rect(&mut img, 1400, 1020, 280, 120, Rgba([55, 65, 81, 255]));
    stroke_rect(&mut img, 1400, 1020, 280, 120, 3, Rgba([148, 163, 184, 255]));
    draw_text(&mut img, 1440, 1062, 5, "CANCEL", Rgba([226, 232, 240, 255]));

    // Primary action button at exact [1760..2080, 1020..1140], center (1920, 1080).
    let (btn_bg, btn_border, btn_label, label_x) = match state {
        CanvasState::F7Save => (Rgba([22, 138, 72, 255]), Rgba([74, 222, 128, 255]), "SAVE", BTN_X + 95),
        CanvasState::F8Delete => (
            Rgba([185, 28, 28, 255]),
            Rgba([248, 113, 113, 255]),
            "DELETE",
            BTN_X + 64,
        ),
    };
    fill_rect(&mut img, BTN_X, BTN_Y, BTN_W, BTN_H, btn_bg);
    stroke_rect(&mut img, BTN_X, BTN_Y, BTN_W, BTN_H, 4, btn_border);
    draw_text(&mut img, label_x, BTN_Y + 42, 5, btn_label, Rgba([255, 255, 255, 255]));

    // High-contrast 1-pixel precision crosshair marker right at (1920, 1080) corners
    // and unique fiducial ticks inside the overlap zone so bit-for-bit crop checks catch
    // any 1-pixel shift or downscale blur immediately.
    img.put_pixel(1920, 1024, Rgba([255, 255, 0, 255]));
    img.put_pixel(1921, 1024, Rgba([0, 255, 255, 255]));
    img.put_pixel(1920, 1135, Rgba([255, 0, 255, 255]));

    // Dense micro-controls below the button inside the overlap zone (1680..2400, 1200..1360).
    for i in 0..8u32 {
        let bx = 1480 + i * 110;
        fill_rect(&mut img, bx, 1240, 84, 56, Rgba([40, 49, 63, 255]));
        stroke_rect(&mut img, bx, 1240, 84, 56, 2, Rgba([100, 116, 139, 255]));
        fill_rect(
            &mut img,
            bx + 26,
            1258,
            32,
            20,
            Rgba([(60 + i * 24) as u8, (190 - i * 15) as u8, 220, 255]),
        );
    }

    img
}

fn encode_png(img: &RgbaImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png)
        .expect("encode RGBA image to PNG");
    out.into_inner()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn evidence_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evidence/wu-2.1")
}

#[tokio::test]
async fn v1_4k_treeless_canvas_discriminating_experiment() {
    let evidence = evidence_dir();
    std::fs::create_dir_all(&evidence).expect("create evidence/wu-2.1 directory");

    // 1. Render real 4K (3840x2160) F7 ("SAVE") and F8 ("DELETE") frames.
    let f7_full = render_4k_canvas(CanvasState::F7Save);
    let f8_full = render_4k_canvas(CanvasState::F8Delete);
    assert_eq!(f7_full.dimensions(), (CANVAS_W, CANVAS_H));
    assert_eq!(f8_full.dimensions(), (CANVAS_W, CANVAS_H));

    // Overlapping HD 1:1 local zoom crops from the exact same 4K F7 source.
    let crop_a_rect = (1440u32, 780u32, 960u32, 600u32);
    let crop_b_rect = (1680u32, 900u32, 960u32, 600u32);

    let crop_a_img =
        imageops::crop_imm(&f7_full, crop_a_rect.0, crop_a_rect.1, crop_a_rect.2, crop_a_rect.3).to_image();
    let crop_b_img =
        imageops::crop_imm(&f7_full, crop_b_rect.0, crop_b_rect.1, crop_b_rect.2, crop_b_rect.3).to_image();
    let f8_crop_img =
        imageops::crop_imm(&f8_full, crop_a_rect.0, crop_a_rect.1, crop_a_rect.2, crop_a_rect.3).to_image();

    // Bit-for-bit verification: every pixel in both crops equals the un-downsampled 4K source.
    for y in 0..crop_a_rect.3 {
        for x in 0..crop_a_rect.2 {
            assert_eq!(
                crop_a_img.get_pixel(x, y),
                f7_full.get_pixel(crop_a_rect.0 + x, crop_a_rect.1 + y)
            );
        }
    }
    for y in 0..crop_b_rect.3 {
        for x in 0..crop_b_rect.2 {
            assert_eq!(
                crop_b_img.get_pixel(x, y),
                f7_full.get_pixel(crop_b_rect.0 + x, crop_b_rect.1 + y)
            );
        }
    }

    let f7_full_png = encode_png(&f7_full);
    let crop_a_png = encode_png(&crop_a_img);
    let crop_b_png = encode_png(&crop_b_img);
    let f8_crop_png = encode_png(&f8_crop_img);
    let f8_full_png = encode_png(&f8_full);

    // Persist inspectable evidence PNGs for visual audit.
    std::fs::write(evidence.join("canvas_4k_f7_full.png"), &f7_full_png).expect("write f7 full");
    std::fs::write(evidence.join("canvas_4k_f7_crop_a_hd.png"), &crop_a_png).expect("write crop a");
    std::fs::write(evidence.join("canvas_4k_f7_crop_b_hd.png"), &crop_b_png).expect("write crop b");
    std::fs::write(evidence.join("canvas_4k_f8_mutated_crop_hd.png"), &f8_crop_png).expect("write f8 mutated crop");

    // 2. Register F7 + two overlapping HD crops in CaptureService with deterministic clock.
    let clock = Arc::new(ManualClock::default());
    let service = CaptureService::with_clock(
        CaptureRegistryConfig {
            max_captures: 16,
            max_total_bytes: 64 * 1024 * 1024,
            max_encoded_width: 8192,
            max_encoded_height: 8192,
            max_decoded_bytes: 128 * 1024 * 1024,
            ttl: Duration::from_secs(30),
        },
        Arc::<ManualClock>::clone(&clock),
    )
    .expect("create CaptureService");

    let target = CaptureTarget::Window {
        pid: 4242,
        window_id: 9001,
    };
    let binding = service.binding("wu21-4k-canvas", 1).expect("binding");
    let native_4k = NativeActionDimensions::new(CANVAS_W, CANVAS_H).expect("4k dims");

    let f7_id = service
        .publish(CapturePublication {
            png_bytes: f7_full_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(CANVAS_W, CANVAS_H).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 7,
            parent_capture_id: None,
        })
        .expect("publish F7 full frame");

    let transform_a =
        ScreenshotToActionTransform::new(1.0, 0.0, 0.0, 1.0, f64::from(crop_a_rect.0), f64::from(crop_a_rect.1))
            .expect("transform A");
    let transform_b =
        ScreenshotToActionTransform::new(1.0, 0.0, 0.0, 1.0, f64::from(crop_b_rect.0), f64::from(crop_b_rect.1))
            .expect("transform B");

    let crop_a_id = service
        .publish_derived_crop(DerivedCapturePublication {
            parent_capture_id: f7_id,
            png_bytes: crop_a_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(crop_a_rect.2, crop_a_rect.3).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: transform_a,
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 7,
        })
        .expect("derive crop A from F7");

    let crop_b_id = service
        .publish_derived_crop(DerivedCapturePublication {
            parent_capture_id: f7_id,
            png_bytes: crop_b_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(crop_b_rect.2, crop_b_rect.3).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: transform_b,
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 7,
        })
        .expect("derive crop B from F7");

    // Verify 0.0 px bidirectional inverse transform across both overlapping crops.
    let inv_a = transform_a.inverse().expect("inverse A");
    let inv_b = transform_b.inverse().expect("inverse B");
    let (local_ax, local_ay) = inv_a.apply(BTN_CENTER_X, BTN_CENTER_Y);
    let (local_bx, local_by) = inv_b.apply(BTN_CENTER_X, BTN_CENTER_Y);
    assert_eq!((local_ax, local_ay), (480.0, 300.0));
    assert_eq!((local_bx, local_by), (240.0, 180.0));
    let (roundtrip_ax, roundtrip_ay) = transform_a.apply(local_ax, local_ay);
    let (roundtrip_bx, roundtrip_by) = transform_b.apply(local_bx, local_by);
    let max_coord_error_px = (roundtrip_ax - BTN_CENTER_X)
        .abs()
        .max((roundtrip_ay - BTN_CENTER_Y).abs())
        .max((roundtrip_bx - BTN_CENTER_X).abs())
        .max((roundtrip_by - BTN_CENTER_Y).abs());
    assert_eq!(max_coord_error_px, 0.0, "HD crop inverse error must be 0 px");

    // 3. Passive peek, perception read, and preview_action must neither consume nor renew TTL.
    let peek_before = service.observe_passive_peek(crop_a_id, &binding).unwrap();
    assert_eq!(peek_before.parent_ticket_id, f7_id);
    assert_eq!(peek_before.family_members, 3);
    clock.advance(Duration::from_secs(5));
    let _perception = service.read_for_perception(crop_a_id, &binding).unwrap();
    let preview = service
        .preview_action(CaptureActionRequest {
            capture_id: crop_a_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: local_ax,
            screenshot_y: local_ay,
            current_scene_revision: 7,
        })
        .expect("preview must succeed without consuming");
    assert_eq!((preview.action_x, preview.action_y), (BTN_CENTER_X, BTN_CENTER_Y));
    let peek_after = service.observe_passive_peek(crop_a_id, &binding).unwrap();
    assert_eq!(
        peek_after.expires_at, peek_before.expires_at,
        "passive peek and preview must never extend F7 TTL"
    );

    // 4. First click via crop A succeeds and hits "SAVE"; sibling crop B and parent F7 fail closed.
    let mut delivered_actions: Vec<(&str, f64, f64)> = Vec::new();
    let first_admit = service
        .admit_action(CaptureActionRequest {
            capture_id: crop_a_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: local_ax,
            screenshot_y: local_ay,
            current_scene_revision: 7,
        })
        .expect("first click on crop A must be admitted");
    assert_eq!(
        (first_admit.action_x, first_admit.action_y),
        (BTN_CENTER_X, BTN_CENTER_Y)
    );
    delivered_actions.push(("SAVE", first_admit.action_x, first_admit.action_y));

    let sibling_err = service
        .admit_action(CaptureActionRequest {
            capture_id: crop_b_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: local_bx,
            screenshot_y: local_by,
            current_scene_revision: 7,
        })
        .expect_err("sibling crop B must be rejected after crop A consumed family ticket");
    assert_eq!(sibling_err, CaptureActionError::Lookup(CaptureLookupError::Consumed));
    assert_eq!(sibling_err.wire_code(), "capture_consumed");

    let parent_err = service
        .admit_action(CaptureActionRequest {
            capture_id: f7_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: BTN_CENTER_X,
            screenshot_y: BTN_CENTER_Y,
            current_scene_revision: 7,
        })
        .expect_err("parent F7 must also be consumed");
    assert_eq!(parent_err, CaptureActionError::Lookup(CaptureLookupError::Consumed));
    assert_eq!(delivered_actions.len(), 1);

    // 5. F7 "SAVE" -> F8 "DELETE" at the exact same coordinates: stale F7 ticket rejected.
    let f7_prime_id = service
        .publish(CapturePublication {
            png_bytes: f7_full_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(CANVAS_W, CANVAS_H).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 7,
            parent_capture_id: None,
        })
        .expect("publish fresh F7'");
    let f7_prime_crop = service
        .publish_derived_crop(DerivedCapturePublication {
            parent_capture_id: f7_prime_id,
            png_bytes: crop_a_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(crop_a_rect.2, crop_a_rect.3).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: transform_a,
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 7,
        })
        .expect("derive crop from F7'");

    // Publish F8 ("DELETE" at exact same (1920, 1080)), advancing target scene revision to 8.
    let f8_id = service
        .publish(CapturePublication {
            png_bytes: f8_full_png,
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(CANVAS_W, CANVAS_H).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 8,
            parent_capture_id: None,
        })
        .expect("publish F8");
    assert_eq!(service.latest_scene_revision(&target), 8);

    // Passive peek on F7' must NOT roll back revision or revive F7'.
    let _ = service.observe_passive_peek(f7_prime_crop, &binding);
    assert_eq!(service.latest_scene_revision(&target), 8);

    let f7_stale_err = service
        .admit_action(CaptureActionRequest {
            capture_id: f7_prime_crop,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: local_ax,
            screenshot_y: local_ay,
            current_scene_revision: 7, // caller even submits old rev 7
        })
        .expect_err("F7' ticket must be rejected once target advanced to F8");
    assert_eq!(
        f7_stale_err,
        CaptureActionError::SceneRevisionMismatch {
            capture_revision: 7,
            current_revision: 8,
        }
    );
    assert_eq!(f7_stale_err.wire_code(), "capture_scene_revision_mismatch");
    // Confirm DELETE was never delivered.
    assert_eq!(delivered_actions.len(), 1);

    // 6. Target resize mismatch rejection on live F8.
    let resized = NativeActionDimensions::new(2560, 1440).unwrap();
    let resize_err = service
        .admit_action(CaptureActionRequest {
            capture_id: f8_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: resized,
            screenshot_x: BTN_CENTER_X,
            screenshot_y: BTN_CENTER_Y,
            current_scene_revision: 8,
        })
        .expect_err("target resize must reject F8");
    assert_eq!(resize_err, CaptureActionError::NativeActionFrameMismatch);
    assert_eq!(resize_err.wire_code(), "capture_frame_mismatch");

    // 7. Passive reads do not renew TTL: advancing past 30s expires F8 and refuses derivation.
    clock.advance(Duration::from_secs(31));
    let expired_err = service
        .admit_action(CaptureActionRequest {
            capture_id: f8_id,
            binding: binding.clone(),
            target: target.clone(),
            current_native_action_dimensions: native_4k,
            screenshot_x: BTN_CENTER_X,
            screenshot_y: BTN_CENTER_Y,
            current_scene_revision: 8,
        })
        .expect_err("F8 must expire after TTL without passive renewal");
    assert_eq!(expired_err, CaptureActionError::Lookup(CaptureLookupError::Expired));
    let derive_expired_err = service
        .publish_derived_crop(DerivedCapturePublication {
            parent_capture_id: f8_id,
            png_bytes: f8_crop_png.clone(),
            target: target.clone(),
            encoded_dimensions: EncodedScreenshotDimensions::new(crop_a_rect.2, crop_a_rect.3).unwrap(),
            native_action_dimensions: native_4k,
            screenshot_to_action: transform_a,
            session_id: Arc::from("wu21-4k-canvas"),
            session_generation: 1,
            scene_revision: 8,
        })
        .expect_err("deriving a crop from an expired parent must fail closed");
    assert_eq!(derive_expired_err, CaptureStoreError::ParentCaptureUnavailable);

    // 8. ObservationLineage confirms F7 "Save" -> F8 "Delete" semantic mutation produces Diff.
    let mut lineage = ObservationLineage::new("canvas-4k", 8).unwrap();
    let rev7 = lineage
        .observe(
            vec![
                CapturedNode {
                    identity: "canvas-root",
                    depth: 0,
                    body: "Window \"Canvas\" rev=7".to_owned(),
                    actionable_index: None,
                },
                CapturedNode {
                    identity: "primary-btn",
                    depth: 1,
                    body: "Button \"SAVE\" bounds=(1760,1020,320,120)".to_owned(),
                    actionable_index: Some(0),
                },
            ],
            None,
            false,
        )
        .unwrap();
    let rev8 = lineage
        .observe(
            vec![
                CapturedNode {
                    identity: "canvas-root",
                    depth: 0,
                    body: "Window \"Canvas\" rev=8".to_owned(),
                    actionable_index: None,
                },
                CapturedNode {
                    identity: "primary-btn",
                    depth: 1,
                    body: "Button \"DELETE\" bounds=(1760,1020,320,120)".to_owned(),
                    actionable_index: Some(0),
                },
            ],
            Some(&rev7.revision_id),
            false,
        )
        .unwrap();
    assert_ne!(rev7.revision_id, rev8.revision_id);
    assert_ne!(rev8.mode, ObservationMode::NoChange);

    // 9. Worker-absent independence + oversized (>8192 px / >32 Mi px) tiling coordinate remap.
    let unavailable_client = PerceptionClient::unavailable();
    assert!(!unavailable_client.is_available());
    let unavailable_err = unavailable_client
        .parse(
            "f7-crop-a",
            crop_a_rect.2,
            crop_a_rect.3,
            &crop_a_png,
            &PerceptionCancellation::default(),
        )
        .await
        .expect_err("unavailable worker must fail cleanly with NotInstalled");
    assert_eq!(unavailable_err.code, VisualParseErrorCode::NotInstalled);

    let tile_plan =
        plan_tiles(9600, 4320, 4 * 1024 * 1024, TileConfig::default()).expect("plan tiles for 9600x4320 ultrawide");
    assert!(tile_plan.is_tiled());
    assert!(tile_plan.tiles.len() >= 6);
    // Simulate a duplicate detection in the overlap region between tile 0 and tile 1.
    let tile0 = tile_plan.tiles[0];
    let tile1 = tile_plan.tiles[1];
    assert!(tile1.x < tile0.x + tile0.width, "adjacent tiles must overlap");
    let global_x = tile1.x + 16;
    let global_y = 200;
    let batch0 = remap_tile_regions(
        tile0,
        &[VisualRegion {
            id: "t0-icon".to_owned(),
            kind: VisualRegionKind::Icon,
            bounds: VisualRegionBounds {
                x: global_x - tile0.x,
                y: global_y - tile0.y,
                width: 48,
                height: 48,
            },
            text: None,
            label: Some("save-icon".to_owned()),
            confidence: 0.72,
            interactive: true,
            parent_id: None,
            group_id: None,
            reading_order: None,
        }],
        9600,
        4320,
    );
    let batch1 = remap_tile_regions(
        tile1,
        &[VisualRegion {
            id: "t1-icon".to_owned(),
            kind: VisualRegionKind::Icon,
            bounds: VisualRegionBounds {
                x: global_x - tile1.x,
                y: global_y - tile1.y,
                width: 48,
                height: 48,
            },
            text: None,
            label: Some("save-icon".to_owned()),
            confidence: 0.91,
            interactive: true,
            parent_id: None,
            group_id: None,
            reading_order: None,
        }],
        9600,
        4320,
    );
    let merged = merge_and_deduplicate_regions(&[batch0, batch1], 0.5);
    assert_eq!(merged.len(), 1, "overlap seam duplicate must deduplicate to 1 region");
    assert_eq!(merged[0].bounds.x, global_x);
    assert_eq!(merged[0].bounds.y, global_y);
    assert!((merged[0].confidence - 0.91).abs() < 1e-9);

    // 10. Persist machine-readable V1 experiment evidence report.
    let report = json!({
        "work_unit": "WU-2.1",
        "deliverable": "V1",
        "canvas_dimensions": { "width": CANVAS_W, "height": CANVAS_H },
        "primary_button_bounds": { "x": BTN_X, "y": BTN_Y, "width": BTN_W, "height": BTN_H, "center": [BTN_CENTER_X, BTN_CENTER_Y] },
        "crops": {
            "crop_a": { "rect": [crop_a_rect.0, crop_a_rect.1, crop_a_rect.2, crop_a_rect.3], "local_center": [local_ax, local_ay], "sha256": sha256_hex(&crop_a_png) },
            "crop_b": { "rect": [crop_b_rect.0, crop_b_rect.1, crop_b_rect.2, crop_b_rect.3], "local_center": [local_bx, local_by], "sha256": sha256_hex(&crop_b_png) },
            "f8_mutated_crop": { "rect": [crop_a_rect.0, crop_a_rect.1, crop_a_rect.2, crop_a_rect.3], "sha256": sha256_hex(&f8_crop_png) },
            "f7_full": { "sha256": sha256_hex(&f7_full_png), "bytes": f7_full_png.len() }
        },
        "checks": {
            "same_frame_hd_pixel_exact_match": "Pass",
            "bidirectional_inverse_error_px": max_coord_error_px,
            "passive_and_preview_non_consuming_non_renewing": "Pass",
            "first_click_crop_a_admitted_save": "Pass",
            "sibling_crop_b_rejected_code": sibling_err.wire_code(),
            "parent_f7_rejected_code": parent_err.wire_code(),
            "f7_to_f8_save_to_delete_rejected_code": f7_stale_err.wire_code(),
            "target_resize_rejected_code": resize_err.wire_code(),
            "ttl_expiry_rejected_code": expired_err.wire_code(),
            "worker_absent_native_zoom_independent": "Pass",
            "oversized_9600x4320_tile_count": tile_plan.tiles.len(),
            "oversized_overlap_dedup_exact_coords": [merged[0].bounds.x, merged[0].bounds.y]
        },
        "honest_gaps": [
            {
                "component": "OmniParser v2 ONNX (icon_detect) & PP-OCRv5 real weights",
                "status": "Gap",
                "reason": "Local hash-pinned ONNX weights and onnxruntime.dll are not pre-downloaded on this machine; real_models.rs remains #[ignore].",
                "repro_command": "python model-packs/fetch_model_packs.py --pack omniparser-v2-onnx-agpl --dest model-packs/downloads"
            },
            {
                "component": "OmniParser v3 TorchScript (icon_detect_v3 YOLOv9-E MIT) & icon_caption (Florence-2 MIT)",
                "status": "Gap",
                "reason": "Local 281 MB TorchScript / 1.08 GB safetensors weights and torchvision/transformers are not installed on this host.",
                "repro_command": "python model-packs/fetch_model_packs.py --pack omniparser-v3-torchscript-mit --dest model-packs/downloads && python workers/omniparser-v3/benchmark_compare.py --v3-weights-dir model-packs/downloads"
            },
            {
                "component": "Chinese PP-OCRv5 dictionary (zh-CN)",
                "status": "Gap",
                "reason": "Upstream artifacts.lock.json pins only en_PP-OCRv5_mobile_rec_onnx; Chinese recognizer weights and character dictionary require separate hash pinning."
            }
        ]
    });
    std::fs::write(
        evidence.join("v1_experiment_report.json"),
        serde_json::to_string_pretty(&report).expect("serialize report"),
    )
    .expect("write v1_experiment_report.json");
}
