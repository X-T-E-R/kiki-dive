//! Zero-runtime-dependency `dive.screen.v2` control, geometry, and Ready wire projections.
//!
//! Parameterized over geometry rectangle (`R`) and control-state (`C`) types so:
//! - Standalone WASM / web / NSH clients use the pure wire defaults (`ScreenRect`,
//!   `TargetGeometry<ScreenRect>`, `ScreenControlState`) with zero `tokio`, `getrandom`,
//!   `uuid/v4`, or OS dependencies.
//! - `cua-devices` binds the exact same struct definitions to `cua_contract::Rect` and
//!   `cua_contract::ControlState`, guaranteeing a single wire schema with zero drift.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::frame::MediaKind;

/// Wire-level virtual-desktop pixel rectangle matching `cua_contract::Rect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl ScreenRect {
    #[must_use]
    pub const fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x.abs_diff(self.x) < self.width
            && y.abs_diff(self.y) < self.height
    }
}

/// Wire projection of who currently holds write control of an input domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenControlHolder {
    #[default]
    Free,
    Agent,
    Human,
}

/// Wire projection of takeover / hold kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenControlKind {
    #[default]
    Soft,
    ManualLock,
    AgentPause,
}

/// Wire projection of configurable human-coexistence policy per domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenControlPolicy {
    pub auto_yield: bool,
    pub deadband_px: u32,
    pub last_actor_wins: bool,
}

impl Default for ScreenControlPolicy {
    fn default() -> Self {
        Self {
            auto_yield: false,
            deadband_px: 48,
            last_actor_wins: false,
        }
    }
}

/// Wire projection of authoritative control & takeover state attached to `ScreenReady`
/// and `Takeover` stream events.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenControlState {
    pub holder: ScreenControlHolder,
    pub kind: ScreenControlKind,
    pub policy: ScreenControlPolicy,
    pub epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
}

/// Target binding pinning an operation to a specific runtime instance, target key,
/// connection generation, and geometry revision (63A §4.2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub runtime_instance: Uuid,
    pub key: String,
    pub connection_generation: u64,
    pub geometry_rev: u32,
}

fn default_none<T>() -> Option<T> {
    None
}

/// Physical and logical screen geometry versioned monotonically by `rev`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetGeometry<R = ScreenRect> {
    pub rev: u32,
    pub source_px: (u32, u32),
    pub logical_px: (u32, u32),
    /// Physical origin in virtual desktop space (supports negative multi-monitor coordinates).
    pub origin_px: (i32, i32),
    #[serde(default = "default_none", skip_serializing_if = "Option::is_none")]
    pub crop: Option<R>,
    pub content_rect: R,
    /// Clockwise rotation in degrees (0, 90, 180, 270).
    pub rotation: u16,
    pub dpi: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<String>,
}

/// Consumer subscription offer (63A §6.1 `open`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenOffer {
    #[serde(default = "default_offers")]
    pub offers: Vec<MediaKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// Bounded per-consumer frame queue depth (defaults to 4 frames; never blocks producer).
    #[serde(default = "default_queue_capacity")]
    pub max_buffered_frames: usize,
    /// Optional byte budget per consumer queue (defaults to 8 MiB; 0 disables byte cap).
    #[serde(default = "default_queue_bytes")]
    pub max_buffered_bytes: usize,
}

fn default_offers() -> Vec<MediaKind> {
    vec![
        MediaKind::H264AnnexB,
        MediaKind::RectV1,
        MediaKind::Jpeg,
        MediaKind::Png,
    ]
}

fn default_queue_capacity() -> usize {
    4
}

fn default_queue_bytes() -> usize {
    8 * 1024 * 1024
}

impl Default for ScreenOffer {
    fn default() -> Self {
        Self {
            offers: default_offers(),
            max_edge: Some(1920),
            fps: Some(30),
            bitrate: None,
            max_buffered_frames: default_queue_capacity(),
            max_buffered_bytes: default_queue_bytes(),
        }
    }
}

/// Subscription negotiation receipt (`ready`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScreenReady<G = TargetGeometry<ScreenRect>, C = ScreenControlState> {
    pub subscription_id: Uuid,
    pub binding: Binding,
    pub epoch: u32,
    pub actual_codec: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default = "default_none", skip_serializing_if = "Option::is_none")]
    pub geometry: Option<G>,
    pub control: C,
}

/// Geometry / stream metadata update (`meta`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScreenMeta<R = ScreenRect> {
    pub epoch: u32,
    pub geometry_rev: u32,
    pub source_px: (u32, u32),
    pub content_rect: R,
    pub rotation: u16,
    pub codec: MediaKind,
}

/// Device disconnect / stream loss event (`lost`), freezing last frame and invalidating
/// old-geometry input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenLost {
    pub target_key: String,
    pub epoch: u32,
    pub reason: String,
    pub last_seq: u32,
}

/// Wire event pushed on a `dive.screen.v2` subscription stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "frame", content = "payload", rename_all = "snake_case")]
pub enum WireScreenStreamFrame<R = ScreenRect, G = TargetGeometry<R>, C = ScreenControlState> {
    Ready(ScreenReady<G, C>),
    /// Raw 32-byte BE `dive.screen.v2` header concatenated with payload bytes.
    Media {
        #[serde(with = "serde_bytes")]
        wire_bytes: Vec<u8>,
    },
    Meta(ScreenMeta<R>),
    Lost(ScreenLost),
    Takeover(C),
    Closed {
        reason: String,
    },
}
