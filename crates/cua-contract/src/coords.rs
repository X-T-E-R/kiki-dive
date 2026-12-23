//! Single canonical coordinate mapper across `Unit(0..1)`, `Norm1000(0..1000)`,
//! `FramePixel` (pixel centers), Kiki `ImagePixel` (endpoints), and `TargetPixel`.
//!
//! All dialect and bridge coordinate translations delegate here so 4K and
//! negative-origin multi-monitor setups never drift across consumers.

use serde::{Deserialize, Serialize};

use crate::{
    desktop::{NormPoint, Rect},
    error::ContractError,
};

/// Active image content rectangle inside an encoded frame (excludes letterbox/padding).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl ContentRect {
    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }
}

impl Rect {
    /// Rejects empty rects and rects whose inclusive bottom-right pixel overflows `i32`.
    pub fn validate(self) -> Result<(), ContractError> {
        if self.width == 0
            || self.height == 0
            || self.x.checked_add_unsigned(self.width - 1).is_none()
            || self.y.checked_add_unsigned(self.height - 1).is_none()
        {
            return Err(ContractError::InvalidRequest(format!("bounds {self:?}")));
        }
        Ok(())
    }

    /// Returns `true` when `inner` fits completely within `self` (both must be valid).
    pub fn contains_rect(self, inner: Rect) -> bool {
        if self.validate().is_err() || inner.validate().is_err() {
            return false;
        }
        let self_right = i64::from(self.x) + i64::from(self.width);
        let self_bottom = i64::from(self.y) + i64::from(self.height);
        let inner_right = i64::from(inner.x) + i64::from(inner.width);
        let inner_bottom = i64::from(inner.y) + i64::from(inner.height);
        inner.x >= self.x && inner.y >= self.y && inner_right <= self_right && inner_bottom <= self_bottom
    }
}

impl NormPoint {
    /// Maps closed `[0, 1]` coordinates to inclusive virtual-desktop pixel coordinates.
    pub fn to_pixel(self, bounds: Rect) -> Result<(i32, i32), ContractError> {
        bounds.validate()?;
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !(0.0..=1.0).contains(&self.x)
            || !(0.0..=1.0).contains(&self.y)
        {
            return Err(ContractError::InvalidRequest(format!("point {self:?}")));
        }
        Ok((
            unit_axis_to_pixel(self.x, bounds.x, bounds.width),
            unit_axis_to_pixel(self.y, bounds.y, bounds.height),
        ))
    }

    /// Encodes a virtual-desktop physical pixel inside `bounds` into closed `[0, 1]` space.
    pub fn from_pixel(bounds: Rect, x: i32, y: i32) -> Result<Self, ContractError> {
        bounds.validate()?;
        if !bounds.contains(x, y) {
            return Err(ContractError::InvalidRequest(format!("pixel ({x}, {y})")));
        }
        Ok(Self {
            x: pixel_axis_to_unit(x, bounds.x, bounds.width),
            y: pixel_axis_to_unit(y, bounds.y, bounds.height),
        })
    }
}

fn unit_axis_to_pixel(u: f64, origin: i32, length: u32) -> i32 {
    if length <= 1 {
        return origin;
    }
    let offset = (u * f64::from(length - 1)).round() as u32;
    origin.saturating_add_unsigned(offset.min(length - 1))
}

fn pixel_axis_to_unit(coord: i32, origin: i32, length: u32) -> f64 {
    if length <= 1 {
        return 0.0;
    }
    f64::from(coord.abs_diff(origin)) / f64::from(length - 1)
}

/// Authoritative coordinate mapper for one captured or cropped desktop view.
///
/// Maps points expressed in a view's dialect coordinate space to virtual-desktop
/// physical pixels and back to source-frame [`NormPoint`] (always relative to
/// `source_bounds`, never double-scaled by `roi`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordMapper {
    /// Full physical bounds of the source observation.
    pub source_bounds: Rect,
    /// Physical ROI represented by this view (fits inside `source_bounds`).
    pub roi: Rect,
    /// Actual delivered encoded image dimensions `(width, height)`.
    pub image_size: (u32, u32),
    /// Active content rectangle inside the encoded image (excludes letterbox/padding).
    pub content_rect: ContentRect,
}

impl CoordMapper {
    /// Constructs a mapper for an uncropped view whose image matches `bounds` 1:1.
    pub fn for_bounds(bounds: Rect) -> Result<Self, ContractError> {
        Self::new(bounds, bounds, (bounds.width, bounds.height), None)
    }

    /// Constructs and validates a mapper for a full or cropped view.
    pub fn new(
        source_bounds: Rect,
        roi: Rect,
        image_size: (u32, u32),
        content_rect: Option<ContentRect>,
    ) -> Result<Self, ContractError> {
        source_bounds.validate()?;
        roi.validate()?;
        if !source_bounds.contains_rect(roi) {
            return Err(ContractError::InvalidRequest(format!(
                "roi {roi:?} lies outside source bounds {source_bounds:?}"
            )));
        }
        if image_size.0 == 0 || image_size.1 == 0 {
            return Err(ContractError::InvalidRequest(format!(
                "image_size {image_size:?} must be non-empty"
            )));
        }
        let content_rect = content_rect.unwrap_or_else(|| ContentRect::full(image_size.0, image_size.1));
        if content_rect.width == 0
            || content_rect.height == 0
            || u64::from(content_rect.x) + u64::from(content_rect.width) > u64::from(image_size.0)
            || u64::from(content_rect.y) + u64::from(content_rect.height) > u64::from(image_size.1)
        {
            return Err(ContractError::InvalidRequest(format!(
                "content_rect {content_rect:?} lies outside image_size {image_size:?}"
            )));
        }
        Ok(Self {
            source_bounds,
            roi,
            image_size,
            content_rect,
        })
    }

    /// Maps closed `[0, 1]` coordinates relative to `self.roi` into physical pixels.
    pub fn unit_to_physical(&self, u: f64, v: f64) -> Result<(i32, i32), ContractError> {
        NormPoint { x: u, y: v }.to_pixel(self.roi)
    }

    /// Maps closed `[0, 1000]` coordinates relative to `self.roi` into physical pixels.
    pub fn norm1000_to_physical(&self, x: f64, y: f64) -> Result<(i32, i32), ContractError> {
        if !x.is_finite() || !y.is_finite() || !(0.0..=1000.0).contains(&x) || !(0.0..=1000.0).contains(&y) {
            return Err(ContractError::InvalidRequest(format!(
                "norm1000 point ({x}, {y}) outside [0, 1000]"
            )));
        }
        self.unit_to_physical(x / 1000.0, y / 1000.0)
    }

    /// Maps an integer frame pixel index `(ix, iy)` using pixel-center sampling
    /// (`o + floor(((i - p) + 0.5) * L / W)`), rejecting letterbox and out-of-domain indices.
    pub fn frame_pixel_to_physical(&self, ix: i32, iy: i32) -> Result<(i32, i32), ContractError> {
        let px = i64::from(self.content_rect.x);
        let py = i64::from(self.content_rect.y);
        let cw = i64::from(self.content_rect.width);
        let ch = i64::from(self.content_rect.height);
        let rx = i64::from(ix) - px;
        let ry = i64::from(iy) - py;
        if rx < 0 || ry < 0 || rx >= cw || ry >= ch {
            return Err(ContractError::InvalidRequest(format!(
                "frame pixel ({ix}, {iy}) outside active content rect {:?}",
                self.content_rect
            )));
        }
        let map_axis = |rel: i64, content_len: u32, origin: i32, phys_len: u32| -> i32 {
            if phys_len <= 1 {
                return origin;
            }
            let offset = (((rel as f64) + 0.5) * f64::from(phys_len) / f64::from(content_len)).floor() as i64;
            let clamped = offset.clamp(0, i64::from(phys_len - 1)) as u32;
            origin.saturating_add_unsigned(clamped)
        };
        Ok((
            map_axis(rx, self.content_rect.width, self.roi.x, self.roi.width),
            map_axis(ry, self.content_rect.height, self.roi.y, self.roi.height),
        ))
    }

    /// Maps Kiki `image_pixels` coordinates using the inclusive endpoint contract
    /// (`u = (i - p) / max(1, W - 1)`), rejecting letterbox and out-of-domain values.
    pub fn image_pixel_to_physical(&self, ix: f64, iy: f64) -> Result<(i32, i32), ContractError> {
        if !ix.is_finite() || !iy.is_finite() {
            return Err(ContractError::InvalidRequest(format!(
                "image pixel ({ix}, {iy}) must be finite"
            )));
        }
        let rel_x = ix - f64::from(self.content_rect.x);
        let rel_y = iy - f64::from(self.content_rect.y);
        let max_x = f64::from(self.content_rect.width.saturating_sub(1));
        let max_y = f64::from(self.content_rect.height.saturating_sub(1));
        if rel_x < 0.0 || rel_y < 0.0 || rel_x > max_x || rel_y > max_y {
            return Err(ContractError::InvalidRequest(format!(
                "image pixel ({ix}, {iy}) outside active content rect {:?}",
                self.content_rect
            )));
        }
        let u = if self.content_rect.width <= 1 {
            0.0
        } else {
            rel_x / max_x
        };
        let v = if self.content_rect.height <= 1 {
            0.0
        } else {
            rel_y / max_y
        };
        self.unit_to_physical(u, v)
    }

    /// Maps target-local physical pixels (`0..roi.width`, `0..roi.height`) to
    /// virtual-desktop physical pixels.
    pub fn target_pixel_to_physical(&self, tx: i32, ty: i32) -> Result<(i32, i32), ContractError> {
        if tx < 0
            || ty < 0
            || u32::try_from(tx).ok().is_none_or(|x| x >= self.roi.width)
            || u32::try_from(ty).ok().is_none_or(|y| y >= self.roi.height)
        {
            return Err(ContractError::InvalidRequest(format!(
                "target pixel ({tx}, {ty}) outside roi {:?}",
                self.roi
            )));
        }
        Ok((
            self.roi.x.saturating_add_unsigned(tx as u32),
            self.roi.y.saturating_add_unsigned(ty as u32),
        ))
    }

    /// Encodes a virtual-desktop physical pixel into full-source [`NormPoint`]
    /// (`self.source_bounds`), never double-scaling by `roi`.
    pub fn physical_to_source_norm(&self, x: i32, y: i32) -> Result<NormPoint, ContractError> {
        NormPoint::from_pixel(self.source_bounds, x, y)
    }

    pub fn unit_to_source_norm(&self, u: f64, v: f64) -> Result<NormPoint, ContractError> {
        let (x, y) = self.unit_to_physical(u, v)?;
        self.physical_to_source_norm(x, y)
    }

    pub fn norm1000_to_source_norm(&self, x: f64, y: f64) -> Result<NormPoint, ContractError> {
        let (px, py) = self.norm1000_to_physical(x, y)?;
        self.physical_to_source_norm(px, py)
    }

    pub fn frame_pixel_to_source_norm(&self, ix: i32, iy: i32) -> Result<NormPoint, ContractError> {
        let (px, py) = self.frame_pixel_to_physical(ix, iy)?;
        self.physical_to_source_norm(px, py)
    }

    pub fn image_pixel_to_source_norm(&self, ix: f64, iy: f64) -> Result<NormPoint, ContractError> {
        let (px, py) = self.image_pixel_to_physical(ix, iy)?;
        self.physical_to_source_norm(px, py)
    }

    pub fn target_pixel_to_source_norm(&self, tx: i32, ty: i32) -> Result<NormPoint, ContractError> {
        let (px, py) = self.target_pixel_to_physical(tx, ty)?;
        self.physical_to_source_norm(px, py)
    }

    /// Continuous affine mapping from active content coordinates `[0, W) x [0, H)`
    /// to source virtual-desktop pixels (no half-pixel shift, for region bounds).
    pub fn content_to_source_continuous(&self, cx: f64, cy: f64) -> Result<(f64, f64), ContractError> {
        let w = f64::from(self.content_rect.width);
        let h = f64::from(self.content_rect.height);
        if !cx.is_finite() || !cy.is_finite() || cx < 0.0 || cy < 0.0 || cx >= w || cy >= h {
            return Err(ContractError::InvalidRequest(format!(
                "continuous coordinate ({cx}, {cy}) outside [0, {w}) x [0, {h})"
            )));
        }
        let m11 = f64::from(self.roi.width) / w;
        let m22 = f64::from(self.roi.height) / h;
        Ok((
            m11.mul_add(cx, f64::from(self.roi.x)),
            m22.mul_add(cy, f64::from(self.roi.y)),
        ))
    }

    /// Continuous inverse mapping from source virtual-desktop pixels inside `roi`
    /// back to active content coordinates `[0, W) x [0, H)`.
    pub fn source_to_content_continuous(&self, sx: f64, sy: f64) -> Result<(f64, f64), ContractError> {
        let tx = f64::from(self.roi.x);
        let ty = f64::from(self.roi.y);
        let right = tx + f64::from(self.roi.width);
        let bottom = ty + f64::from(self.roi.height);
        if !sx.is_finite() || !sy.is_finite() || sx < tx || sy < ty || sx >= right || sy >= bottom {
            return Err(ContractError::InvalidRequest(format!(
                "source coordinate ({sx}, {sy}) outside roi {:?}",
                self.roi
            )));
        }
        let m11 = f64::from(self.roi.width) / f64::from(self.content_rect.width);
        let m22 = f64::from(self.roi.height) / f64::from(self.content_rect.height);
        Ok(((sx - tx) / m11, (sy - ty) / m22))
    }

    /// Affine coefficients `[m11, m12, m21, m22, tx, ty]` mapping active content
    /// coordinates to source virtual-desktop pixels.
    pub fn to_affine_coefficients(&self) -> [f64; 6] {
        [
            f64::from(self.roi.width) / f64::from(self.content_rect.width),
            0.0,
            0.0,
            f64::from(self.roi.height) / f64::from(self.content_rect.height),
            f64::from(self.roi.x),
            f64::from(self.roi.y),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_origin_4k_frame_pixel_vs_norm1000_matches_spec() {
        let bounds = Rect {
            x: -3840,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let mapper = CoordMapper::new(bounds, bounds, (1280, 720), None).unwrap();
        assert_eq!(mapper.frame_pixel_to_physical(0, 0).unwrap(), (-3839, 1));
        assert_eq!(mapper.frame_pixel_to_physical(1279, 719).unwrap(), (-2, 2158));
        assert_eq!(mapper.norm1000_to_physical(1000.0, 1000.0).unwrap(), (-1, 2159));
        assert_eq!(mapper.norm1000_to_physical(0.0, 0.0).unwrap(), (-3840, 0));
        assert_eq!(mapper.image_pixel_to_physical(0.0, 0.0).unwrap(), (-3840, 0));
        assert_eq!(mapper.image_pixel_to_physical(1279.0, 719.0).unwrap(), (-1, 2159));
    }

    #[test]
    fn overlapping_zoom_rois_resolve_same_physical_target() {
        let source = Rect {
            x: -3840,
            y: -1080,
            width: 7680,
            height: 2160,
        };
        let roi_a = Rect {
            x: -1000,
            y: -400,
            width: 800,
            height: 600,
        };
        let roi_b = Rect {
            x: -1200,
            y: -500,
            width: 1000,
            height: 800,
        };
        let target = (-600, -100);
        let map_a = CoordMapper::new(source, roi_a, (800, 600), None).unwrap();
        let map_b = CoordMapper::new(source, roi_b, (1000, 800), None).unwrap();

        let p_a = map_a.image_pixel_to_physical(400.0, 300.0).unwrap();
        let p_b = map_b.image_pixel_to_physical(600.0, 400.0).unwrap();
        assert_eq!(p_a, target);
        assert_eq!(p_b, target);
        assert_eq!(
            map_a.physical_to_source_norm(p_a.0, p_a.1).unwrap(),
            map_b.physical_to_source_norm(p_b.0, p_b.1).unwrap()
        );
    }

    #[test]
    fn rejects_letterbox_out_of_domain_and_handles_one_pixel_axis() {
        let bounds = Rect {
            x: -1,
            y: -2,
            width: 1,
            height: 1,
        };
        let one_px = CoordMapper::for_bounds(bounds).unwrap();
        assert_eq!(one_px.unit_to_physical(1.0, 1.0).unwrap(), (-1, -2));
        assert_eq!(one_px.frame_pixel_to_physical(0, 0).unwrap(), (-1, -2));
        assert_eq!(one_px.image_pixel_to_physical(0.0, 0.0).unwrap(), (-1, -2));

        let letterboxed = CoordMapper::new(
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            (1280, 800),
            Some(ContentRect {
                x: 0,
                y: 40,
                width: 1280,
                height: 720,
            }),
        )
        .unwrap();
        assert!(letterboxed.frame_pixel_to_physical(100, 10).is_err());
        assert!(letterboxed.image_pixel_to_physical(100.0, 10.0).is_err());
        assert!(letterboxed.frame_pixel_to_physical(100, 760).is_err());
        assert!(letterboxed.norm1000_to_physical(1001.0, 0.0).is_err());
        assert!(letterboxed.unit_to_physical(f64::NAN, 0.5).is_err());
    }
}
