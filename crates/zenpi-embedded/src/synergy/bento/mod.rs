//! Single unified BentoBox layout engine (`Freeform` + 5 `Preset`s + `Dashboard`).
//!
//! Pure, UI-independent and transport-independent layout owner shared across
//! headless, TUI, and cross-project `zenterm` interop.

mod freeform;
mod legacy;
mod preset;
mod spec;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use {freeform::*, legacy::*, preset::*, spec::*};

pub const BENTO_SCHEMA_VERSION: u32 = 1;
pub const MAX_BENTO_SPEC_BYTES: usize = 256 * 1024;
pub const MAX_FREEFORM_NODES: usize = 512;
pub const MAX_FREEFORM_DEPTH: usize = 64;
pub const MAX_COLLAPSED_SLOTS: usize = 64;
pub const MAX_SLOT_BINDINGS: usize = 128;
pub const MAX_GRID_BLOCKS: usize = 256;

/// Identifier of a split node inside a [`FreeformLayout`].
pub type NodeId = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PageViewMode {
    #[default]
    Freeform,
    Preset,
    Dashboard,
}

macro_rules! named_enum {
    ($(#[$meta:meta])* pub enum $name:ident [$len:expr] { $($var:ident => $str:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($var),+ }

        impl $name {
            pub const ALL: [Self; $len] = [$(Self::$var),+];
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var => $str),+ }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

named_enum! {
    /// Named responsive 3-column bento presets.
    pub enum PresetKind [5] {
        Project => "project", Goal => "goal", Learn => "learn", Review => "review", Session => "session",
    }
}

/// Backward-compatible alias for [`PresetKind`].
pub type TabId = PresetKind;

impl PresetKind {
    pub const fn to_preset_kind(self) -> Self {
        self
    }
    pub const fn from_preset_kind(kind: Self) -> Self {
        kind
    }
}

named_enum! {
    /// Stable v1 wire-compatible preset pane slot identifiers (`zenterm` parity).
    pub enum PaneId [21] {
        ProjectConversation => "project_conversation", Resources => "resources",
        GoalConversation => "goal_conversation", Gantt => "gantt", Arch => "arch",
        Execution => "execution", Browser => "browser", Terminal => "terminal",
        LearnConversation => "learn_conversation", LearnResources => "learn_resources",
        LearnQueue => "learn_queue", LearnMapping => "learn_mapping", Evidence => "evidence",
        ReviewConversation => "review_conversation", Checks => "checks",
        ApprovalQueue => "approval_queue", Diff => "diff", SessionList => "session_list",
        SessionConversation => "session_conversation", ReplayControls => "replay_controls",
        EventTimeline => "event_timeline",
    }
}

impl PaneId {
    pub fn from_slot_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
    pub const fn is_optional(self) -> bool {
        matches!(self, Self::Browser | Self::Terminal)
    }
}

#[derive(Clone, Debug, PartialEq, Error)]
pub enum BentoError {
    #[error("unsupported bento schema version {found} (expected {expected})")]
    SchemaVersion { found: u32, expected: u32 },
    #[error("bento spec exceeds maximum size of {max} bytes (got {found})")]
    SpecTooLarge { found: usize, max: usize },
    #[error("invalid split ratio {0}")]
    InvalidRatio(f32),
    #[error("invalid preset ratios ({left}, {center}, {right})")]
    InvalidPresetRatios { left: u16, center: u16, right: u16 },
    #[error("invalid row weights (gantt={gantt}, execution={execution})")]
    InvalidRowWeights { gantt: u16, execution: u16 },
    #[error("unknown slot `{0}`")]
    UnknownSlot(String),
    #[error("duplicate slot `{0}`")]
    DuplicateSlot(String),
    #[error("empty slot id")]
    EmptySlotId,
    #[error("unknown split node {0}")]
    UnknownNode(NodeId),
    #[error("cannot remove last slot `{0}`")]
    LastSlot(String),
    #[error("no ephemeral slot")]
    NoEphemeral,
    #[error("tree depth exceeds maximum {0}")]
    MaxDepthExceeded(usize),
    #[error("tree node count exceeds maximum {0}")]
    MaxNodesExceeded(usize),
    #[error("invalid bento layout: {0}")]
    Invalid(String),
    #[error("bento JSON: {0}")]
    Json(String),
}
