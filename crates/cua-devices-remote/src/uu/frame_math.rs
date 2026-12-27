//! Symmetric black-bar cropping math for captured UU Remote stream frames.
//!
//! Exact port of `kiki-uu-remote/lib/frame-math.mjs:12-256` with all safety
//! guards preserved:
//! 1. All-black / dark-screen non-collapse guard (never returns a 0x0 rect).
//! 2. Symmetry guard (`|top - bottom| <= symmetry_tolerance`, same for left/right).
//! 3. Mutual-exclusivity guard (`min(bar_x, bar_y) <= mutual_exclusivity_tolerance`),
//!    rejecting thick bars on all four sides.
//! 4. Minimum content ratio guard (`min_content_ratio`).
//! 5. Explicit aspect override fitting the largest inscribed rect.

use cua_contract::Rect;
use serde::{Deserialize, Serialize};

/// Axis along which symmetric black bars were trimmed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrimAxis {
    #[default]
    None,
    Letterbox,
    Pillarbox,
}

impl TrimAxis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Letterbox => "letterbox",
            Self::Pillarbox => "pillarbox",
        }
    }
}

/// Detected black-bar margins on all four sides of the raw frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Margins {
    pub top: u32,
    pub bottom: u32,
    pub left: u32,
    pub right: u32,
}

/// Explicit remote aspect ratio specification (numeric ratio or `"16:9"` style text).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RemoteAspectSpec {
    Number(f64),
    Text(String),
}

impl From<f64> for RemoteAspectSpec {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<&str> for RemoteAspectSpec {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for RemoteAspectSpec {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// Configuration for [`compute_stream_content_rect`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BlackBarOptions {
    pub auto_trim_black_bars: bool,
    pub remote_aspect: Option<RemoteAspectSpec>,
    pub max_channel: u8,
    pub max_variance: f64,
    pub symmetry_tolerance: u32,
    pub mutual_exclusivity_tolerance: u32,
    pub min_bar_px: u32,
    pub min_content_ratio: f64,
}

impl Default for BlackBarOptions {
    fn default() -> Self {
        Self {
            auto_trim_black_bars: true,
            remote_aspect: None,
            max_channel: 6,
            max_variance: 2.0,
            symmetry_tolerance: 3,
            mutual_exclusivity_tolerance: 3,
            min_bar_px: 2,
            min_content_ratio: 0.25,
        }
    }
}

impl BlackBarOptions {
    #[must_use]
    pub fn with_aspect(mut self, spec: impl Into<RemoteAspectSpec>) -> Self {
        self.remote_aspect = Some(spec.into());
        self
    }
}

/// Computed active remote stream content rectangle inside a captured frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamContentRect {
    pub rect: Rect,
    pub trimmed: bool,
    pub axis: TrimAxis,
    pub reason: Option<String>,
    pub margins: Option<Margins>,
}

fn is_unsigned_decimal_token(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let mut parts = token.split('.');
    let Some(int_part) = parts.next() else {
        return false;
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(frac) => {
            parts.next().is_none()
                && !frac.is_empty()
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

fn parse_aspect_text(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let sep_pos = trimmed
        .char_indices()
        .find(|(_, ch)| matches!(ch, ':' | '/' | 'x' | 'X'));
    if let Some((idx, sep)) = sep_pos {
        let left = trimmed.get(..idx).unwrap_or("").trim();
        let right_idx = idx.saturating_add(sep.len_utf8());
        let right = trimmed.get(right_idx..).unwrap_or("").trim();
        if is_unsigned_decimal_token(left) && is_unsigned_decimal_token(right) {
            let w = left.parse::<f64>().ok()?;
            let h = right.parse::<f64>().ok()?;
            if w > 0.0 && h > 0.0 {
                let ratio = w / h;
                return (ratio > 0.1 && ratio < 12.0).then_some(ratio);
            }
        }
        return None;
    }
    let numeric = trimmed.parse::<f64>().ok()?;
    (numeric.is_finite() && numeric > 0.1 && numeric < 12.0).then_some(numeric)
}

/// Parses an explicit aspect ratio specification (`16:9`, `16/9`, `16x9`, or a
/// finite number strictly between 0.1 and 12).
#[must_use]
pub fn parse_aspect_ratio(spec: &RemoteAspectSpec) -> Option<f64> {
    match spec {
        RemoteAspectSpec::Number(value) => {
            (value.is_finite() && *value > 0.1 && *value < 12.0).then_some(*value)
        }
        RemoteAspectSpec::Text(text) => parse_aspect_text(text),
    }
}

fn fit_inscribed_aspect(width: u32, height: u32, aspect: f64) -> StreamContentRect {
    let canvas_aspect = f64::from(width) / f64::from(height);
    if (canvas_aspect - aspect).abs() <= 0.004 {
        return StreamContentRect {
            rect: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            trimmed: false,
            axis: TrimAxis::None,
            reason: None,
            margins: None,
        };
    }
    if canvas_aspect > aspect {
        let scaled = (f64::from(height) * aspect).round().max(0.0) as u32;
        let content_width = scaled.max(1).min(width);
        let x = (width - content_width) / 2;
        let trimmed = content_width < width;
        return StreamContentRect {
            rect: Rect {
                x: i32::try_from(x).unwrap_or(0),
                y: 0,
                width: content_width,
                height,
            },
            trimmed,
            axis: if trimmed {
                TrimAxis::Pillarbox
            } else {
                TrimAxis::None
            },
            reason: None,
            margins: None,
        };
    }
    let scaled = (f64::from(width) / aspect).round().max(0.0) as u32;
    let content_height = scaled.max(1).min(height);
    let y = (height - content_height) / 2;
    let trimmed = content_height < height;
    StreamContentRect {
        rect: Rect {
            x: 0,
            y: i32::try_from(y).unwrap_or(0),
            width,
            height: content_height,
        },
        trimmed,
        axis: if trimmed {
            TrimAxis::Letterbox
        } else {
            TrimAxis::None
        },
        reason: None,
        margins: None,
    }
}

fn pixel_rgb(data: &[u8], index: usize) -> Option<(u8, u8, u8)> {
    let end = index.checked_add(3)?;
    let mut iter = data.get(index..end)?.iter();
    Some((*iter.next()?, *iter.next()?, *iter.next()?))
}

fn is_uniform_black_row(
    data: &[u8],
    width: u32,
    y: u32,
    max_channel: u8,
    max_variance: f64,
    step: u32,
) -> bool {
    let Some(row_base) = (y as usize)
        .checked_mul(width as usize)
        .and_then(|v| v.checked_mul(4))
    else {
        return false;
    };
    let mut count: u64 = 0;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;

    let mut x: u32 = 0;
    while x < width {
        let Some(offset) = (x as usize).checked_mul(4) else {
            return false;
        };
        let Some(index) = row_base.checked_add(offset) else {
            return false;
        };
        let Some((r, g, b)) = pixel_rgb(data, index) else {
            return false;
        };
        if r > max_channel || g > max_channel || b > max_channel {
            return false;
        }
        let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
        count += 1;
        sum += lum;
        sum_sq += lum * lum;
        x = x.saturating_add(step);
    }

    let Some(last_offset) = (width as usize).saturating_sub(1).checked_mul(4) else {
        return false;
    };
    let Some(last_index) = row_base.checked_add(last_offset) else {
        return false;
    };
    let Some((lr, lg, lb)) = pixel_rgb(data, last_index) else {
        return false;
    };
    if lr > max_channel || lg > max_channel || lb > max_channel {
        return false;
    }
    if count <= 1 {
        return true;
    }
    let mean = sum / count as f64;
    let variance = (sum_sq / count as f64 - mean * mean).max(0.0);
    variance < max_variance
}

fn is_uniform_black_column(
    data: &[u8],
    width: u32,
    height: u32,
    x: u32,
    max_channel: u8,
    max_variance: f64,
    step: u32,
) -> bool {
    let Some(col_offset) = (x as usize).checked_mul(4) else {
        return false;
    };
    let Some(stride) = (width as usize).checked_mul(4) else {
        return false;
    };
    let mut count: u64 = 0;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;

    let mut y: u32 = 0;
    while y < height {
        let Some(row_offset) = (y as usize).checked_mul(stride) else {
            return false;
        };
        let Some(index) = row_offset.checked_add(col_offset) else {
            return false;
        };
        let Some((r, g, b)) = pixel_rgb(data, index) else {
            return false;
        };
        if r > max_channel || g > max_channel || b > max_channel {
            return false;
        }
        let lum = (f64::from(r) + f64::from(g) + f64::from(b)) / 3.0;
        count += 1;
        sum += lum;
        sum_sq += lum * lum;
        y = y.saturating_add(step);
    }

    let Some(last_row_offset) = (height as usize).saturating_sub(1).checked_mul(stride) else {
        return false;
    };
    let Some(last_index) = last_row_offset.checked_add(col_offset) else {
        return false;
    };
    let Some((lr, lg, lb)) = pixel_rgb(data, last_index) else {
        return false;
    };
    if lr > max_channel || lg > max_channel || lb > max_channel {
        return false;
    }
    if count <= 1 {
        return true;
    }
    let mean = sum / count as f64;
    let variance = (sum_sq / count as f64 - mean * mean).max(0.0);
    variance < max_variance
}

/// Computes the active remote stream content rectangle inside an RGBA bitmap.
///
/// `rgba` must be tightly packed 4 bytes per pixel (`R, G, B, A`), matching
/// `image::RgbaImage::into_raw()`.
#[must_use]
pub fn compute_stream_content_rect(
    rgba: &[u8],
    width: u32,
    height: u32,
    opts: &BlackBarOptions,
) -> StreamContentRect {
    let width = width.max(1);
    let height = height.max(1);
    let full = |reason: Option<&str>, margins: Option<Margins>| StreamContentRect {
        rect: Rect {
            x: 0,
            y: 0,
            width,
            height,
        },
        trimmed: false,
        axis: TrimAxis::None,
        reason: reason.map(ToOwned::to_owned),
        margins,
    };

    if let Some(spec) = &opts.remote_aspect
        && let Some(aspect) = parse_aspect_ratio(spec)
    {
        return fit_inscribed_aspect(width, height, aspect);
    }
    if !opts.auto_trim_black_bars {
        return full(None, None);
    }

    let required = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    match required {
        Some(required) if rgba.len() >= required => {}
        _ => return full(Some("no_pixel_data"), None),
    }

    let max_channel = opts.max_channel;
    let max_variance = if opts.max_variance.is_finite() {
        opts.max_variance
    } else {
        2.0
    };
    let symmetry_tolerance = opts.symmetry_tolerance;
    let mutual_exclusivity_tolerance = opts.mutual_exclusivity_tolerance;
    let min_bar_px = opts.min_bar_px;
    let min_content_ratio = if opts.min_content_ratio.is_finite() {
        opts.min_content_ratio
    } else {
        0.25
    };

    let row_step = (width / 512).max(1);
    let col_step = (height / 512).max(1);

    let mut top = 0u32;
    while top < height
        && is_uniform_black_row(rgba, width, top, max_channel, max_variance, row_step)
    {
        top += 1;
    }
    if top >= height {
        return full(Some("all_black"), None);
    }

    let mut bottom = 0u32;
    while bottom < height - top
        && is_uniform_black_row(
            rgba,
            width,
            height - 1 - bottom,
            max_channel,
            max_variance,
            row_step,
        )
    {
        bottom += 1;
    }

    let mut left = 0u32;
    while left < width
        && is_uniform_black_column(
            rgba,
            width,
            height,
            left,
            max_channel,
            max_variance,
            col_step,
        )
    {
        left += 1;
    }
    if left >= width {
        return full(Some("all_black"), None);
    }

    let mut right = 0u32;
    while right < width - left
        && is_uniform_black_column(
            rgba,
            width,
            height,
            width - 1 - right,
            max_channel,
            max_variance,
            col_step,
        )
    {
        right += 1;
    }

    let bar_x = left.min(right);
    let bar_y = top.min(bottom);
    let margins = Margins {
        top,
        bottom,
        left,
        right,
    };

    // Mutual exclusivity: a single aspect-ratio fit never adds thick black bars on all 4 sides.
    if bar_x.min(bar_y) > mutual_exclusivity_tolerance {
        return full(Some("four_sided_margin_rejected"), Some(margins));
    }

    let valid_letterbox = (top >= min_bar_px || bottom >= min_bar_px)
        && top.abs_diff(bottom) <= symmetry_tolerance
        && bar_x <= mutual_exclusivity_tolerance;

    let valid_pillarbox = (left >= min_bar_px || right >= min_bar_px)
        && left.abs_diff(right) <= symmetry_tolerance
        && bar_y <= mutual_exclusivity_tolerance;

    let trim_top = if valid_letterbox { top } else { 0 };
    let trim_bottom = if valid_letterbox { bottom } else { 0 };
    let trim_left = if valid_pillarbox && !valid_letterbox {
        left
    } else {
        0
    };
    let trim_right = if valid_pillarbox && !valid_letterbox {
        right
    } else {
        0
    };

    let content_width = width
        .saturating_sub(trim_left)
        .saturating_sub(trim_right);
    let content_height = height
        .saturating_sub(trim_top)
        .saturating_sub(trim_bottom);
    let min_w = width.min(
        8u32.max(((f64::from(width)) * min_content_ratio).ceil().max(0.0) as u32),
    );
    let min_h = height.min(
        8u32.max(((f64::from(height)) * min_content_ratio).ceil().max(0.0) as u32),
    );

    if content_width < min_w || content_height < min_h {
        return full(Some("insufficient_content"), Some(margins));
    }

    let trimmed = trim_top > 0 || trim_bottom > 0 || trim_left > 0 || trim_right > 0;
    let axis = if !trimmed {
        TrimAxis::None
    } else if trim_top > 0 || trim_bottom > 0 {
        TrimAxis::Letterbox
    } else {
        TrimAxis::Pillarbox
    };

    StreamContentRect {
        rect: Rect {
            x: i32::try_from(trim_left).unwrap_or(i32::MAX),
            y: i32::try_from(trim_top).unwrap_or(i32::MAX),
            width: content_width,
            height: content_height,
        },
        trimmed,
        axis,
        reason: None,
        margins: Some(margins),
    }
}
