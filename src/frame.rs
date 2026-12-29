//! Compact frame metadata and local verification contracts.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use cua_contract::{
    CoordMapper, ImageFormat, JPEG_QUALITY_MAX, JPEG_QUALITY_MIN, JpegSubsampling,
    ObservationMeta as WireObservationMeta, PngCompression, PngFilter, ResizeFilter, ViewGeometry,
};
use fast_image_resize::{
    FilterType as FirFilterType, PixelType as FirPixelType, ResizeAlg as FirResizeAlg,
    ResizeOptions as FirResizeOptions, Resizer as FirResizer,
    images::{CroppedImage as FirCroppedImage, Image as FirImage, ImageRef as FirImageRef},
};
pub use image::RgbaImage;
use image::imageops;
use thiserror::Error;
use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use crate::desktop::{MonitorInfo, NormPoint, Observation, Rect, WindowInfo};

pub const GRID_WIDTH: usize = 256;
pub const GRID_HEIGHT: usize = 160;

#[derive(Clone, PartialEq, Eq)]
pub struct FrameSignature {
    /// Row-major luminance, one byte per cell.
    pub luma: Box<[u8; GRID_WIDTH * GRID_HEIGHT]>,
    pub digest: u64,
}

/// Dirty bounds use the same virtual desktop pixels as the source observation.
pub type DirtyRect = Rect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsDelta {
    pub focus_changed: bool,
    pub title_changed: bool,
    pub geometry_changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoiComparison {
    MeaningfulChange,
    CursorFlickerOnly,
    Unchanged,
    Inconclusive,
}

/// Full-frame mean absolute luminance difference (normalized to `[0, 1]`).
///
/// Uses the 256×160 `FrameSignature` luma grid: `Σ|ΔY| / (255·N)`. This is a
/// cheap candidate signal only; local or color-only changes must be confirmed
/// with [`compare_roi_pixels`] on original pixels.
pub fn frame_signature_luma_mad(a: &FrameSignature, b: &FrameSignature) -> f64 {
    const N: usize = GRID_WIDTH * GRID_HEIGHT;
    let sum: u64 = a
        .luma
        .iter()
        .zip(b.luma.iter())
        .map(|(left, right)| u64::from(left.abs_diff(*right)))
        .sum();
    sum as f64 / (255.0 * N as f64)
}

/// Original-pixel ROI comparison shared by frame-difference and adaptive
/// settle logic. Bounds and raster dimensions must match; the ROI must lie
/// fully inside the source bounds. Ignores alpha and rounding noise (`<= 3`
/// per RGB channel) and classifies a narrow contiguous vertical stroke as
/// caret flicker instead of meaningful change.
pub fn compare_roi_pixels(
    before: &RgbaImage,
    before_bounds: Rect,
    after: &RgbaImage,
    after_bounds: Rect,
    roi: Rect,
) -> RoiComparison {
    if before_bounds != after_bounds || before.dimensions() != after.dimensions() {
        return RoiComparison::Inconclusive;
    }
    let Some((x, y, w, h)) = roi_pixels(before_bounds, before.dimensions(), roi) else {
        return RoiComparison::Inconclusive;
    };
    const CARET_MAX_WIDTH: u32 = 4;
    const CARET_MAX_HEIGHT: u32 = 48;
    const CARET_MIN_HEIGHT: u32 = 8;
    let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
    let mut changed = 0;
    let mut row_changed = [0u32; CARET_MAX_HEIGHT as usize];
    let mut columns = [(0u32, 0u32); CARET_MAX_WIDTH as usize];
    let mut column_count = 0;
    for row in 0..h {
        // Most rows in a desktop capture are identical even during an edit.
        let start = ((y + row) as usize * before.width() as usize + x as usize) * 4;
        let range = start..start + w as usize * 4;
        if before.as_raw()[range.clone()] == after.as_raw()[range] {
            continue;
        }
        for col in 0..w {
            let a = before.get_pixel(x + col, y + row);
            let b = after.get_pixel(x + col, y + row);
            if (0..3).all(|i| a[i].abs_diff(b[i]) <= 3) {
                continue;
            }
            changed += 1;
            left = left.min(col);
            right = right.max(col + 1);
            top = top.min(row);
            bottom = bottom.max(row + 1);
            if right - left > CARET_MAX_WIDTH || bottom - top > CARET_MAX_HEIGHT {
                return RoiComparison::MeaningfulChange;
            }
            row_changed[(row - top) as usize] += 1;
            match columns[..column_count].iter_mut().find(|(c, _)| *c == col) {
                Some((_, count)) => *count += 1,
                None => {
                    columns[column_count] = (col, 1);
                    column_count += 1;
                }
            }
        }
    }
    if changed == 0 {
        return RoiComparison::Unchanged;
    }
    let (width, height) = (right - left, bottom - top);
    let min_row = width.div_ceil(2);
    let contiguous_stroke = height >= CARET_MIN_HEIGHT
        && height >= width * 4
        && column_count as u32 == width
        && row_changed[..height as usize].iter().all(|&count| count >= min_row);
    if contiguous_stroke && changed * 4 >= width * height * 3 {
        RoiComparison::CursorFlickerOnly
    } else {
        RoiComparison::MeaningfulChange
    }
}

fn roi_pixels(bounds: Rect, dims: (u32, u32), roi: Rect) -> Option<(u32, u32, u32, u32)> {
    fn axis(origin: i32, length: u32, start: i32, size: u32, pixels: u32) -> Option<(u32, u32)> {
        let first = u32::try_from(origin.checked_sub(start)?).ok()?;
        let last = first.checked_add(length.checked_sub(1)?)?;
        if last >= size || pixels == 0 {
            return None;
        }
        let scale = f64::from(pixels - 1) / f64::from((size - 1).max(1));
        let first = (f64::from(first) * scale).round() as u32;
        let last = (f64::from(last) * scale).round() as u32;
        Some((first, last - first + 1))
    }
    if roi.width == 0 || roi.height == 0 {
        return None;
    }
    let (x, w) = axis(roi.x, roi.width, bounds.x, bounds.width, dims.0)?;
    let (y, h) = axis(roi.y, roi.height, bounds.y, bounds.height, dims.1)?;
    Some((x, y, w, h))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDecision {
    pub reason: FrameReason,
    pub send_frame: bool,
    pub dirty_rect: Option<DirtyRect>,
    pub os_delta: OsDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameReason {
    Initial,
    Uncompared,
    ContentChanged,
    GeometryChanged,
    MonitorChanged,
    FocusChanged,
    Unchanged,
}

/// Local adapter acknowledgement, never a tool argument. Only an unchanged
/// capture can reuse an earlier upload. Failed uploads do not qualify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDelivery {
    Sent(u64),
    Unchanged {
        observation_id: u64,
        last_sent_observation_id: u64,
    },
}

/// A stream may alias its latest offered frame to the last successful upload.
/// Review captures and MCP observations are never offered through this path.
#[cfg(feature = "byok")]
#[derive(Default)]
pub(crate) struct TransmittedObservations {
    tracking: bool,
    offered: Option<(u64, Rect, u64)>,
    sent: Option<(u64, Rect, u64)>,
    unchanged: Option<u64>,
}

#[cfg(feature = "byok")]
impl TransmittedObservations {
    /// A new socket needs a fresh upload acknowledgement, but may resend the
    /// frame already offered to this stream without another desktop capture.
    pub fn begin_epoch(&mut self, latest: Option<&Observation>, scene_revision: u64) {
        if self.offered.is_none()
            && let Some(frame) = latest
        {
            self.offer(frame, scene_revision);
        }
        self.tracking = true;
        self.sent = None;
        self.unchanged = None;
    }

    pub fn offer(&mut self, frame: &Observation, scene_revision: u64) {
        let next = (frame.observation_id, frame.bounds, scene_revision);
        if self.offered != Some(next) {
            self.offered = Some(next);
            self.unchanged = None;
        }
    }

    pub fn acknowledge(&mut self, delivery: FrameDelivery) {
        let Some((id, bounds, revision)) = self.offered else {
            return;
        };
        match delivery {
            FrameDelivery::Sent(sent) if sent == id => {
                self.tracking = true;
                self.sent = self.offered;
                self.unchanged = None;
            }
            FrameDelivery::Unchanged {
                observation_id,
                last_sent_observation_id,
            } if observation_id == id && self.sent == Some((last_sent_observation_id, bounds, revision)) => {
                self.unchanged = Some(id);
            }
            _ => {}
        }
    }

    pub fn visible_id(&self, current: u64, revision: u64) -> Option<u64> {
        // Existing adapters without delivery acknowledgements send every frame.
        if !self.tracking {
            return Some(current);
        }
        let (id, _, sent_revision) = self.sent?;
        ((id == current || self.unchanged == Some(current)) && revision == sent_revision).then_some(id)
    }
}

fn bin(i: usize, count: usize, size: u32) -> std::ops::Range<u32> {
    let edge = |n: usize| (n as u64 * u64::from(size) / count as u64) as u32;
    let start = edge(i);
    start..edge(i + 1).max(start + 1)
}

impl FrameSignature {
    pub fn new(frame: &image::RgbaImage) -> Self {
        let mut luma = Box::new([0; GRID_WIDTH * GRID_HEIGHT]);
        let (width, height) = frame.dimensions();
        // Average all pixels in each bin. Repeat source pixels for tiny captures.
        if width != 0 && height != 0 {
            for (i, cell) in luma.iter_mut().enumerate() {
                let xs = bin(i % GRID_WIDTH, GRID_WIDTH, width);
                let ys = bin(i / GRID_WIDTH, GRID_HEIGHT, height);
                let count = xs.len() as u64 * ys.len() as u64;
                let mut sum = 0u64;
                for y in ys {
                    for x in xs.clone() {
                        let [r, g, b, _] = frame.get_pixel(x, y).0;
                        sum += 77 * u64::from(r) + 150 * u64::from(g) + 29 * u64::from(b);
                    }
                }
                *cell = ((sum + 128 * count) / (256 * count)) as u8;
            }
        }
        Self {
            digest: xxhash_rust::xxh3::xxh3_64(luma.as_slice()),
            luma,
        }
    }

    fn dirty(&self, other: &Self, bounds: Rect, raster: (u32, u32)) -> Option<Rect> {
        if self.digest == other.digest && self.luma == other.luma {
            return None;
        }
        let (mut left, mut top, mut right, mut bottom) = (GRID_WIDTH, GRID_HEIGHT, 0, 0);
        for (i, (a, b)) in self.luma.iter().zip(other.luma.iter()).enumerate() {
            if a != b {
                let (x, y) = (i % GRID_WIDTH, i / GRID_WIDTH);
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        // Map the actual source bins, including rounding at fractional scales.
        let axis = |lo: usize, hi: usize, size: u32, cells: usize, pixels: u32| {
            let scale = |n: u32| u64::from(n) * u64::from(size);
            let first = scale(bin(lo, cells, pixels).start) / u64::from(pixels);
            let end = scale(bin(hi - 1, cells, pixels).end).div_ceil(u64::from(pixels));
            (first as u32, (end - first) as u32)
        };
        let (dx, width) = axis(left, right, bounds.width, GRID_WIDTH, raster.0);
        let (dy, height) = axis(top, bottom, bounds.height, GRID_HEIGHT, raster.1);
        Some(Rect {
            x: bounds.x.saturating_add_unsigned(dx),
            y: bounds.y.saturating_add_unsigned(dy),
            width,
            height,
        })
    }
}

struct Scene {
    id: u64,
    bounds: Rect,
    size: (u32, u32),
    monitors: Vec<MonitorInfo>,
    window: Option<WindowInfo>,
    signature: FrameSignature,
}

#[derive(Default)]
pub struct FrameGate {
    last_sent: Option<u64>,
    committed: Option<Scene>,
    pending: Option<Scene>,
}

impl FrameGate {
    /// Only the matching upload can promote a candidate to the comparison baseline.
    pub fn mark_sent(&mut self, observation_id: u64) {
        self.last_sent = Some(observation_id);
        if self.pending.as_ref().is_some_and(|s| s.id == observation_id) {
            self.committed = self.pending.take();
        } else if self.committed.as_ref().is_some_and(|s| s.id != observation_id) {
            self.committed = None;
        }
    }

    pub fn last_sent_observation_id(&self) -> Option<u64> {
        self.last_sent
    }

    pub fn observe(&mut self, observation: &Observation) -> FrameDecision {
        let next = self.pending.insert(Scene {
            id: observation.observation_id,
            bounds: observation.bounds,
            size: observation.frame.dimensions(),
            monitors: observation.monitors.clone(),
            window: observation.active_window.clone(),
            signature: FrameSignature::new(&observation.frame),
        });
        let Some(prev) = &self.committed else {
            return FrameDecision {
                reason: FrameReason::Initial,
                send_frame: true,
                dirty_rect: Some(next.bounds),
                os_delta: OsDelta::default(),
            };
        };
        let (a, b) = (prev.window.as_ref(), next.window.as_ref());
        let geometry = prev.bounds != next.bounds || prev.size != next.size;
        let monitors = prev.monitors != next.monitors;
        let os_delta = OsDelta {
            focus_changed: a.map(|w| (&w.id, &w.app)) != b.map(|w| (&w.id, &w.app)),
            title_changed: a.map(|w| &w.title) != b.map(|w| &w.title),
            geometry_changed: geometry || a.and_then(|w| w.bounds) != b.and_then(|w| w.bounds),
        };
        let dirty_rect = if geometry || monitors {
            Some(next.bounds)
        } else {
            prev.signature.dirty(&next.signature, next.bounds, next.size)
        };
        let reason = if monitors {
            FrameReason::MonitorChanged
        } else if os_delta.geometry_changed {
            FrameReason::GeometryChanged
        } else if os_delta.focus_changed || os_delta.title_changed {
            FrameReason::FocusChanged
        } else if dirty_rect.is_some() {
            FrameReason::ContentChanged
        } else {
            FrameReason::Unchanged
        };
        FrameDecision {
            reason,
            send_frame: reason != FrameReason::Unchanged,
            dirty_rect,
            os_delta,
        }
    }

    pub fn compare_roi(&self, before: &Observation, after: &Observation, roi: Rect) -> RoiComparison {
        if before.bounds != after.bounds
            || before.frame.dimensions() != after.frame.dimensions()
            || before.monitors != after.monitors
        {
            return RoiComparison::Inconclusive;
        }
        compare_roi_pixels(
            before.frame.as_ref(),
            before.bounds,
            after.frame.as_ref(),
            after.bounds,
            roi,
        )
    }
}

/// Map inclusive source pixel endpoints into a possibly reduced capture.
#[allow(dead_code)]
pub(crate) fn frame_roi(obs: &Observation, roi: Rect) -> Option<(u32, u32, u32, u32)> {
    fn axis(origin: i32, length: u32, start: i32, size: u32, pixels: u32) -> Option<(u32, u32)> {
        let first = u32::try_from(origin.checked_sub(start)?).ok()?;
        let last = first.checked_add(length.checked_sub(1)?)?;
        if last >= size || pixels == 0 {
            return None;
        }
        let scale = f64::from(pixels - 1) / f64::from((size - 1).max(1));
        let first = (f64::from(first) * scale).round() as u32;
        let last = (f64::from(last) * scale).round() as u32;
        Some((first, last - first + 1))
    }
    let bounds = obs.bounds;
    let (x, w) = axis(roi.x, roi.width, bounds.x, bounds.width, obs.frame.width())?;
    let (y, h) = axis(roi.y, roi.height, bounds.y, bounds.height, obs.frame.height())?;
    Some((x, y, w, h))
}

/// Maximum number of undownsampled source frames retained by [`SourceFramePool`].
pub const SOURCE_POOL_MAX_SLOTS: usize = 16;
/// Maximum RGBA memory retained by [`SourceFramePool`].
pub const SOURCE_POOL_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of evicted observation IDs remembered as tombstones.
pub const SOURCE_POOL_EVICTED_LIMIT: usize = 1024;

/// Failures from source frame pooling and same-frame high-definition cropping.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SourceFrameError {
    #[error("downsampled source frame rejected: expected {expected:?} pixels, got {actual:?}")]
    DownsampledSourceRejected { expected: (u32, u32), actual: (u32, u32) },
    #[error("observation id {0} was already bound to a source frame")]
    ObservationIdReused(u64),
    #[error("observation {observation_id} was evicted from the source frame pool")]
    Evicted { observation_id: u64 },
    #[error("unknown observation {0} in the source frame pool")]
    UnknownObservation(u64),
    #[error("roi {roi:?} is invalid for source bounds {bounds:?}")]
    InvalidRoi { bounds: Rect, roi: Rect },
    #[error("source frame has empty dimensions {width}x{height}")]
    EmptyDimensions { width: u32, height: u32 },
    #[error("source bounds {bounds:?} overflow virtual desktop coordinates")]
    InvalidBounds { bounds: Rect },
    #[error("max_size {max_size:?} requires positive width and height")]
    InvalidMaxSize { max_size: (u32, u32) },
    #[error("coordinate ({x}, {y}) is non-finite or outside the transform domain")]
    InvalidCoordinate { x: f64, y: f64 },
    #[error("image resize failed: {0}")]
    ResizeFailed(String),
}

/// One undownsampled source frame retained in [`SourceFramePool`].
#[derive(Clone, Debug)]
pub struct SourceFrameSlot {
    pub observation_id: u64,
    pub scene_revision: u64,
    pub captured_at: tokio::time::Instant,
    pub bounds: Rect,
    pub frame: Arc<RgbaImage>,
    pub source_digest: u128,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
}

/// Exact affine mapping from crop raster pixels back to source pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ZoomTransform {
    pub source_bounds: Rect,
    pub roi: Rect,
    pub crop_size: (u32, u32),
}

impl ZoomTransform {
    fn mapper(&self) -> Result<CoordMapper, SourceFrameError> {
        validate_roi(self.source_bounds, self.roi)?;
        if self.crop_size.0 == 0 || self.crop_size.1 == 0 {
            return Err(SourceFrameError::InvalidRoi {
                bounds: self.source_bounds,
                roi: self.roi,
            });
        }
        CoordMapper::new(self.source_bounds, self.roi, self.crop_size, None).map_err(|_| {
            SourceFrameError::InvalidRoi {
                bounds: self.source_bounds,
                roi: self.roi,
            }
        })
    }

    /// Map a continuous crop pixel coordinate in `[0, w) x [0, h)` to source
    /// virtual-desktop pixels. A 1:1 crop maps with zero error to
    /// `(roi.x + cx, roi.y + cy)`.
    pub fn crop_pixel_to_source_pixel(&self, cx: f64, cy: f64) -> Result<(f64, f64), SourceFrameError> {
        self.mapper()?
            .content_to_source_continuous(cx, cy)
            .map_err(|_| SourceFrameError::InvalidCoordinate { x: cx, y: cy })
    }

    /// Map a source pixel inside `roi` back to continuous crop pixels.
    pub fn source_pixel_to_crop_pixel(&self, sx: f64, sy: f64) -> Result<(f64, f64), SourceFrameError> {
        self.mapper()?
            .source_to_content_continuous(sx, sy)
            .map_err(|_| SourceFrameError::InvalidCoordinate { x: sx, y: sy })
    }

    /// Express a crop pixel coordinate in the normalized `[0, 1]` pixel space
    /// of the parent observation bounds.
    pub fn crop_pixel_to_norm_point(&self, cx: f64, cy: f64) -> Result<NormPoint, SourceFrameError> {
        let (sx, sy) = self.crop_pixel_to_source_pixel(cx, cy)?;
        let span_x = f64::from(self.source_bounds.width.saturating_sub(1).max(1));
        let span_y = f64::from(self.source_bounds.height.saturating_sub(1).max(1));
        Ok(NormPoint {
            x: ((sx - f64::from(self.source_bounds.x)) / span_x).clamp(0.0, 1.0),
            y: ((sy - f64::from(self.source_bounds.y)) / span_y).clamp(0.0, 1.0),
        })
    }

    /// Affine coefficients `[m11, m12, m21, m22, tx, ty]` mapping crop pixels to
    /// source virtual-desktop pixels.
    pub fn to_affine_coefficients(&self) -> [f64; 6] {
        match self.mapper() {
            Ok(mapper) => mapper.to_affine_coefficients(),
            Err(_) => {
                let m11 = if self.crop_size.0 == 0 {
                    0.0
                } else {
                    f64::from(self.roi.width) / f64::from(self.crop_size.0)
                };
                let m22 = if self.crop_size.1 == 0 {
                    0.0
                } else {
                    f64::from(self.roi.height) / f64::from(self.crop_size.1)
                };
                [m11, 0.0, 0.0, m22, f64::from(self.roi.x), f64::from(self.roi.y)]
            }
        }
    }
}

/// Local high-definition crop derived from a single source frame.
#[derive(Clone, Debug)]
pub struct ZoomCrop {
    pub observation_id: u64,
    pub scene_revision: u64,
    pub source_bounds: Rect,
    pub roi: Rect,
    pub source_digest: u128,
    pub crop_digest: u128,
    pub image: RgbaImage,
    pub transform: ZoomTransform,
    pub monitors: Vec<MonitorInfo>,
    pub active_window: Option<WindowInfo>,
}

/// Fixed-budget pool of undownsampled source frames for same-frame HD zoom.
/// Normal frames respect [`SOURCE_POOL_MAX_BYTES`] and [`SOURCE_POOL_MAX_SLOTS`];
/// one frame larger than the whole byte budget (for example a 6400x3200
/// virtual desktop) is retained as the sole slot so the current frame stays
/// available for same-frame crops.
#[derive(Default)]
pub struct SourceFramePool {
    slots: VecDeque<SourceFrameSlot>,
    total_bytes: usize,
    evicted_ids: Vec<u64>,
}

impl SourceFramePool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Retain one full-resolution observation. Downsampled rasters and reused
    /// observation IDs are refused without mutating the pool. A frame larger
    /// than the pool byte budget is kept as the sole slot until the next frame
    /// replaces it.
    pub fn insert(&mut self, obs: &Observation, scene_revision: u64) -> Result<(), SourceFrameError> {
        let source_digest = xxh3_128(obs.frame.as_raw());
        self.insert_prehashed(obs, scene_revision, source_digest)
    }

    /// Retain one full-resolution observation using a caller-computed `xxh3_128`
    /// digest so off-queue staging does not recompute the hash under the pool lock.
    pub fn insert_prehashed(
        &mut self,
        obs: &Observation,
        scene_revision: u64,
        source_digest: u128,
    ) -> Result<(), SourceFrameError> {
        validate_source_dimensions(&obs.frame, obs.bounds)?;
        if self.is_bound(obs.observation_id) {
            return Err(SourceFrameError::ObservationIdReused(obs.observation_id));
        }
        let bytes = frame_bytes(&obs.frame);
        // A monitor topology change invalidates every older viewport.
        let mut index = 0;
        while index < self.slots.len() {
            let incompatible = self.slots[index].monitors != obs.monitors;
            if incompatible {
                if let Some(removed) = self.slots.remove(index) {
                    self.total_bytes = self.total_bytes.saturating_sub(frame_bytes(&removed.frame));
                    self.record_evicted(removed.observation_id);
                }
            } else {
                index += 1;
            }
        }
        while self.slots.len() >= SOURCE_POOL_MAX_SLOTS {
            self.evict_oldest();
        }
        // Normal frames keep the byte budget. A single frame larger than the
        // whole budget is retained as the sole slot: the loop evicts every
        // older frame first, and the next insert evicts it through this same
        // budget check.
        while self.total_bytes.saturating_add(bytes) > SOURCE_POOL_MAX_BYTES && !self.slots.is_empty() {
            self.evict_oldest();
        }
        self.slots.push_back(SourceFrameSlot {
            observation_id: obs.observation_id,
            scene_revision,
            captured_at: obs.captured_at,
            bounds: obs.bounds,
            frame: Arc::clone(&obs.frame),
            source_digest,
            monitors: obs.monitors.clone(),
            active_window: obs.active_window.clone(),
        });
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        Ok(())
    }

    /// Read-only lookup. Reading a slot never refreshes its eviction position.
    pub fn get(&self, observation_id: u64) -> Result<&SourceFrameSlot, SourceFrameError> {
        if let Some(slot) = self.slots.iter().find(|slot| slot.observation_id == observation_id) {
            return Ok(slot);
        }
        if self.evicted_ids.contains(&observation_id) {
            return Err(SourceFrameError::Evicted { observation_id });
        }
        Err(SourceFrameError::UnknownObservation(observation_id))
    }

    /// Cut a local crop from the retained undownsampled source frame. The ROI
    /// must lie fully within this slot's source bounds; scaling only shrinks
    /// proportionally when `max_size` is exceeded and never enlarges.
    pub fn crop_hd(
        &self,
        observation_id: u64,
        roi: Rect,
        max_size: Option<(u32, u32)>,
    ) -> Result<ZoomCrop, SourceFrameError> {
        let slot = self.get(observation_id)?;
        let source = ZoomSource {
            observation_id: slot.observation_id,
            scene_revision: slot.scene_revision,
            bounds: slot.bounds,
            frame: slot.frame.as_ref(),
            source_digest: slot.source_digest,
            monitors: &slot.monitors,
            active_window: slot.active_window.as_ref(),
        };
        build_zoom_crop(source, roi, max_size)
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Evicted observation IDs in oldest-first order, bounded by
    /// [`SOURCE_POOL_EVICTED_LIMIT`].
    pub fn evicted_ids(&self) -> &[u64] {
        &self.evicted_ids
    }

    /// Retained slots from oldest to newest, without changing their order.
    pub fn slots(&self) -> impl Iterator<Item = &SourceFrameSlot> + '_ {
        self.slots.iter()
    }

    pub fn slot_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.slots.iter().map(|slot| slot.observation_id)
    }

    /// Updates the authoritative `scene_revision` stamped onto a retained slot
    /// after the control owner confirms session/generation/epoch continuity.
    pub fn set_scene_revision(&mut self, observation_id: u64, scene_revision: u64) -> bool {
        if let Some(slot) = self.slots.iter_mut().find(|slot| slot.observation_id == observation_id) {
            slot.scene_revision = scene_revision;
            return true;
        }
        false
    }

    /// Evicts any retained slot whose monitor topology no longer matches `monitors`.
    pub fn retain_monitors(&mut self, monitors: &[MonitorInfo]) {
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].monitors != monitors {
                if let Some(removed) = self.slots.remove(index) {
                    self.total_bytes = self.total_bytes.saturating_sub(frame_bytes(&removed.frame));
                    self.record_evicted(removed.observation_id);
                }
            } else {
                index += 1;
            }
        }
    }

    fn is_bound(&self, observation_id: u64) -> bool {
        self.slots.iter().any(|slot| slot.observation_id == observation_id)
            || self.evicted_ids.contains(&observation_id)
    }

    fn evict_oldest(&mut self) {
        if let Some(slot) = self.slots.pop_front() {
            self.total_bytes = self.total_bytes.saturating_sub(frame_bytes(&slot.frame));
            self.record_evicted(slot.observation_id);
        }
    }

    fn record_evicted(&mut self, observation_id: u64) {
        if self.evicted_ids.contains(&observation_id) {
            return;
        }
        if self.evicted_ids.len() >= SOURCE_POOL_EVICTED_LIMIT {
            self.evicted_ids.remove(0);
        }
        self.evicted_ids.push(observation_id);
    }
}

/// Thread-safe [`SourceFramePool`] whose mutex recovers from poisoning.
#[derive(Default)]
pub struct SharedSourceFramePool {
    inner: Mutex<SourceFramePool>,
}

impl SharedSourceFramePool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, obs: &Observation, scene_revision: u64) -> Result<(), SourceFrameError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(obs, scene_revision)
    }

    pub fn insert_prehashed(
        &self,
        obs: &Observation,
        scene_revision: u64,
        source_digest: u128,
    ) -> Result<(), SourceFrameError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert_prehashed(obs, scene_revision, source_digest)
    }

    pub fn get(&self, observation_id: u64) -> Result<SourceFrameSlot, SourceFrameError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(observation_id)
            .cloned()
    }

    pub fn crop_hd(
        &self,
        observation_id: u64,
        roi: Rect,
        max_size: Option<(u32, u32)>,
    ) -> Result<ZoomCrop, SourceFrameError> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .crop_hd(observation_id, roi, max_size)
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).total_bytes()
    }

    pub fn evicted_ids(&self) -> Vec<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evicted_ids()
            .to_vec()
    }

    pub fn slot_ids(&self) -> Vec<u64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slot_ids()
            .collect()
    }

    pub fn set_scene_revision(&self, observation_id: u64, scene_revision: u64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_scene_revision(observation_id, scene_revision)
    }

    pub fn retain_monitors(&self, monitors: &[MonitorInfo]) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain_monitors(monitors);
    }

    pub fn contains(&self, observation_id: u64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(observation_id)
            .is_ok()
    }
}

fn frame_bytes(frame: &RgbaImage) -> usize {
    frame.as_raw().capacity()
}

fn validate_source_dimensions(frame: &RgbaImage, bounds: Rect) -> Result<(), SourceFrameError> {
    let expected = (bounds.width, bounds.height);
    let actual = frame.dimensions();
    if actual != expected {
        return Err(SourceFrameError::DownsampledSourceRejected { expected, actual });
    }
    if bounds.width == 0 || bounds.height == 0 {
        return Err(SourceFrameError::EmptyDimensions {
            width: bounds.width,
            height: bounds.height,
        });
    }
    if bounds.x.checked_add_unsigned(bounds.width - 1).is_none()
        || bounds.y.checked_add_unsigned(bounds.height - 1).is_none()
    {
        return Err(SourceFrameError::InvalidBounds { bounds });
    }
    Ok(())
}

pub(crate) fn validate_roi(bounds: Rect, roi: Rect) -> Result<(), SourceFrameError> {
    if roi.width == 0 || roi.height == 0 {
        return Err(SourceFrameError::InvalidRoi { bounds, roi });
    }
    let bounds_right = i64::from(bounds.x) + i64::from(bounds.width);
    let bounds_bottom = i64::from(bounds.y) + i64::from(bounds.height);
    let roi_right = i64::from(roi.x) + i64::from(roi.width);
    let roi_bottom = i64::from(roi.y) + i64::from(roi.height);
    if roi.x < bounds.x || roi.y < bounds.y || roi_right > bounds_right || roi_bottom > bounds_bottom {
        return Err(SourceFrameError::InvalidRoi { bounds, roi });
    }
    Ok(())
}

struct ZoomSource<'a> {
    observation_id: u64,
    scene_revision: u64,
    bounds: Rect,
    frame: &'a RgbaImage,
    source_digest: u128,
    monitors: &'a [MonitorInfo],
    active_window: Option<&'a WindowInfo>,
}

fn build_zoom_crop(
    source: ZoomSource<'_>,
    roi: Rect,
    max_size: Option<(u32, u32)>,
) -> Result<ZoomCrop, SourceFrameError> {
    validate_source_dimensions(source.frame, source.bounds)?;
    validate_roi(source.bounds, roi)?;
    if let Some((mw, mh)) = max_size
        && (mw == 0 || mh == 0)
    {
        return Err(SourceFrameError::InvalidMaxSize { max_size: (mw, mh) });
    }
    let local_x =
        u32::try_from(i64::from(roi.x) - i64::from(source.bounds.x)).map_err(|_| SourceFrameError::InvalidRoi {
            bounds: source.bounds,
            roi,
        })?;
    let local_y =
        u32::try_from(i64::from(roi.y) - i64::from(source.bounds.y)).map_err(|_| SourceFrameError::InvalidRoi {
            bounds: source.bounds,
            roi,
        })?;
    let (image, crop_size) = match max_size {
        Some((mw, mh)) if roi.width > mw || roi.height > mh => {
            let scale = (f64::from(mw) / f64::from(roi.width)).min(f64::from(mh) / f64::from(roi.height));
            let width = (f64::from(roi.width) * scale).round().max(1.0) as u32;
            let height = (f64::from(roi.height) * scale).round().max(1.0) as u32;
            let resized = resize_rgba_cropped(
                source.frame,
                Some((local_x, local_y, roi.width, roi.height)),
                width,
                height,
                ResizeFilter::FastBilinear,
            )
            .map_err(SourceFrameError::ResizeFailed)?;
            (resized, (width, height))
        }
        _ => {
            let cropped = imageops::crop_imm(source.frame, local_x, local_y, roi.width, roi.height).to_image();
            (cropped, (roi.width, roi.height))
        }
    };
    let transform = ZoomTransform {
        source_bounds: source.bounds,
        roi,
        crop_size,
    };
    let crop_digest = xxh3_128(image.as_raw());
    Ok(ZoomCrop {
        observation_id: source.observation_id,
        scene_revision: source.scene_revision,
        source_bounds: source.bounds,
        roi,
        source_digest: source.source_digest,
        crop_digest,
        image,
        transform,
        monitors: source.monitors.to_vec(),
        active_window: source.active_window.cloned(),
    })
}

/// Build a same-frame HD crop directly from one full-resolution observation.
pub fn crop_observation_hd(
    obs: &Observation,
    roi: Rect,
    max_size: Option<(u32, u32)>,
    scene_revision: u64,
) -> Result<ZoomCrop, SourceFrameError> {
    validate_source_dimensions(&obs.frame, obs.bounds)?;
    let source = ZoomSource {
        observation_id: obs.observation_id,
        scene_revision,
        bounds: obs.bounds,
        frame: obs.frame.as_ref(),
        source_digest: xxh3_128(obs.frame.as_raw()),
        monitors: &obs.monitors,
        active_window: obs.active_window.as_ref(),
    };
    build_zoom_crop(source, roi, max_size)
}

/// Deterministic topology hash shared across `ObserveToken` and wire `ObservationMeta`.
pub fn topology_hash(monitors: &[MonitorInfo], source: (u32, u32), viewport: (u32, u32)) -> u64 {
    let bytes = rmp_serde::to_vec_named(&(monitors, source, viewport)).unwrap_or_default();
    xxh3_64(&bytes)
}

thread_local! {
    static THREAD_RESIZER: RefCell<FirResizer> = RefCell::new(FirResizer::new());
}

#[inline]
fn is_fully_opaque_slice(raw: &[u8]) -> bool {
    const ALPHA_MASK_U64: u64 = 0xff00_0000_ff00_0000;
    let mut blocks = raw.chunks_exact(64);
    for block in &mut blocks {
        let w0 = u64::from_le_bytes(block[0..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(block[8..16].try_into().unwrap());
        let w2 = u64::from_le_bytes(block[16..24].try_into().unwrap());
        let w3 = u64::from_le_bytes(block[24..32].try_into().unwrap());
        let w4 = u64::from_le_bytes(block[32..40].try_into().unwrap());
        let w5 = u64::from_le_bytes(block[40..48].try_into().unwrap());
        let w6 = u64::from_le_bytes(block[48..56].try_into().unwrap());
        let w7 = u64::from_le_bytes(block[56..64].try_into().unwrap());
        if ((w0 & w1 & w2 & w3 & w4 & w5 & w6 & w7) & ALPHA_MASK_U64) != ALPHA_MASK_U64 {
            return false;
        }
    }
    blocks.remainder().chunks_exact(4).all(|px| px[3] == 255)
}

#[inline]
fn is_fully_opaque_rgba_region(
    source: &RgbaImage,
    crop: Option<(u32, u32, u32, u32)>,
) -> bool {
    let raw = source.as_raw();
    let stride = source.width() as usize * 4;
    match crop {
        None => is_fully_opaque_slice(raw),
        Some((cx, cy, cw, ch)) => {
            let x_off = cx as usize * 4;
            let row_bytes = cw as usize * 4;
            let y_start = cy as usize;
            let y_end = (cy + ch) as usize;
            if x_off == 0 && row_bytes == stride {
                return is_fully_opaque_slice(&raw[y_start * stride..y_end * stride]);
            }
            for y in y_start..y_end {
                let start = y * stride + x_off;
                if !is_fully_opaque_slice(&raw[start..start + row_bytes]) {
                    return false;
                }
            }
            true
        }
    }
}

#[inline]
fn fir_filter_type(filter: ResizeFilter) -> FirFilterType {
    match filter {
        ResizeFilter::FastBilinear | ResizeFilter::Triangle => FirFilterType::Bilinear,
        ResizeFilter::CatmullRom => FirFilterType::CatmullRom,
        ResizeFilter::Lanczos3 => FirFilterType::Lanczos3,
    }
}

/// Resize an RGBA image (optionally cropping directly from the source frame via
/// zero-copy [`fast_image_resize::images::CroppedImage`] so convolution never
/// samples pixels outside the ROI) using `fast_image_resize` SIMD + `rayon`.
///
/// Preserves alpha precision automatically when any pixel in the active region
/// is non-opaque while skipping alpha premultiplication on opaque desktop frames.
pub fn resize_rgba_cropped(
    source: &RgbaImage,
    crop: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
    filter: ResizeFilter,
) -> Result<RgbaImage, String> {
    resize_rgba_cropped_with_opacity(source, crop, dst_w, dst_h, filter, false)
}

/// Same as [`resize_rgba_cropped`], with an explicit `known_opaque` hint so
/// guaranteed-opaque desktop capture sources (such as Win32 GDI `Dib::capture`)
/// skip scanning all pixels for alpha transparency.
pub fn resize_rgba_cropped_with_opacity(
    source: &RgbaImage,
    crop: Option<(u32, u32, u32, u32)>,
    dst_w: u32,
    dst_h: u32,
    filter: ResizeFilter,
    known_opaque: bool,
) -> Result<RgbaImage, String> {
    if dst_w == 0 || dst_h == 0 {
        return Err(format!("invalid target resize dimensions {dst_w}x{dst_h}"));
    }
    let (src_w, src_h) = source.dimensions();
    if src_w == 0 || src_h == 0 {
        return Err(format!("invalid source dimensions {src_w}x{src_h}"));
    }
    let total_bytes = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("target resize dimensions overflow: {dst_w}x{dst_h}"))?;
    let mut dst_buf = vec![0u8; total_bytes];
    let mut dst = FirImage::from_slice_u8(dst_w, dst_h, &mut dst_buf, FirPixelType::U8x4)
        .map_err(|e| format!("fast_image_resize dst error: {e}"))?;
    let opaque = known_opaque || is_fully_opaque_rgba_region(source, crop);
    let options = FirResizeOptions::new()
        .resize_alg(FirResizeAlg::Convolution(fir_filter_type(filter)))
        .use_alpha(!opaque);
    let src_ref = FirImageRef::new(src_w, src_h, source.as_raw(), FirPixelType::U8x4)
        .map_err(|e| format!("fast_image_resize src error: {e}"))?;
    THREAD_RESIZER.with(|cell| {
        let mut resizer = cell.borrow_mut();
        if let Some((cx, cy, cw, ch)) = crop {
            let cropped = FirCroppedImage::new(&src_ref, cx, cy, cw, ch)
                .map_err(|e| format!("fast_image_resize crop error: {e}"))?;
            resizer
                .resize(&cropped, &mut dst, &options)
                .map_err(|e| format!("fast_image_resize failed: {e}"))
        } else {
            resizer
                .resize(&src_ref, &mut dst, &options)
                .map_err(|e| format!("fast_image_resize failed: {e}"))
        }
    })?;
    RgbaImage::from_raw(dst_w, dst_h, dst_buf)
        .ok_or_else(|| format!("resized buffer size mismatch for {dst_w}x{dst_h}"))
}

/// Resize an entire RGBA image to `(dst_w, dst_h)` using `fast_image_resize`.
pub fn resize_rgba(
    source: &RgbaImage,
    dst_w: u32,
    dst_h: u32,
    filter: ResizeFilter,
) -> Result<RgbaImage, String> {
    resize_rgba_cropped(source, None, dst_w, dst_h, filter)
}

/// Scale `source` proportionally so it fits within `max_size`, never upscaling.
/// Returns `Ok(None)` when `source` already fits inside `max_size`.
pub fn fit_rgba_inside(
    source: &RgbaImage,
    max_size: Option<(u32, u32)>,
    filter: ResizeFilter,
) -> Result<Option<RgbaImage>, String> {
    fit_rgba_inside_with_opacity(source, max_size, filter, false)
}

/// Same as [`fit_rgba_inside`] with a `known_opaque` fast-path hint.
pub fn fit_rgba_inside_with_opacity(
    source: &RgbaImage,
    max_size: Option<(u32, u32)>,
    filter: ResizeFilter,
    known_opaque: bool,
) -> Result<Option<RgbaImage>, String> {
    let Some((mw, mh)) = max_size else {
        return Ok(None);
    };
    if mw == 0 || mh == 0 {
        return Err(format!("max_size ({mw}, {mh}) requires positive width and height"));
    }
    let (w, h) = source.dimensions();
    if w <= mw && h <= mh {
        return Ok(None);
    }
    let scale = (f64::from(mw) / f64::from(w)).min(f64::from(mh) / f64::from(h));
    let out_w = (f64::from(w) * scale).round().max(1.0) as u32;
    let out_h = (f64::from(h) * scale).round().max(1.0) as u32;
    resize_rgba_cropped_with_opacity(source, None, out_w, out_h, filter, known_opaque).map(Some)
}

/// Sampled FNV-1a 64-bit pixel digest matching `win32-native` and `cua-kiki-bridge`.
///
/// Runs in ~22 µs on 4K frames and lets lossless PNG views carry their pixel
/// hash in `ObservationMeta` so bridge consumers without overlays avoid decoding.
pub fn sampled_pixel_hash(image: &RgbaImage) -> String {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return String::new();
    }
    let step_y = (h / 48).max(1);
    let step_x = (w / 64).max(1);
    let mut hash: u64 = 14_695_981_039_346_656_037;
    for value in [u64::from(w), u64::from(h)] {
        hash ^= value;
        hash = hash.wrapping_mul(1_099_511_628_211);
    }
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let pixel = image.get_pixel(x, y);
            for byte in [pixel[0], pixel[1], pixel[2]] {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(1_099_511_628_211);
            }
            x += step_x;
        }
        y += step_y;
    }
    format!("{hash:016x}")
}

/// Render a full or cropped RGBA view from a source frame, scaling down only
/// when `max_size` is exceeded and never upscaling.
///
/// Native-resolution frames use exact pixel-boundary cropping and single-pass
/// `fast_image_resize` scaling without intermediate full-frame clones.
pub fn render_view_raster(
    source_frame: &RgbaImage,
    source_bounds: Rect,
    roi: Option<Rect>,
    max_size: Option<(u32, u32)>,
) -> Result<(RgbaImage, Rect), SourceFrameError> {
    render_view_raster_with_filter(
        source_frame,
        source_bounds,
        roi,
        max_size,
        ResizeFilter::FastBilinear,
    )
}

/// Same as [`render_view_raster`] with an explicit configurable [`ResizeFilter`].
pub fn render_view_raster_with_filter(
    source_frame: &RgbaImage,
    source_bounds: Rect,
    roi: Option<Rect>,
    max_size: Option<(u32, u32)>,
    filter: ResizeFilter,
) -> Result<(RgbaImage, Rect), SourceFrameError> {
    let (raster, resolved_roi) = render_view_raster_cow_with_filter(
        source_frame,
        source_bounds,
        roi,
        max_size,
        filter,
        false,
    )?;
    Ok((raster.into_owned(), resolved_roi))
}

/// Zero-clone variant of [`render_view_raster_with_filter`]: returns
/// [`std::borrow::Cow::Borrowed`] when the full source frame is delivered without
/// cropping or downscaling, avoiding a 31.6 MiB 4K `RgbaImage::clone()`.
pub fn render_view_raster_cow_with_filter<'a>(
    source_frame: &'a RgbaImage,
    source_bounds: Rect,
    roi: Option<Rect>,
    max_size: Option<(u32, u32)>,
    filter: ResizeFilter,
    known_opaque: bool,
) -> Result<(std::borrow::Cow<'a, RgbaImage>, Rect), SourceFrameError> {
    let roi = roi.unwrap_or(source_bounds);
    validate_roi(source_bounds, roi)?;
    if let Some((mw, mh)) = max_size
        && (mw == 0 || mh == 0)
    {
        return Err(SourceFrameError::InvalidMaxSize { max_size: (mw, mh) });
    }
    let (crop_x, crop_y, cw, ch, is_full_frame) =
        if source_frame.dimensions() == (source_bounds.width, source_bounds.height) {
            let local_x = u32::try_from(i64::from(roi.x) - i64::from(source_bounds.x)).map_err(|_| {
                SourceFrameError::InvalidRoi {
                    bounds: source_bounds,
                    roi,
                }
            })?;
            let local_y = u32::try_from(i64::from(roi.y) - i64::from(source_bounds.y)).map_err(|_| {
                SourceFrameError::InvalidRoi {
                    bounds: source_bounds,
                    roi,
                }
            })?;
            (local_x, local_y, roi.width, roi.height, roi == source_bounds)
        } else {
            let axis = |offset: u32, extent: u32, source: u32, pixels: u32| {
                let scale = |n| u64::from(n) * u64::from(pixels);
                let start = scale(offset) / u64::from(source);
                let end = scale(offset + extent).div_ceil(u64::from(source));
                (start as u32, (end - start).max(1) as u32)
            };
            let (x, w) = axis(
                roi.x.abs_diff(source_bounds.x),
                roi.width,
                source_bounds.width,
                source_frame.width(),
            );
            let (y, h) = axis(
                roi.y.abs_diff(source_bounds.y),
                roi.height,
                source_bounds.height,
                source_frame.height(),
            );
            let full = x == 0 && y == 0 && w == source_frame.width() && h == source_frame.height();
            (x, y, w, h, full)
        };

    let image = match max_size {
        Some((mw, mh)) if cw > mw || ch > mh => {
            let scale = (f64::from(mw) / f64::from(cw)).min(f64::from(mh) / f64::from(ch));
            let width = (f64::from(cw) * scale).round().max(1.0) as u32;
            let height = (f64::from(ch) * scale).round().max(1.0) as u32;
            let crop_opt = (!is_full_frame).then_some((crop_x, crop_y, cw, ch));
            std::borrow::Cow::Owned(
                resize_rgba_cropped_with_opacity(source_frame, crop_opt, width, height, filter, known_opaque)
                    .map_err(SourceFrameError::ResizeFailed)?,
            )
        }
        _ => {
            if is_full_frame {
                std::borrow::Cow::Borrowed(source_frame)
            } else {
                std::borrow::Cow::Owned(imageops::crop_imm(source_frame, crop_x, crop_y, cw, ch).to_image())
            }
        }
    };
    Ok((image, roi))
}

/// Encode an RGBA image to lossless PNG with configurable compression and filter.
///
/// Defaults in `ConfigResolver` use `Fast` (`fdeflate`) + `Sub` (~10.6× faster
/// than `Adaptive` on 4K UI screenshots with identical lossless pixels).
pub fn encode_png_rgba(
    image: &RgbaImage,
    compression: PngCompression,
    filter: PngFilter,
) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};

    let comp = match compression {
        PngCompression::Fast => CompressionType::Fast,
        PngCompression::Default => CompressionType::Default,
        PngCompression::Best => CompressionType::Best,
    };
    let filt = match filter {
        PngFilter::Sub => FilterType::Sub,
        PngFilter::Adaptive => FilterType::Adaptive,
        PngFilter::Up => FilterType::Up,
        PngFilter::Paeth => FilterType::Paeth,
        PngFilter::None => FilterType::NoFilter,
    };
    let mut out = Vec::with_capacity((image.width() as usize * image.height() as usize) / 4);
    PngEncoder::new_with_quality(&mut out, comp, filt)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| format!("PNG encode failed: {e}"))?;
    Ok(out)
}

#[cfg(all(windows, feature = "wic-jpeg"))]
mod wic_jpeg {
    use std::cell::RefCell;
    use std::mem::ManuallyDrop;

    use cua_contract::{JPEG_QUALITY_MAX, JPEG_QUALITY_MIN, JpegSubsampling};
    use image::RgbaImage;
    use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        IWICImagingFactory, WICBitmapEncoderNoCache, WICJpegYCrCbSubsampling420,
        WICJpegYCrCbSubsampling444,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, GetHGlobalFromStream, PROPBAG2,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        STREAM_SEEK_CUR,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Variant::{
        VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_R4, VT_UI1,
    };
    use windows::core::PWSTR;

    /// Cap retained thread-local 24bpp BGR scratch capacity at 96 MiB so multi-monitor
    /// virtual desktops (e.g. 6400x3200 = 58.6 MiB BGR) reuse scratch without per-frame
    /// page-fault churn while still bounding extreme allocations.
    const MAX_RETAINED_BGR_BYTES: usize = 96 * 1024 * 1024;

    struct WicThreadState {
        factory: Option<IWICImagingFactory>,
        bgr_scratch: Vec<u8>,
    }

    impl WicThreadState {
        const fn new() -> Self {
            Self {
                factory: None,
                bgr_scratch: Vec::new(),
            }
        }

        fn factory(&mut self) -> Result<&IWICImagingFactory, String> {
            if self.factory.is_none() {
                // SAFETY: CoInitializeEx initializes COM for this thread; RPC_E_CHANGED_MODE
                // means COM is already initialized in another apartment and usable for WIC.
                let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                    return Err(format!("WIC CoInitializeEx failed: {hr}"));
                }
                // SAFETY: CLSID_WICImagingFactory is a standard in-proc COM class.
                let factory: IWICImagingFactory = unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                }
                .map_err(|e| format!("WIC factory creation failed: {e}"))?;
                self.factory = Some(factory);
            }
            self.factory
                .as_ref()
                .ok_or_else(|| "WIC factory unavailable".to_owned())
        }
    }

    thread_local! {
        static WIC_STATE: RefCell<WicThreadState> = const { RefCell::new(WicThreadState::new()) };
    }

    struct GlobalLockGuard(HGLOBAL);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            // SAFETY: self.0 was locked by GlobalLock immediately before constructing this guard.
            let _ = unsafe { GlobalUnlock(self.0) };
        }
    }

    fn variant_f32(value: f32) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_R4,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { fltVal: value },
                }),
            },
        }
    }

    fn variant_u8(value: u8) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt: VT_UI1,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: VARIANT_0_0_0 { bVal: value },
                }),
            },
        }
    }

    fn rgba_to_bgr24_into(rgba: &[u8], out: &mut Vec<u8>) {
        let pixels = rgba.as_chunks::<4>().0;
        let bgr_len = pixels.len() * 3;
        out.clear();
        out.reserve(bgr_len);
        {
            let spare = &mut out.spare_capacity_mut()[..bgr_len];
            for (dst, px) in spare.as_chunks_mut::<3>().0.iter_mut().zip(pixels) {
                dst[0].write(px[2]);
                dst[1].write(px[1]);
                dst[2].write(px[0]);
            }
        }
        // SAFETY: `spare` covers all `bgr_len` bytes and every 3-byte pixel was written above.
        unsafe { out.set_len(bgr_len) };
    }

    pub(crate) fn encode_jpeg_rgba_wic(
        image: &RgbaImage,
        quality: u8,
        subsampling: JpegSubsampling,
    ) -> Result<Vec<u8>, String> {
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            return Err(format!("invalid JPEG dimensions {w}x{h}"));
        }
        let stride = w
            .checked_mul(3)
            .ok_or_else(|| format!("JPEG stride overflow for width {w}"))?;
        let q = quality.clamp(JPEG_QUALITY_MIN, JPEG_QUALITY_MAX);
        let q_f32 = f32::from(q) / 100.0;
        let sub_val = match subsampling {
            JpegSubsampling::S444 => WICJpegYCrCbSubsampling444.0 as u8,
            JpegSubsampling::S420 => WICJpegYCrCbSubsampling420.0 as u8,
        };

        WIC_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            let result = (|| -> Result<Vec<u8>, String> {
                let factory = state.factory()?.clone();

                // SAFETY: CreateStreamOnHGlobal(null, true) allocates a growable memory stream
                // owned by the returned IStream and freed automatically when the stream drops.
                let stream = match unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) } {
                    Ok(stream) => stream,
                    Err(e) => {
                        state.factory = None;
                        return Err(format!("WIC CreateStreamOnHGlobal failed: {e}"));
                    }
                };
                // SAFETY: GUID_ContainerFormatJpeg is a valid static GUID and factory is live.
                let encoder = match unsafe {
                    factory.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                } {
                    Ok(encoder) => encoder,
                    Err(e) => {
                        state.factory = None;
                        return Err(format!("WIC CreateEncoder(JPEG) failed: {e}"));
                    }
                };
                // SAFETY: stream is a valid writable IStream.
                unsafe { encoder.Initialize(&stream, WICBitmapEncoderNoCache) }
                    .map_err(|e| format!("WIC encoder.Initialize failed: {e}"))?;

                let mut frame_opt = None;
                let mut bag_opt = None;
                // SAFETY: out pointers receive newly created WIC frame encoder and property bag.
                unsafe { encoder.CreateNewFrame(&mut frame_opt, &mut bag_opt) }
                    .map_err(|e| format!("WIC CreateNewFrame failed: {e}"))?;
                let frame = frame_opt.ok_or_else(|| "WIC CreateNewFrame returned null frame".to_owned())?;
                let bag = bag_opt.ok_or_else(|| "WIC CreateNewFrame returned null property bag".to_owned())?;

                // UTF-16 NUL-terminated encoder property names matching wincodec.h.
                let mut name_quality: Vec<u16> = "ImageQuality\0".encode_utf16().collect();
                let mut name_subsampling: Vec<u16> =
                    "JpegYCrCbSubsampling\0".encode_utf16().collect();
                let props = [
                    PROPBAG2 {
                        pstrName: PWSTR(name_quality.as_mut_ptr()),
                        ..Default::default()
                    },
                    PROPBAG2 {
                        pstrName: PWSTR(name_subsampling.as_mut_ptr()),
                        ..Default::default()
                    },
                ];
                let values = [variant_f32(q_f32), variant_u8(sub_val)];
                // SAFETY: `props` and `values` both have length 2 and stay alive across `Write`.
                unsafe { bag.Write(2, props.as_ptr(), values.as_ptr()) }
                    .map_err(|e| format!("WIC property bag Write failed: {e}"))?;

                // SAFETY: `bag` is the property bag returned by `CreateNewFrame`.
                unsafe { frame.Initialize(&bag) }
                    .map_err(|e| format!("WIC frame.Initialize failed: {e}"))?;
                // SAFETY: dimensions are validated non-zero.
                unsafe { frame.SetSize(w, h) }
                    .map_err(|e| format!("WIC frame.SetSize failed: {e}"))?;

                let mut fmt = GUID_WICPixelFormat24bppBGR;
                // SAFETY: `fmt` points to a valid writable GUID.
                unsafe { frame.SetPixelFormat(&mut fmt) }
                    .map_err(|e| format!("WIC frame.SetPixelFormat failed: {e}"))?;
                if fmt != GUID_WICPixelFormat24bppBGR {
                    return Err("WIC JPEG encoder rejected 24bppBGR pixel format".to_owned());
                }

                rgba_to_bgr24_into(image.as_raw(), &mut state.bgr_scratch);
                // SAFETY: `state.bgr_scratch` has exact length `h * stride` in 24bpp BGR order.
                unsafe { frame.WritePixels(h, stride, &state.bgr_scratch) }
                    .map_err(|e| format!("WIC frame.WritePixels failed: {e}"))?;
                // SAFETY: all `h` scanlines were written.
                unsafe { frame.Commit() }
                    .map_err(|e| format!("WIC frame.Commit failed: {e}"))?;
                // SAFETY: frame committed; flush JPEG container to `stream`.
                unsafe { encoder.Commit() }
                    .map_err(|e| format!("WIC encoder.Commit failed: {e}"))?;

                let mut pos: u64 = 0;
                // SAFETY: Seeking 0 from STREAM_SEEK_CUR reads the exact written byte count.
                unsafe { stream.Seek(0, STREAM_SEEK_CUR, Some(&mut pos)) }
                    .map_err(|e| format!("WIC stream.Seek failed: {e}"))?;
                let written_len = usize::try_from(pos)
                    .map_err(|_| format!("WIC encoded size {pos} overflows usize"))?;
                if written_len < 4 {
                    return Err(format!("WIC encoded JPEG too short ({written_len} bytes)"));
                }

                // SAFETY: `stream` was created via `CreateStreamOnHGlobal`.
                let hglobal = unsafe { GetHGlobalFromStream(&stream) }
                    .map_err(|e| format!("WIC GetHGlobalFromStream failed: {e}"))?;
                // SAFETY: `hglobal` is live while `stream` is alive.
                let alloc_len = unsafe { GlobalSize(hglobal) };
                if written_len > alloc_len {
                    return Err(format!(
                        "WIC written length {written_len} exceeds HGLOBAL allocation {alloc_len}"
                    ));
                }
                // SAFETY: `hglobal` is valid; guard guarantees `GlobalUnlock` runs on every exit.
                let ptr = unsafe { GlobalLock(hglobal) };
                if ptr.is_null() {
                    return Err("WIC GlobalLock returned null".to_owned());
                }
                let _unlock = GlobalLockGuard(hglobal);
                // SAFETY: `ptr` is valid for `written_len <= alloc_len` bytes while locked.
                let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), written_len) };
                if slice[0] != 0xFF || slice[1] != 0xD8 {
                    return Err("WIC output missing JPEG SOI marker".to_owned());
                }
                Ok(slice.to_vec())
            })();

            if state.bgr_scratch.capacity() > MAX_RETAINED_BGR_BYTES {
                state.bgr_scratch = Vec::new();
            }
            result
        })
    }
}

/// Software SIMD `jpeg-encoder` fallback shared across all platforms and Form A.
pub(crate) fn encode_jpeg_rgba_software(
    image: &RgbaImage,
    quality: u8,
    subsampling: JpegSubsampling,
) -> Result<Vec<u8>, String> {
    let q = quality.clamp(JPEG_QUALITY_MIN, JPEG_QUALITY_MAX);
    let w = u16::try_from(image.width())
        .map_err(|_| format!("JPEG width {} exceeds u16::MAX", image.width()))?;
    let h = u16::try_from(image.height())
        .map_err(|_| format!("JPEG height {} exceeds u16::MAX", image.height()))?;
    let mut out = Vec::with_capacity((image.width() as usize * image.height() as usize) / 8);
    let mut encoder = jpeg_encoder::Encoder::new(&mut out, q);
    let factor = match subsampling {
        JpegSubsampling::S444 => jpeg_encoder::SamplingFactor::R_4_4_4,
        JpegSubsampling::S420 => jpeg_encoder::SamplingFactor::R_4_2_0,
    };
    encoder.set_sampling_factor(factor);
    encoder
        .encode(image.as_raw(), w, h, jpeg_encoder::ColorType::Rgba)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(out)
}

/// Encode an RGBA image to JPEG with configurable quality (`1..=100`) and chroma
/// subsampling (`S444` default preserves UI text).
///
/// On Windows Form B builds (`feature = "wic-jpeg"`), prefers native OS WIC
/// hardware/system JPEG encoding with thread-local factory reuse and seamlessly
/// falls back to SIMD `jpeg-encoder` if COM/WIC is unavailable.
pub fn encode_jpeg_rgba(
    image: &RgbaImage,
    quality: u8,
    subsampling: JpegSubsampling,
) -> Result<Vec<u8>, String> {
    #[cfg(all(windows, feature = "wic-jpeg"))]
    {
        match wic_jpeg::encode_jpeg_rgba_wic(image, quality, subsampling) {
            Ok(bytes) => return Ok(bytes),
            Err(err) => {
                tracing::debug!(%err, "WIC JPEG encode failed; falling back to software jpeg-encoder");
            }
        }
    }
    encode_jpeg_rgba_software(image, quality, subsampling)
}

/// Encode an RGBA view raster to JPEG or PNG for wire delivery with configurable options.
pub fn encode_image_view_with_options(
    image: &RgbaImage,
    format: ImageFormat,
    quality: Option<u8>,
    jpeg_subsampling: JpegSubsampling,
    png_compression: PngCompression,
    png_filter: PngFilter,
) -> Result<Vec<u8>, String> {
    match format {
        ImageFormat::Jpeg => {
            let q = quality.unwrap_or(cua_contract::DEFAULT_JPEG_QUALITY);
            encode_jpeg_rgba(image, q, jpeg_subsampling)
        }
        ImageFormat::Png => encode_png_rgba(image, png_compression, png_filter),
    }
}

/// Encode an RGBA view raster to JPEG or PNG using interactive default options
/// (`Fast + Sub` PNG, SIMD `S444` JPEG).
pub fn encode_image_view(image: &RgbaImage, format: ImageFormat, quality: Option<u8>) -> Result<Vec<u8>, String> {
    encode_image_view_with_options(
        image,
        format,
        quality,
        JpegSubsampling::S444,
        PngCompression::Fast,
        PngFilter::Sub,
    )
}

/// 5x7 crisp bitmap digits shared by grid ruler and Set-of-Mark overlays.
const OVERLAY_DIGITS_5X7: [[u8; 7]; 10] = [
    [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
    [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
    [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
    [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
    [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
    [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
    [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
    [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
    [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
    [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
];

/// Alpha-blend a solid RGBA rectangle onto `image`, clipping to image bounds.
pub fn blend_rgba_rect(image: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, color: [u8; 4]) {
    if w <= 0 || h <= 0 {
        return;
    }
    let (iw, ih) = (image.width() as i32, image.height() as i32);
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x.saturating_add(w)).min(iw);
    let y1 = (y.saturating_add(h)).min(ih);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let alpha = f32::from(color[3]) / 255.0;
    let inv = 1.0 - alpha;
    let stride = image.width() as usize * 4;
    let raw: &mut [u8] = image.as_mut();
    for py in y0..y1 {
        let row_off = (py as usize) * stride;
        for px in x0..x1 {
            let off = row_off + (px as usize) * 4;
            raw[off] = (f32::from(color[0]) * alpha + f32::from(raw[off]) * inv).round() as u8;
            raw[off + 1] =
                (f32::from(color[1]) * alpha + f32::from(raw[off + 1]) * inv).round() as u8;
            raw[off + 2] =
                (f32::from(color[2]) * alpha + f32::from(raw[off + 2]) * inv).round() as u8;
            raw[off + 3] = 255;
        }
    }
}

/// Paint a crisp 2x-scaled 5x7 numeric badge onto `image`, clamped inside bounds.
pub fn draw_number_badge(
    image: &mut RgbaImage,
    x: i32,
    y: i32,
    label: &str,
    bg: [u8; 4],
    fg: [u8; 4],
) {
    let (iw, ih) = (image.width() as i32, image.height() as i32);
    if iw <= 0 || ih <= 0 {
        return;
    }
    let box_w = label.len() as i32 * 12 + 6;
    let box_h = 18;
    let tx = x.clamp(0, (iw - box_w - 1).max(0));
    let ty = y.clamp(0, (ih - box_h - 1).max(0));
    blend_rgba_rect(image, tx, ty, box_w, box_h, bg);
    for (index, ch) in label.chars().enumerate() {
        let Some(digit) = ch.to_digit(10) else {
            continue;
        };
        let glyph = OVERLAY_DIGITS_5X7[digit as usize];
        let base_x = tx + 3 + index as i32 * 12;
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..5 {
                if bits & (1 << (4 - col)) != 0 {
                    blend_rgba_rect(image, base_x + col * 2, ty + 2 + row as i32 * 2, 2, 2, fg);
                }
            }
        }
    }
}

/// Paint the calibrated `normalized_1000` coordinate grid (lines at 100..=900,
/// emphasized major lines at 500, and top/left numeric ruler labels) directly onto
/// the final RGBA raster before encoding.
pub fn draw_grid_overlay(image: &mut RgbaImage) {
    let (width, height) = (image.width() as i32, image.height() as i32);
    if width <= 0 || height <= 0 {
        return;
    }
    let minor = [44u8, 94, 79, 175];
    let major = [44u8, 94, 79, 230];
    let label_fg = [246u8, 244, 239, 255];
    let label_bg = [24u8, 24, 22, 220];
    for step in (100..=900).step_by(100) {
        let gx = ((f64::from(step) / 1000.0) * f64::from((width - 1).max(1))).round() as i32;
        let gy = ((f64::from(step) / 1000.0) * f64::from((height - 1).max(1))).round() as i32;
        let color = if step == 500 { major } else { minor };
        blend_rgba_rect(image, gx, 0, 1, height, color);
        blend_rgba_rect(image, 0, gy, width, 1, color);
        let label = step.to_string();
        draw_number_badge(image, gx + 2, 2, &label, label_bg, label_fg);
        draw_number_badge(image, 2, gy + 2, &label, label_bg, label_fg);
    }
}

/// Decode encoded PNG/JPEG bytes into an [`RgbaImage`].
pub fn decode_rgba_image(bytes: &[u8]) -> Result<RgbaImage, String> {
    image::load_from_memory(bytes)
        .map(|img| img.to_rgba8())
        .map_err(|e| format!("failed to decode image bytes: {e}"))
}

/// Construct an [`RgbaImage`] from raw RGBA8 bytes (truncating any trailing slack),
/// paint [`draw_grid_overlay`] in place, and return the mutated raster.
pub fn paint_grid_on_raw_rgba(
    mut rgba: Vec<u8>,
    width: u32,
    height: u32,
) -> Result<RgbaImage, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid RGBA dimensions {width}x{height}"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| format!("RGBA dimensions overflow {width}x{height}"))?;
    if rgba.len() < expected {
        return Err(format!(
            "RGBA buffer too short: got {} bytes for {width}x{height}",
            rgba.len()
        ));
    }
    rgba.truncate(expected);
    let mut img = RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("failed to build RgbaImage for {width}x{height}"))?;
    draw_grid_overlay(&mut img);
    Ok(img)
}

/// Shared constructor for serializable wire [`cua_contract::ObservationMeta`].
#[allow(clippy::too_many_arguments)]
pub fn build_wire_observation_meta(
    observation_id: u64,
    session_id: String,
    generation_id: u64,
    execution_epoch: cua_contract::ExecutionEpoch,
    scene_revision: u64,
    monitor_id: Option<String>,
    source_bounds: Rect,
    source_raster_size: (u32, u32),
    roi: Rect,
    delivered_size: (u32, u32),
    format: ImageFormat,
    monitors: Vec<MonitorInfo>,
    active_window: Option<WindowInfo>,
    pointer: Option<crate::desktop::PointerState>,
    source_digest: Option<u128>,
    same_frame_zoom_available: bool,
    derived_from_source: bool,
    accessibility: Option<cua_contract::AxSummary>,
) -> WireObservationMeta {
    let topo = topology_hash(&monitors, source_raster_size, delivered_size);
    WireObservationMeta {
        observation_id,
        session_id,
        generation_id,
        execution_epoch,
        scene_revision,
        monitor_id,
        topology_hash: topo,
        geometry: ViewGeometry {
            source_bounds,
            roi,
            image_width: delivered_size.0,
            image_height: delivered_size.1,
            content_rect: None,
        },
        format,
        monitors,
        active_window,
        pointer,
        source_digest: source_digest.map(|d| format!("{d:032x}")),
        same_frame_zoom_available,
        derived_from_source,
        accessibility,
        sampled_pixel_hash: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};
    use std::sync::Arc;

    const ROI: Rect = Rect {
        x: 10,
        y: 10,
        width: 160,
        height: 120,
    };

    fn observation(id: u64, paint: &[(u32, u32, u32, u32)]) -> Observation {
        // paint entries are (x, y, width, height) blocks of white in frame pixels.
        let mut frame = RgbaImage::new(200, 200);
        for &(x, y, w, h) in paint {
            for row in y..y + h {
                for col in x..x + w {
                    frame.put_pixel(col, row, Rgba([255; 4]));
                }
            }
        }
        Observation {
            observation_id: id,
            captured_at: tokio::time::Instant::now(),
            bounds: Rect {
                x: 0,
                y: 0,
                width: 200,
                height: 200,
            },
            frame: Arc::new(frame),
            monitors: vec![],
            active_window: None,
            pointer: None,
        }
    }

    fn compare(before: &Observation, after: &Observation) -> RoiComparison {
        FrameGate::default().compare_roi(before, after, ROI)
    }

    #[test]
    fn identical_frames_are_unchanged() {
        let before = observation(1, &[]);
        let after = observation(2, &[]);
        assert_eq!(compare(&before, &after), RoiComparison::Unchanged);
    }

    #[test]
    fn a_caret_blink_is_flicker_only() {
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 2, 16)]);
        assert_eq!(compare(&before, &after), RoiComparison::CursorFlickerOnly);
    }

    #[test]
    fn a_scaled_caret_blink_is_flicker_only() {
        // A caret on a 2x display is about 4 frame pixels wide; it must not
        // read as a meaningful change just for being rendered larger.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 32)]);
        assert_eq!(compare(&before, &after), RoiComparison::CursorFlickerOnly);
    }

    /// A 4x32 stroke whose edge columns only clear the noise floor on half
    /// their rows: the left edge on the top half, the right edge on the
    /// bottom half. The measured box stays 4 wide on both sides, and exactly
    /// 96 of its 128 pixels changed, the 75% density boundary. Dropping one
    /// more pixel leaves every other caret property intact (box, aspect,
    /// contiguity), so only the density rule can reject it.
    fn antialiased_caret(drop_one: bool) -> Observation {
        let mut after = observation(2, &[(51, 40, 2, 32), (50, 40, 1, 16), (53, 56, 1, 16)]);
        if drop_one {
            Arc::make_mut(&mut after.frame).put_pixel(51, 40, Rgba([0, 0, 0, 255]));
        }
        after
    }

    #[test]
    fn a_caret_with_antialiased_edges_is_flicker_only() {
        // 96/128 changed pixels is exactly the density boundary.
        let before = observation(1, &[]);
        assert_eq!(
            compare(&before, &antialiased_caret(false)),
            RoiComparison::CursorFlickerOnly
        );
    }

    #[test]
    fn a_stroke_below_the_density_boundary_is_a_meaningful_change() {
        // 95/128 changed pixels, same 4x32 box: just under the boundary.
        let before = observation(1, &[]);
        assert_eq!(
            compare(&before, &antialiased_caret(true)),
            RoiComparison::MeaningfulChange
        );
    }

    #[test]
    fn a_dot_is_a_meaningful_change() {
        // A solid 4x4 status dot or bullet is 100% dense, but it is not a
        // vertical stroke: too short, and no taller than it is wide.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 4)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_short_thick_bar_is_a_meaningful_change() {
        // 4x12 is solid and contiguous, but only 3x taller than wide; a caret
        // rendered 4px wide by scaling is proportionally taller than this.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 4, 12)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_disconnected_glyph_is_a_meaningful_change() {
        // An i (dot over stem) and an exclamation mark (stem over dot) are
        // each dense inside their box, but the blank gap rows break the
        // stroke, so neither is a caret blink.
        let before = observation(1, &[]);
        let dotted_i = observation(2, &[(50, 40, 2, 2), (50, 44, 2, 10)]);
        assert_eq!(compare(&before, &dotted_i), RoiComparison::MeaningfulChange);
        let exclamation = observation(2, &[(50, 40, 2, 10), (50, 52, 2, 2)]);
        assert_eq!(compare(&before, &exclamation), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn separated_bars_are_a_meaningful_change() {
        // Two solid 4x18 bars with 12 blank rows between them fill exactly
        // 75% of their 4x48 box; the blank rows are what give them away.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 20, 4, 18), (50, 50, 4, 18)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn side_by_side_marks_are_a_meaningful_change() {
        // Marks filling 75% of a 4x16 box but leaving a blank column inside
        // it are not one caret; only the blank column rejects this shape.
        let before = observation(1, &[]);
        let after = observation(2, &[(50, 40, 2, 16), (53, 40, 1, 16)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_filled_region_is_a_meaningful_change() {
        let before = observation(1, &[]);
        let after = observation(2, &[(40, 30, 60, 40)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn a_horizontal_rule_is_a_meaningful_change() {
        let before = observation(1, &[]);
        let after = observation(2, &[(30, 60, 30, 3)]);
        assert_eq!(compare(&before, &after), RoiComparison::MeaningfulChange);
    }

    #[test]
    fn mismatched_geometry_is_inconclusive() {
        let before = observation(1, &[]);
        let mut after = observation(2, &[]);
        after.bounds.width = 320;
        assert_eq!(compare(&before, &after), RoiComparison::Inconclusive);
    }

    const UHD_BOUNDS: Rect = Rect {
        x: -2560,
        y: -1440,
        width: 3840,
        height: 2160,
    };

    fn patterned_frame(bounds: Rect) -> RgbaImage {
        let mut frame = RgbaImage::new(bounds.width, bounds.height);
        if bounds.width == 0 || bounds.height == 0 {
            return frame;
        }
        let row_bytes = bounds.width as usize * 4;
        let pixels: &mut [u8] = frame.as_mut();
        for (y, row) in pixels.chunks_exact_mut(row_bytes).enumerate() {
            let ay = bounds.y.wrapping_add(y as i32);
            for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let ax = bounds.x.wrapping_add(x as i32);
                let mut mixed = ax.wrapping_mul(31).wrapping_add(ay.wrapping_mul(131));
                mixed ^= ax.wrapping_shl(16);
                let v = mixed as u32;
                pixel[0] = v as u8;
                pixel[1] = (v >> 8) as u8;
                pixel[2] = (v >> 16) as u8;
                pixel[3] = 0xff;
            }
        }
        frame
    }

    fn pool_obs(id: u64, bounds: Rect, frame: RgbaImage, monitors: Vec<MonitorInfo>) -> Observation {
        Observation {
            observation_id: id,
            captured_at: tokio::time::Instant::now(),
            bounds,
            frame: Arc::new(frame),
            monitors,
            active_window: None,
            pointer: None,
        }
    }

    fn solid_observation(id: u64, bounds: Rect, marker: u8) -> Observation {
        let mut frame = RgbaImage::new(bounds.width, bounds.height);
        if bounds.width > 0 && bounds.height > 0 {
            frame.put_pixel(0, 0, Rgba([marker, 0, 0, 255]));
        }
        pool_obs(id, bounds, frame, Vec::new())
    }

    fn monitor_info(id: &str, bounds: Rect, scale_factor: f64, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: id.into(),
            bounds,
            scale_factor,
            primary,
            work_area: None,
        }
    }

    fn assert_rows_match_crop(crop: &ZoomCrop, source: &RgbaImage, bounds: Rect, roi: Rect) {
        assert_eq!(crop.image.dimensions(), (roi.width, roi.height));
        let local_x = usize::try_from(i64::from(roi.x) - i64::from(bounds.x)).unwrap();
        let local_y = usize::try_from(i64::from(roi.y) - i64::from(bounds.y)).unwrap();
        let row_bytes = roi.width as usize * 4;
        let source_stride = bounds.width as usize * 4;
        for row in 0..roi.height as usize {
            let source_start = (local_y + row) * source_stride + local_x * 4;
            let crop_start = row * row_bytes;
            assert_eq!(
                &crop.image.as_raw()[crop_start..crop_start + row_bytes],
                &source.as_raw()[source_start..source_start + row_bytes],
                "row {row} is not bit-identical to the source"
            );
        }
    }

    #[test]
    fn source_pool_4k_overlapping_crops_are_bit_exact_and_invert_with_zero_error() {
        let source_frame = patterned_frame(UHD_BOUNDS);
        let expected_digest = xxh3_128(source_frame.as_raw());
        let monitors = vec![monitor_info("left-4k", UHD_BOUNDS, 1.0, true)];
        let mut source = pool_obs(7, UHD_BOUNDS, source_frame, monitors.clone());
        source.active_window = Some(WindowInfo {
            id: "window-1".into(),
            title: "Canvas".into(),
            app: Some("canvas".into()),
            editable: None,
            bounds: Some(Rect {
                x: -2000,
                y: -1000,
                width: 1800,
                height: 1200,
            }),
        });
        let mut pool = SourceFramePool::default();
        pool.insert(&source, 42).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_bytes(), source.frame.as_raw().capacity());

        let first_roi = Rect {
            x: -2460,
            y: -1360,
            width: 640,
            height: 360,
        };
        let second_roi = Rect {
            x: -2140,
            y: -1240,
            width: 800,
            height: 450,
        };
        let first = pool.crop_hd(7, first_roi, None).unwrap();
        let second = pool.crop_hd(7, second_roi, None).unwrap();
        let samples = |roi: Rect| {
            [
                (0.0, 0.0),
                (1.0, 2.0),
                ((roi.width / 2) as f64, (roi.height / 2) as f64),
                ((roi.width - 1) as f64, (roi.height - 1) as f64),
            ]
        };
        for (crop, roi) in [(&first, first_roi), (&second, second_roi)] {
            assert_eq!(crop.observation_id, 7);
            assert_eq!(crop.scene_revision, 42);
            assert_eq!(crop.source_bounds, UHD_BOUNDS);
            assert_eq!(crop.roi, roi);
            assert_eq!(crop.source_digest, expected_digest);
            assert_eq!(crop.crop_digest, xxh3_128(crop.image.as_raw()));
            assert_eq!(crop.monitors, monitors);
            assert_eq!(crop.active_window, source.active_window);
            assert_eq!(
                crop.transform,
                ZoomTransform {
                    source_bounds: UHD_BOUNDS,
                    roi,
                    crop_size: (roi.width, roi.height),
                }
            );
            assert_eq!(
                crop.transform.to_affine_coefficients(),
                [1.0, 0.0, 0.0, 1.0, f64::from(roi.x), f64::from(roi.y)]
            );
            assert_rows_match_crop(crop, source.frame.as_ref(), UHD_BOUNDS, roi);
            for (cx, cy) in samples(roi) {
                let (sx, sy) = crop.transform.crop_pixel_to_source_pixel(cx, cy).unwrap();
                assert_eq!(sx - (f64::from(roi.x) + cx), 0.0);
                assert_eq!(sy - (f64::from(roi.y) + cy), 0.0);
                let (bx, by) = crop.transform.source_pixel_to_crop_pixel(sx, sy).unwrap();
                assert_eq!(bx - cx, 0.0);
                assert_eq!(by - cy, 0.0);
            }
        }
        // The overlap of the two crops is bit-identical across both views and source.
        let overlap_x = second_roi.x;
        let overlap_y = second_roi.y;
        let overlap_width = (first_roi.x + first_roi.width as i32) - overlap_x;
        let overlap_height = (first_roi.y + first_roi.height as i32) - overlap_y;
        assert!(overlap_width > 0 && overlap_height > 0);
        let first_local_x = (overlap_x - first_roi.x) as usize;
        let first_local_y = (overlap_y - first_roi.y) as usize;
        let source_local_x = (overlap_x - UHD_BOUNDS.x) as usize;
        let source_local_y = (overlap_y - UHD_BOUNDS.y) as usize;
        let overlap_row_bytes = overlap_width as usize * 4;
        for row in 0..overlap_height as usize {
            let first_start = ((first_local_y + row) * first_roi.width as usize + first_local_x) * 4;
            let second_start = row * second_roi.width as usize * 4;
            let source_start = ((source_local_y + row) * UHD_BOUNDS.width as usize + source_local_x) * 4;
            let first_slice = &first.image.as_raw()[first_start..first_start + overlap_row_bytes];
            let second_slice = &second.image.as_raw()[second_start..second_start + overlap_row_bytes];
            let source_slice = &source.frame.as_raw()[source_start..source_start + overlap_row_bytes];
            assert_eq!(first_slice, second_slice, "overlap row {row} differs between crops");
            assert_eq!(first_slice, source_slice, "overlap row {row} differs from source");
        }
        // NormPoint conversion matches the shared normalized pixel convention.
        for (cx, cy) in [(0.0f64, 0.0f64), (300.0, 120.0), (639.0, 359.0)] {
            let norm = first.transform.crop_pixel_to_norm_point(cx, cy).unwrap();
            let expected = NormPoint::from_pixel(UHD_BOUNDS, first_roi.x + cx as i32, first_roi.y + cy as i32).unwrap();
            assert_eq!(norm, expected);
            let (px, py) = norm.to_pixel(UHD_BOUNDS).unwrap();
            assert_eq!((px, py), (first_roi.x + cx as i32, first_roi.y + cy as i32));
        }
        // Exact 2x proportional downscale on a negative-origin ROI keeps 0.0 px error.
        let scaled = pool.crop_hd(7, second_roi, Some((400, 225))).unwrap();
        assert_eq!(scaled.image.dimensions(), (400, 225));
        assert_eq!(scaled.transform.crop_size, (400, 225));
        assert_eq!(
            scaled.transform.to_affine_coefficients(),
            [2.0, 0.0, 0.0, 2.0, f64::from(second_roi.x), f64::from(second_roi.y)]
        );
        for (cx, cy) in [(0.0f64, 0.0f64), (1.0, 2.0), (200.0, 100.0), (399.0, 224.0)] {
            let (sx, sy) = scaled.transform.crop_pixel_to_source_pixel(cx, cy).unwrap();
            assert_eq!(sx - (f64::from(second_roi.x) + 2.0 * cx), 0.0);
            assert_eq!(sy - (f64::from(second_roi.y) + 2.0 * cy), 0.0);
            let (bx, by) = scaled.transform.source_pixel_to_crop_pixel(sx, sy).unwrap();
            assert_eq!(bx - cx, 0.0);
            assert_eq!(by - cy, 0.0);
        }
        // Affine coefficients apply the identical continuous mapping.
        let affine = scaled.transform.to_affine_coefficients();
        let mapped_x = affine[0].mul_add(123.0, affine[1].mul_add(45.0, affine[4]));
        let mapped_y = affine[2].mul_add(123.0, affine[3].mul_add(45.0, affine[5]));
        let (direct_x, direct_y) = scaled.transform.crop_pixel_to_source_pixel(123.0, 45.0).unwrap();
        assert_eq!((mapped_x, mapped_y), (direct_x, direct_y));
    }

    #[test]
    fn downsampled_and_empty_sources_never_enter_the_pool() {
        let bounds = Rect {
            x: -1920,
            y: -1080,
            width: 3840,
            height: 2160,
        };
        let mut pool = SourceFramePool::default();
        let thumb = pool_obs(9, bounds, RgbaImage::new(1920, 1080), vec![]);
        assert_eq!(
            pool.insert(&thumb, 1).unwrap_err(),
            SourceFrameError::DownsampledSourceRejected {
                expected: (3840, 2160),
                actual: (1920, 1080),
            }
        );
        assert!(pool.is_empty());
        assert_eq!(pool.total_bytes(), 0);
        assert!(matches!(pool.get(9), Err(SourceFrameError::UnknownObservation(9))));
        // Rejection did not bind the ID; a later full-resolution capture can use it.
        let full = pool_obs(9, bounds, RgbaImage::new(3840, 2160), vec![]);
        pool.insert(&full, 2).unwrap();
        assert_eq!(pool.get(9).unwrap().scene_revision, 2);
        let empty_bounds = Rect {
            x: 0,
            y: 0,
            width: 0,
            height: 16,
        };
        let empty = pool_obs(10, empty_bounds, RgbaImage::new(0, 16), vec![]);
        assert_eq!(
            pool.insert(&empty, 3).unwrap_err(),
            SourceFrameError::EmptyDimensions { width: 0, height: 16 }
        );
        let overflow_bounds = Rect {
            x: i32::MAX,
            y: 0,
            width: 2,
            height: 2,
        };
        let overflow = pool_obs(11, overflow_bounds, RgbaImage::new(2, 2), vec![]);
        assert_eq!(
            pool.insert(&overflow, 4).unwrap_err(),
            SourceFrameError::InvalidBounds {
                bounds: overflow_bounds
            }
        );
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn pool_enforces_sixteen_slots_and_rejects_reused_observation_ids() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut pool = SourceFramePool::default();
        for id in 1..=SOURCE_POOL_MAX_SLOTS as u64 {
            pool.insert(&solid_observation(id, bounds, id as u8), id).unwrap();
        }
        assert_eq!(pool.len(), SOURCE_POOL_MAX_SLOTS);
        let live_digest = pool.get(16).unwrap().source_digest;
        let live_revision = pool.get(16).unwrap().scene_revision;
        // Rebinding a live ID to different pixels is refused without overwriting it.
        let rebound_live = solid_observation(16, bounds, 250);
        assert_eq!(
            pool.insert(&rebound_live, 99).unwrap_err(),
            SourceFrameError::ObservationIdReused(16)
        );
        assert_eq!(pool.get(16).unwrap().source_digest, live_digest);
        assert_eq!(pool.get(16).unwrap().scene_revision, live_revision);
        // The 17th frame evicts the oldest slot (id 1).
        pool.insert(&solid_observation(17, bounds, 17), 17).unwrap();
        assert_eq!(pool.len(), SOURCE_POOL_MAX_SLOTS);
        assert_eq!(
            pool.get(1).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 1 }
        );
        assert_eq!(
            pool.crop_hd(1, bounds, None).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 1 }
        );
        assert!(pool.get(2).is_ok());
        assert!(pool.get(17).is_ok());
        // Evicted tombstones refuse same-ID rebinding too.
        let rebound_evicted = solid_observation(1, bounds, 222);
        assert_eq!(
            pool.insert(&rebound_evicted, 18).unwrap_err(),
            SourceFrameError::ObservationIdReused(1)
        );
        assert!(pool.get(17).is_ok());
        assert!(matches!(
            pool.get(1),
            Err(SourceFrameError::Evicted { observation_id: 1 })
        ));
    }

    #[test]
    fn pool_enforces_64_mib_budget_and_retains_a_lone_oversized_frame() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 4096,
            height: 2048,
        };
        let frame_bytes = 4096usize * 2048 * 4;
        assert_eq!(frame_bytes, SOURCE_POOL_MAX_BYTES / 2);
        let mut pool = SourceFramePool::default();
        pool.insert(&solid_observation(1, bounds, 1), 1).unwrap();
        pool.insert(&solid_observation(2, bounds, 2), 2).unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.total_bytes(), SOURCE_POOL_MAX_BYTES);
        pool.insert(&solid_observation(3, bounds, 3), 3).unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.total_bytes(), SOURCE_POOL_MAX_BYTES);
        assert_eq!(
            pool.get(1).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 1 }
        );
        assert!(pool.get(2).is_ok());
        assert!(pool.get(3).is_ok());

        // A 6400x3200 virtual desktop is 81,920,000 bytes, larger than the
        // 64 MiB pool budget. It is retained as the sole slot so the current
        // frame stays available for same-frame HD crops.
        let oversized_bounds = Rect {
            x: 0,
            y: 0,
            width: 6400,
            height: 3200,
        };
        let oversized_bytes = 6400usize * 3200 * 4;
        assert_eq!(oversized_bytes, 81_920_000);
        assert!(oversized_bytes > SOURCE_POOL_MAX_BYTES);
        let mut oversized_frame = RgbaImage::new(oversized_bounds.width, oversized_bounds.height);
        oversized_frame.put_pixel(6399, 3199, Rgba([9, 8, 7, 255]));
        let oversized = pool_obs(4, oversized_bounds, oversized_frame, vec![]);
        assert_eq!(oversized.frame.as_raw().capacity(), oversized_bytes);
        pool.insert(&oversized, 44).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_bytes(), oversized_bytes);
        assert_eq!(pool.get(4).unwrap().scene_revision, 44);
        assert_eq!(
            pool.get(2).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 2 }
        );
        assert_eq!(
            pool.get(3).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 3 }
        );
        let corner = pool
            .crop_hd(
                4,
                Rect {
                    x: 6390,
                    y: 3190,
                    width: 10,
                    height: 10,
                },
                None,
            )
            .unwrap();
        assert_eq!(corner.image.get_pixel(9, 9), &Rgba([9, 8, 7, 255]));
        assert_eq!(corner.observation_id, 4);
        assert_eq!(corner.scene_revision, 44);

        // The next normal frame evicts the oversized slot and fits the budget.
        pool.insert(&solid_observation(5, bounds, 5), 55).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_bytes(), frame_bytes);
        assert_eq!(
            pool.get(4).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 4 }
        );
        assert_eq!(pool.get(5).unwrap().scene_revision, 55);

        // An oversized frame evicts existing slots again and remains alone;
        // live or tombstoned IDs still reject rebinding without mutating it.
        let mut second_oversized = oversized.clone();
        second_oversized.observation_id = 6;
        pool.insert(&second_oversized, 66).unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.total_bytes(), oversized_bytes);
        assert_eq!(
            pool.get(5).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 5 }
        );
        assert_eq!(pool.get(6).unwrap().scene_revision, 66);
        let mut reused = oversized.clone();
        reused.observation_id = 6;
        assert_eq!(
            pool.insert(&reused, 77).unwrap_err(),
            SourceFrameError::ObservationIdReused(6)
        );
        assert_eq!(pool.len(), 1);
        assert_eq!(pool.get(6).unwrap().scene_revision, 66);
        assert_eq!(
            pool.insert(&oversized, 78).unwrap_err(),
            SourceFrameError::ObservationIdReused(4)
        );

        // Owner-stamped revisions and topology retention still apply to it.
        assert!(pool.set_scene_revision(6, 88));
        assert_eq!(pool.get(6).unwrap().scene_revision, 88);
        let monitors = vec![monitor_info("main", oversized_bounds, 1.0, true)];
        pool.retain_monitors(&monitors);
        assert_eq!(
            pool.get(6).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 6 }
        );
        assert!(pool.is_empty());
        assert_eq!(pool.total_bytes(), 0);
    }

    #[test]
    fn shared_pool_insert_prehashed_retains_lone_oversized_current_frame() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 6400,
            height: 3200,
        };
        let oversized_bytes = 6400usize * 3200 * 4;
        let monitors = vec![monitor_info("all", bounds, 1.5, true)];
        let mut frame = RgbaImage::new(bounds.width, bounds.height);
        frame.put_pixel(3200, 1600, Rgba([1, 2, 3, 255]));
        let obs = pool_obs(9, bounds, frame, monitors.clone());
        let digest = xxh3_128(obs.frame.as_raw());
        let shared = SharedSourceFramePool::new();
        shared.insert_prehashed(&obs, 0, digest).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared.total_bytes(), oversized_bytes);
        assert!(shared.contains(9));
        assert!(shared.set_scene_revision(9, 12));
        let slot = shared.get(9).unwrap();
        assert_eq!(slot.scene_revision, 12);
        assert_eq!(slot.source_digest, digest);
        let crop = shared
            .crop_hd(
                9,
                Rect {
                    x: 3190,
                    y: 1590,
                    width: 20,
                    height: 20,
                },
                None,
            )
            .unwrap();
        assert_eq!(crop.observation_id, 9);
        assert_eq!(crop.scene_revision, 12);
        assert_eq!(crop.source_digest, digest);
        assert_eq!(crop.image.get_pixel(10, 10), &Rgba([1, 2, 3, 255]));

        // A newer normal capture evicts the oversized slot and restores the
        // normal budget accounting through the shared pool.
        let small_bounds = Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        };
        let small = pool_obs(10, small_bounds, RgbaImage::new(64, 64), monitors);
        shared.insert(&small, 2).unwrap();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared.total_bytes(), 64 * 64 * 4);
        assert_eq!(
            shared.get(9).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 9 }
        );
        assert!(shared.evicted_ids().contains(&9));
        assert!(shared.contains(10));

        // A topology change through retain_monitors also evicts the slot.
        shared.retain_monitors(&[]);
        assert!(shared.is_empty());
        assert_eq!(shared.total_bytes(), 0);
        assert!(!shared.contains(10));
    }

    #[test]
    fn monitor_topology_changes_evict_incompatible_slots_into_tombstones() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let first_monitors = vec![monitor_info(
            "left",
            Rect {
                x: -8,
                y: 0,
                width: 8,
                height: 8,
            },
            1.0,
            false,
        )];
        let second_monitors = vec![
            monitor_info(
                "left",
                Rect {
                    x: -8,
                    y: 0,
                    width: 8,
                    height: 8,
                },
                1.0,
                false,
            ),
            monitor_info(
                "main",
                Rect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 8,
                },
                1.0,
                true,
            ),
        ];
        let mut pool = SourceFramePool::default();
        pool.insert(&pool_obs(1, bounds, RgbaImage::new(8, 8), first_monitors.clone()), 1)
            .unwrap();
        pool.insert(&pool_obs(2, bounds, RgbaImage::new(8, 8), first_monitors.clone()), 2)
            .unwrap();
        pool.insert(&pool_obs(3, bounds, RgbaImage::new(8, 8), second_monitors.clone()), 3)
            .unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(
            pool.get(1).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 1 }
        );
        assert_eq!(
            pool.get(2).unwrap_err(),
            SourceFrameError::Evicted { observation_id: 2 }
        );
        assert_eq!(pool.get(3).unwrap().monitors, second_monitors);
        pool.insert(&pool_obs(4, bounds, RgbaImage::new(8, 8), second_monitors.clone()), 4)
            .unwrap();
        assert_eq!(pool.len(), 2);
        assert!(pool.get(3).is_ok());
        assert!(pool.get(4).is_ok());
        // A rejected capture with a new topology must not purge compatible slots.
        let bad = pool_obs(5, bounds, RgbaImage::new(4, 4), first_monitors);
        assert!(matches!(
            pool.insert(&bad, 5),
            Err(SourceFrameError::DownsampledSourceRejected { .. })
        ));
        assert_eq!(pool.len(), 2);
        assert!(pool.get(3).is_ok());
        assert!(pool.get(4).is_ok());
    }

    #[test]
    fn read_operations_never_refresh_eviction_order() {
        let bounds = Rect {
            x: -4,
            y: -4,
            width: 8,
            height: 8,
        };
        let roi = Rect {
            x: -4,
            y: -4,
            width: 4,
            height: 4,
        };
        for via_crop in [false, true] {
            let mut pool = SourceFramePool::default();
            for id in 1..=SOURCE_POOL_MAX_SLOTS as u64 {
                pool.insert(&solid_observation(id, bounds, id as u8), id).unwrap();
            }
            let order_before: Vec<u64> = pool.slot_ids().collect();
            assert_eq!(order_before, (1..=SOURCE_POOL_MAX_SLOTS as u64).collect::<Vec<_>>());
            for _ in 0..5 {
                if via_crop {
                    assert_eq!(pool.crop_hd(1, roi, None).unwrap().observation_id, 1);
                } else {
                    assert_eq!(pool.get(1).unwrap().observation_id, 1);
                }
            }
            let order_after: Vec<u64> = pool.slot_ids().collect();
            assert_eq!(order_before, order_after);
            assert_eq!(pool.total_bytes(), SOURCE_POOL_MAX_SLOTS * 8 * 8 * 4);
            // Despite repeated reads, id 1 remains the oldest and is evicted next.
            pool.insert(&solid_observation(17, bounds, 17), 17).unwrap();
            assert_eq!(
                pool.get(1).unwrap_err(),
                SourceFrameError::Evicted { observation_id: 1 }
            );
            assert!(pool.get(2).is_ok());
            assert!(pool.get(17).is_ok());
        }
    }

    #[test]
    fn crop_hd_validates_roi_max_size_and_never_upsamples() {
        let bounds = Rect {
            x: -100,
            y: -50,
            width: 200,
            height: 100,
        };
        let mut frame = RgbaImage::new(200, 100);
        frame.put_pixel(0, 0, Rgba([9, 8, 7, 255]));
        frame.put_pixel(199, 0, Rgba([1, 2, 3, 255]));
        frame.put_pixel(0, 99, Rgba([4, 5, 6, 255]));
        frame.put_pixel(199, 99, Rgba([7, 8, 9, 255]));
        let mut pool = SourceFramePool::default();
        pool.insert(&pool_obs(1, bounds, frame, vec![]), 5).unwrap();

        let invalid_rois = [
            Rect {
                x: -100,
                y: -50,
                width: 0,
                height: 10,
            },
            Rect {
                x: -100,
                y: -50,
                width: 10,
                height: 0,
            },
            Rect {
                x: -101,
                y: -50,
                width: 10,
                height: 10,
            },
            Rect {
                x: -100,
                y: -51,
                width: 10,
                height: 10,
            },
            Rect {
                x: 90,
                y: -50,
                width: 11,
                height: 10,
            },
            Rect {
                x: -100,
                y: 40,
                width: 10,
                height: 11,
            },
            Rect {
                x: i32::MIN,
                y: -50,
                width: 10,
                height: 10,
            },
        ];
        for roi in invalid_rois {
            assert_eq!(
                pool.crop_hd(1, roi, None).unwrap_err(),
                SourceFrameError::InvalidRoi { bounds, roi }
            );
        }
        let full = pool.crop_hd(1, bounds, None).unwrap();
        assert_eq!(full.image.dimensions(), (200, 100));
        assert_eq!(full.image.get_pixel(0, 0).0, [9, 8, 7, 255]);
        assert_eq!(full.image.get_pixel(199, 0).0, [1, 2, 3, 255]);
        assert_eq!(full.image.get_pixel(0, 99).0, [4, 5, 6, 255]);
        assert_eq!(full.image.get_pixel(199, 99).0, [7, 8, 9, 255]);

        let edge_roi = Rect {
            x: 99,
            y: 49,
            width: 1,
            height: 1,
        };
        let edge = pool.crop_hd(1, edge_roi, None).unwrap();
        assert_eq!(edge.image.dimensions(), (1, 1));
        assert_eq!(edge.image.get_pixel(0, 0).0, [7, 8, 9, 255]);

        let small_roi = Rect {
            x: -90,
            y: -40,
            width: 20,
            height: 10,
        };
        assert_eq!(
            pool.crop_hd(1, small_roi, Some((0, 10))).unwrap_err(),
            SourceFrameError::InvalidMaxSize { max_size: (0, 10) }
        );
        assert_eq!(
            pool.crop_hd(1, small_roi, Some((10, 0))).unwrap_err(),
            SourceFrameError::InvalidMaxSize { max_size: (10, 0) }
        );
        let untouched = pool.crop_hd(1, small_roi, Some((100, 100))).unwrap();
        assert_eq!(untouched.image.dimensions(), (20, 10));
        assert_eq!(untouched.transform.crop_size, (20, 10));
        assert_eq!(
            untouched.transform.to_affine_coefficients(),
            [1.0, 0.0, 0.0, 1.0, -90.0, -40.0]
        );
        let downscaled = pool.crop_hd(1, bounds, Some((100, 1000))).unwrap();
        assert_eq!(downscaled.image.dimensions(), (100, 50));
        assert!(downscaled.image.width() <= 100 && downscaled.image.height() <= 1000);
        assert_eq!(
            downscaled.transform.to_affine_coefficients(),
            [2.0, 0.0, 0.0, 2.0, -100.0, -50.0]
        );

        let transform = full.transform;
        for (cx, cy) in [
            (-0.001, 0.0),
            (0.0, -0.001),
            (200.0, 0.0),
            (0.0, 100.0),
            (f64::NAN, 0.0),
            (0.0, f64::INFINITY),
        ] {
            assert!(matches!(
                transform.crop_pixel_to_source_pixel(cx, cy),
                Err(SourceFrameError::InvalidCoordinate { .. })
            ));
        }
        for (sx, sy) in [
            (-100.5, -50.0),
            (-100.0, -50.5),
            (100.0, -50.0),
            (-100.0, 50.0),
            (f64::NAN, -50.0),
            (-100.0, f64::NEG_INFINITY),
        ] {
            assert!(matches!(
                transform.source_pixel_to_crop_pixel(sx, sy),
                Err(SourceFrameError::InvalidCoordinate { .. })
            ));
        }
        assert_eq!(transform.crop_pixel_to_source_pixel(199.0, 99.0).unwrap(), (99.0, 49.0));
        assert_eq!(transform.source_pixel_to_crop_pixel(99.0, 49.0).unwrap(), (199.0, 99.0));
        let broken = ZoomTransform {
            source_bounds: bounds,
            roi: Rect {
                x: -100,
                y: -50,
                width: 10,
                height: 10,
            },
            crop_size: (0, 10),
        };
        assert!(broken.crop_pixel_to_source_pixel(0.0, 0.0).is_err());
        assert_eq!(broken.to_affine_coefficients(), [0.0, 0.0, 0.0, 1.0, -100.0, -50.0]);
    }

    #[test]
    fn shared_pool_recovers_from_poisoned_lock() {
        let shared = Arc::new(SharedSourceFramePool::new());
        let bounds = Rect {
            x: -8,
            y: -8,
            width: 16,
            height: 16,
        };
        shared.insert(&solid_observation(1, bounds, 11), 3).unwrap();
        let poisoner = Arc::clone(&shared);
        let joined = std::thread::spawn(move || {
            let _guard = poisoner.inner.lock().unwrap();
            panic!("poison source frame pool lock");
        })
        .join();
        assert!(joined.is_err());
        let slot = shared.get(1).unwrap();
        assert_eq!(slot.observation_id, 1);
        let crop = shared
            .crop_hd(
                1,
                Rect {
                    x: -8,
                    y: -8,
                    width: 8,
                    height: 8,
                },
                None,
            )
            .unwrap();
        assert_eq!(crop.image.dimensions(), (8, 8));
        shared.insert(&solid_observation(2, bounds, 22), 4).unwrap();
        assert_eq!(shared.len(), 2);
        assert_eq!(shared.slot_ids(), vec![1, 2]);
        assert_eq!(shared.total_bytes(), 2 * 16 * 16 * 4);
    }

    #[test]
    fn evicted_tombstones_are_bounded_and_unknown_ids_are_distinct() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let mut pool = SourceFramePool::default();
        assert!(matches!(pool.get(42), Err(SourceFrameError::UnknownObservation(42))));
        assert!(matches!(
            pool.crop_hd(42, bounds, None),
            Err(SourceFrameError::UnknownObservation(42))
        ));
        let total = SOURCE_POOL_MAX_SLOTS + SOURCE_POOL_EVICTED_LIMIT + 20;
        for id in 1..=total as u64 {
            pool.insert(&solid_observation(id, bounds, id as u8), id).unwrap();
        }
        assert_eq!(pool.evicted_ids().len(), SOURCE_POOL_EVICTED_LIMIT);
        let latest_evicted = (total - SOURCE_POOL_MAX_SLOTS) as u64;
        assert_eq!(
            pool.get(latest_evicted).unwrap_err(),
            SourceFrameError::Evicted {
                observation_id: latest_evicted
            }
        );
        assert!(matches!(pool.get(1), Err(SourceFrameError::UnknownObservation(1))));
        let expected_first = (total - SOURCE_POOL_MAX_SLOTS - SOURCE_POOL_EVICTED_LIMIT + 1) as u64;
        assert_eq!(pool.evicted_ids().first().copied(), Some(expected_first));
        assert_eq!(pool.len(), SOURCE_POOL_MAX_SLOTS);
    }

    #[test]
    fn render_view_raster_cow_borrows_without_clone_when_uncropped_and_unscaled() {
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 48,
        };
        let frame = RgbaImage::from_pixel(64, 48, Rgba([12, 34, 56, 255]));
        let (cow, resolved) = render_view_raster_cow_with_filter(
            &frame,
            bounds,
            None,
            None,
            ResizeFilter::FastBilinear,
            true,
        )
        .expect("full frame cow");
        assert_eq!(resolved, bounds);
        assert!(
            matches!(cow, std::borrow::Cow::Borrowed(_)),
            "uncropped unscaled view must borrow source_frame without cloning"
        );
        assert_eq!(cow.as_raw().as_ptr(), frame.as_raw().as_ptr());

        let roi = Rect {
            x: 8,
            y: 4,
            width: 16,
            height: 12,
        };
        let (cropped, resolved_roi) = render_view_raster_cow_with_filter(
            &frame,
            bounds,
            Some(roi),
            None,
            ResizeFilter::FastBilinear,
            true,
        )
        .expect("cropped cow");
        assert_eq!(resolved_roi, roi);
        assert!(matches!(cropped, std::borrow::Cow::Owned(_)));
        assert_eq!(cropped.dimensions(), (16, 12));

        let (scaled, _) = render_view_raster_cow_with_filter(
            &frame,
            bounds,
            None,
            Some((32, 24)),
            ResizeFilter::FastBilinear,
            true,
        )
        .expect("scaled cow");
        assert!(matches!(scaled, std::borrow::Cow::Owned(_)));
        assert_eq!(scaled.dimensions(), (32, 24));
    }

    fn synthetic_ui_rgba(width: u32, height: u32) -> RgbaImage {
        let mut img = RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                let r = ((x * 255) / width.max(1)) as u8;
                let g = ((y * 255) / height.max(1)) as u8;
                let b = (((x ^ y) * 3) & 0xFF) as u8;
                img.put_pixel(x, y, Rgba([r, g, b, 255]));
            }
        }
        img
    }

    fn rgb_mae(a: &RgbaImage, b: &RgbaImage) -> f64 {
        assert_eq!(a.dimensions(), b.dimensions());
        let mut sum: u64 = 0;
        let mut channels: u64 = 0;
        for (pa, pb) in a.pixels().zip(b.pixels()) {
            for c in 0..3 {
                sum += u64::from(pa[c].abs_diff(pb[c]));
                channels += 1;
            }
        }
        sum as f64 / channels.max(1) as f64
    }

    #[test]
    fn jpeg_encoder_roundtrips_s444_s420_and_quality_bounds() {
        let src = synthetic_ui_rgba(320, 240);
        for subsampling in [JpegSubsampling::S444, JpegSubsampling::S420] {
            for quality in [1u8, 85u8, 100u8] {
                let encoded =
                    encode_jpeg_rgba(&src, quality, subsampling).expect("encode_jpeg_rgba");
                assert!(encoded.len() >= 4, "JPEG output must be non-empty");
                assert_eq!(&encoded[..2], &[0xFF, 0xD8], "missing JPEG SOI marker");
                assert_eq!(
                    &encoded[encoded.len() - 2..],
                    &[0xFF, 0xD9],
                    "missing JPEG EOI marker"
                );
                let decoded = image::load_from_memory_with_format(&encoded, image::ImageFormat::Jpeg)
                    .expect("independent JPEG decode")
                    .to_rgba8();
                assert_eq!(decoded.dimensions(), src.dimensions());
                if quality >= 85 {
                    let mae = rgb_mae(&src, &decoded);
                    let limit = match subsampling {
                        JpegSubsampling::S444 => 3.5,
                        JpegSubsampling::S420 => 8.0,
                    };
                    assert!(
                        mae < limit,
                        "unexpectedly high RGB MAE {mae:.3} (limit {limit}) for {subsampling:?} q={quality}"
                    );
                }
            }
        }
    }

    #[cfg(all(windows, feature = "wic-jpeg"))]
    #[test]
    fn wic_jpeg_direct_matches_quality_and_subsampling_contract() {
        let src = synthetic_ui_rgba(640, 480);
        for subsampling in [JpegSubsampling::S444, JpegSubsampling::S420] {
            let wic_bytes = wic_jpeg::encode_jpeg_rgba_wic(&src, 85, subsampling)
                .expect("WIC JPEG encode must succeed on Windows");
            assert_eq!(&wic_bytes[..2], &[0xFF, 0xD8]);
            assert_eq!(&wic_bytes[wic_bytes.len() - 2..], &[0xFF, 0xD9]);
            let wic_decoded =
                image::load_from_memory_with_format(&wic_bytes, image::ImageFormat::Jpeg)
                    .expect("decode WIC JPEG")
                    .to_rgba8();
            assert_eq!(wic_decoded.dimensions(), src.dimensions());

            let sw_bytes = encode_jpeg_rgba_software(&src, 85, subsampling)
                .expect("software JPEG encode");
            let sw_decoded =
                image::load_from_memory_with_format(&sw_bytes, image::ImageFormat::Jpeg)
                    .expect("decode software JPEG")
                    .to_rgba8();

            let wic_mae = rgb_mae(&src, &wic_decoded);
            let sw_mae = rgb_mae(&src, &sw_decoded);
            assert!(
                (wic_mae - sw_mae).abs() < 1.5,
                "WIC MAE {wic_mae:.3} diverged from software MAE {sw_mae:.3} for {subsampling:?}"
            );
        }
        // S444 retains full chroma and should produce larger output than S420 on rich color gradients.
        let s444 = wic_jpeg::encode_jpeg_rgba_wic(&src, 85, JpegSubsampling::S444).unwrap();
        let s420 = wic_jpeg::encode_jpeg_rgba_wic(&src, 85, JpegSubsampling::S420).unwrap();
        assert!(
            s444.len() > s420.len(),
            "expected S444 ({}) > S420 ({}) on chroma gradient",
            s444.len(),
            s420.len()
        );
    }

    #[test]
    fn draw_grid_overlay_paints_calibrated_ruler_and_changes_pixel_hash() {
        let base = RgbaImage::from_pixel(200, 120, Rgba([240, 240, 240, 255]));
        let base_hash = sampled_pixel_hash(&base);
        let mut gridded = base.clone();
        draw_grid_overlay(&mut gridded);
        assert_ne!(sampled_pixel_hash(&gridded), base_hash);

        // 500/1000 major line at x=round(0.5*199)=100 and y=round(0.5*119)=60 must be painted.
        let gx500 = ((500.0 / 1000.0) * 199.0_f64).round() as u32;
        let gy500 = ((500.0 / 1000.0) * 119.0_f64).round() as u32;
        assert_ne!(gridded.get_pixel(gx500, 90).0, [240, 240, 240, 255]);
        assert_ne!(gridded.get_pixel(150, gy500).0, [240, 240, 240, 255]);
        // Interior off-grid pixel stays untouched.
        assert_eq!(gridded.get_pixel(150, 90).0, [240, 240, 240, 255]);

        // Raw RGBA helper produces identical pixels to in-place draw_grid_overlay.
        let via_raw = paint_grid_on_raw_rgba(base.into_raw(), 200, 120).expect("raw grid");
        assert_eq!(via_raw.as_raw(), gridded.as_raw());
    }
}
