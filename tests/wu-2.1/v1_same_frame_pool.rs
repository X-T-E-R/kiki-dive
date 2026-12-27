//! Root-crate WU-2.1 integration test verifying `deskdive::frame::SourceFramePool`
//! and `deskdive::host::observation::{crop_same_frame_hd, derive_zoom_view}` on a
//! 4K (3840x2160) treeless canvas.
//!
//! Registered via `evidence/wu-2.1/root_cargo_wiring.md` for `WU-0.1` to wire
//! into root `Cargo.toml` as `[[test]] name = "wu21_same_frame_pool"`.

use std::sync::Arc;

use deskdive::desktop::{MonitorInfo, Observation, Rect};
use deskdive::frame::{SOURCE_POOL_MAX_BYTES, SOURCE_POOL_MAX_SLOTS, SourceFrameError, SourceFramePool};
use image::{Rgba, RgbaImage};

fn make_4k_obs(id: u64, fill_r: u8) -> Observation {
    let mut frame = RgbaImage::from_pixel(3840, 2160, Rgba([fill_r, 30, 40, 255]));
    // Paint a distinctive 4x4 target block at (1918..1922, 1078..1082).
    for y in 1078..1082 {
        for x in 1918..1922 {
            frame.put_pixel(x, y, Rgba([22, 138, 72, 255]));
        }
    }
    let bounds = Rect {
        x: 0,
        y: 0,
        width: 3840,
        height: 2160,
    };
    Observation {
        observation_id: id,
        captured_at: tokio::time::Instant::now(),
        bounds,
        frame: Arc::new(frame),
        monitors: vec![MonitorInfo {
            id: "display-4k".to_owned(),
            bounds,
            scale_factor: 2.0,
            primary: true,
            work_area: Some(bounds),
        }],
        active_window: None,
        pointer: None,
    }
}

#[test]
fn same_frame_4k_pool_enforces_hd_crops_budget_and_no_rebind() {
    assert_eq!(SOURCE_POOL_MAX_SLOTS, 16);
    assert_eq!(SOURCE_POOL_MAX_BYTES, 64 * 1024 * 1024);

    let mut pool = SourceFramePool::new();
    let f7 = make_4k_obs(7, 18);
    pool.insert(&f7, 7).expect("4K frame fits in 64 MiB budget");

    let roi_a = Rect {
        x: 1440,
        y: 780,
        width: 960,
        height: 600,
    };
    let roi_b = Rect {
        x: 1680,
        y: 900,
        width: 960,
        height: 600,
    };
    let crop_a = pool.crop_hd(7, roi_a, None).expect("crop A");
    let crop_b = pool.crop_hd(7, roi_b, None).expect("crop B");

    assert_eq!(crop_a.source_digest, crop_b.source_digest);
    assert_eq!(crop_a.image.get_pixel(480, 300), &Rgba([22, 138, 72, 255]));
    assert_eq!(crop_b.image.get_pixel(240, 180), &Rgba([22, 138, 72, 255]));

    assert_eq!(
        crop_a.transform.crop_pixel_to_source_pixel(480.0, 300.0).unwrap(),
        (1920.0, 1080.0)
    );
    assert_eq!(
        crop_b.transform.crop_pixel_to_source_pixel(240.0, 180.0).unwrap(),
        (1920.0, 1080.0)
    );

    // Inserting two more 4K frames (~33 MiB each) exceeds 64 MiB and evicts frame 7.
    pool.insert(&make_4k_obs(8, 25), 8).unwrap();
    pool.insert(&make_4k_obs(9, 32), 9).unwrap();
    assert_eq!(
        pool.crop_hd(7, roi_a, None).unwrap_err(),
        SourceFrameError::Evicted { observation_id: 7 }
    );
    // Rebinding evicted ID 7 to a new frame is strictly forbidden.
    assert_eq!(
        pool.insert(&make_4k_obs(7, 99), 10).unwrap_err(),
        SourceFrameError::ObservationIdReused(7)
    );
}
