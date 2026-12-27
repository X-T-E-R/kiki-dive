// Ported from donors/cua/libs/cua-driver/rust/crates/cua-driver-core/src/capture_registry.rs
// (commit b3a4fcebd8f089a362d06e4df4e1a5db95491189)
// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded, immutable screenshot storage for later coordinate-bound actions.
//!
//! This registry deliberately does not store accessibility elements or mirror
//! the element cache. A later integration with the snapshot-owned transforms
//! from #3630 should keep the snapshot as the authority for element tokens and
//! screenshot freshness. At capture publication, compose the snapshot's
//! delivered-image-to-native transform with any native-to-action transform and
//! store that single screenshot-to-action transform here. Retire the capture
//! when the owning snapshot, session, or runtime generation is retired.
//!
//! The registry grants no screenshot or action permission. Callers must pass
//! already-authorized PNG bytes and must independently authorize every action.
//! In particular, this foundation is not wired into platform adapters, action
//! dispatch, session hooks, or permission checks. That P1 integration remains
//! required before a capture ID can authorize or drive any production action.
//! Target-specific bounds and coordinate semantics must be revalidated there.
//!
//! TTL cleanup is bounded and lazy: [`CaptureService::prune_expired`] scans at
//! most `max_captures` entries and drops expired PNG references. An eventual
//! runtime owner must call it from its maintenance/metrics path if no store or
//! lookup traffic is occurring.
//!
//! WU-2.1 extensions: same-frame derived HD crops share one parent ticket and
//! are consumed atomically together so one action spends the whole frame
//! family; passive reads, previews, and peeks never consume a ticket or extend
//! its expiry; and per-target scene revisions invalidate stale frames and any
//! derived crops before action admission.

use image::{ImageDecoder, Limits};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::Cursor;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use uuid::Uuid;

pub(crate) const DEFAULT_MAX_CAPTURE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct CaptureId {
    namespace: [u8; 16],
    sequence: u64,
}

impl fmt::Debug for CaptureId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CaptureId(")?;
        fmt::Display::fmt(self, formatter)?;
        formatter.write_str(")")
    }
}

impl fmt::Display for CaptureId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("capture_")?;
        for byte in self.namespace {
            write!(formatter, "{byte:02x}")?;
        }
        write!(formatter, "_{:016x}", self.sequence)
    }
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CaptureIdParseError {
    #[error("capture id has an invalid format")]
    InvalidFormat,
}

impl FromStr for CaptureId {
    type Err = CaptureIdParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value
            .strip_prefix("capture_")
            .ok_or(CaptureIdParseError::InvalidFormat)?;
        let (namespace, sequence) = value.split_once('_').ok_or(CaptureIdParseError::InvalidFormat)?;
        if namespace.len() != 32 || sequence.len() != 16 {
            return Err(CaptureIdParseError::InvalidFormat);
        }
        let mut namespace_bytes = [0_u8; 16];
        for (index, byte) in namespace_bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&namespace[index * 2..index * 2 + 2], 16)
                .map_err(|_| CaptureIdParseError::InvalidFormat)?;
        }
        let sequence = u64::from_str_radix(sequence, 16).map_err(|_| CaptureIdParseError::InvalidFormat)?;
        Ok(Self {
            namespace: namespace_bytes,
            sequence,
        })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ContentDigest([u8; 32]);

impl ContentDigest {
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl fmt::Debug for ContentDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("sha256:")?;
        for byte in self.0 {
            write!(formatter, "{byte:02x}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum CaptureTarget {
    Window { pid: u32, window_id: u64 },
    PrimaryDesktop,
}

impl CaptureTarget {
    fn validate(&self) -> Result<(), CaptureStoreError> {
        match self {
            Self::Window { pid, window_id } if *pid == 0 || *window_id == 0 => Err(CaptureStoreError::InvalidTarget),
            Self::Window { .. } | Self::PrimaryDesktop => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedScreenshotDimensions {
    width: u32,
    height: u32,
}

impl EncodedScreenshotDimensions {
    pub fn new(width: u32, height: u32) -> Result<Self, CaptureStoreError> {
        if width == 0 || height == 0 {
            return Err(CaptureStoreError::InvalidEncodedDimensions);
        }
        Ok(Self { width, height })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

/// Dimensions of the full-resolution native frame used by action coordinates.
///
/// These may differ from [`EncodedScreenshotDimensions`] when a screenshot is
/// downscaled. They are metadata for later integration; this inert registry
/// does not claim that the action frame matches the target's current bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NativeActionDimensions {
    width: u32,
    height: u32,
}

impl NativeActionDimensions {
    pub fn new(width: u32, height: u32) -> Result<Self, CaptureStoreError> {
        if width == 0 || height == 0 {
            return Err(CaptureStoreError::InvalidNativeActionDimensions);
        }
        Ok(Self { width, height })
    }

    pub fn width(self) -> u32 {
        self.width
    }

    pub fn height(self) -> u32 {
        self.height
    }
}

/// Continuous affine mapping from screenshot pixels to action coordinates.
///
/// For a screenshot point `(x, y)`, the action point is:
/// `((m11*x) + (m12*y) + tx, (m21*x) + (m22*y) + ty)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenshotToActionTransform {
    m11: f64,
    m12: f64,
    m21: f64,
    m22: f64,
    tx: f64,
    ty: f64,
}

impl ScreenshotToActionTransform {
    pub fn new(m11: f64, m12: f64, m21: f64, m22: f64, tx: f64, ty: f64) -> Result<Self, CaptureStoreError> {
        let values = [m11, m12, m21, m22, tx, ty];
        let determinant = m11.mul_add(m22, -(m12 * m21));
        if values.iter().any(|value| !value.is_finite())
            || !determinant.is_finite()
            || determinant.abs() <= f64::EPSILON
        {
            return Err(CaptureStoreError::InvalidTransform);
        }
        Ok(Self {
            m11,
            m12,
            m21,
            m22,
            tx,
            ty,
        })
    }

    pub fn identity() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            tx: 0.0,
            ty: 0.0,
        }
    }

    pub fn apply(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.m11.mul_add(x, self.m12.mul_add(y, self.tx)),
            self.m21.mul_add(x, self.m22.mul_add(y, self.ty)),
        )
    }

    pub fn coefficients(self) -> [f64; 6] {
        [self.m11, self.m12, self.m21, self.m22, self.tx, self.ty]
    }

    /// Exact inverse mapping from action coordinates back to screenshot
    /// pixels, used for bidirectional transform validation.
    pub fn inverse(self) -> Result<Self, CaptureStoreError> {
        let determinant = self.m11.mul_add(self.m22, -(self.m12 * self.m21));
        if !determinant.is_finite() || determinant.abs() <= f64::EPSILON {
            return Err(CaptureStoreError::InvalidTransform);
        }
        let inverse_determinant = 1.0 / determinant;
        let m11 = self.m22 * inverse_determinant;
        let m12 = -self.m12 * inverse_determinant;
        let m21 = -self.m21 * inverse_determinant;
        let m22 = self.m11 * inverse_determinant;
        let tx = -m11.mul_add(self.tx, m12 * self.ty);
        let ty = -m21.mul_add(self.tx, m22 * self.ty);
        Self::new(m11, m12, m21, m22, tx, ty)
    }

    fn validate_extent(self, dimensions: EncodedScreenshotDimensions) -> Result<(), CaptureStoreError> {
        let max_x = f64::from(dimensions.width.saturating_sub(1));
        let max_y = f64::from(dimensions.height.saturating_sub(1));
        for (x, y) in [(0.0, 0.0), (max_x, 0.0), (0.0, max_y), (max_x, max_y)] {
            let (action_x, action_y) = self.apply(x, y);
            if !action_x.is_finite() || !action_y.is_finite() {
                return Err(CaptureStoreError::InvalidTransformExtent);
            }
        }
        Ok(())
    }

    /// Compose two mappings, applying `self` first and `next` second.
    pub fn then(self, next: Self) -> Result<Self, CaptureStoreError> {
        Self::new(
            next.m11.mul_add(self.m11, next.m12 * self.m21),
            next.m11.mul_add(self.m12, next.m12 * self.m22),
            next.m21.mul_add(self.m11, next.m22 * self.m21),
            next.m21.mul_add(self.m12, next.m22 * self.m22),
            next.m11.mul_add(self.tx, next.m12.mul_add(self.ty, next.tx)),
            next.m21.mul_add(self.tx, next.m22.mul_add(self.ty, next.ty)),
        )
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
pub struct CaptureBinding {
    runtime_generation: u64,
    session_id: Arc<str>,
    session_generation: u64,
}

impl fmt::Debug for CaptureBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CaptureBinding")
            .field("runtime_generation", &self.runtime_generation)
            .field("session_id", &"[redacted]")
            .field("session_generation", &self.session_generation)
            .finish()
    }
}

impl CaptureBinding {
    pub fn new(
        runtime_generation: u64,
        session_id: impl Into<Arc<str>>,
        session_generation: u64,
    ) -> Result<Self, CaptureStoreError> {
        let session_id = session_id.into();
        if runtime_generation == 0 || session_generation == 0 || session_id.trim().is_empty() {
            return Err(CaptureStoreError::InvalidBinding);
        }
        Ok(Self {
            runtime_generation,
            session_id,
            session_generation,
        })
    }

    pub fn runtime_generation(&self) -> u64 {
        self.runtime_generation
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }
}

pub trait MonotonicClock: Send + Sync + 'static {
    fn now(&self) -> Duration;
}

#[derive(Debug)]
pub struct SystemMonotonicClock {
    origin: Instant,
}

impl SystemMonotonicClock {
    pub fn new() -> Self {
        Self { origin: Instant::now() }
    }
}

impl Default for SystemMonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock for SystemMonotonicClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureRegistryConfig {
    pub max_captures: usize,
    pub max_total_bytes: usize,
    pub max_encoded_width: u32,
    pub max_encoded_height: u32,
    pub max_decoded_bytes: u64,
    pub ttl: Duration,
}

impl CaptureRegistryConfig {
    fn validate(self) -> Result<Self, CaptureStoreError> {
        if self.max_captures == 0
            || self.max_total_bytes == 0
            || self.max_encoded_width == 0
            || self.max_encoded_height == 0
            || self.max_decoded_bytes == 0
            || self.ttl.is_zero()
        {
            return Err(CaptureStoreError::InvalidConfig);
        }
        Ok(self)
    }
}

impl Default for CaptureRegistryConfig {
    fn default() -> Self {
        Self {
            max_captures: 32,
            max_total_bytes: DEFAULT_MAX_CAPTURE_BYTES,
            max_encoded_width: 16_384,
            max_encoded_height: 16_384,
            max_decoded_bytes: 512 * 1024 * 1024,
            ttl: Duration::from_secs(60),
        }
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum CaptureStoreError {
    #[error("capture registry limits and ttl must be non-zero")]
    InvalidConfig,
    #[error("capture binding is invalid")]
    InvalidBinding,
    #[error("capture target is invalid")]
    InvalidTarget,
    #[error("encoded screenshot dimensions are invalid or do not match the PNG")]
    InvalidEncodedDimensions,
    #[error("native action dimensions are invalid")]
    InvalidNativeActionDimensions,
    #[error("screenshot-to-action transform is invalid")]
    InvalidTransform,
    #[error("screenshot-to-action transform is not finite across the encoded image extent")]
    InvalidTransformExtent,
    #[error("capture bytes are not a valid PNG")]
    InvalidPng,
    #[error("PNG dimensions or decoded allocation exceed registry limits")]
    PngDecodeLimitExceeded,
    #[error("capture exceeds the registry byte limit")]
    CaptureTooLarge,
    #[error("capture id space is exhausted")]
    IdExhausted,
    #[error("capture expiry cannot be represented")]
    ExpiryOverflow,
    #[error("parent capture is no longer available for a derived crop")]
    ParentCaptureUnavailable,
    #[error("derived crop binding, target, action frame, or scene revision does not match its parent capture")]
    ParentCaptureMismatch,
}

#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub enum CaptureLookupError {
    #[error("capture id is unknown")]
    Unknown,
    #[error("capture has expired")]
    Expired,
    #[error("capture has already been consumed; observe again before acting")]
    Consumed,
    #[error("capture belongs to another runtime or session generation")]
    GenerationMismatch,
    #[error("capture belongs to another target")]
    TargetMismatch,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PruneOutcome {
    pub captures_removed: usize,
    pub encoded_bytes_released: usize,
}

struct CaptureRegistration {
    png_bytes: Vec<u8>,
    target: CaptureTarget,
    encoded_dimensions: EncodedScreenshotDimensions,
    native_action_dimensions: NativeActionDimensions,
    screenshot_to_action: ScreenshotToActionTransform,
    binding: CaptureBinding,
    scene_revision: u64,
}

pub struct CapturePublication {
    pub png_bytes: Vec<u8>,
    pub target: CaptureTarget,
    pub encoded_dimensions: EncodedScreenshotDimensions,
    pub native_action_dimensions: NativeActionDimensions,
    pub screenshot_to_action: ScreenshotToActionTransform,
    pub session_id: Arc<str>,
    pub session_generation: u64,
    /// Scene or window revision observed when this capture was taken.
    pub scene_revision: u64,
    /// When set, the publication is admitted as a derived crop of that parent
    /// capture with the same checks as [`CaptureService::publish_derived_crop`].
    pub parent_capture_id: Option<CaptureId>,
}

/// Explicit description of a local high-definition `zoom` crop derived from an
/// existing capture.
///
/// A derived crop must match its parent's session binding, target, native
/// action frame, and scene revision. It inherits the parent's remaining TTL and
/// shares the parent's one-shot consumption ticket, so consuming any family
/// member spends the parent and every sibling crop together.
pub struct DerivedCapturePublication {
    pub parent_capture_id: CaptureId,
    pub png_bytes: Vec<u8>,
    pub target: CaptureTarget,
    pub encoded_dimensions: EncodedScreenshotDimensions,
    pub native_action_dimensions: NativeActionDimensions,
    pub screenshot_to_action: ScreenshotToActionTransform,
    pub session_id: Arc<str>,
    pub session_generation: u64,
    pub scene_revision: u64,
}

pub struct CaptureActionRequest {
    pub capture_id: CaptureId,
    pub binding: CaptureBinding,
    /// Target identity observed immediately before native dispatch.
    pub target: CaptureTarget,
    /// Native action frame observed immediately before native dispatch.
    pub current_native_action_dimensions: NativeActionDimensions,
    pub screenshot_x: f64,
    pub screenshot_y: f64,
    /// Live scene or window revision observed immediately before dispatch.
    pub current_scene_revision: u64,
}

#[derive(Debug)]
pub struct CaptureActionAdmission {
    pub capture_id: CaptureId,
    pub target: CaptureTarget,
    pub action_x: f64,
    pub action_y: f64,
    pub native_action_dimensions: NativeActionDimensions,
    pub digest: ContentDigest,
}

/// Passive metadata view of a live capture ticket. Reading it never consumes
/// the ticket, extends its expiry, or advances/rolls back scene revisions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturePeekInfo {
    pub capture_id: CaptureId,
    pub parent_ticket_id: CaptureId,
    pub parent_capture_id: Option<CaptureId>,
    pub target: CaptureTarget,
    pub encoded_dimensions: EncodedScreenshotDimensions,
    pub native_action_dimensions: NativeActionDimensions,
    pub scene_revision: u64,
    pub digest: ContentDigest,
    pub created_at: Duration,
    pub expires_at: Duration,
    pub family_members: usize,
}

#[derive(Clone, Copy, Debug, Error, PartialEq)]
pub enum CaptureActionError {
    #[error(transparent)]
    Lookup(#[from] CaptureLookupError),
    #[error("screenshot point must be finite and within the encoded capture")]
    InvalidScreenshotPoint,
    #[error("mapped action point is not finite")]
    InvalidMappedPoint,
    #[error("capture native action frame no longer matches the live target")]
    NativeActionFrameMismatch,
    #[error(
        "capture scene revision {capture_revision} no longer matches live revision {current_revision}; observe again before acting"
    )]
    SceneRevisionMismatch {
        capture_revision: u64,
        current_revision: u64,
    },
}

/// Wire code for a capture ID that does not parse.
pub const CAPTURE_ID_INVALID_CODE: &str = "capture_id_invalid";

/// Wire code for a capture-bound action refusal with no more specific cause.
pub const CAPTURE_ACTION_REFUSED_CODE: &str = "capture_action_refused";

impl CaptureIdParseError {
    /// Stable structured `code` reported by every platform adapter.
    pub const fn wire_code(&self) -> &'static str {
        CAPTURE_ID_INVALID_CODE
    }
}

impl CaptureLookupError {
    /// Stable structured `code` reported by every platform adapter.
    pub const fn wire_code(&self) -> &'static str {
        match self {
            Self::Unknown => "capture_not_found",
            Self::Expired => "capture_expired",
            Self::Consumed => "capture_consumed",
            Self::GenerationMismatch => "capture_generation_mismatch",
            Self::TargetMismatch => "capture_target_mismatch",
        }
    }
}

/// Recovery hint for a capture the caller's session cannot see. Captures
/// belong to the session that took them, an unnamed one-shot CLI call's
/// session ends with that call, and an admitted action spends its capture.
pub const CAPTURE_SESSION_HINT: &str = "Captures belong to the session that took them, and an unnamed one-shot CLI call's \
     session ends with that call, so pass the same \"session\" label to the capture read and \
     to this call. If both already share a label, take a fresh capture in that session.";

impl CaptureLookupError {
    /// Session recovery hint for misses a missing or mismatched `session`
    /// label explains; `None` when the session cannot be the cause.
    pub const fn session_hint(&self) -> Option<&'static str> {
        match self {
            Self::Unknown | Self::GenerationMismatch => Some(CAPTURE_SESSION_HINT),
            Self::Expired | Self::Consumed | Self::TargetMismatch => None,
        }
    }
}

impl CaptureActionError {
    /// Session recovery hint, when the refusal is a session-explained miss.
    pub const fn session_hint(&self) -> Option<&'static str> {
        match self {
            Self::Lookup(lookup) => lookup.session_hint(),
            _ => None,
        }
    }

    /// Stable structured `code` reported by every platform adapter when
    /// capture-bound action admission refuses. Adapters must not remap it.
    pub const fn wire_code(&self) -> &'static str {
        match self {
            Self::Lookup(lookup) => lookup.wire_code(),
            Self::InvalidScreenshotPoint | Self::InvalidMappedPoint => "capture_coordinate_invalid",
            Self::NativeActionFrameMismatch => "capture_frame_mismatch",
            Self::SceneRevisionMismatch { .. } => "capture_scene_revision_mismatch",
        }
    }
}

/// Maps an adapter's admission failure to its shared wire code. Parse and
/// admission errors keep their core code; any other failure is a generic
/// capture-bound action refusal.
pub fn admission_error_code(error: &(dyn std::error::Error + 'static)) -> &'static str {
    if let Some(parse) = error.downcast_ref::<CaptureIdParseError>() {
        return parse.wire_code();
    }
    error
        .downcast_ref::<CaptureActionError>()
        .map_or(CAPTURE_ACTION_REFUSED_CODE, CaptureActionError::wire_code)
}

/// Session recovery hint for an adapter's admission failure, if any.
pub fn admission_session_hint(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    error
        .downcast_ref::<CaptureActionError>()
        .and_then(CaptureActionError::session_hint)
}

#[derive(Clone)]
struct StoredCapture {
    id: CaptureId,
    parent_ticket_id: CaptureId,
    parent_capture_id: Option<CaptureId>,
    scene_revision: u64,
    png_bytes: Arc<[u8]>,
    digest: ContentDigest,
    target: CaptureTarget,
    encoded_dimensions: EncodedScreenshotDimensions,
    native_action_dimensions: NativeActionDimensions,
    screenshot_to_action: ScreenshotToActionTransform,
    binding: CaptureBinding,
    created_at: Duration,
    expires_at: Duration,
}

impl fmt::Debug for StoredCapture {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StoredCapture")
            .field("id", &self.id)
            .field("parent_ticket_id", &self.parent_ticket_id)
            .field("parent_capture_id", &self.parent_capture_id)
            .field("scene_revision", &self.scene_revision)
            .field("byte_len", &self.png_bytes.len())
            .field("digest", &self.digest)
            .field("target", &self.target)
            .field("encoded_dimensions", &self.encoded_dimensions)
            .field("native_action_dimensions", &self.native_action_dimensions)
            .field("screenshot_to_action", &self.screenshot_to_action)
            .field("binding", &self.binding)
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct PerceptionCapture(StoredCapture);

impl PerceptionCapture {
    pub fn id(&self) -> CaptureId {
        self.0.id
    }

    pub fn parent_ticket_id(&self) -> CaptureId {
        self.0.parent_ticket_id
    }

    pub fn parent_capture_id(&self) -> Option<CaptureId> {
        self.0.parent_capture_id
    }

    pub fn scene_revision(&self) -> u64 {
        self.0.scene_revision
    }

    pub fn png_bytes(&self) -> Arc<[u8]> {
        Arc::clone(&self.0.png_bytes)
    }

    pub fn digest(&self) -> ContentDigest {
        self.0.digest
    }

    pub fn target(&self) -> &CaptureTarget {
        &self.0.target
    }

    pub fn encoded_dimensions(&self) -> EncodedScreenshotDimensions {
        self.0.encoded_dimensions
    }

    pub fn native_action_dimensions(&self) -> NativeActionDimensions {
        self.0.native_action_dimensions
    }

    pub fn screenshot_to_action(&self) -> ScreenshotToActionTransform {
        self.0.screenshot_to_action
    }

    pub fn created_at(&self) -> Duration {
        self.0.created_at
    }

    pub fn expires_at(&self) -> Duration {
        self.0.expires_at
    }
}

struct RegistryInner {
    captures: HashMap<CaptureId, StoredCapture>,
    insertion_order: VecDeque<CaptureId>,
    expired_ids: HashSet<CaptureId>,
    expired_order: VecDeque<CaptureId>,
    consumed_ids: HashSet<CaptureId>,
    consumed_order: VecDeque<CaptureId>,
    total_bytes: usize,
    next_sequence: u64,
}

struct CaptureRegistry {
    config: CaptureRegistryConfig,
    clock: Arc<dyn MonotonicClock>,
    namespace: [u8; 16],
    inner: Mutex<RegistryInner>,
}

impl CaptureRegistry {
    fn with_clock(config: CaptureRegistryConfig, clock: Arc<dyn MonotonicClock>) -> Result<Self, CaptureStoreError> {
        let config = config.validate()?;
        Ok(Self::new_validated(config, clock))
    }

    fn new_validated(config: CaptureRegistryConfig, clock: Arc<dyn MonotonicClock>) -> Self {
        Self {
            config,
            clock,
            namespace: *Uuid::new_v4().as_bytes(),
            inner: Mutex::new(RegistryInner {
                captures: HashMap::new(),
                insertion_order: VecDeque::new(),
                expired_ids: HashSet::new(),
                expired_order: VecDeque::new(),
                consumed_ids: HashSet::new(),
                consumed_order: VecDeque::new(),
                total_bytes: 0,
                next_sequence: 0,
            }),
        }
    }

    fn validate_payload(
        &self,
        png_bytes: Vec<u8>,
        encoded_dimensions: EncodedScreenshotDimensions,
        screenshot_to_action: ScreenshotToActionTransform,
    ) -> Result<(Arc<[u8]>, ContentDigest, usize), CaptureStoreError> {
        if png_bytes.len() > self.config.max_total_bytes {
            return Err(CaptureStoreError::CaptureTooLarge);
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(self.config.max_encoded_width);
        limits.max_image_height = Some(self.config.max_encoded_height);
        limits.max_alloc = Some(self.config.max_decoded_bytes);
        let decoder = image::codecs::png::PngDecoder::with_limits(Cursor::new(&png_bytes), limits)
            .map_err(map_png_admission_error)?;
        let decoded_dimensions = decoder.dimensions();
        if decoded_dimensions != (encoded_dimensions.width, encoded_dimensions.height) {
            return Err(CaptureStoreError::InvalidEncodedDimensions);
        }
        if decoder.total_bytes() > self.config.max_decoded_bytes {
            return Err(CaptureStoreError::PngDecodeLimitExceeded);
        }
        screenshot_to_action.validate_extent(encoded_dimensions)?;
        image::DynamicImage::from_decoder(decoder).map_err(map_png_admission_error)?;
        let png_bytes: Arc<[u8]> = png_bytes.into();
        let byte_len = png_bytes.len();
        let digest = ContentDigest(Sha256::digest(&png_bytes).into());
        Ok((png_bytes, digest, byte_len))
    }

    fn store(&self, registration: CaptureRegistration) -> Result<CaptureId, CaptureStoreError> {
        registration.target.validate()?;
        let (png_bytes, digest, byte_len) = self.validate_payload(
            registration.png_bytes,
            registration.encoded_dimensions,
            registration.screenshot_to_action,
        )?;
        let created_at = self.clock.now();
        let expires_at = created_at
            .checked_add(self.config.ttl)
            .ok_or(CaptureStoreError::ExpiryOverflow)?;

        let mut inner = self.lock_inner();
        self.prune_expired_locked(&mut inner, created_at);
        if inner.next_sequence == u64::MAX {
            return Err(CaptureStoreError::IdExhausted);
        }
        while inner.captures.len() >= self.config.max_captures
            || inner.total_bytes.saturating_add(byte_len) > self.config.max_total_bytes
        {
            self.evict_oldest(&mut inner);
        }
        let sequence = inner.next_sequence;
        inner.next_sequence += 1;
        let id = CaptureId {
            namespace: self.namespace,
            sequence,
        };
        let capture = StoredCapture {
            id,
            parent_ticket_id: id,
            parent_capture_id: None,
            scene_revision: registration.scene_revision,
            png_bytes,
            digest,
            target: registration.target,
            encoded_dimensions: registration.encoded_dimensions,
            native_action_dimensions: registration.native_action_dimensions,
            screenshot_to_action: registration.screenshot_to_action,
            binding: registration.binding,
            created_at,
            expires_at,
        };
        inner.total_bytes += byte_len;
        inner.insertion_order.push_back(id);
        inner.captures.insert(id, capture);
        Ok(id)
    }

    fn store_derived(
        &self,
        registration: CaptureRegistration,
        parent_capture_id: CaptureId,
        latest_scene_revision: &HashMap<CaptureTarget, u64>,
    ) -> Result<CaptureId, CaptureStoreError> {
        registration.target.validate()?;
        let (png_bytes, digest, byte_len) = self.validate_payload(
            registration.png_bytes,
            registration.encoded_dimensions,
            registration.screenshot_to_action,
        )?;
        let created_at = self.clock.now();
        let mut inner = self.lock_inner();
        self.prune_expired_locked(&mut inner, created_at);
        let Some(parent) = inner.captures.get(&parent_capture_id) else {
            return Err(CaptureStoreError::ParentCaptureUnavailable);
        };
        if parent.binding != registration.binding
            || parent.target != registration.target
            || parent.native_action_dimensions != registration.native_action_dimensions
            || parent.scene_revision != registration.scene_revision
            || latest_scene_revision.get(&registration.target).copied().unwrap_or(0) > parent.scene_revision
        {
            return Err(CaptureStoreError::ParentCaptureMismatch);
        }
        let parent_ticket_id = parent.parent_ticket_id;
        let parent_expires_at = parent.expires_at;
        let own_expires_at = created_at
            .checked_add(self.config.ttl)
            .ok_or(CaptureStoreError::ExpiryOverflow)?;
        let expires_at = own_expires_at.min(parent_expires_at);
        if expires_at <= created_at {
            return Err(CaptureStoreError::ParentCaptureUnavailable);
        }
        if inner.next_sequence == u64::MAX {
            return Err(CaptureStoreError::IdExhausted);
        }
        while inner.captures.len() >= self.config.max_captures
            || inner.total_bytes.saturating_add(byte_len) > self.config.max_total_bytes
        {
            let victim = inner.insertion_order.iter().copied().find(|id| {
                inner
                    .captures
                    .get(id)
                    .is_some_and(|capture| capture.parent_ticket_id != parent_ticket_id)
            });
            if let Some(victim_id) = victim {
                if let Some(ticket_id) = inner.captures.get(&victim_id).map(|capture| capture.parent_ticket_id) {
                    self.remove_family(&mut inner, ticket_id);
                } else {
                    self.remove_capture(&mut inner, victim_id);
                }
                continue;
            }
            let sibling = inner.insertion_order.iter().copied().find(|id| {
                *id != parent_capture_id
                    && inner
                        .captures
                        .get(id)
                        .is_some_and(|capture| capture.parent_ticket_id == parent_ticket_id)
            });
            if let Some(sibling_id) = sibling {
                self.remove_capture(&mut inner, sibling_id);
                continue;
            }
            return Err(CaptureStoreError::ParentCaptureUnavailable);
        }
        let sequence = inner.next_sequence;
        inner.next_sequence += 1;
        let id = CaptureId {
            namespace: self.namespace,
            sequence,
        };
        let capture = StoredCapture {
            id,
            parent_ticket_id,
            parent_capture_id: Some(parent_capture_id),
            scene_revision: registration.scene_revision,
            png_bytes,
            digest,
            target: registration.target,
            encoded_dimensions: registration.encoded_dimensions,
            native_action_dimensions: registration.native_action_dimensions,
            screenshot_to_action: registration.screenshot_to_action,
            binding: registration.binding,
            created_at,
            expires_at,
        };
        inner.total_bytes += byte_len;
        inner.insertion_order.push_back(id);
        inner.captures.insert(id, capture);
        Ok(id)
    }

    /// Read immutable screenshot material without making it action-capable.
    fn read_for_perception(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<PerceptionCapture, CaptureLookupError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.resolve_locked(&mut inner, id, binding, now)
            .map(|capture| PerceptionCapture(capture.clone()))
    }

    /// Passive ticket-state peek: same lookup and expiry refusal as a read,
    /// without consuming the ticket or touching its expiry.
    fn peek(&self, id: CaptureId, binding: &CaptureBinding) -> Result<CapturePeekInfo, CaptureLookupError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        let capture = self.resolve_locked(&mut inner, id, binding, now)?;
        let mut info = CapturePeekInfo {
            capture_id: capture.id,
            parent_ticket_id: capture.parent_ticket_id,
            parent_capture_id: capture.parent_capture_id,
            target: capture.target.clone(),
            encoded_dimensions: capture.encoded_dimensions,
            native_action_dimensions: capture.native_action_dimensions,
            scene_revision: capture.scene_revision,
            digest: capture.digest,
            created_at: capture.created_at,
            expires_at: capture.expires_at,
            family_members: 0,
        };
        let ticket_id = info.parent_ticket_id;
        info.family_members = inner
            .captures
            .values()
            .filter(|candidate| candidate.parent_ticket_id == ticket_id)
            .count();
        Ok(info)
    }

    fn admit_action(
        &self,
        request: CaptureActionRequest,
        latest_scene_revision: &HashMap<CaptureTarget, u64>,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.admit_action_with(request, true, latest_scene_revision)
    }

    /// Admission without spending the capture: the same checks and mapping,
    /// but the capture stays usable if the action is then refused.
    fn preview_action(
        &self,
        request: CaptureActionRequest,
        latest_scene_revision: &HashMap<CaptureTarget, u64>,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        self.admit_action_with(request, false, latest_scene_revision)
    }

    fn admit_action_with(
        &self,
        request: CaptureActionRequest,
        consume: bool,
        latest_scene_revision: &HashMap<CaptureTarget, u64>,
    ) -> Result<CaptureActionAdmission, CaptureActionError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        let capture = self.resolve_locked(&mut inner, request.capture_id, &request.binding, now)?;
        if capture.target != request.target {
            return Err(CaptureLookupError::TargetMismatch.into());
        }
        let latest = latest_scene_revision.get(&capture.target).copied().unwrap_or(0);
        if capture.scene_revision != request.current_scene_revision || capture.scene_revision < latest {
            return Err(CaptureActionError::SceneRevisionMismatch {
                capture_revision: capture.scene_revision,
                current_revision: request.current_scene_revision.max(latest),
            });
        }
        if capture.native_action_dimensions != request.current_native_action_dimensions {
            return Err(CaptureActionError::NativeActionFrameMismatch);
        }
        let max_x = f64::from(capture.encoded_dimensions.width);
        let max_y = f64::from(capture.encoded_dimensions.height);
        if !request.screenshot_x.is_finite()
            || !request.screenshot_y.is_finite()
            || request.screenshot_x < 0.0
            || request.screenshot_y < 0.0
            || request.screenshot_x >= max_x
            || request.screenshot_y >= max_y
        {
            return Err(CaptureActionError::InvalidScreenshotPoint);
        }
        let (action_x, action_y) = capture
            .screenshot_to_action
            .apply(request.screenshot_x, request.screenshot_y);
        if !action_x.is_finite() || !action_y.is_finite() {
            return Err(CaptureActionError::InvalidMappedPoint);
        }
        let ticket_id = capture.parent_ticket_id;
        let member_id = capture.id;
        let admission = CaptureActionAdmission {
            capture_id: capture.id,
            target: capture.target.clone(),
            action_x,
            action_y,
            native_action_dimensions: capture.native_action_dimensions,
            digest: capture.digest,
        };
        if consume {
            self.consume_family(&mut inner, ticket_id, member_id);
        }
        Ok(admission)
    }

    fn retire(&self, id: CaptureId, binding: &CaptureBinding) -> Result<(), CaptureLookupError> {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.resolve_locked(&mut inner, id, binding, now)?;
        let family_root = inner
            .captures
            .get(&id)
            .filter(|capture| capture.parent_capture_id.is_none())
            .map(|capture| capture.parent_ticket_id);
        if let Some(ticket_id) = family_root {
            self.remove_family(&mut inner, ticket_id);
        } else {
            self.remove_capture(&mut inner, id);
        }
        Ok(())
    }

    /// The one lookup every read, admission, peek, and retirement shares.
    /// Refusal order: an expired entry (tombstoned on first sight) reports
    /// `Expired`; a missing entry reports `Consumed` from its tombstone,
    /// `Expired` from its expiry tombstone, else `Unknown`; then a foreign
    /// binding reports `GenerationMismatch`.
    fn resolve_locked<'a>(
        &self,
        inner: &'a mut RegistryInner,
        id: CaptureId,
        binding: &CaptureBinding,
        now: Duration,
    ) -> Result<&'a StoredCapture, CaptureLookupError> {
        if inner.captures.get(&id).is_some_and(|capture| capture.expires_at <= now) {
            self.remove_capture(inner, id);
            self.remember_expired(inner, id);
            return Err(CaptureLookupError::Expired);
        }
        let Some(capture) = inner.captures.get(&id) else {
            if inner.consumed_ids.contains(&id) {
                return Err(CaptureLookupError::Consumed);
            }
            return Err(if inner.expired_ids.contains(&id) {
                CaptureLookupError::Expired
            } else {
                CaptureLookupError::Unknown
            });
        };
        if capture.binding != *binding {
            return Err(CaptureLookupError::GenerationMismatch);
        }
        Ok(capture)
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn retire_session(&self, binding: &CaptureBinding) -> usize {
        self.retire_matching(|capture| capture.binding == *binding)
    }

    fn retire_runtime(&self, runtime_generation: u64) -> usize {
        self.retire_matching(|capture| capture.binding.runtime_generation == runtime_generation)
    }

    /// Drop all registry-owned references whose TTL has elapsed.
    ///
    /// Work is bounded by `max_captures`. The returned byte count is the sum of
    /// encoded PNG lengths removed from the registry; independently cloned
    /// perception results may keep their own immutable references alive.
    fn prune_expired(&self) -> PruneOutcome {
        let now = self.clock.now();
        let mut inner = self.lock_inner();
        self.prune_expired_locked(&mut inner, now)
    }

    fn retire_matching(&self, matches: impl Fn(&StoredCapture) -> bool) -> usize {
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let ids = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| inner.captures.get(id).is_some_and(&matches))
            .collect::<Vec<_>>();
        for id in &ids {
            self.remove_capture(&mut inner, *id);
        }
        ids.len()
    }

    fn prune_expired_locked(&self, inner: &mut RegistryInner, now: Duration) -> PruneOutcome {
        let expired = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| inner.captures.get(id).is_some_and(|capture| capture.expires_at <= now))
            .collect::<Vec<_>>();
        let mut outcome = PruneOutcome::default();
        for id in expired {
            outcome.encoded_bytes_released += self.remove_capture(inner, id);
            outcome.captures_removed += 1;
            self.remember_expired(inner, id);
        }
        outcome
    }

    fn evict_oldest(&self, inner: &mut RegistryInner) {
        if let Some(id) = inner.insertion_order.front().copied() {
            let ticket_id = inner
                .captures
                .get(&id)
                .map(|capture| capture.parent_ticket_id)
                .unwrap_or(id);
            if self.remove_family(inner, ticket_id) == 0 {
                self.remove_capture(inner, id);
            }
        }
    }

    fn remove_family(&self, inner: &mut RegistryInner, ticket_id: CaptureId) -> usize {
        let members = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| {
                inner
                    .captures
                    .get(id)
                    .is_some_and(|capture| capture.parent_ticket_id == ticket_id)
            })
            .collect::<Vec<_>>();
        let mut removed = 0;
        for id in members {
            removed += self.remove_capture(inner, id);
        }
        removed
    }

    fn consume_family(&self, inner: &mut RegistryInner, ticket_id: CaptureId, consumed_member_id: CaptureId) {
        let members = inner
            .insertion_order
            .iter()
            .copied()
            .filter(|id| {
                inner
                    .captures
                    .get(id)
                    .is_some_and(|capture| capture.parent_ticket_id == ticket_id)
            })
            .collect::<Vec<_>>();
        for id in members {
            self.remove_capture(inner, id);
            self.remember_consumed(inner, id);
        }
        self.remember_consumed(inner, consumed_member_id);
        self.remember_consumed(inner, ticket_id);
    }

    fn remove_capture(&self, inner: &mut RegistryInner, id: CaptureId) -> usize {
        let mut removed_bytes = 0;
        if let Some(capture) = inner.captures.remove(&id) {
            removed_bytes = capture.png_bytes.len();
            inner.total_bytes = inner.total_bytes.saturating_sub(removed_bytes);
        }
        if let Some(index) = inner.insertion_order.iter().position(|candidate| *candidate == id) {
            inner.insertion_order.remove(index);
        }
        removed_bytes
    }

    fn remember_expired(&self, inner: &mut RegistryInner, id: CaptureId) {
        if inner.expired_ids.insert(id) {
            inner.expired_order.push_back(id);
        }
        while inner.expired_order.len() > self.config.max_captures {
            if let Some(oldest) = inner.expired_order.pop_front() {
                inner.expired_ids.remove(&oldest);
            }
        }
    }

    fn remember_consumed(&self, inner: &mut RegistryInner, id: CaptureId) {
        if inner.consumed_ids.insert(id) {
            inner.consumed_order.push_back(id);
        }
        while inner.consumed_order.len() > self.config.max_captures {
            if let Some(oldest) = inner.consumed_order.pop_front() {
                inner.consumed_ids.remove(&oldest);
            }
        }
    }
}

static NEXT_RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_runtime_generation() -> Result<u64, CaptureStoreError> {
    let mut current = NEXT_RUNTIME_GENERATION.load(Ordering::Relaxed);
    loop {
        if current == 0 || current == u64::MAX {
            return Err(CaptureStoreError::IdExhausted);
        }
        match NEXT_RUNTIME_GENERATION.compare_exchange_weak(current, current + 1, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return Ok(current),
            Err(observed) => current = observed,
        }
    }
}

/// Runtime-owned facade for immutable capture publication, perception reads,
/// and one-shot action admission.
pub struct CaptureService {
    runtime_generation: u64,
    registry: CaptureRegistry,
    session_generations: Mutex<HashMap<Arc<str>, u64>>,
    latest_scene_revision: Mutex<HashMap<CaptureTarget, u64>>,
}

impl CaptureService {
    pub fn new(config: CaptureRegistryConfig) -> Result<Self, CaptureStoreError> {
        Self::with_clock(config, Arc::new(SystemMonotonicClock::new()))
    }

    pub fn with_clock(
        config: CaptureRegistryConfig,
        clock: Arc<dyn MonotonicClock>,
    ) -> Result<Self, CaptureStoreError> {
        let runtime_generation = next_runtime_generation()?;
        Ok(Self {
            runtime_generation,
            registry: CaptureRegistry::with_clock(config, clock)?,
            session_generations: Mutex::new(HashMap::new()),
            latest_scene_revision: Mutex::new(HashMap::new()),
        })
    }

    pub fn runtime_generation(&self) -> u64 {
        self.runtime_generation
    }

    pub fn binding(
        &self,
        session_id: impl Into<Arc<str>>,
        session_generation: u64,
    ) -> Result<CaptureBinding, CaptureStoreError> {
        CaptureBinding::new(self.runtime_generation, session_id, session_generation)
    }

    /// Return the current private generation for a runtime-scoped session.
    pub fn current_binding(&self, session_id: impl Into<Arc<str>>) -> Result<CaptureBinding, CaptureStoreError> {
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            return Err(CaptureStoreError::InvalidBinding);
        }
        let generation = *self
            .session_generations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(Arc::clone(&session_id))
            .or_insert(1);
        self.binding(session_id, generation)
    }

    /// Resolve trusted runtime arguments after the dispatch boundary has
    /// replaced the public session label with `_session_id`.
    pub fn binding_from_args(&self, args: &serde_json::Value) -> Result<CaptureBinding, CaptureStoreError> {
        let session_id = args
            .get("_session_id")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or(CaptureStoreError::InvalidBinding)?;
        self.current_binding(Arc::<str>::from(session_id))
    }

    pub fn publish(&self, publication: CapturePublication) -> Result<CaptureId, CaptureStoreError> {
        if let Some(parent_capture_id) = publication.parent_capture_id {
            return self.publish_derived_crop(DerivedCapturePublication {
                parent_capture_id,
                png_bytes: publication.png_bytes,
                target: publication.target,
                encoded_dimensions: publication.encoded_dimensions,
                native_action_dimensions: publication.native_action_dimensions,
                screenshot_to_action: publication.screenshot_to_action,
                session_id: publication.session_id,
                session_generation: publication.session_generation,
                scene_revision: publication.scene_revision,
            });
        }
        let binding = self.binding(publication.session_id, publication.session_generation)?;
        let target = publication.target.clone();
        let scene_revision = publication.scene_revision;
        let mut latest = self
            .latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = self.registry.store(CaptureRegistration {
            png_bytes: publication.png_bytes,
            target: publication.target,
            encoded_dimensions: publication.encoded_dimensions,
            native_action_dimensions: publication.native_action_dimensions,
            screenshot_to_action: publication.screenshot_to_action,
            binding,
            scene_revision,
        })?;
        let entry = latest.entry(target).or_insert(0);
        if scene_revision > *entry {
            *entry = scene_revision;
        }
        Ok(id)
    }

    /// Publish a local high-definition `zoom` crop derived from an existing
    /// parent capture in the same frame family.
    ///
    /// The parent must still be live and must match the derived crop's
    /// binding, target, native action frame, and scene revision. The crop
    /// inherits the parent's remaining TTL and shares its one-shot ticket.
    pub fn publish_derived_crop(&self, derived: DerivedCapturePublication) -> Result<CaptureId, CaptureStoreError> {
        let binding = self.binding(derived.session_id, derived.session_generation)?;
        let target = derived.target.clone();
        let scene_revision = derived.scene_revision;
        let mut latest = self
            .latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = self.registry.store_derived(
            CaptureRegistration {
                png_bytes: derived.png_bytes,
                target: derived.target,
                encoded_dimensions: derived.encoded_dimensions,
                native_action_dimensions: derived.native_action_dimensions,
                screenshot_to_action: derived.screenshot_to_action,
                binding,
                scene_revision,
            },
            derived.parent_capture_id,
            &latest,
        )?;
        let entry = latest.entry(target).or_insert(0);
        if scene_revision > *entry {
            *entry = scene_revision;
        }
        Ok(id)
    }

    /// Advance the monotonic scene/window revision recorded for `target`.
    ///
    /// Revisions never move backwards: a lower revision is ignored. Returns
    /// the effective latest revision for the target.
    pub fn advance_scene_revision(&self, target: &CaptureTarget, revision: u64) -> u64 {
        let mut latest = self
            .latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = latest.entry(target.clone()).or_insert(0);
        if revision > *entry {
            *entry = revision;
        }
        *entry
    }

    /// Latest monotonic scene revision observed for `target`, or 0 if none.
    pub fn latest_scene_revision(&self, target: &CaptureTarget) -> u64 {
        self.latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(target)
            .copied()
            .unwrap_or(0)
    }

    pub fn parse_capture_id(&self, value: &str) -> Result<CaptureId, CaptureIdParseError> {
        value.parse()
    }

    pub fn read_for_perception(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<PerceptionCapture, CaptureLookupError> {
        self.registry.read_for_perception(id, binding)
    }

    pub fn admit_action(&self, request: CaptureActionRequest) -> Result<CaptureActionAdmission, CaptureActionError> {
        let latest = self
            .latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.registry.admit_action(request, &latest)
    }

    /// [`Self::admit_action`] that leaves the capture unspent. For an action
    /// that may still be refused after its point is mapped (a background click
    /// that finds no accessible control): the caller spends the capture with
    /// `admit_action` only once the action is dispatched.
    pub fn preview_action(&self, request: CaptureActionRequest) -> Result<CaptureActionAdmission, CaptureActionError> {
        let latest = self
            .latest_scene_revision
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.registry.preview_action(request, &latest)
    }

    /// Passive metadata/ticket-state peek. Never consumes the ticket, never
    /// refreshes `expires_at`, and never revives an expired or stale capture.
    pub fn observe_passive_peek(
        &self,
        id: CaptureId,
        binding: &CaptureBinding,
    ) -> Result<CapturePeekInfo, CaptureLookupError> {
        self.registry.peek(id, binding)
    }

    /// Predict, without consuming anything, whether a capture-bound action
    /// with these trusted runtime arguments will be refused at admission.
    /// Returns the stable refusal wire code (`capture_id_invalid`,
    /// `capture_binding_failed`, `capture_not_found`, `capture_expired`,
    /// `capture_consumed`, `capture_generation_mismatch`) or `None` when the
    /// capture is currently admissible or `args` carries no `capture_id`.
    ///
    /// This is advisory: admission in the platform adapter remains the only
    /// authority. Callers use it to avoid expensive work (for example
    /// recording evidence) for calls that cannot dispatch. The refusals it
    /// reports are monotonic: an unknown, expired, or superseded capture never
    /// becomes admissible again.
    pub fn predict_action_refusal(&self, args: &serde_json::Value) -> Option<&'static str> {
        let capture_id = args.get("capture_id")?.as_str()?;
        let id = match capture_id.parse::<CaptureId>() {
            Ok(id) => id,
            Err(error) => return Some(error.wire_code()),
        };
        let Ok(binding) = self.binding_from_args(args) else {
            return Some("capture_binding_failed");
        };
        self.registry
            .read_for_perception(id, &binding)
            .err()
            .map(|error| error.wire_code())
    }

    pub fn retire_session(&self, binding: &CaptureBinding) -> usize {
        let removed = self.registry.retire_session(binding);
        if binding.runtime_generation == self.runtime_generation {
            let mut generations = self
                .session_generations
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let generation = generations
                .entry(Arc::clone(&binding.session_id))
                .or_insert(binding.session_generation);
            if *generation == binding.session_generation {
                *generation = generation.saturating_add(1).max(1);
            }
        }
        removed
    }

    /// Retire one capture when its owning snapshot is superseded.
    pub fn retire_capture(&self, id: CaptureId, binding: &CaptureBinding) -> Result<(), CaptureLookupError> {
        self.registry.retire(id, binding)
    }

    pub fn retire_session_id(&self, session_id: &str) -> usize {
        let Ok(binding) = self.current_binding(Arc::<str>::from(session_id)) else {
            return 0;
        };
        self.retire_session(&binding)
    }

    pub fn retire_runtime(&self) -> usize {
        self.registry.retire_runtime(self.runtime_generation)
    }

    pub fn prune_expired(&self) -> PruneOutcome {
        self.registry.prune_expired()
    }
}

impl Default for CaptureService {
    fn default() -> Self {
        let runtime_generation = next_runtime_generation().unwrap_or(u64::MAX);
        Self {
            runtime_generation,
            registry: CaptureRegistry::new_validated(
                CaptureRegistryConfig::default(),
                Arc::new(SystemMonotonicClock::new()),
            ),
            session_generations: Mutex::new(HashMap::new()),
            latest_scene_revision: Mutex::new(HashMap::new()),
        }
    }
}

impl Drop for CaptureService {
    fn drop(&mut self) {
        self.registry.retire_runtime(self.runtime_generation);
    }
}

fn map_png_admission_error(error: image::ImageError) -> CaptureStoreError {
    if matches!(error, image::ImageError::Limits(_)) {
        CaptureStoreError::PngDecodeLimitExceeded
    } else {
        CaptureStoreError::InvalidPng
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct ManualClock(AtomicU64);

    impl ManualClock {
        fn advance(&self, duration: Duration) {
            self.0.fetch_add(
                u64::try_from(duration.as_millis()).expect("test duration fits"),
                Ordering::SeqCst,
            );
        }
    }

    impl MonotonicClock for ManualClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.0.load(Ordering::SeqCst))
        }
    }

    fn config(max_captures: usize, max_total_bytes: usize) -> CaptureRegistryConfig {
        CaptureRegistryConfig {
            max_captures,
            max_total_bytes,
            max_encoded_width: 4096,
            max_encoded_height: 4096,
            max_decoded_bytes: 64 * 1024 * 1024,
            ttl: Duration::from_secs(10),
        }
    }

    fn clocked(config: CaptureRegistryConfig) -> (CaptureService, Arc<ManualClock>) {
        let clock = Arc::new(ManualClock::default());
        let cloned_clock = Arc::<ManualClock>::clone(&clock);
        let service_clock: Arc<dyn MonotonicClock> = cloned_clock;
        (CaptureService::with_clock(config, service_clock).unwrap(), clock)
    }

    fn binding(runtime: u64, session: &str, generation: u64) -> CaptureBinding {
        CaptureBinding::new(runtime, Arc::<str>::from(session), generation).unwrap()
    }

    fn png(width: u32, height: u32, value: u8) -> Vec<u8> {
        let raw = vec![value; usize::try_from(width * height * 4).unwrap()];
        let image = image::RgbaImage::from_raw(width, height, raw).unwrap();
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    /// A 2x2 identity-mapped capture published for `session` at `generation`.
    fn publication(png_bytes: Vec<u8>, target: CaptureTarget, session: &str, generation: u64) -> CapturePublication {
        CapturePublication {
            png_bytes,
            target,
            encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
            native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            session_id: Arc::from(session),
            session_generation: generation,
            scene_revision: 1,
            parent_capture_id: None,
        }
    }

    /// Registry-level registration, used only where a test needs captures
    /// owned by a runtime generation other than the service's own.
    fn registration(png_bytes: Vec<u8>, target: CaptureTarget, binding: CaptureBinding) -> CaptureRegistration {
        CaptureRegistration {
            png_bytes,
            target,
            encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
            native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::identity(),
            binding,
            scene_revision: 1,
        }
    }

    fn action_request(
        capture_id: CaptureId,
        binding: CaptureBinding,
        target: CaptureTarget,
        native: (u32, u32),
    ) -> CaptureActionRequest {
        CaptureActionRequest {
            capture_id,
            binding,
            target,
            current_native_action_dimensions: NativeActionDimensions::new(native.0, native.1).unwrap(),
            screenshot_x: 0.5,
            screenshot_y: 0.5,
            current_scene_revision: 1,
        }
    }

    fn unknown_id() -> CaptureId {
        CaptureId {
            namespace: [0; 16],
            sequence: 99,
        }
    }

    #[test]
    fn stores_immutable_png_metadata_and_never_reuses_ids() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::Window { pid: 7, window_id: 9 };
        let bytes = png(2, 2, 42);
        let expected_digest = Sha256::digest(&bytes);
        let first = service
            .publish(publication(bytes.clone(), target.clone(), "session-a", 1))
            .unwrap();
        let capture = service.read_for_perception(first, &owner).unwrap();
        assert_eq!(capture.png_bytes().as_ref(), bytes.as_slice());
        assert_eq!(capture.digest().as_bytes(), expected_digest.as_slice());
        assert_eq!(capture.target(), &target);
        assert_eq!(
            capture.encoded_dimensions(),
            EncodedScreenshotDimensions::new(2, 2).unwrap()
        );

        service.retire_capture(first, &owner).unwrap();
        let second = service.publish(publication(bytes, target, "session-a", 1)).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn rejects_invalid_png_dimensions_target_and_transform_before_storage() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        assert_eq!(
            service.publish(publication(b"not a png".to_vec(), target.clone(), "session-a", 1)),
            Err(CaptureStoreError::InvalidPng)
        );
        assert_eq!(
            service.publish(publication(png(3, 2, 1), target, "session-a", 1)),
            Err(CaptureStoreError::InvalidEncodedDimensions)
        );
        let invalid_target = CaptureTarget::Window { pid: 0, window_id: 9 };
        assert_eq!(
            service.publish(publication(png(2, 2, 1), invalid_target, "session-a", 1)),
            Err(CaptureStoreError::InvalidTarget)
        );
        assert_eq!(service.retire_runtime(), 0, "nothing was stored");
        assert_eq!(
            ScreenshotToActionTransform::new(f64::NAN, 0.0, 0.0, 1.0, 0.0, 0.0),
            Err(CaptureStoreError::InvalidTransform)
        );
        assert_eq!(
            ScreenshotToActionTransform::new(1.0, 2.0, 2.0, 4.0, 0.0, 0.0),
            Err(CaptureStoreError::InvalidTransform)
        );
    }

    #[test]
    fn rejects_pngs_before_decode_when_dimensions_or_allocation_exceed_limits() {
        let bytes = png(2, 2, 1);
        let target = CaptureTarget::PrimaryDesktop;

        let mut dimension_config = config(2, 10_000);
        dimension_config.max_encoded_width = 1;
        let service = CaptureService::new(dimension_config).unwrap();
        assert_eq!(
            service.publish(publication(bytes.clone(), target.clone(), "session-a", 1)),
            Err(CaptureStoreError::PngDecodeLimitExceeded)
        );

        let mut allocation_config = config(2, 10_000);
        allocation_config.max_decoded_bytes = 8;
        let service = CaptureService::new(allocation_config).unwrap();
        assert_eq!(
            service.publish(publication(bytes, target, "session-a", 1)),
            Err(CaptureStoreError::PngDecodeLimitExceeded)
        );
    }

    #[test]
    fn transform_composition_preserves_continuous_coordinates() {
        let image_to_native = ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 3.0, 4.0, 5.0).unwrap();
        let native_to_action = ScreenshotToActionTransform::new(1.0, 0.5, 0.0, 1.0, -2.0, 7.0).unwrap();
        let composed = image_to_native.then(native_to_action).unwrap();
        let intermediate = image_to_native.apply(1.25, 2.5);
        assert_eq!(
            composed.apply(1.25, 2.5),
            native_to_action.apply(intermediate.0, intermediate.1)
        );
    }

    #[test]
    fn downscaled_capture_keeps_encoded_and_native_action_dimensions_distinct() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                native_action_dimensions: NativeActionDimensions::new(4, 6).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 3.0, 0.0, 0.0).unwrap(),
                ..publication(png(2, 2, 1), target.clone(), "session-a", 1)
            })
            .unwrap();

        assert_eq!(
            service.read_for_perception(id, &owner).unwrap().encoded_dimensions(),
            EncodedScreenshotDimensions::new(2, 2).unwrap()
        );
        let mut request = action_request(id, owner, target, (4, 6));
        request.screenshot_x = 1.0;
        request.screenshot_y = 1.0;
        let admission = service.admit_action(request).unwrap();
        assert_eq!((admission.action_x, admission.action_y), (2.0, 3.0));
        assert_eq!(
            admission.native_action_dimensions,
            NativeActionDimensions::new(4, 6).unwrap()
        );
    }

    #[test]
    fn preview_leaves_the_capture_unspent_until_it_is_admitted() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(publication(png(2, 2, 1), target.clone(), "session-a", 1))
            .unwrap();
        let request = || action_request(id, owner.clone(), target.clone(), (2, 2));
        // A previewed action that is then refused leaves the capture usable.
        let previewed = service.preview_action(request()).unwrap();
        service.preview_action(request()).unwrap();
        // Admission spends it, exactly once.
        let admitted = service.admit_action(request()).unwrap();
        assert_eq!(
            (previewed.action_x, previewed.action_y),
            (admitted.action_x, admitted.action_y)
        );
        assert!(service.admit_action(request()).is_err());
        assert!(service.preview_action(request()).is_err());
    }

    #[test]
    fn rejects_transform_that_overflows_across_encoded_extent() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let capture = CapturePublication {
            encoded_dimensions: EncodedScreenshotDimensions::new(3, 2).unwrap(),
            screenshot_to_action: ScreenshotToActionTransform::new(f64::MAX, 0.0, 0.0, 1.0, 0.0, 0.0).unwrap(),
            ..publication(png(3, 2, 1), CaptureTarget::PrimaryDesktop, "session-a", 1)
        };
        assert_eq!(service.publish(capture), Err(CaptureStoreError::InvalidTransformExtent));
    }

    #[test]
    fn perception_read_refusals_are_specific() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let id = service
            .publish(publication(png(2, 2, 1), CaptureTarget::PrimaryDesktop, "session-a", 1))
            .unwrap();
        assert_eq!(
            service.read_for_perception(unknown_id(), &owner).unwrap_err(),
            CaptureLookupError::Unknown
        );
        assert_eq!(
            service
                .read_for_perception(id, &service.binding("session-a", 2).unwrap())
                .unwrap_err(),
            CaptureLookupError::GenerationMismatch
        );
        assert!(service.read_for_perception(id, &owner).is_ok());
    }

    #[test]
    fn unknown_expired_session_runtime_target_replacement_eviction_and_resize_refuse_dispatch() {
        let dispatched = AtomicU64::new(0);
        let attempt = |service: &CaptureService, request: CaptureActionRequest| {
            let result = service.admit_action(request);
            if result.is_ok() {
                dispatched.fetch_add(1, Ordering::SeqCst);
            }
            result
        };
        let target = CaptureTarget::Window { pid: 42, window_id: 7 };
        let publish = |service: &CaptureService, value: u8| {
            service
                .publish(publication(png(2, 2, value), target.clone(), "session-a", 3))
                .unwrap()
        };

        let service = CaptureService::new(config(8, 100_000)).unwrap();
        let owner = service.binding("session-a", 3).unwrap();
        assert_eq!(
            attempt(
                &service,
                action_request(unknown_id(), owner.clone(), target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );

        for wrong_binding in [
            service.binding("session-b", 3).unwrap(),
            binding(service.runtime_generation() + 1, "session-a", 3),
        ] {
            let id = publish(&service, 1);
            assert_eq!(
                attempt(&service, action_request(id, wrong_binding, target.clone(), (2, 2))).unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch)
            );
            service.retire_capture(id, &owner).unwrap();
        }

        let id = publish(&service, 2);
        assert_eq!(
            attempt(
                &service,
                action_request(id, owner.clone(), CaptureTarget::PrimaryDesktop, (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::TargetMismatch)
        );
        service.retire_capture(id, &owner).unwrap();

        let replaced = publish(&service, 3);
        service.retire_capture(replaced, &owner).unwrap();
        let _replacement = publish(&service, 4);
        assert_eq!(
            attempt(
                &service,
                action_request(replaced, owner.clone(), target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );

        let resized = publish(&service, 5);
        assert_eq!(
            attempt(&service, action_request(resized, owner.clone(), target.clone(), (3, 2))).unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );

        let evicting = CaptureService::new(config(1, 100_000)).unwrap();
        let evicting_owner = evicting.binding("session-a", 3).unwrap();
        let evicted = publish(&evicting, 6);
        let _newest = publish(&evicting, 7);
        assert_eq!(
            attempt(
                &evicting,
                action_request(evicted, evicting_owner, target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Unknown)
        );

        let (expiring, clock) = clocked(config(2, 100_000));
        let expiring_owner = expiring.binding("session-a", 3).unwrap();
        let expired = publish(&expiring, 8);
        clock.advance(Duration::from_secs(10));
        assert_eq!(
            attempt(
                &expiring,
                action_request(expired, expiring_owner, target.clone(), (2, 2))
            )
            .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn refusal_precedence_when_several_conditions_fail() {
        let (service, clock) = clocked(config(8, 100_000));
        let owner = service.binding("owner", 1).unwrap();
        let stranger = service.binding("stranger", 1).unwrap();
        let target = CaptureTarget::Window { pid: 42, window_id: 7 };
        let publish = || {
            service
                .publish(publication(png(2, 2, 1), target.clone(), "owner", 1))
                .unwrap()
        };

        // Expired beats a foreign binding, both on first sight of the live
        // entry and afterwards from its tombstone.
        let read = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service.read_for_perception(read, &stranger).unwrap_err(),
                CaptureLookupError::Expired
            );
        }
        let retired = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service.retire_capture(retired, &stranger),
                Err(CaptureLookupError::Expired)
            );
        }
        let admitted = publish();
        clock.advance(Duration::from_secs(10));
        for _ in 0..2 {
            assert_eq!(
                service
                    .admit_action(action_request(admitted, stranger.clone(), target.clone(), (2, 2)))
                    .unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::Expired)
            );
        }

        // Live capture: every refusal below leaves it readable by its owner.
        let id = publish();
        let still_live = || assert!(service.read_for_perception(id, &owner).is_ok());

        // Generation beats target.
        assert_eq!(
            service
                .admit_action(action_request(
                    id,
                    stranger.clone(),
                    CaptureTarget::PrimaryDesktop,
                    (2, 2)
                ))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch)
        );
        still_live();

        // Target beats native frame.
        assert_eq!(
            service
                .admit_action(action_request(id, owner.clone(), CaptureTarget::PrimaryDesktop, (3, 2)))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::TargetMismatch)
        );
        still_live();

        // Native frame beats an out-of-bounds screenshot point.
        let mut request = action_request(id, owner.clone(), target.clone(), (3, 2));
        request.screenshot_x = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );
        still_live();

        // Retirement refuses a foreign binding without removing the capture.
        assert_eq!(
            service.retire_capture(id, &stranger),
            Err(CaptureLookupError::GenerationMismatch)
        );
        still_live();
    }

    #[test]
    fn mapped_point_overflow_refuses_without_consuming() {
        // Storage validates the transform only at the pixel-centre corners
        // (x <= width - 1), while admission accepts fractional points up to the
        // exclusive width. A huge finite scale passes storage yet overflows for
        // an admitted point between the last pixel centre and the edge.
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                screenshot_to_action: ScreenshotToActionTransform::new(f64::MAX, 0.0, 0.0, 1.0, 0.0, 0.0).unwrap(),
                ..publication(png(2, 2, 1), target.clone(), "session-a", 1)
            })
            .unwrap();
        let at = |x: f64, y: f64| {
            let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
            request.screenshot_x = x;
            request.screenshot_y = y;
            service.admit_action(request)
        };

        let refusal = at(1.5, 0.5).unwrap_err();
        assert_eq!(refusal, CaptureActionError::InvalidMappedPoint);
        assert_eq!(refusal.wire_code(), "capture_coordinate_invalid");
        assert!(service.read_for_perception(id, &owner).is_ok());
        assert_eq!(
            service.predict_action_refusal(&serde_json::json!({
                "capture_id": id.to_string(),
                "_session_id": "session-a",
            })),
            None
        );

        // An out-of-bounds point that would also overflow reports the point.
        assert_eq!(at(2.0, 0.5).unwrap_err(), CaptureActionError::InvalidScreenshotPoint);

        let admission = at(0.5, 0.5).unwrap();
        assert_eq!((admission.action_x, admission.action_y), (0.5 * f64::MAX, 0.5));
    }

    #[test]
    fn encoded_pixel_edges_are_half_open_and_refuse_without_consuming() {
        let service = CaptureService::new(config(2, 10_000)).unwrap();
        let owner = service.binding("edge", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(publication(png(2, 2, 1), target.clone(), "edge", 1))
            .unwrap();
        let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
        request.screenshot_x = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &owner).is_ok());

        let mut request = action_request(id, owner.clone(), target.clone(), (2, 2));
        request.screenshot_y = 2.0;
        assert_eq!(
            service.admit_action(request).unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &owner).is_ok());

        let mut request = action_request(id, owner, target, (2, 2));
        request.screenshot_x = 2.0 - f64::EPSILON;
        request.screenshot_y = 2.0 - f64::EPSILON;
        assert!(service.admit_action(request).is_ok());
    }

    #[test]
    fn bounded_maintenance_releases_expired_png_without_lookup_or_store() {
        let (service, clock) = clocked(config(2, 10_000));
        let owner = service.binding("session-a", 1).unwrap();
        let id = service
            .publish(publication(png(2, 2, 1), CaptureTarget::PrimaryDesktop, "session-a", 1))
            .unwrap();
        let bytes = service.read_for_perception(id, &owner).unwrap().png_bytes();
        let weak_bytes = Arc::downgrade(&bytes);
        let byte_len = bytes.len();
        drop(bytes);
        clock.advance(Duration::from_secs(10));
        assert_eq!(
            service.prune_expired(),
            PruneOutcome {
                captures_removed: 1,
                encoded_bytes_released: byte_len,
            }
        );
        assert!(weak_bytes.upgrade().is_none());
        assert_eq!(
            service.read_for_perception(id, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
        assert_eq!(service.retire_runtime(), 0, "pruning left nothing behind");
    }

    #[test]
    fn count_and_byte_limits_evict_oldest_deterministically() {
        let sample = png(2, 2, 1);
        let byte_limit = sample.len() * 2;
        for (name, limits) in [("count", config(2, 100_000)), ("bytes", config(4, byte_limit))] {
            let service = CaptureService::new(limits).unwrap();
            let owner = service.binding("session-a", 1).unwrap();
            let store = || {
                service
                    .publish(publication(
                        sample.clone(),
                        CaptureTarget::PrimaryDesktop,
                        "session-a",
                        1,
                    ))
                    .unwrap()
            };
            let (first, second, third) = (store(), store(), store());
            assert_eq!(
                service.read_for_perception(first, &owner).unwrap_err(),
                CaptureLookupError::Unknown,
                "{name} limit evicts the oldest"
            );
            assert!(service.read_for_perception(second, &owner).is_ok(), "{name}");
            assert!(service.read_for_perception(third, &owner).is_ok(), "{name}");
            assert_eq!(service.retire_runtime(), 2, "{name}");
        }
    }

    #[test]
    fn session_and_runtime_cleanup_are_generation_exact() {
        // One registry holding captures from two runtime generations: the
        // storage seam a single runtime-owned service cannot construct.
        let registry = CaptureRegistry::with_clock(config(4, 10_000), Arc::new(ManualClock::default())).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let first = binding(1, "same-label", 1);
        let second = binding(1, "same-label", 2);
        let other_runtime = binding(2, "same-label", 1);
        let store = |value: u8, owner: &CaptureBinding| {
            registry
                .store(registration(png(2, 2, value), target.clone(), owner.clone()))
                .unwrap()
        };
        let first_id = store(1, &first);
        let second_id = store(2, &second);
        let other_id = store(3, &other_runtime);
        let reads = |id, owner: &CaptureBinding| registry.read_for_perception(id, owner).is_ok();

        assert_eq!(registry.retire_session(&first), 1);
        assert!(!reads(first_id, &first));
        assert!(reads(second_id, &second));
        assert!(reads(other_id, &other_runtime));

        assert_eq!(registry.retire_runtime(1), 1);
        assert!(!reads(second_id, &second));
        assert!(reads(other_id, &other_runtime));

        assert_eq!(registry.retire_runtime(2), 1);
        assert!(!reads(other_id, &other_runtime));
        assert_eq!(registry.retire_runtime(2), 0);

        // The service retires only its own runtime generation.
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let own = service
            .publish(publication(png(2, 2, 4), target.clone(), "same-label", 1))
            .unwrap();
        let foreign = binding(service.runtime_generation() + 1, "same-label", 1);
        let foreign_id = service
            .registry
            .store(registration(png(2, 2, 5), target, foreign.clone()))
            .unwrap();
        assert_eq!(service.retire_runtime(), 1);
        assert_eq!(
            service
                .read_for_perception(own, &service.binding("same-label", 1).unwrap())
                .unwrap_err(),
            CaptureLookupError::Unknown
        );
        assert!(service.registry.read_for_perception(foreign_id, &foreign).is_ok());
    }

    #[test]
    fn service_round_trips_ids_and_applies_full_affine_once() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::Window { pid: 42, window_id: 7 };
        let transform = ScreenshotToActionTransform::new(2.0, 0.5, -0.25, 3.0, 11.0, -4.0).unwrap();
        let id = service
            .publish(CapturePublication {
                png_bytes: png(4, 3, 9),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 3).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                screenshot_to_action: transform,
                session_id: Arc::from("session-a"),
                session_generation: 2,
                scene_revision: 1,
                parent_capture_id: None,
            })
            .unwrap();
        assert_eq!(service.parse_capture_id(&id.to_string()).unwrap(), id);
        let binding = service.binding("session-a", 2).unwrap();
        let admission = service
            .admit_action(CaptureActionRequest {
                capture_id: id,
                binding: binding.clone(),
                target: target.clone(),
                current_native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                screenshot_x: 2.5,
                screenshot_y: 1.5,
                current_scene_revision: 1,
            })
            .unwrap();
        assert_eq!((admission.action_x, admission.action_y), (16.75, -0.125));
        assert_eq!(admission.target, target);
        assert_eq!(
            service
                .admit_action(CaptureActionRequest {
                    capture_id: id,
                    binding,
                    target: CaptureTarget::Window { pid: 42, window_id: 7 },
                    current_native_action_dimensions: NativeActionDimensions::new(40, 30).unwrap(),
                    screenshot_x: 2.5,
                    screenshot_y: 1.5,
                    current_scene_revision: 1,
                })
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Consumed)
        );
    }

    #[test]
    fn invalid_action_point_does_not_consume_capture() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let id = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 5),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 1,
                parent_capture_id: None,
            })
            .unwrap();
        let binding = service.binding("session-a", 1).unwrap();
        assert_eq!(
            service
                .admit_action(CaptureActionRequest {
                    capture_id: id,
                    binding: binding.clone(),
                    target: target.clone(),
                    current_native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                    screenshot_x: f64::NAN,
                    screenshot_y: 0.0,
                    current_scene_revision: 1,
                })
                .unwrap_err(),
            CaptureActionError::InvalidScreenshotPoint
        );
        assert!(service.read_for_perception(id, &binding).is_ok());
    }

    #[test]
    fn capture_id_parser_rejects_noncanonical_ids() {
        let id = CaptureId {
            namespace: [0xab; 16],
            sequence: 15,
        };
        assert_eq!(id.to_string().parse::<CaptureId>().unwrap(), id);
        for invalid in [
            "",
            "capture_deadbeef_000000000000000f",
            "capture_zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz_000000000000000f",
            "capture_abababababababababababababababab_0_f",
        ] {
            assert_eq!(
                invalid.parse::<CaptureId>().unwrap_err(),
                CaptureIdParseError::InvalidFormat
            );
        }
    }

    #[test]
    fn service_owns_session_generation_and_advances_it_on_retirement() {
        let service = CaptureService::new(config(4, 10_000)).unwrap();
        let first = service
            .binding_from_args(&serde_json::json!({"_session_id": "runtime/session-a"}))
            .unwrap();
        assert_eq!(first.session_generation(), 1);
        assert_eq!(service.retire_session_id("runtime/session-a"), 0);
        let second = service.current_binding("runtime/session-a").unwrap();
        assert_eq!(second.session_generation(), 2);
        assert_eq!(first.runtime_generation(), second.runtime_generation());
        assert_eq!(
            service
                .binding_from_args(&serde_json::json!({"session": "public-forgery"}))
                .unwrap_err(),
            CaptureStoreError::InvalidBinding
        );
    }

    #[test]
    fn poisoned_registry_and_session_locks_recover_without_panicking_or_underflowing() {
        let service = Arc::new(CaptureService::new(config(2, 10_000)).unwrap());
        let owner = service.binding("poisoned", 1).unwrap();
        let id = service
            .publish(publication(png(2, 2, 1), CaptureTarget::PrimaryDesktop, "poisoned", 1))
            .unwrap();
        let poisoned_registry = Arc::clone(&service);
        assert!(
            std::thread::spawn(move || {
                let mut inner = poisoned_registry.registry.inner.lock().unwrap();
                inner.total_bytes = 0;
                panic!("poison registry lock");
            })
            .join()
            .is_err()
        );
        assert_eq!(service.retire_capture(id, &owner), Ok(()));
        assert_eq!(service.registry.lock_inner().total_bytes, 0);

        let service = Arc::new(CaptureService::new(config(2, 10_000)).unwrap());
        let poisoned_sessions = Arc::clone(&service);
        assert!(
            std::thread::spawn(move || {
                let _guard = poisoned_sessions.session_generations.lock().unwrap();
                panic!("poison session lock");
            })
            .join()
            .is_err()
        );
        assert_eq!(
            service.current_binding("still-available").unwrap().session_generation(),
            1
        );
    }

    #[test]
    fn session_explained_capture_misses_carry_the_session_hint() {
        for (error, hinted) in [
            (CaptureLookupError::Unknown, true),
            (CaptureLookupError::GenerationMismatch, true),
            (CaptureLookupError::Expired, false),
            (CaptureLookupError::Consumed, false),
            (CaptureLookupError::TargetMismatch, false),
        ] {
            let expected = hinted.then_some(CAPTURE_SESSION_HINT);
            assert_eq!(error.session_hint(), expected);
            let action_error = CaptureActionError::Lookup(error);
            assert_eq!(admission_session_hint(&action_error), expected);
        }
        let invalid_point = CaptureActionError::InvalidScreenshotPoint;
        assert_eq!(admission_session_hint(&invalid_point), None);
        let parse_error = CaptureIdParseError::InvalidFormat;
        assert_eq!(admission_session_hint(&parse_error), None);
    }

    #[test]
    fn capture_refusals_have_one_wire_code_table() {
        for (error, code) in [
            (
                CaptureActionError::Lookup(CaptureLookupError::Unknown),
                "capture_not_found",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::Expired),
                "capture_expired",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::Consumed),
                "capture_consumed",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::GenerationMismatch),
                "capture_generation_mismatch",
            ),
            (
                CaptureActionError::Lookup(CaptureLookupError::TargetMismatch),
                "capture_target_mismatch",
            ),
            (CaptureActionError::InvalidScreenshotPoint, "capture_coordinate_invalid"),
            (CaptureActionError::InvalidMappedPoint, "capture_coordinate_invalid"),
            (CaptureActionError::NativeActionFrameMismatch, "capture_frame_mismatch"),
            (
                CaptureActionError::SceneRevisionMismatch {
                    capture_revision: 7,
                    current_revision: 8,
                },
                "capture_scene_revision_mismatch",
            ),
        ] {
            assert_eq!(error.wire_code(), code);
            assert_eq!(admission_error_code(&error), code);
        }
        let parse_error = CaptureIdParseError::InvalidFormat;
        assert_eq!(admission_error_code(&parse_error), "capture_id_invalid");
        let generic_error = std::io::Error::other("live target unavailable");
        assert_eq!(admission_error_code(&generic_error), "capture_action_refused");
    }

    #[test]
    fn refusal_prediction_matches_admission_without_consuming_the_capture() {
        let clock = Arc::new(ManualClock::default());
        let service = CaptureService::with_clock(config(4, 10_000), {
            let cloned_clock = Arc::<ManualClock>::clone(&clock);
            let service_clock: Arc<dyn MonotonicClock> = cloned_clock;
            service_clock
        })
        .unwrap();
        let args = serde_json::json!({"_session_id": "predict"});
        let binding = service.binding_from_args(&args).unwrap();
        let publish = || {
            service
                .publish(CapturePublication {
                    png_bytes: png(2, 2, 1),
                    target: CaptureTarget::PrimaryDesktop,
                    encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                    native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                    screenshot_to_action: ScreenshotToActionTransform::identity(),
                    session_id: Arc::<str>::from("predict"),
                    session_generation: binding.session_generation(),
                    scene_revision: 1,
                    parent_capture_id: None,
                })
                .unwrap()
        };
        let with_capture = |id: &str, session: Option<&str>| {
            let mut value = serde_json::json!({"capture_id": id, "x": 0, "y": 0});
            if let Some(session) = session {
                value["_session_id"] = serde_json::json!(session);
            }
            value
        };
        let admit = |id: CaptureId| {
            service.admit_action(CaptureActionRequest {
                capture_id: id,
                binding: binding.clone(),
                target: CaptureTarget::PrimaryDesktop,
                current_native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_x: 0.0,
                screenshot_y: 0.0,
                current_scene_revision: 1,
            })
        };

        assert_eq!(service.predict_action_refusal(&args), None, "no capture_id");
        assert_eq!(
            service.predict_action_refusal(&with_capture("not-a-capture", Some("predict"))),
            Some(CAPTURE_ID_INVALID_CODE)
        );

        let live = publish();
        let live_text = live.to_string();
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, None)),
            Some("capture_binding_failed")
        );
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("other"))),
            Some("capture_generation_mismatch")
        );
        // Predicting admissibility must not consume the one-shot capture.
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("predict"))),
            None
        );
        admit(live).expect("prediction left the capture admissible");
        assert_eq!(
            service.predict_action_refusal(&with_capture(&live_text, Some("predict"))),
            Some("capture_consumed")
        );
        assert_eq!(admit(live).unwrap_err().wire_code(), "capture_consumed");

        let expiring = publish();
        clock.advance(Duration::from_secs(11));
        assert_eq!(
            service.predict_action_refusal(&with_capture(&expiring.to_string(), Some("predict"))),
            Some("capture_expired")
        );
        assert_eq!(admit(expiring).unwrap_err().wire_code(), "capture_expired");
    }

    fn scene_request(
        capture_id: CaptureId,
        binding: CaptureBinding,
        target: CaptureTarget,
        native: (u32, u32),
        revision: u64,
    ) -> CaptureActionRequest {
        CaptureActionRequest {
            capture_id,
            binding,
            target,
            current_native_action_dimensions: NativeActionDimensions::new(native.0, native.1).unwrap(),
            screenshot_x: 0.5,
            screenshot_y: 0.5,
            current_scene_revision: revision,
        }
    }

    #[test]
    fn same_frame_sibling_crops_share_one_consumption_ticket() {
        let service = CaptureService::new(config(8, 200_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::Window { pid: 42, window_id: 7 };
        let parent_transform = ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 2.0, 0.0, 0.0).unwrap();
        let parent_id = service
            .publish(CapturePublication {
                png_bytes: png(8, 8, 21),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(8, 8).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(16, 16).unwrap(),
                screenshot_to_action: parent_transform,
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        // Crop A: top-left 4x4 region at parent offset (0, 0).
        let crop_a = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: parent_id,
                png_bytes: png(4, 4, 31),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 4).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(16, 16).unwrap(),
                screenshot_to_action: parent_transform,
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            })
            .unwrap();
        // Crop B: overlapping 4x4 region at parent offset (2, 2).
        let crop_offset = ScreenshotToActionTransform::new(1.0, 0.0, 0.0, 1.0, 2.0, 2.0).unwrap();
        let crop_b_transform = crop_offset.then(parent_transform).unwrap();
        let crop_b = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: parent_id,
                png_bytes: png(4, 4, 41),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 4).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(16, 16).unwrap(),
                screenshot_to_action: crop_b_transform,
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            })
            .unwrap();
        let parent_peek = service.observe_passive_peek(parent_id, &owner).unwrap();
        assert_eq!(parent_peek.parent_ticket_id, parent_id);
        assert_eq!(parent_peek.parent_capture_id, None);
        assert_eq!(parent_peek.family_members, 3);
        let peek_a = service.observe_passive_peek(crop_a, &owner).unwrap();
        assert_eq!(peek_a.parent_ticket_id, parent_id);
        assert_eq!(peek_a.parent_capture_id, Some(parent_id));
        let peek_b = service.observe_passive_peek(crop_b, &owner).unwrap();
        assert_eq!(peek_b.parent_ticket_id, parent_id);
        assert_eq!(peek_b.parent_capture_id, Some(parent_id));
        assert_eq!(peek_b.family_members, 3);

        let request = |id: CaptureId, x: f64, y: f64| CaptureActionRequest {
            capture_id: id,
            binding: owner.clone(),
            target: target.clone(),
            current_native_action_dimensions: NativeActionDimensions::new(16, 16).unwrap(),
            screenshot_x: x,
            screenshot_y: y,
            current_scene_revision: 7,
        };
        assert_eq!(service.preview_action(request(crop_a, 1.0, 1.0)).unwrap().action_x, 2.0);
        assert_eq!(service.preview_action(request(crop_b, 1.0, 1.0)).unwrap().action_x, 6.0);
        let admitted = service.admit_action(request(crop_a, 1.0, 1.0)).unwrap();
        assert_eq!((admitted.action_x, admitted.action_y), (2.0, 2.0));
        for consumed in [parent_id, crop_a, crop_b] {
            assert_eq!(
                service.admit_action(request(consumed, 1.0, 1.0)).unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::Consumed)
            );
            assert_eq!(
                service.preview_action(request(consumed, 1.0, 1.0)).unwrap_err(),
                CaptureActionError::Lookup(CaptureLookupError::Consumed)
            );
            assert_eq!(
                service.read_for_perception(consumed, &owner).unwrap_err(),
                CaptureLookupError::Consumed
            );
            assert_eq!(
                service.observe_passive_peek(consumed, &owner).unwrap_err(),
                CaptureLookupError::Consumed
            );
        }
        assert_eq!(CaptureLookupError::Consumed.wire_code(), "capture_consumed");
        assert_eq!(
            CaptureActionError::Lookup(CaptureLookupError::Consumed).wire_code(),
            "capture_consumed"
        );
        assert_eq!(
            service.predict_action_refusal(&serde_json::json!({
                "capture_id": crop_b.to_string(),
                "_session_id": "session-a",
            })),
            Some("capture_consumed")
        );
        assert_eq!(service.retire_runtime(), 0);
    }

    #[test]
    fn consuming_parent_spends_all_derived_crops_and_never_reuses_ticket() {
        let service = CaptureService::new(config(8, 200_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let parent_id = service
            .publish(CapturePublication {
                png_bytes: png(4, 4, 1),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 4).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(4, 4).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 5,
                parent_capture_id: None,
            })
            .unwrap();
        // Publish a derived crop through the CapturePublication parent route.
        let crop_id = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 2),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(4, 4).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 5,
                parent_capture_id: Some(parent_id),
            })
            .unwrap();
        service
            .admit_action(scene_request(parent_id, owner.clone(), target.clone(), (4, 4), 5))
            .unwrap();
        assert_eq!(
            service
                .admit_action(scene_request(crop_id, owner.clone(), target.clone(), (4, 4), 5))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Consumed)
        );
        assert_eq!(
            service.read_for_perception(crop_id, &owner).unwrap_err(),
            CaptureLookupError::Consumed
        );
        assert_eq!(
            service.publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: parent_id,
                png_bytes: png(2, 2, 3),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(4, 4).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 5,
            }),
            Err(CaptureStoreError::ParentCaptureUnavailable)
        );
        assert_eq!(service.retire_runtime(), 0);
    }

    #[test]
    fn preview_read_and_passive_peek_never_consume_or_extend_ttl() {
        let (service, clock) = clocked(config(8, 200_000));
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let parent = service
            .publish(CapturePublication {
                scene_revision: 7,
                ..publication(png(2, 2, 7), target.clone(), "session-a", 1)
            })
            .unwrap();
        let initial = service.observe_passive_peek(parent, &owner).unwrap();
        assert_eq!(initial.created_at, Duration::ZERO);
        assert_eq!(initial.expires_at, Duration::from_secs(10));

        clock.advance(Duration::from_secs(4));
        let request = || scene_request(parent, owner.clone(), target.clone(), (2, 2), 7);
        for _ in 0..3 {
            service.preview_action(request()).unwrap();
            assert!(service.read_for_perception(parent, &owner).is_ok());
            let peek = service.observe_passive_peek(parent, &owner).unwrap();
            assert_eq!(peek.created_at, Duration::ZERO);
            assert_eq!(peek.expires_at, Duration::from_secs(10));
        }
        // A crop derived later inherits the parent's remaining expiry, not a fresh TTL.
        let crop = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: parent,
                png_bytes: png(2, 2, 8),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            })
            .unwrap();
        let crop_peek = service.observe_passive_peek(crop, &owner).unwrap();
        assert_eq!(crop_peek.created_at, Duration::from_secs(4));
        assert_eq!(crop_peek.expires_at, Duration::from_secs(10));

        clock.advance(Duration::from_secs(5));
        let crop_request = || scene_request(crop, owner.clone(), target.clone(), (2, 2), 7);
        service.preview_action(crop_request()).unwrap();
        service.preview_action(request()).unwrap();
        assert!(service.read_for_perception(crop, &owner).is_ok());
        assert_eq!(
            service.observe_passive_peek(crop, &owner).unwrap().expires_at,
            Duration::from_secs(10)
        );

        clock.advance(Duration::from_secs(1));
        assert_eq!(
            service.preview_action(request()).unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(
            service.admit_action(request()).unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(
            service.preview_action(crop_request()).unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(
            service.admit_action(crop_request()).unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Expired)
        );
        assert_eq!(
            service.read_for_perception(parent, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
        assert_eq!(
            service.read_for_perception(crop, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
        assert_eq!(
            service.observe_passive_peek(parent, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
        assert_eq!(
            service.observe_passive_peek(crop, &owner).unwrap_err(),
            CaptureLookupError::Expired
        );
    }

    #[test]
    fn scene_revision_advance_rejects_stale_f7_frame_and_derived_crops() {
        let service = CaptureService::new(config(8, 200_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::Window { pid: 7, window_id: 70 };
        let f7 = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 7),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        let f7_crop = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: f7,
                png_bytes: png(2, 2, 8),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            })
            .unwrap();
        service
            .preview_action(scene_request(f7, owner.clone(), target.clone(), (2, 2), 7))
            .unwrap();

        // F8 replaces "Save" with "Delete" at the same geometry: revision 8.
        let f8 = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 80),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 8,
                parent_capture_id: None,
            })
            .unwrap();
        assert_eq!(service.latest_scene_revision(&target), 8);
        let expected = CaptureActionError::SceneRevisionMismatch {
            capture_revision: 7,
            current_revision: 8,
        };
        assert_eq!(expected.wire_code(), "capture_scene_revision_mismatch");
        for capture in [f7, f7_crop] {
            for revision in [7, 8] {
                assert_eq!(
                    service
                        .admit_action(scene_request(capture, owner.clone(), target.clone(), (2, 2), revision))
                        .unwrap_err(),
                    expected
                );
                assert_eq!(
                    service
                        .preview_action(scene_request(capture, owner.clone(), target.clone(), (2, 2), revision))
                        .unwrap_err(),
                    expected
                );
            }
        }
        assert_eq!(service.observe_passive_peek(f7, &owner).unwrap().family_members, 2);
        assert_eq!(service.latest_scene_revision(&target), 8);
        let admitted = service
            .admit_action(scene_request(f8, owner.clone(), target.clone(), (2, 2), 8))
            .unwrap();
        assert_eq!(admitted.capture_id, f8);

        // Explicit advance is monotonic and passive peeks never roll it back.
        let target2 = CaptureTarget::Window { pid: 9, window_id: 90 };
        let old = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 9),
                target: target2.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        assert_eq!(service.advance_scene_revision(&target2, 8), 8);
        assert_eq!(service.advance_scene_revision(&target2, 5), 8);
        assert_eq!(service.latest_scene_revision(&target2), 8);
        assert_eq!(service.observe_passive_peek(old, &owner).unwrap().scene_revision, 7);
        assert_eq!(service.latest_scene_revision(&target2), 8);
        for revision in [7, 8] {
            assert_eq!(
                service
                    .preview_action(scene_request(old, owner.clone(), target2.clone(), (2, 2), revision))
                    .unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn native_action_frame_resize_rejects_crop_without_consuming() {
        let service = CaptureService::new(config(8, 200_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let parent = service
            .publish(CapturePublication {
                png_bytes: png(4, 4, 1),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(4, 4).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(4, 4).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 3,
                parent_capture_id: None,
            })
            .unwrap();
        let crop = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: parent,
                png_bytes: png(2, 2, 2),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(4, 4).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 3,
            })
            .unwrap();
        assert_eq!(
            service
                .preview_action(scene_request(crop, owner.clone(), target.clone(), (5, 4), 3))
                .unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );
        assert_eq!(
            service
                .admit_action(scene_request(crop, owner.clone(), target.clone(), (5, 4), 3))
                .unwrap_err(),
            CaptureActionError::NativeActionFrameMismatch
        );
        // The refusal left the family spendable once at the original frame size.
        let admitted = service
            .admit_action(scene_request(crop, owner.clone(), target.clone(), (4, 4), 3))
            .unwrap();
        assert_eq!(admitted.native_action_dimensions.width(), 4);
        assert_eq!(
            service
                .admit_action(scene_request(parent, owner, target, (4, 4), 3))
                .unwrap_err(),
            CaptureActionError::Lookup(CaptureLookupError::Consumed)
        );
    }

    #[test]
    fn historical_frames_and_unavailable_or_mismatched_parents_are_rejected() {
        let (service, clock) = clocked(config(12, 400_000));
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::Window { pid: 11, window_id: 12 };
        let live7 = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 7),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        let live_crop = service
            .publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: live7,
                png_bytes: png(2, 2, 8),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            })
            .unwrap();
        assert_eq!(service.advance_scene_revision(&target, 8), 8);
        let stale = CaptureActionError::SceneRevisionMismatch {
            capture_revision: 7,
            current_revision: 8,
        };
        assert_eq!(
            service
                .admit_action(scene_request(live7, owner.clone(), target.clone(), (2, 2), 7))
                .unwrap_err(),
            stale
        );
        assert_eq!(
            service
                .admit_action(scene_request(live_crop, owner.clone(), target.clone(), (2, 2), 8))
                .unwrap_err(),
            stale
        );
        // Publishing a historical frame after the revision advanced cannot lower it.
        let historical = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 9),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        assert_eq!(service.latest_scene_revision(&target), 8);
        assert_eq!(
            service
                .admit_action(scene_request(historical, owner.clone(), target.clone(), (2, 2), 7))
                .unwrap_err(),
            stale
        );
        assert_eq!(
            service.publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: live7,
                png_bytes: png(2, 2, 10),
                target: target.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
            }),
            Err(CaptureStoreError::ParentCaptureMismatch)
        );

        // Field-level parent mismatches on a fresh target.
        let target2 = CaptureTarget::Window { pid: 21, window_id: 22 };
        let parent = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 11),
                target: target2.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 3,
                parent_capture_id: None,
            })
            .unwrap();
        let mismatched_crop =
            |session: &str, crop_target: CaptureTarget, native: (u32, u32), revision: u64| DerivedCapturePublication {
                parent_capture_id: parent,
                png_bytes: png(2, 2, 12),
                target: crop_target,
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(native.0, native.1).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from(session),
                session_generation: 1,
                scene_revision: revision,
            };
        assert_eq!(
            service.publish_derived_crop(mismatched_crop("other-session", target2.clone(), (2, 2), 3)),
            Err(CaptureStoreError::ParentCaptureMismatch)
        );
        assert_eq!(
            service.publish_derived_crop(mismatched_crop("session-a", CaptureTarget::PrimaryDesktop, (2, 2), 3)),
            Err(CaptureStoreError::ParentCaptureMismatch)
        );
        assert_eq!(
            service.publish_derived_crop(mismatched_crop("session-a", target2.clone(), (3, 2), 3)),
            Err(CaptureStoreError::ParentCaptureMismatch)
        );
        assert_eq!(
            service.publish_derived_crop(mismatched_crop("session-a", target2.clone(), (2, 2), 4)),
            Err(CaptureStoreError::ParentCaptureMismatch)
        );
        assert_eq!(
            service.publish_derived_crop(DerivedCapturePublication {
                parent_capture_id: unknown_id(),
                png_bytes: png(2, 2, 13),
                target: target2.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 3,
            }),
            Err(CaptureStoreError::ParentCaptureUnavailable)
        );

        // An expired parent cannot be revived by deriving a crop.
        clock.advance(Duration::from_secs(10));
        assert_eq!(
            service.publish_derived_crop(mismatched_crop("session-a", target2.clone(), (2, 2), 3)),
            Err(CaptureStoreError::ParentCaptureUnavailable)
        );
    }

    #[test]
    fn screenshot_to_action_transform_inverse_round_trips_bidirectionally() {
        let forward = ScreenshotToActionTransform::new(2.0, 0.5, -0.25, 3.0, 11.0, -4.0).unwrap();
        let inverse = forward.inverse().unwrap();
        let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        for composite in [forward.then(inverse).unwrap(), inverse.then(forward).unwrap()] {
            for (actual, expected) in composite.coefficients().iter().zip(identity) {
                assert!(
                    (actual - expected).abs() < 1e-12,
                    "composite coefficient {actual} differs from {expected}"
                );
            }
        }
        for x in [0.0, 0.5, 1.25, 3.0, 17.75] {
            for y in [0.0, 0.25, 2.0, 9.5] {
                let (action_x, action_y) = forward.apply(x, y);
                let (round_x, round_y) = inverse.apply(action_x, action_y);
                assert!((round_x - x).abs() < 1e-12);
                assert!((round_y - y).abs() < 1e-12);
                let (back_x, back_y) = forward.apply(round_x, round_y);
                assert!((back_x - action_x).abs() < 1e-12);
                assert!((back_y - action_y).abs() < 1e-12);
            }
        }

        // Integer unimodular grid maps back with exact 0 px error.
        let integer_transform = ScreenshotToActionTransform::new(1.0, 2.0, 0.0, 1.0, 5.0, -3.0).unwrap();
        let integer_inverse = integer_transform.inverse().unwrap();
        for x in (0_i32..=8).map(f64::from) {
            for y in (0_i32..=8).map(f64::from) {
                let (action_x, action_y) = integer_transform.apply(x, y);
                assert_eq!(action_x, x + 2.0 * y + 5.0);
                assert_eq!(action_y, y - 3.0);
                let (round_x, round_y) = integer_inverse.apply(action_x, action_y);
                assert_eq!((round_x, round_y), (x, y));
                let (back_x, back_y) = integer_transform.apply(round_x, round_y);
                assert_eq!((back_x, back_y), (action_x, action_y));
            }
        }

        // A derived crop maps back to its parent-local grid through the parent inverse.
        let parent = ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 2.0, 0.0, 0.0).unwrap();
        let crop = ScreenshotToActionTransform::new(2.0, 0.0, 0.0, 2.0, 4.0, 4.0).unwrap();
        let parent_inverse = parent.inverse().unwrap();
        let crop_to_parent = crop.then(parent_inverse).unwrap();
        for x in (0_i32..=4).map(f64::from) {
            for y in (0_i32..=4).map(f64::from) {
                assert_eq!(crop_to_parent.apply(x, y), (x + 2.0, y + 2.0));
            }
        }
    }

    #[test]
    fn consumed_tombstones_are_bounded_and_scene_revisions_are_target_scoped() {
        let service = CaptureService::new(config(2, 100_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target = CaptureTarget::PrimaryDesktop;
        let publish_one = || {
            service
                .publish(CapturePublication {
                    png_bytes: png(2, 2, 1),
                    target: target.clone(),
                    encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                    native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                    screenshot_to_action: ScreenshotToActionTransform::identity(),
                    session_id: Arc::from("session-a"),
                    session_generation: 1,
                    scene_revision: 1,
                    parent_capture_id: None,
                })
                .unwrap()
        };
        let consume = |id: CaptureId| {
            service
                .admit_action(scene_request(id, owner.clone(), target.clone(), (2, 2), 1))
                .unwrap()
        };
        let first = publish_one();
        consume(first);
        let second = publish_one();
        consume(second);
        assert_eq!(
            service.read_for_perception(first, &owner).unwrap_err(),
            CaptureLookupError::Consumed
        );
        let third = publish_one();
        consume(third);
        assert_eq!(
            service.read_for_perception(first, &owner).unwrap_err(),
            CaptureLookupError::Unknown,
            "the oldest consumed tombstone is evicted once the bound is exceeded"
        );
        assert_eq!(
            service.read_for_perception(second, &owner).unwrap_err(),
            CaptureLookupError::Consumed
        );
        assert_eq!(
            service.read_for_perception(third, &owner).unwrap_err(),
            CaptureLookupError::Consumed
        );

        let service = CaptureService::new(config(4, 100_000)).unwrap();
        let owner = service.binding("session-a", 1).unwrap();
        let target_a = CaptureTarget::Window { pid: 1, window_id: 1 };
        let target_b = CaptureTarget::Window { pid: 2, window_id: 2 };
        let first = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 1),
                target: target_a.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        let second = service
            .publish(CapturePublication {
                png_bytes: png(2, 2, 2),
                target: target_b.clone(),
                encoded_dimensions: EncodedScreenshotDimensions::new(2, 2).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(2, 2).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::identity(),
                session_id: Arc::from("session-a"),
                session_generation: 1,
                scene_revision: 7,
                parent_capture_id: None,
            })
            .unwrap();
        assert_eq!(service.advance_scene_revision(&target_a, 8), 8);
        assert_eq!(service.latest_scene_revision(&target_a), 8);
        assert_eq!(service.latest_scene_revision(&target_b), 7);
        let admitted = service
            .admit_action(scene_request(second, owner.clone(), target_b, (2, 2), 7))
            .unwrap();
        assert_eq!(admitted.capture_id, second);
        assert_eq!(
            service
                .preview_action(scene_request(first, owner, target_a, (2, 2), 8))
                .unwrap_err(),
            CaptureActionError::SceneRevisionMismatch {
                capture_revision: 7,
                current_revision: 8,
            }
        );
    }
}
