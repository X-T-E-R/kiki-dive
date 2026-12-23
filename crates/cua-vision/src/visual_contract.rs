// Ported from upstream trycua/cua (libs/cua-driver/rust/crates/cua-driver-contract/src/visual.rs:28-725)
// (commit b3a4fcebd8f089a362d06e4df4e1a5db95491189)
// SPDX-License-Identifier: MIT

//! Model-neutral DTOs for parsing an immutable screenshot into visual regions.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const VISUAL_REGIONS_SCHEMA: &str = "cua.visual_regions_v1";

/// Exact screen content that produced the immutable capture.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisualCaptureSource {
    Window { pid: u32, window_id: u64 },
    PrimaryDesktop { display_id: String },
}

/// Screenshot identity and geometry retained by the capture registry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisualScreenshotReference {
    pub reference: String,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Normative mapping from source screenshot pixels to action coordinates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisualActionCoordinateSpace {
    ScreenshotPixels,
    Affine {
        m11: f64,
        m12: f64,
        m21: f64,
        m22: f64,
        tx: f64,
        ty: f64,
    },
}

impl VisualActionCoordinateSpace {
    pub fn map_point(&self, pixel_x: f64, pixel_y: f64) -> (f64, f64) {
        match self {
            Self::ScreenshotPixels => (pixel_x, pixel_y),
            Self::Affine {
                m11,
                m12,
                m21,
                m22,
                tx,
                ty,
            } => (
                m11.mul_add(pixel_x, m12.mul_add(pixel_y, *tx)),
                m21.mul_add(pixel_x, m22.mul_add(pixel_y, *ty)),
            ),
        }
    }

    pub fn validate(&self) -> Result<(), VisualContractValidationError> {
        match self {
            Self::ScreenshotPixels => Ok(()),
            Self::Affine {
                m11,
                m12,
                m21,
                m22,
                tx,
                ty,
            } if [m11, m12, m21, m22, tx, ty].into_iter().all(|value| value.is_finite())
                && m11.mul_add(*m22, -(*m12 * *m21)).abs() > f64::EPSILON =>
            {
                Ok(())
            }
            Self::Affine { .. } => Err(VisualContractValidationError::InvalidCoordinateSpace),
        }
    }
}

/// Immutable capture provenance echoed by a parse result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VisualCaptureProvenance {
    pub capture_id: String,
    pub source: VisualCaptureSource,
    pub screenshot: VisualScreenshotReference,
    pub action_coordinate_space: VisualActionCoordinateSpace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_at: Option<String>,
}

/// Optional, model-neutral controls for one bounded parse.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ParseVisualRegionsOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<VisualRegionKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_regions: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ParseVisualRegionsInput {
    pub capture_id: String,
    #[serde(default)]
    pub options: ParseVisualRegionsOptions,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum VisualRegionKind {
    Text,
    Icon,
}

/// Integer pixel-edge bounds `[x, x + width) x [y, y + height)`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisualRegionBounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl VisualRegionBounds {
    pub fn center(&self) -> (f64, f64) {
        (
            f64::from(self.x) + f64::from(self.width) / 2.0,
            f64::from(self.y) + f64::from(self.height) / 2.0,
        )
    }

    pub fn right(&self) -> u64 {
        u64::from(self.x) + u64::from(self.width)
    }

    pub fn bottom(&self) -> u64 {
        u64::from(self.y) + u64::from(self.height)
    }

    pub fn area(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn iou(&self, other: &Self) -> f64 {
        let inter_left = self.x.max(other.x);
        let inter_top = self.y.max(other.y);
        let inter_right = self.right().min(other.right());
        let inter_bottom = self.bottom().min(other.bottom());
        if inter_right <= u64::from(inter_left) || inter_bottom <= u64::from(inter_top) {
            return 0.0;
        }
        let inter = (inter_right - u64::from(inter_left)) * (inter_bottom - u64::from(inter_top));
        let union = self.area() + other.area() - inter;
        if union == 0 { 0.0 } else { inter as f64 / union as f64 }
    }
}

/// One parser-observed region in the exact source screenshot pixel space.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VisualRegion {
    pub id: String,
    pub kind: VisualRegionKind,
    pub bounds: VisualRegionBounds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub confidence: f64,
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reading_order: Option<u32>,
}

impl VisualRegion {
    pub fn action_center(&self, space: &VisualActionCoordinateSpace) -> (f64, f64) {
        let (pixel_x, pixel_y) = self.bounds.center();
        space.map_point(pixel_x, pixel_y)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisualParserMetadata {
    pub extension_id: String,
    pub extension_version: String,
    pub model_id: String,
    pub model_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_source_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onnx_runtime_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onnx_runtime_library_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisualParseWarning {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VisualParseTiming {
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preprocess_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ParseVisualRegionsOutput {
    pub schema: String,
    pub capture: VisualCaptureProvenance,
    pub parser: VisualParserMetadata,
    pub regions: Vec<VisualRegion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<VisualParseWarning>,
    pub timing: VisualParseTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Stable machine-readable failures for capture lookup and visual parsing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum VisualParseErrorCode {
    NotInstalled,
    CaptureNotFound,
    CaptureExpired,
    CaptureStale,
    CaptureGenerationMismatch,
    UnsupportedTarget,
    UnsupportedPlatform,
    IncompatibleProtocol,
    InvalidFrame,
    WorkerLaunchFailed,
    WorkerCrashed,
    WorkerCancelled,
    Timeout,
    ResourceLimitExceeded,
    ArtifactInvalid,
    InferenceFailed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Error)]
#[error("{code:?}: {message}")]
pub struct VisualParseError {
    pub code: VisualParseErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisualContractValidationError {
    EmptyCaptureId,
    InvalidCaptureSource,
    EmptyScreenshotReference,
    InvalidScreenshotDimensions,
    UnsupportedScreenshotMimeType,
    InvalidScreenshotDigest,
    InvalidCaptureMetadata,
    InvalidCoordinateSpace,
    InvalidMinimumConfidence,
    InvalidMaximumRegions,
    InvalidRegionKinds,
    InvalidResultSchema,
    InvalidRegionSize,
    RegionOutsideScreenshot,
    InvalidRegionConfidence,
    EmptyRegionId,
    DuplicateRegionId,
    InvalidRegionContent,
    MissingRegionReference,
    SelfRegionReference,
    CyclicParentReference,
    InvalidParserMetadata,
    InvalidWarning,
    InvalidTiming,
    InvalidRequestId,
    InvalidError,
}

impl fmt::Display for VisualContractValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::EmptyCaptureId => "capture_id must not be empty",
            Self::InvalidCaptureSource => "capture source must identify a positive window or the primary display",
            Self::EmptyScreenshotReference => "screenshot reference must not be empty",
            Self::InvalidScreenshotDimensions => "screenshot dimensions must be positive",
            Self::UnsupportedScreenshotMimeType => "screenshot mime_type must be image/png",
            Self::InvalidScreenshotDigest => "screenshot sha256 must be a 64-character hex digest",
            Self::InvalidCaptureMetadata => "optional capture metadata must not be empty",
            Self::InvalidCoordinateSpace => "action coordinate transform must be finite and invertible",
            Self::InvalidMinimumConfidence => "min_confidence must be finite and between 0 and 1",
            Self::InvalidMaximumRegions => "max_regions must be positive",
            Self::InvalidRegionKinds => "kinds must contain unique text or icon entries",
            Self::InvalidResultSchema => "visual result schema is not cua.visual_regions_v1",
            Self::InvalidRegionSize => "visual region width and height must be positive",
            Self::RegionOutsideScreenshot => "visual region bounds exceed the screenshot",
            Self::InvalidRegionConfidence => "region confidence must be finite and between 0 and 1",
            Self::EmptyRegionId => "visual region id must not be empty",
            Self::DuplicateRegionId => "visual region ids must be unique within a result",
            Self::InvalidRegionContent => "text and icon regions require matching content",
            Self::MissingRegionReference => "parent_id and group_id must reference a result region",
            Self::SelfRegionReference => "a region cannot parent or group itself",
            Self::CyclicParentReference => "parent_id references must not form a cycle",
            Self::InvalidParserMetadata => "parser and model identifiers and versions must not be empty",
            Self::InvalidWarning => "warning code and message must not be empty",
            Self::InvalidTiming => "timing components must not exceed total duration",
            Self::InvalidRequestId => "request_id must not be empty when present",
            Self::InvalidError => "visual parse error message and optional detail must not be empty",
        })
    }
}

impl std::error::Error for VisualContractValidationError {}

fn nonempty(value: &str) -> bool {
    !value.trim().is_empty()
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl VisualScreenshotReference {
    pub fn validate(&self) -> Result<(), VisualContractValidationError> {
        if !nonempty(&self.reference) {
            return Err(VisualContractValidationError::EmptyScreenshotReference);
        }
        if self.width == 0 || self.height == 0 {
            return Err(VisualContractValidationError::InvalidScreenshotDimensions);
        }
        if self.mime_type != "image/png" {
            return Err(VisualContractValidationError::UnsupportedScreenshotMimeType);
        }
        if self.sha256.as_ref().is_some_and(|digest| !valid_sha256(digest)) {
            return Err(VisualContractValidationError::InvalidScreenshotDigest);
        }
        Ok(())
    }
}

impl ParseVisualRegionsInput {
    pub fn validate(&self) -> Result<(), VisualContractValidationError> {
        if !nonempty(&self.capture_id) {
            return Err(VisualContractValidationError::EmptyCaptureId);
        }
        if self
            .options
            .min_confidence
            .is_some_and(|value| !value.is_finite() || !(0.0..=1.0).contains(&value))
        {
            return Err(VisualContractValidationError::InvalidMinimumConfidence);
        }
        if self.options.max_regions == Some(0) {
            return Err(VisualContractValidationError::InvalidMaximumRegions);
        }
        if self.options.kinds.as_ref().is_some_and(|kinds| {
            kinds.is_empty() || kinds.len() > 2 || kinds.iter().collect::<BTreeSet<_>>().len() != kinds.len()
        }) {
            return Err(VisualContractValidationError::InvalidRegionKinds);
        }
        Ok(())
    }
}

impl ParseVisualRegionsOutput {
    pub fn validate(&self) -> Result<(), VisualContractValidationError> {
        if self.schema != VISUAL_REGIONS_SCHEMA {
            return Err(VisualContractValidationError::InvalidResultSchema);
        }
        if !nonempty(&self.capture.capture_id) {
            return Err(VisualContractValidationError::EmptyCaptureId);
        }
        match &self.capture.source {
            VisualCaptureSource::Window { pid, window_id } if *pid == 0 || *window_id == 0 => {
                return Err(VisualContractValidationError::InvalidCaptureSource);
            }
            VisualCaptureSource::PrimaryDesktop { display_id } if display_id != "primary" => {
                return Err(VisualContractValidationError::InvalidCaptureSource);
            }
            _ => {}
        }
        self.capture.screenshot.validate()?;
        self.capture.action_coordinate_space.validate()?;
        if self.capture.captured_at.as_ref().is_some_and(|value| !nonempty(value)) {
            return Err(VisualContractValidationError::InvalidCaptureMetadata);
        }
        if !nonempty(&self.parser.extension_id)
            || !nonempty(&self.parser.extension_version)
            || !nonempty(&self.parser.model_id)
            || !nonempty(&self.parser.model_version)
            || self.parser.runtime.as_ref().is_some_and(|value| !nonempty(value))
            || self.parser.backend.as_ref().is_some_and(|value| !nonempty(value))
            || self
                .parser
                .model_source_revision
                .as_ref()
                .is_some_and(|value| !nonempty(value))
            || self
                .parser
                .onnx_runtime_version
                .as_ref()
                .is_some_and(|value| !nonempty(value))
            || self
                .parser
                .model_manifest_sha256
                .as_ref()
                .is_some_and(|value| !valid_sha256(value))
            || self
                .parser
                .onnx_runtime_library_sha256
                .as_ref()
                .is_some_and(|value| !valid_sha256(value))
            || self
                .parser
                .fixture_sha256
                .as_ref()
                .is_some_and(|value| !valid_sha256(value))
        {
            return Err(VisualContractValidationError::InvalidParserMetadata);
        }
        if self.request_id.as_ref().is_some_and(|value| !nonempty(value)) {
            return Err(VisualContractValidationError::InvalidRequestId);
        }
        if self.warnings.iter().any(|warning| {
            !nonempty(&warning.code)
                || !nonempty(&warning.message)
                || warning.detail.as_ref().is_some_and(|value| !nonempty(value))
        }) {
            return Err(VisualContractValidationError::InvalidWarning);
        }
        if self
            .timing
            .preprocess_ms
            .unwrap_or(0)
            .checked_add(self.timing.inference_ms.unwrap_or(0))
            .is_none_or(|value| value > self.timing.duration_ms)
        {
            return Err(VisualContractValidationError::InvalidTiming);
        }
        if self.regions.iter().any(|region| !nonempty(&region.id)) {
            return Err(VisualContractValidationError::EmptyRegionId);
        }
        let region_ids: BTreeSet<&str> = self.regions.iter().map(|region| region.id.as_str()).collect();
        if region_ids.len() != self.regions.len() {
            return Err(VisualContractValidationError::DuplicateRegionId);
        }
        for region in &self.regions {
            if region.bounds.width == 0 || region.bounds.height == 0 {
                return Err(VisualContractValidationError::InvalidRegionSize);
            }
            let right = region
                .bounds
                .x
                .checked_add(region.bounds.width)
                .ok_or(VisualContractValidationError::RegionOutsideScreenshot)?;
            let bottom = region
                .bounds
                .y
                .checked_add(region.bounds.height)
                .ok_or(VisualContractValidationError::RegionOutsideScreenshot)?;
            if right > self.capture.screenshot.width || bottom > self.capture.screenshot.height {
                return Err(VisualContractValidationError::RegionOutsideScreenshot);
            }
            if !region.confidence.is_finite() || !(0.0..=1.0).contains(&region.confidence) {
                return Err(VisualContractValidationError::InvalidRegionConfidence);
            }
            if region.text.as_ref().is_some_and(|value| !nonempty(value))
                || region.label.as_ref().is_some_and(|value| !nonempty(value))
            {
                return Err(VisualContractValidationError::InvalidRegionContent);
            }
            let content_valid = match region.kind {
                VisualRegionKind::Text => region.text.as_deref().is_some_and(nonempty),
                VisualRegionKind::Icon => region.label.as_deref().is_some_and(nonempty),
            };
            if !content_valid {
                return Err(VisualContractValidationError::InvalidRegionContent);
            }
            for reference in [&region.parent_id, &region.group_id].into_iter().flatten() {
                if reference == &region.id {
                    return Err(VisualContractValidationError::SelfRegionReference);
                }
                if !region_ids.contains(reference.as_str()) {
                    return Err(VisualContractValidationError::MissingRegionReference);
                }
            }
        }
        for region in &self.regions {
            let mut visited = BTreeSet::from([region.id.as_str()]);
            let mut parent = region.parent_id.as_deref();
            while let Some(parent_id) = parent {
                if !visited.insert(parent_id) {
                    return Err(VisualContractValidationError::CyclicParentReference);
                }
                parent = self
                    .regions
                    .iter()
                    .find(|candidate| candidate.id == parent_id)
                    .and_then(|candidate| candidate.parent_id.as_deref());
            }
        }
        Ok(())
    }
}

impl VisualParseError {
    pub fn validate(&self) -> Result<(), VisualContractValidationError> {
        if !nonempty(&self.message) || self.detail.as_ref().is_some_and(|value| !nonempty(value)) {
            return Err(VisualContractValidationError::InvalidError);
        }
        Ok(())
    }
}
