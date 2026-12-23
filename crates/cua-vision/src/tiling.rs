//! Oversized image tiling, PNG tile preparation, and coordinate remapping for
//! the optional perception worker.
//!
//! The single-frame ceilings mirror `cua-perception/1` validation in
//! `upstream trycua/cua (libs/cua-driver/rust/crates/cua-perception/src/lib.rs:30-35)`
//! (commit `b3a4fcebd8f089a362d06e4df4e1a5db95491189`); this module adapts them
//! for RustCUA's full-image coordinate contract and deterministic region merge.

use std::borrow::Borrow;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder, RgbaImage};

use crate::visual_contract::{
    VisualParseError, VisualParseErrorCode, VisualRegion, VisualRegionBounds, VisualRegionKind,
};

/// Maximum PNG/JPEG payload size accepted by one `cua-perception/1` parse.
pub const MAX_SINGLE_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum width or height accepted by one `cua-perception/1` parse.
pub const MAX_SINGLE_IMAGE_DIMENSION: u32 = 8_192;
/// Maximum pixel count accepted by one `cua-perception/1` parse.
pub const MAX_SINGLE_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;

/// Ceiling on tiles produced by recursive adaptive splitting of one planned tile.
const MAX_ADAPTIVE_TILES: usize = 4_096;

/// Tiling policy for images that exceed the single-frame worker limits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileConfig {
    pub max_tile_width: u32,
    pub max_tile_height: u32,
    pub overlap_px: u32,
    pub iou_dedup_threshold: f64,
    pub max_tile_bytes: usize,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            max_tile_width: 4_096,
            max_tile_height: 4_096,
            overlap_px: 128,
            iou_dedup_threshold: 0.5,
            max_tile_bytes: MAX_SINGLE_IMAGE_BYTES,
        }
    }
}

/// One tile rectangle in full-image pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl TileRect {
    pub fn right(&self) -> u64 {
        u64::from(self.x) + u64::from(self.width)
    }

    pub fn bottom(&self) -> u64 {
        u64::from(self.y) + u64::from(self.height)
    }

    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn contains_pixel(&self, x: u32, y: u32) -> bool {
        u64::from(x) >= u64::from(self.x)
            && u64::from(x) < self.right()
            && u64::from(y) >= u64::from(self.y)
            && u64::from(y) < self.bottom()
    }
}

/// Deterministic tile layout covering the complete source image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TilePlan {
    pub full_width: u32,
    pub full_height: u32,
    /// Encoded byte length observed by the planner (or an over-limit marker when
    /// image dimensions already force tiling before encoding).
    pub encoded_bytes: usize,
    pub tiles: Vec<TileRect>,
}

impl TilePlan {
    /// True when the plan is exactly the unsplit full image.
    pub fn is_single_tile(&self) -> bool {
        self.tiles.len() == 1
            && self.tiles[0]
                == TileRect {
                    x: 0,
                    y: 0,
                    width: self.full_width,
                    height: self.full_height,
                }
    }

    pub fn is_tiled(&self) -> bool {
        !self.is_single_tile()
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.len()
    }
}

/// One tile crop together with its encoded PNG payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTile {
    pub tile: TileRect,
    pub png_bytes: Vec<u8>,
}

/// Plan the tile layout for an image of `width x height` pixels whose encoded
/// payload is `encoded_bytes` bytes.
///
/// Images within every single-frame limit and within the configured tile bounds
/// produce one full-image tile. Any exceeded limit produces an overlapping grid
/// whose tiles cover every source pixel and obey `max_tile_width`,
/// `max_tile_height` and [`MAX_SINGLE_IMAGE_PIXELS`].
pub fn plan_tiles(
    width: u32,
    height: u32,
    encoded_bytes: usize,
    config: impl Borrow<TileConfig>,
) -> Result<TilePlan, VisualParseError> {
    let config = config.borrow();
    validate_config(config)?;
    if width == 0 || height == 0 {
        return Err(invalid_frame("tile planning requires non-zero image dimensions", None));
    }

    let pixels = u64::from(width) * u64::from(height);
    let exceeds_protocol_dimensions =
        width > MAX_SINGLE_IMAGE_DIMENSION || height > MAX_SINGLE_IMAGE_DIMENSION || pixels > MAX_SINGLE_IMAGE_PIXELS;
    let exceeds_configured_dimensions = width > config.max_tile_width || height > config.max_tile_height;
    let exceeds_payload_limits = encoded_bytes > MAX_SINGLE_IMAGE_BYTES || encoded_bytes > config.max_tile_bytes;

    if !exceeds_protocol_dimensions && !exceeds_configured_dimensions && !exceeds_payload_limits {
        return Ok(TilePlan {
            full_width: width,
            full_height: height,
            encoded_bytes,
            tiles: vec![TileRect {
                x: 0,
                y: 0,
                width,
                height,
            }],
        });
    }

    let (max_span_x, max_span_y) = if !exceeds_protocol_dimensions && !exceeds_configured_dimensions {
        // The payload alone exceeds the byte budget: split into two spans per
        // axis (when the axis is large enough) while retaining the configured
        // overlap so detections across the new seams remain recoverable.
        (
            byte_split_span(width, config.max_tile_width, config.overlap_px),
            byte_split_span(height, config.max_tile_height, config.overlap_px),
        )
    } else {
        (config.max_tile_width, config.max_tile_height)
    };

    let x_spans = axis_spans(width, max_span_x, config.overlap_px);
    let y_spans = axis_spans(height, max_span_y, config.overlap_px);
    let mut tiles = Vec::with_capacity(x_spans.len().saturating_mul(y_spans.len()));
    for (tile_y, tile_height) in &y_spans {
        for (tile_x, tile_width) in &x_spans {
            let tile = TileRect {
                x: *tile_x,
                y: *tile_y,
                width: *tile_width,
                height: *tile_height,
            };
            if tile.width == 0
                || tile.height == 0
                || tile.width > config.max_tile_width
                || tile.height > config.max_tile_height
                || tile.pixels() > MAX_SINGLE_IMAGE_PIXELS
            {
                return Err(invalid_frame(
                    "tile plan produced a tile outside the configured bounds",
                    Some(format!(
                        "tile {}x{} at ({},{})",
                        tile.width, tile.height, tile.x, tile.y
                    )),
                ));
            }
            tiles.push(tile);
        }
    }
    Ok(TilePlan {
        full_width: width,
        full_height: height,
        encoded_bytes,
        tiles,
    })
}

/// Crop `tile` from `source` and encode it as an RGBA PNG.
pub fn crop_tile_to_png(source: &RgbaImage, tile: TileRect) -> Result<Vec<u8>, VisualParseError> {
    validate_tile_bounds(source.width(), source.height(), tile)?;
    let cropped = image::imageops::crop_imm(source, tile.x, tile.y, tile.width, tile.height).to_image();
    encode_png(&cropped)
}

/// Recursively quarter `tile` until every encoded PNG fits within
/// `max_tile_bytes`, or fail with [`VisualParseErrorCode::ResourceLimitExceeded`]
/// when even a single-pixel tile cannot fit.
pub fn adaptive_split_if_oversized(
    source: &RgbaImage,
    tile: TileRect,
    max_tile_bytes: usize,
) -> Result<Vec<PreparedTile>, VisualParseError> {
    if max_tile_bytes == 0 {
        return Err(invalid_frame("a per-tile byte budget must be non-zero", None));
    }
    validate_tile_bounds(source.width(), source.height(), tile)?;
    let mut prepared = Vec::new();
    split_recursive(source, tile, max_tile_bytes, &mut prepared)?;
    Ok(prepared)
}

/// Translate tile-local regions back into full-image coordinates, clipping any
/// region that extends past the tile or the source image.
pub fn remap_tile_regions(
    tile: TileRect,
    local_regions: &[VisualRegion],
    full_width: u32,
    full_height: u32,
) -> Vec<VisualRegion> {
    let image_right = u64::from(full_width);
    let image_bottom = u64::from(full_height);
    let tile_right = tile.right().min(image_right);
    let tile_bottom = tile.bottom().min(image_bottom);

    local_regions
        .iter()
        .filter_map(|region| {
            if region.bounds.width == 0 || region.bounds.height == 0 {
                return None;
            }
            let abs_left = u64::from(tile.x) + u64::from(region.bounds.x);
            let abs_top = u64::from(tile.y) + u64::from(region.bounds.y);
            let abs_right = (u64::from(tile.x) + u64::from(region.bounds.x) + u64::from(region.bounds.width))
                .min(tile_right)
                .min(image_right);
            let abs_bottom = (u64::from(tile.y) + u64::from(region.bounds.y) + u64::from(region.bounds.height))
                .min(tile_bottom)
                .min(image_bottom);
            if abs_right <= abs_left || abs_bottom <= abs_top {
                return None;
            }
            Some(VisualRegion {
                id: region.id.clone(),
                kind: region.kind,
                bounds: VisualRegionBounds {
                    x: u32::try_from(abs_left).ok()?,
                    y: u32::try_from(abs_top).ok()?,
                    width: u32::try_from(abs_right - abs_left).ok()?,
                    height: u32::try_from(abs_bottom - abs_top).ok()?,
                },
                text: region.text.clone(),
                label: region.label.clone(),
                confidence: region.confidence,
                interactive: region.interactive,
                parent_id: region.parent_id.clone(),
                group_id: region.group_id.clone(),
                reading_order: region.reading_order,
            })
        })
        .collect()
}

/// Merge remapped tile batches, dropping same-kind duplicates whose IoU meets
/// or exceeds `iou_threshold` while keeping the highest-confidence detection.
/// The surviving regions receive deterministic reading-order and unique ids.
pub fn merge_and_deduplicate_regions(remapped_batches: &[Vec<VisualRegion>], iou_threshold: f64) -> Vec<VisualRegion> {
    let threshold = if iou_threshold.is_finite() {
        iou_threshold.clamp(0.0, 1.0)
    } else {
        0.5
    };

    struct Candidate {
        region: VisualRegion,
        batch_index: usize,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    for (batch_index, batch) in remapped_batches.iter().enumerate() {
        for region in batch {
            candidates.push(Candidate {
                region: region.clone(),
                batch_index,
            });
        }
    }

    // Highest confidence first so the first survivor of an overlapping cluster
    // is always the strongest detection; remaining keys make ties deterministic
    // regardless of the order in which batches were produced.
    candidates.sort_by(|left, right| {
        right
            .region
            .confidence
            .total_cmp(&left.region.confidence)
            .then_with(|| left.region.bounds.y.cmp(&right.region.bounds.y))
            .then_with(|| left.region.bounds.x.cmp(&right.region.bounds.x))
            .then_with(|| left.region.bounds.width.cmp(&right.region.bounds.width))
            .then_with(|| left.region.bounds.height.cmp(&right.region.bounds.height))
            .then_with(|| left.region.kind.cmp(&right.region.kind))
            .then_with(|| left.region.text.cmp(&right.region.text))
            .then_with(|| left.region.label.cmp(&right.region.label))
            .then_with(|| left.batch_index.cmp(&right.batch_index))
            .then_with(|| left.region.id.cmp(&right.region.id))
    });

    let mut kept: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        let duplicate = kept.iter().any(|existing| {
            existing.region.kind == candidate.region.kind
                && existing.region.bounds.iou(&candidate.region.bounds) >= threshold
        });
        if !duplicate {
            kept.push(candidate);
        }
    }

    // Deterministic reading order: top-to-bottom, left-to-right, then strongest
    // confidence and stable content keys.
    kept.sort_by(|left, right| {
        left.region
            .bounds
            .y
            .cmp(&right.region.bounds.y)
            .then_with(|| left.region.bounds.x.cmp(&right.region.bounds.x))
            .then_with(|| left.region.kind.cmp(&right.region.kind))
            .then_with(|| right.region.confidence.total_cmp(&left.region.confidence))
            .then_with(|| left.region.text.cmp(&right.region.text))
            .then_with(|| left.region.label.cmp(&right.region.label))
            .then_with(|| left.batch_index.cmp(&right.batch_index))
            .then_with(|| left.region.id.cmp(&right.region.id))
    });

    let mut next_id: u32 = 0;
    let mut id_map: std::collections::HashMap<(usize, String), String> = std::collections::HashMap::new();
    let mut assigned_ids: Vec<String> = Vec::with_capacity(kept.len());
    for candidate in &kept {
        next_id = next_id.saturating_add(1);
        let prefix = match candidate.region.kind {
            VisualRegionKind::Text => "text",
            VisualRegionKind::Icon => "icon",
        };
        let new_id = format!("{prefix}-{next_id}");
        id_map.insert((candidate.batch_index, candidate.region.id.clone()), new_id.clone());
        assigned_ids.push(new_id);
    }

    kept.into_iter()
        .zip(assigned_ids)
        .map(|(mut candidate, new_id)| {
            let old_id = candidate.region.id.clone();
            candidate.region.parent_id = remap_reference(
                candidate.region.parent_id.as_deref(),
                &old_id,
                candidate.batch_index,
                &id_map,
            );
            candidate.region.group_id = remap_reference(
                candidate.region.group_id.as_deref(),
                &old_id,
                candidate.batch_index,
                &id_map,
            );
            candidate.region.id = new_id;
            candidate.region
        })
        .collect()
}

fn remap_reference(
    reference: Option<&str>,
    own_old_id: &str,
    batch_index: usize,
    id_map: &std::collections::HashMap<(usize, String), String>,
) -> Option<String> {
    let reference = reference?;
    if reference == own_old_id {
        return None;
    }
    id_map.get(&(batch_index, reference.to_owned())).cloned()
}

fn validate_config(config: &TileConfig) -> Result<(), VisualParseError> {
    let pixels_per_tile = u64::from(config.max_tile_width) * u64::from(config.max_tile_height);
    if config.max_tile_width == 0
        || config.max_tile_height == 0
        || config.max_tile_bytes == 0
        || config.max_tile_width > MAX_SINGLE_IMAGE_DIMENSION
        || config.max_tile_height > MAX_SINGLE_IMAGE_DIMENSION
        || pixels_per_tile > MAX_SINGLE_IMAGE_PIXELS
        || config.overlap_px >= config.max_tile_width
        || config.overlap_px >= config.max_tile_height
        || !config.iou_dedup_threshold.is_finite()
        || !(0.0..=1.0).contains(&config.iou_dedup_threshold)
    {
        return Err(invalid_frame(
            "tile configuration exceeds the single-frame protocol limits or is invalid",
            None,
        ));
    }
    Ok(())
}

fn validate_tile_bounds(width: u32, height: u32, tile: TileRect) -> Result<(), VisualParseError> {
    if tile.width == 0 || tile.height == 0 {
        return Err(invalid_frame(
            "tile dimensions must be non-zero",
            Some(format!("{}x{}", tile.width, tile.height)),
        ));
    }
    if tile.right() > u64::from(width) || tile.bottom() > u64::from(height) {
        return Err(invalid_frame(
            "tile bounds exceed the source image",
            Some(format!(
                "tile ({},{}) {}x{} in {}x{}",
                tile.x, tile.y, tile.width, tile.height, width, height
            )),
        ));
    }
    Ok(())
}

/// Effective maximum span for the payload-only overflow path: the smallest span
/// that yields two overlapping spans along an axis of `total` pixels.
fn byte_split_span(total: u32, max_span: u32, overlap_px: u32) -> u32 {
    if total <= 1 {
        return total.max(1);
    }
    let half = total.div_ceil(2);
    let half_overlap = overlap_px.div_ceil(2);
    half.saturating_add(half_overlap).min(max_span).min(total).max(1)
}

/// Split `total` pixels into contiguous spans of at most `max_span` pixels with
/// adjacent spans overlapping by `overlap` pixels.
fn axis_spans(total: u32, max_span: u32, overlap: u32) -> Vec<(u32, u32)> {
    if total <= max_span {
        return vec![(0, total)];
    }
    let step = max_span.saturating_sub(overlap).max(1);
    let total64 = u64::from(total);
    let max64 = u64::from(max_span);
    let mut spans = Vec::new();
    let mut start: u64 = 0;
    loop {
        let remaining = total64 - start;
        let length = remaining.min(max64);
        spans.push((start as u32, length as u32));
        if start + length >= total64 {
            break;
        }
        start += u64::from(step);
    }
    spans
}

fn encode_png(image: &RgbaImage) -> Result<Vec<u8>, VisualParseError> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(image.as_raw(), image.width(), image.height(), ExtendedColorType::Rgba8)
        .map_err(|cause| invalid_frame("failed to encode a tiled image as PNG", Some(cause.to_string())))?;
    Ok(bytes)
}

fn split_recursive(
    source: &RgbaImage,
    tile: TileRect,
    max_tile_bytes: usize,
    prepared: &mut Vec<PreparedTile>,
) -> Result<(), VisualParseError> {
    if prepared.len() >= MAX_ADAPTIVE_TILES {
        return Err(VisualParseError {
            code: VisualParseErrorCode::ResourceLimitExceeded,
            message: "adaptive tile splitting exceeded its tile-count ceiling".to_owned(),
            retryable: false,
            detail: Some(format!("limit {MAX_ADAPTIVE_TILES} tiles")),
        });
    }
    let png_bytes = crop_tile_to_png(source, tile)?;
    if png_bytes.len() <= max_tile_bytes {
        prepared.push(PreparedTile { tile, png_bytes });
        return Ok(());
    }
    if tile.width <= 1 && tile.height <= 1 {
        return Err(VisualParseError {
            code: VisualParseErrorCode::ResourceLimitExceeded,
            message: "a single pixel tile exceeds the per-tile PNG byte budget".to_owned(),
            retryable: false,
            detail: Some(format!("encoded {} bytes with limit {max_tile_bytes}", png_bytes.len())),
        });
    }
    for quadrant in split_quadrants(tile) {
        split_recursive(source, quadrant, max_tile_bytes, prepared)?;
    }
    Ok(())
}

fn split_quadrants(tile: TileRect) -> Vec<TileRect> {
    let half_width = tile.width.div_ceil(2);
    let half_height = tile.height.div_ceil(2);
    let right_width = tile.width - half_width;
    let bottom_height = tile.height - half_height;
    let mut quadrants = Vec::with_capacity(4);
    quadrants.push(TileRect {
        x: tile.x,
        y: tile.y,
        width: half_width,
        height: half_height,
    });
    if right_width > 0 {
        quadrants.push(TileRect {
            x: tile.x + half_width,
            y: tile.y,
            width: right_width,
            height: half_height,
        });
    }
    if bottom_height > 0 {
        quadrants.push(TileRect {
            x: tile.x,
            y: tile.y + half_height,
            width: half_width,
            height: bottom_height,
        });
        if right_width > 0 {
            quadrants.push(TileRect {
                x: tile.x + half_width,
                y: tile.y + half_height,
                width: right_width,
                height: bottom_height,
            });
        }
    }
    quadrants
}

fn invalid_frame(message: &'static str, detail: Option<String>) -> VisualParseError {
    VisualParseError {
        code: VisualParseErrorCode::InvalidFrame,
        message: message.to_owned(),
        retryable: false,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn region(
        id: &str,
        kind: VisualRegionKind,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        confidence: f64,
    ) -> VisualRegion {
        let (text, label) = match kind {
            VisualRegionKind::Text => (Some(format!("text-{id}")), None),
            VisualRegionKind::Icon => (None, Some(format!("icon-{id}"))),
        };
        VisualRegion {
            id: id.to_owned(),
            kind,
            bounds: VisualRegionBounds { x, y, width, height },
            text,
            label,
            confidence,
            interactive: false,
            parent_id: None,
            group_id: None,
            reading_order: None,
        }
    }

    fn exercise_coverage(plan: &TilePlan, max_width: u32, max_height: u32) {
        assert!(!plan.tiles.is_empty());
        let mut xs: Vec<(u64, u64)> = plan
            .tiles
            .iter()
            .map(|tile| (u64::from(tile.x), tile.right()))
            .collect();
        xs.sort_unstable();
        xs.dedup();
        assert_eq!(xs.first().map(|span| span.0), Some(0));
        assert_eq!(xs.last().map(|span| span.1), Some(u64::from(plan.full_width)));
        for pair in xs.windows(2) {
            assert!(pair[1].0 <= pair[0].1, "x spans leave a gap: {pair:?} in {plan:?}");
        }
        let mut ys: Vec<(u64, u64)> = plan
            .tiles
            .iter()
            .map(|tile| (u64::from(tile.y), tile.bottom()))
            .collect();
        ys.sort_unstable();
        ys.dedup();
        assert_eq!(ys.first().map(|span| span.0), Some(0));
        assert_eq!(ys.last().map(|span| span.1), Some(u64::from(plan.full_height)));
        for pair in ys.windows(2) {
            assert!(pair[1].0 <= pair[0].1, "y spans leave a gap: {pair:?} in {plan:?}");
        }
        for x in &xs {
            for y in &ys {
                let expected = TileRect {
                    x: u32::try_from(x.0).unwrap(),
                    y: u32::try_from(y.0).unwrap(),
                    width: u32::try_from(x.1 - x.0).unwrap(),
                    height: u32::try_from(y.1 - y.0).unwrap(),
                };
                assert!(plan.tiles.contains(&expected), "missing tile {expected:?} in {plan:?}");
            }
        }
        for tile in &plan.tiles {
            assert!(tile.width > 0 && tile.height > 0);
            assert!(tile.width <= max_width, "tile {tile:?} too wide");
            assert!(tile.height <= max_height, "tile {tile:?} too tall");
            assert!(
                tile.pixels() <= MAX_SINGLE_IMAGE_PIXELS,
                "tile {tile:?} exceeds pixel ceiling"
            );
            assert!(tile.right() <= u64::from(plan.full_width));
            assert!(tile.bottom() <= u64::from(plan.full_height));
        }
    }

    #[test]
    fn default_config_matches_the_protocol_single_frame_limits() {
        assert_eq!(MAX_SINGLE_IMAGE_BYTES, 8 * 1024 * 1024);
        assert_eq!(MAX_SINGLE_IMAGE_DIMENSION, 8_192);
        assert_eq!(MAX_SINGLE_IMAGE_PIXELS, 32 * 1024 * 1024);
        let config = TileConfig::default();
        assert_eq!(config.max_tile_width, 4_096);
        assert_eq!(config.max_tile_height, 4_096);
        assert_eq!(config.overlap_px, 128);
        assert_eq!(config.iou_dedup_threshold, 0.5);
        assert_eq!(config.max_tile_bytes, MAX_SINGLE_IMAGE_BYTES);
    }

    #[test]
    fn within_every_limit_returns_the_full_image_single_tile() {
        for (width, height, bytes) in [(1, 1, 68), (1920, 1080, 200_000), (4096, 4096, MAX_SINGLE_IMAGE_BYTES)] {
            let plan = plan_tiles(width, height, bytes, TileConfig::default()).unwrap();
            assert!(plan.is_single_tile());
            assert!(!plan.is_tiled());
            assert_eq!(plan.tile_count(), 1);
            assert_eq!(
                plan.tiles,
                vec![TileRect {
                    x: 0,
                    y: 0,
                    width,
                    height
                }]
            );
        }
    }

    #[test]
    fn width_above_8192_splits_into_overlapping_tiles() {
        let config = TileConfig::default();
        let plan = plan_tiles(9600, 2160, 1_000_000, config).unwrap();
        assert!(plan.is_tiled());
        assert_eq!(plan.tile_count(), 3);
        assert_eq!(
            plan.tiles,
            vec![
                TileRect {
                    x: 0,
                    y: 0,
                    width: 4096,
                    height: 2160
                },
                TileRect {
                    x: 3968,
                    y: 0,
                    width: 4096,
                    height: 2160
                },
                TileRect {
                    x: 7936,
                    y: 0,
                    width: 1664,
                    height: 2160
                },
            ]
        );
        assert_eq!(plan.tiles[0].right() - u64::from(plan.tiles[1].x), 128);
        assert_eq!(plan.tiles[1].right() - u64::from(plan.tiles[2].x), 128);
        exercise_coverage(&plan, config.max_tile_width, config.max_tile_height);
    }

    #[test]
    fn eight_k_pixel_count_above_32_million_splits_on_both_axes() {
        let config = TileConfig::default();
        let plan = plan_tiles(7680, 4320, 1_000_000, config).unwrap();
        assert!(plan.is_tiled());
        assert_eq!(plan.tile_count(), 4);
        exercise_coverage(&plan, config.max_tile_width, config.max_tile_height);
        assert_eq!(
            plan.tiles,
            vec![
                TileRect {
                    x: 0,
                    y: 0,
                    width: 4096,
                    height: 4096
                },
                TileRect {
                    x: 3968,
                    y: 0,
                    width: 3712,
                    height: 4096
                },
                TileRect {
                    x: 0,
                    y: 3968,
                    width: 4096,
                    height: 352
                },
                TileRect {
                    x: 3968,
                    y: 3968,
                    width: 3712,
                    height: 352
                },
            ]
        );
        let corner = plan
            .tiles
            .iter()
            .find(|tile| tile.contains_pixel(7679, 4319))
            .expect("bottom-right pixel must be covered");
        assert!(corner.contains_pixel(7679, 4319));
        assert!(plan.tiles.iter().any(|tile| tile.contains_pixel(3968, 3968)));
    }

    #[test]
    fn payload_above_8_mib_splits_into_overlapping_tiles() {
        let config = TileConfig::default();
        let plan = plan_tiles(1024, 1024, MAX_SINGLE_IMAGE_BYTES + 1, config).unwrap();
        assert!(plan.is_tiled());
        assert_eq!(plan.tile_count(), 4);
        exercise_coverage(&plan, config.max_tile_width, config.max_tile_height);
        let first_column: Vec<_> = plan.tiles.iter().filter(|tile| tile.y == 0).copied().collect();
        assert_eq!(first_column.len(), 2);
        assert_eq!(first_column[0].right() - u64::from(first_column[1].x), 128);
        assert_eq!(first_column[0].width, 576);
        assert_eq!(first_column[1].width, 576);
    }

    #[test]
    fn invalid_config_and_dimensions_fail_closed() {
        let config = TileConfig::default();
        assert!(plan_tiles(0, 100, 10, config).is_err());
        assert!(plan_tiles(100, 0, 10, config).is_err());
        let bad_overlap = TileConfig {
            overlap_px: 4096,
            ..config
        };
        assert!(plan_tiles(100, 100, 10, bad_overlap).is_err());
        let oversized_tile = TileConfig {
            max_tile_width: 8192,
            max_tile_height: 8192,
            ..config
        };
        assert!(plan_tiles(100, 100, 10, oversized_tile).is_err());
        let bad_iou = TileConfig {
            iou_dedup_threshold: f64::NAN,
            ..config
        };
        assert!(plan_tiles(100, 100, 10, bad_iou).is_err());
        let zero_bytes = TileConfig {
            max_tile_bytes: 0,
            ..config
        };
        assert!(plan_tiles(100, 100, 10, zero_bytes).is_err());
    }

    fn noisy_image(width: u32, height: u32) -> RgbaImage {
        let mut state = 0x1234_5678_u32;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.push((state >> 24) as u8);
            pixels.push((state >> 16) as u8);
            pixels.push((state >> 8) as u8);
            pixels.push(state as u8);
        }
        RgbaImage::from_raw(width, height, pixels).expect("image buffer matches dimensions")
    }

    #[test]
    fn crop_tile_to_png_preserves_exact_source_pixels() {
        let source = noisy_image(64, 48);
        let tile = TileRect {
            x: 10,
            y: 12,
            width: 32,
            height: 16,
        };
        let png = crop_tile_to_png(&source, tile).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (32, 16));
        for (dx, dy) in [(0, 0), (31, 0), (0, 15), (31, 15), (7, 9)] {
            assert_eq!(decoded.get_pixel(dx, dy), source.get_pixel(tile.x + dx, tile.y + dy));
        }

        let outside = TileRect {
            x: 60,
            y: 0,
            width: 8,
            height: 8,
        };
        assert_eq!(
            crop_tile_to_png(&source, outside).unwrap_err().code,
            VisualParseErrorCode::InvalidFrame
        );
        let zero = TileRect {
            x: 0,
            y: 0,
            width: 0,
            height: 8,
        };
        assert_eq!(
            crop_tile_to_png(&source, zero).unwrap_err().code,
            VisualParseErrorCode::InvalidFrame
        );
    }

    #[test]
    fn adaptive_split_recursively_quarters_until_every_png_fits() {
        let source = noisy_image(64, 64);
        let full = TileRect {
            x: 0,
            y: 0,
            width: 64,
            height: 64,
        };
        let budget = 1_500;
        let prepared = adaptive_split_if_oversized(&source, full, budget).unwrap();
        assert!(prepared.len() > 1, "high-entropy tile must be split when over budget");
        let mut coverage = vec![0_u32; 64 * 64];
        for prepared_tile in &prepared {
            assert!(
                prepared_tile.png_bytes.len() <= budget,
                "tile {:?} encoded {} bytes over budget {budget}",
                prepared_tile.tile,
                prepared_tile.png_bytes.len()
            );
            let decoded = image::load_from_memory(&prepared_tile.png_bytes).unwrap().to_rgba8();
            assert_eq!(
                decoded.dimensions(),
                (prepared_tile.tile.width, prepared_tile.tile.height)
            );
            assert_eq!(
                decoded.get_pixel(0, 0),
                source.get_pixel(prepared_tile.tile.x, prepared_tile.tile.y)
            );
            let last_x = prepared_tile.tile.width - 1;
            let last_y = prepared_tile.tile.height - 1;
            assert_eq!(
                decoded.get_pixel(last_x, last_y),
                source.get_pixel(prepared_tile.tile.x + last_x, prepared_tile.tile.y + last_y)
            );
            for y in prepared_tile.tile.y..prepared_tile.tile.y + prepared_tile.tile.height {
                for x in prepared_tile.tile.x..prepared_tile.tile.x + prepared_tile.tile.width {
                    coverage[(y * 64 + x) as usize] += 1;
                }
            }
        }
        assert!(
            coverage.iter().all(|&count| count == 1),
            "adaptive quadrants must partition the source tile exactly once"
        );

        let error = adaptive_split_if_oversized(&source, full, 10).unwrap_err();
        assert_eq!(error.code, VisualParseErrorCode::ResourceLimitExceeded);
    }

    #[test]
    fn remap_translates_tile_local_coordinates_without_any_offset() {
        let tile = TileRect {
            x: 3968,
            y: 128,
            width: 4096,
            height: 2048,
        };
        let local = region("text-1", VisualRegionKind::Text, 10, 20, 100, 40, 0.75);
        let remapped = remap_tile_regions(tile, std::slice::from_ref(&local), 9600, 2160);
        assert_eq!(remapped.len(), 1);
        assert_eq!(
            remapped[0].bounds,
            VisualRegionBounds {
                x: 3978,
                y: 148,
                width: 100,
                height: 40
            }
        );
        assert_eq!(remapped[0].id, local.id);
        assert_eq!(remapped[0].kind, local.kind);
        assert_eq!(remapped[0].text, local.text);
        assert_eq!(remapped[0].confidence, local.confidence);
    }

    #[test]
    fn remap_clips_to_tile_and_full_image_bounds() {
        let tile = TileRect {
            x: 100,
            y: 50,
            width: 50,
            height: 50,
        };
        let crossing_right = region("text-1", VisualRegionKind::Text, 40, 4, 20, 10, 0.9);
        let crossing_bottom = region("text-2", VisualRegionKind::Text, 20, 45, 20, 20, 0.9);
        let outside = region("text-3", VisualRegionKind::Text, 50, 0, 10, 10, 0.9);
        let remapped = remap_tile_regions(tile, &[crossing_right, crossing_bottom, outside], 150, 100);
        assert_eq!(remapped.len(), 2);
        assert_eq!(
            remapped[0].bounds,
            VisualRegionBounds {
                x: 140,
                y: 54,
                width: 10,
                height: 10
            }
        );
        assert_eq!(
            remapped[1].bounds,
            VisualRegionBounds {
                x: 120,
                y: 95,
                width: 20,
                height: 5
            }
        );
    }

    #[test]
    fn merge_keeps_highest_confidence_across_seams_and_reassigns_unique_ids() {
        let tile_a = TileRect {
            x: 0,
            y: 0,
            width: 256,
            height: 256,
        };
        let tile_b = TileRect {
            x: 224,
            y: 0,
            width: 256,
            height: 256,
        };
        let batch_a = remap_tile_regions(
            tile_a,
            &[
                region("text-1", VisualRegionKind::Text, 224, 10, 32, 20, 0.80),
                region("icon-1", VisualRegionKind::Icon, 8, 8, 16, 16, 0.70),
            ],
            500,
            300,
        );
        let batch_b = remap_tile_regions(
            tile_b,
            &[
                region("text-1", VisualRegionKind::Text, 0, 10, 32, 20, 0.95),
                region("icon-1", VisualRegionKind::Icon, 8, 8, 16, 16, 0.65),
            ],
            500,
            300,
        );
        assert_eq!(batch_a[0].bounds, batch_b[0].bounds);

        let merged = merge_and_deduplicate_regions(&[batch_a.clone(), batch_b.clone()], 0.5);
        let texts: Vec<_> = merged
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Text)
            .collect();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].bounds.x, 224);
        assert_eq!(texts[0].confidence, 0.95);
        assert!(texts[0].id.starts_with("text-"));

        let icons: Vec<_> = merged
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Icon)
            .collect();
        assert_eq!(icons.len(), 2);
        assert_eq!(icons[0].bounds.x, 8);
        assert_eq!(icons[1].bounds.x, 232);
        assert_ne!(icons[0].id, icons[1].id);

        let ids: HashSet<_> = merged.iter().map(|region| region.id.clone()).collect();
        assert_eq!(ids.len(), merged.len());

        // Batch order must not change the deterministic output.
        let reversed = merge_and_deduplicate_regions(&[batch_b, batch_a], 0.5);
        assert_eq!(merged, reversed);
    }

    #[test]
    fn merge_dedup_boundary_is_inclusive_and_kind_aware() {
        let full = region("text-1", VisualRegionKind::Text, 0, 0, 10, 10, 0.6);
        let nested = region("text-2", VisualRegionKind::Text, 0, 0, 10, 5, 0.9);
        let icon = region("icon-1", VisualRegionKind::Icon, 0, 0, 10, 10, 0.5);

        // IoU(nested, full) = 50 / 100 = 0.5 exactly.
        let merged = merge_and_deduplicate_regions(&[vec![full.clone(), icon.clone()], vec![nested.clone()]], 0.5);
        let texts: Vec<_> = merged
            .iter()
            .filter(|region| region.kind == VisualRegionKind::Text)
            .collect();
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].confidence, 0.9);
        assert_eq!(texts[0].bounds.height, 5);
        assert!(merged.iter().any(|region| region.kind == VisualRegionKind::Icon));

        let strict = merge_and_deduplicate_regions(&[vec![full], vec![nested, icon]], 0.500_1);
        assert_eq!(
            strict
                .iter()
                .filter(|region| region.kind == VisualRegionKind::Text)
                .count(),
            2
        );
        assert_eq!(
            strict
                .iter()
                .filter(|region| region.kind == VisualRegionKind::Icon)
                .count(),
            1
        );
    }

    #[test]
    fn merge_remaps_or_clears_parent_and_group_references() {
        let icon = VisualRegion {
            id: "icon-1".to_owned(),
            kind: VisualRegionKind::Icon,
            bounds: VisualRegionBounds {
                x: 10,
                y: 10,
                width: 20,
                height: 20,
            },
            text: None,
            label: Some("button".to_owned()),
            confidence: 0.8,
            interactive: true,
            parent_id: None,
            group_id: None,
            reading_order: None,
        };
        let mut label = region("text-1", VisualRegionKind::Text, 12, 12, 16, 10, 0.9);
        label.parent_id = Some("icon-1".to_owned());
        label.group_id = Some("icon-1".to_owned());
        let mut orphan = region("text-2", VisualRegionKind::Text, 60, 12, 16, 10, 0.7);
        orphan.parent_id = Some("missing".to_owned());

        let merged = merge_and_deduplicate_regions(&[vec![icon, label, orphan]], 0.5);
        assert_eq!(merged.len(), 3);
        let icon_id = merged
            .iter()
            .find(|region| region.kind == VisualRegionKind::Icon)
            .unwrap()
            .id
            .clone();
        let label_region = merged
            .iter()
            .find(|region| region.text.as_deref() == Some("text-text-1"))
            .unwrap();
        assert_eq!(label_region.parent_id.as_deref(), Some(icon_id.as_str()));
        assert_eq!(label_region.group_id.as_deref(), Some(icon_id.as_str()));
        let orphan_region = merged
            .iter()
            .find(|region| region.text.as_deref() == Some("text-text-2"))
            .unwrap();
        assert_eq!(orphan_region.parent_id, None);
    }
}
