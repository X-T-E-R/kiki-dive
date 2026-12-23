//! Serializable observation view, geometry, and accessibility summary types
//! shared across `E1`, `cua-kiki-bridge`, and `cua-brain`.

use serde::{Deserialize, Serialize};

use crate::{
    authority::ExecutionEpoch,
    coords::{ContentRect, CoordMapper},
    desktop::{CaptureRequest, MonitorInfo, PointerState, Rect, WindowInfo},
    error::ContractError,
    settings::{JpegSubsampling, PngCompression, PngFilter, ResizeFilter},
};

/// Wire image encoding format for an [`ObserveViewRequest`] / `ObservationView`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageFormat {
    #[default]
    Jpeg,
    Png,
}

impl ImageFormat {
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Png => "image/png",
        }
    }
}

/// Exact geometric contract binding one delivered view back to its source observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewGeometry {
    /// Physical bounds of the source observation (full display or virtual desktop).
    pub source_bounds: Rect,
    /// Physical ROI represented by this delivered view (equals `source_bounds` when uncropped).
    pub roi: Rect,
    /// Actual encoded image width in pixels.
    pub image_width: u32,
    /// Actual encoded image height in pixels.
    pub image_height: u32,
    /// Active content rect within the encoded image (defaults to full image).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_rect: Option<ContentRect>,
}

impl ViewGeometry {
    pub fn mapper(&self) -> Result<CoordMapper, ContractError> {
        CoordMapper::new(
            self.source_bounds,
            self.roi,
            (self.image_width, self.image_height),
            self.content_rect,
        )
    }
}

/// Outcome of an optional bounded accessibility sample adjacent to a capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxStatus {
    #[default]
    NotRequested,
    Ok,
    WindowChanged,
    Denied,
    TimedOut,
    Unavailable,
}

/// One visible, password-redacted control inside an [`AxSummary`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxNodeSummary {
    pub node_ref: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub states: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<Rect>,
    #[serde(default)]
    pub is_password: bool,
}

/// Bounded accessibility tree summary for the target active window.
///
/// Sampled adjacent to capture; never claims hardware frame synchronization and
/// never includes raw password field values.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxSummary {
    pub status: AxStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
    #[serde(default)]
    pub sampled_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub nodes: Vec<AxNodeSummary>,
}

/// Serializable metadata carried alongside an encoded observation image.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservationMeta {
    pub observation_id: u64,
    pub session_id: String,
    pub generation_id: u64,
    pub execution_epoch: ExecutionEpoch,
    pub scene_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<String>,
    pub topology_hash: u64,
    pub geometry: ViewGeometry,
    pub format: ImageFormat,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<WindowInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<PointerState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_digest: Option<String>,
    /// True when the native source raster is retained in the 16-slot pool for same-frame HD zoom.
    #[serde(default)]
    pub same_frame_zoom_available: bool,
    /// True when this view was derived from `source_id` without capturing a new desktop frame.
    #[serde(default)]
    pub derived_from_source: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessibility: Option<AxSummary>,
    /// Optional sampled pixel digest computed directly on the final delivered
    /// lossless raster (populated for PNG views so downstream consumers without
    /// overlays can skip redundant PNG decoding). Never populated for lossy JPEG.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_pixel_hash: Option<String>,
}

/// Request for a unified observation view: fresh capture when `source_id` is `None`,
/// or same-frame HD derivation when `source_id` names a retained source observation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObserveViewRequest {
    #[serde(default)]
    pub capture: CaptureRequest,
    /// Derive a crop/zoom view from an existing retained source frame without capturing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<u64>,
    /// Optional physical ROI in virtual-desktop pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roi: Option<Rect>,
    #[serde(default)]
    pub format: ImageFormat,
    /// JPEG quality (`1..=100`) when `format == ImageFormat::Jpeg`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
    /// Request bounded accessibility summary of the active window (password fields redacted).
    #[serde(default)]
    pub include_accessibility: bool,
    /// Optional cap on returned accessibility nodes (bounded by host limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_accessibility_nodes: Option<u32>,
    /// Optional cap on UIA subtree traversal depth (bounded by host limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_accessibility_depth: Option<u32>,
    /// Optional character cap for accessibility label/value truncation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessibility_text_cap_chars: Option<usize>,
    /// Optional timeout in milliseconds for bounded accessibility sampling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessibility_timeout_ms: Option<u64>,
    /// Optional downscaling filter override (`fast_bilinear` default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_filter: Option<ResizeFilter>,
    /// Optional PNG compression override (`fast` default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png_compression: Option<PngCompression>,
    /// Optional PNG predictor filter override (`sub` default, lossless).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub png_filter: Option<PngFilter>,
    /// Optional JPEG chroma subsampling override (`s444` default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_subsampling: Option<JpegSubsampling>,
}
