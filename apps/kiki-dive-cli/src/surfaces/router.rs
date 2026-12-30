//! Unified multi-surface orchestrator (`SurfaceRouter`) implementing:
//! - [`FrameSource`] (non-blocking composition from per-source `watch` slots into
//!   fixed-canvas I420/RGB24 frames paired 1:1 with immutable [`SceneMap`])
//! - [`SurfaceDispatch`] (strict pre-clamp hit-test & unprojection, focus isolation,
//!   cross-domain modifier release, local desktop E1 forwarding with real E1 obs id)
//! - [`SurfaceToolController`] (`surface_manage` + `surface_input` with `rev` & `token`
//!   version binding, source-resolution `zoom` crop and `restore` snapshot recovery)
//! - [`EmergencyStopPort`] (out-of-band stop across active held control domains; zero E1
//!   calls when the plan contains no writable `display:*` tiles)

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use cua_brain::skydive::{
    ActiveFocus, CapturedVideoFrame, CommandKind, CommandResult, ControlSessionId,
    CustomTileRect, DEFAULT_TILE_BORDER_PX, DEFAULT_TILE_HEADER_PX, EmergencyStopPort,
    FrameSource, Hit, HitRejectReason, HitRole, MonotonicClock, MosaicTileRenderInput,
    MultiDisplayComposer, ParsedCommand, SceneCompileOptions, SceneMap, SessionFuture,
    SourceGeometry, SurfaceDispatch, SurfaceInputRequest, SurfaceKind, SurfaceLayoutKind,
    SurfaceManageRequest, SurfaceRotation, SurfaceRouteDecision, SurfaceToolController,
    TileBinding, TileId, TileLayoutInput, TileMap, TileStatus, ViewTransform,
    compile_scene_map_checked, parse_drag_points_unclamped, resolve_zoom_region,
};
use divekit_contract::{Rect, StopReport};
use image::{RgbaImage, imageops};
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::plan::{LayoutScriptConfig, SurfacePlan, execute_layout_script_cancellable};
use super::{
    ControlSurface, ProviderObservation, RefreshCause, SurfaceAction, TileState, rgba_to_i420,
};

/// Default stale threshold for polled sources (`0` = disabled unless explicitly configured per tile).
pub const DEFAULT_STALE_AFTER_MS: u64 = 0;

/// One registered surface slot owned by [`SurfaceRouter`].
pub struct RegisteredSurface {
    pub tile_id: TileId,
    pub label: String,
    pub role: HitRole,
    pub rotation: SurfaceRotation,
    pub custom_rect: Option<CustomTileRect>,
    pub z: i32,
    pub header_px: Option<u32>,
    pub stale_after: Option<Duration>,
    pub surface: Arc<dyn ControlSurface>,
    pub rx: watch::Receiver<Arc<TileState>>,
}

/// Configuration for building a [`SurfaceRouter`].
#[derive(Clone, Debug)]
pub struct SurfaceRouterConfig {
    pub canvas: (u32, u32),
    pub layout: SurfaceLayoutKind,
    pub main_tile: Option<TileId>,
    pub split_ratio: Option<f64>,
    pub border_px: u32,
    pub header_px: u32,
    pub layout_script: Option<LayoutScriptConfig>,
}

impl SurfaceRouterConfig {
    #[must_use]
    pub fn from_plan(plan: &SurfacePlan, canvas: (u32, u32)) -> Self {
        let single_no_chrome = plan.tiles.len() == 1
            && plan.layout == SurfaceLayoutKind::Single
            && plan.header_px.is_none()
            && plan.border_px.is_none();
        Self {
            canvas: ((canvas.0.max(2)) & !1, (canvas.1.max(2)) & !1),
            layout: plan.layout,
            main_tile: plan.main.as_ref().map(TileId::new),
            split_ratio: plan.split_ratio,
            border_px: plan
                .border_px
                .unwrap_or(if single_no_chrome { 0 } else { DEFAULT_TILE_BORDER_PX }),
            header_px: plan
                .header_px
                .unwrap_or(if single_no_chrome { 0 } else { DEFAULT_TILE_HEADER_PX }),
            layout_script: plan.layout_script.clone(),
        }
    }
}

#[derive(Clone, Debug)]
struct SavedLayoutSnapshot {
    layout: SurfaceLayoutKind,
    main_tile: Option<TileId>,
    split_ratio: Option<f64>,
    zoomed_tile: Option<(TileId, Option<String>)>,
    frozen_slots: HashMap<TileId, (CustomTileRect, i32, Option<u32>)>,
}

#[derive(Clone, Debug)]
struct TileProofEntry {
    proof: ProviderObservation,
    source_size: (u32, u32),
}

/// Atomic snapshot pairing an immutable [`SceneMap`] with the exact per-tile
/// observation proofs collected from the same composed frame (M1).
struct PublishedScene {
    scene: Arc<SceneMap>,
    proofs: HashMap<TileId, TileProofEntry>,
}

/// Comparable layout/status signature per tile so unchanged offline/starting
/// tiles never gratuitously bump `scene_rev` and invalidate healthy tokens (M6).
#[derive(Clone, Debug, PartialEq, Eq)]
struct TileLayoutSignature {
    binding: TileBinding,
    status: TileStatus,
    presented_size: (u32, u32),
    roi: Rect,
    rotation: SurfaceRotation,
}

struct RouterState {
    session: ControlSessionId,
    scene_rev: u64,
    layout_rev: u64,
    lease_rev: u64,
    focus_rev: u64,
    layout: SurfaceLayoutKind,
    main_tile: Option<TileId>,
    split_ratio: Option<f64>,
    border_px: u32,
    header_px: u32,
    canvas: (u32, u32),
    /// Active zoom state `(tile_id, optional region preset)`.
    zoomed: Option<(TileId, Option<String>)>,
    /// Saved pre-zoom layout so `surface_manage(op=restore)` returns cleanly.
    saved_before_zoom: Option<SavedLayoutSnapshot>,
    /// Active keyboard focus owner (`ActiveFocus`).
    active_focus: Option<ActiveFocus>,
    /// True only when focus was acquired via native pointer/click, sole initial Live
    /// direct tile, or explicit `surface_manage(focus)`. Explicit `surface_input`
    /// transfers `active_focus` for subsequent `surface_input(key/text)` without
    /// opening unaddressed native keyboard routing to that tile (M2).
    native_keyboard_focus_allowed: bool,
    /// Active mouse-button hold `(tile_id, last_canvas_pos)` tracked across streaming
    /// `move`/`release` commands so dragging across a higher-z PIP is rejected in place (M3).
    active_pointer_hold: Option<(TileId, (i32, i32))>,
    /// Atomically published `(SceneMap, proofs)` pair.
    published: Arc<PublishedScene>,
    /// Initial committed [`SceneMap`] of this `ControlSessionId`. Raw native coordinates
    /// are rejected only when the topmost z-order owner in `initial_scene` at `(x, y)`
    /// differs from the currently hit tile (reusing `SceneMap::topmost_tile_at`), so
    /// custom z-ordered overlays work natively and `restore` recovers original tiles (AS/M1).
    initial_scene: Arc<SceneMap>,
    /// Frozen per-tile `(outer_px, z, header_px)` captured from the canonical compiler
    /// (`compile_scene_map_checked`) so mid-session rotation or resolution changes
    /// refit strictly inside each tile's original `outer` slot instead of reshuffling
    /// sibling tiles (M1).
    frozen_slots: HashMap<TileId, (CustomTileRect, i32, Option<u32>)>,
    /// Last observed per-tile signature used to detect genuine state transitions (M6).
    last_tile_sigs: HashMap<TileId, TileLayoutSignature>,
    /// External tiles that have dispatched stateful input and may require `ReleaseAll` (M4).
    held_external_tiles: HashMap<TileId, Option<ProviderObservation>>,
    /// Per-tile latest frame sequence observed before/at the most recent mutating action
    /// so post-action evidence settlement rejects pre-action stale keepalives on that tile (R4-10).
    tile_action_watermarks: HashMap<TileId, u64>,
    /// Cached `layout_script` overrides (populated at startup or layout reload).
    script_rects: HashMap<TileId, (CustomTileRect, i32, Option<u32>)>,
}

impl RouterState {
    fn grant_initial_focus(&mut self, slots: &[RegisteredSurface]) {
        // Revision zero means no grant or explicit clear has ever occurred. Count
        // registered tiles, not just those visible in a zoomed scene.
        if self.focus_rev != 0 || self.active_focus.is_some() {
            return;
        }
        let mut direct = slots.iter().filter(|s| s.role == HitRole::Direct);
        if let Some(slot) = direct.next()
            && direct.next().is_none()
            && let Some(tile) = self.published.scene.tile(slot.tile_id.as_str())
            && tile.role == HitRole::Direct
            && tile.status == TileStatus::Live
        {
            self.focus_rev += 1;
            self.active_focus = Some(ActiveFocus {
                tile: tile.tile.clone(),
                binding: tile.binding.clone(),
                focus_rev: self.focus_rev,
                lease_rev: self.lease_rev,
            });
            self.native_keyboard_focus_allowed = true;
        }
    }
}

/// Unified host-side router for composable multi-surface SkyDive sessions.
pub struct SurfaceRouter {
    slots: Vec<RegisteredSurface>,
    layout_script: Option<LayoutScriptConfig>,
    local_emergency_stop: Option<Arc<dyn EmergencyStopPort>>,
    rt_handle: Handle,
    cancel: CancellationToken,
    baseline_seq: AtomicU64,
    native_tracker: std::sync::OnceLock<Arc<crate::tool_wiring::OperatorActionDeliveryTracker>>,
    state: RwLock<RouterState>,
}

impl SurfaceRouter {
    /// Constructs a [`SurfaceRouter`] from pre-built heterogeneous surface adapters.
    /// Runs `layout_script` eagerly when configured so invalid scripts fail fast at startup.
    pub async fn new(
        config: SurfaceRouterConfig,
        slots: Vec<RegisteredSurface>,
        local_emergency_stop: Option<Arc<dyn EmergencyStopPort>>,
        cancel: CancellationToken,
    ) -> Result<Self, String> {
        if slots.is_empty() {
            return Err("SurfaceRouter requires at least one surface tile".to_owned());
        }
        let rt_handle = Handle::current();

        // When a user `layout_script` is configured, wait briefly (up to 400 ms) for
        // fast sources to emit their first real frame so the script receives actual
        // native_size and Live status rather than placeholder dimensions (M6).
        if config.layout_script.is_some() {
            let deadline = Instant::now() + Duration::from_millis(400);
            while Instant::now() < deadline {
                let any_starting = slots
                    .iter()
                    .any(|s| s.rx.borrow().status() == TileStatus::Starting);
                if !any_starting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }

        let mut script_rects: HashMap<TileId, (CustomTileRect, i32, Option<u32>)> = HashMap::new();
        let initial_inputs = snapshot_tile_inputs(&slots, None, &script_rects);

        let compile_layout = if let Some(ref script_cfg) = config.layout_script {
            let merged =
                execute_layout_script_cancellable(script_cfg, config.canvas, &initial_inputs, &cancel)
                    .await?;
            for item in &merged {
                if let Some(rect) = item.custom_rect {
                    script_rects.insert(item.tile.clone(), (rect, item.z, item.header_px));
                }
            }
            SurfaceLayoutKind::Custom
        } else {
            config.layout
        };

        let (compiled_inputs, initial_proofs, initial_sigs) =
            snapshot_tile_inputs_with_meta(&slots, None, &script_rects);
        let compile_opts = SceneCompileOptions {
            session: ControlSessionId(1),
            layout_rev: 1,
            baseline_id: 1,
            canvas: config.canvas,
            layout: compile_layout,
            main_tile: config.main_tile.clone(),
            split_ratio: config.split_ratio,
            border_px: config.border_px,
            header_px: config.header_px,
        };
        // Delegate layout resolution strictly to the single canonical compiler
        // (`cua_brain::skydive::compile_scene_map_checked`) — zero parallel layout
        // resolver in `router.rs` — then freeze every tile's `outer` slot so mid-session
        // source rotations refit in place without shifting sibling tiles (AS / M1).
        let scene = Arc::new(compile_scene_map_checked(&compiled_inputs, &compile_opts)?);
        let effective_layout = scene.layout;
        let frozen_slots = capture_frozen_slots(&scene, slots.len());
        let initial_scene = Arc::clone(&scene);

        let published = Arc::new(PublishedScene {
            scene,
            proofs: initial_proofs,
        });

        let mut state = RouterState {
            session: ControlSessionId(1),
            scene_rev: 1,
            layout_rev: 1,
            lease_rev: 1,
            focus_rev: 0,
            layout: effective_layout,
            main_tile: config.main_tile,
            split_ratio: config.split_ratio,
            border_px: config.border_px,
            header_px: config.header_px,
            canvas: config.canvas,
            zoomed: None,
            saved_before_zoom: None,
            active_focus: None,
            native_keyboard_focus_allowed: false,
            active_pointer_hold: None,
            published,
            initial_scene,
            frozen_slots,
            last_tile_sigs: initial_sigs,
            held_external_tiles: HashMap::new(),
            tile_action_watermarks: HashMap::new(),
            script_rects,
        };
        state.grant_initial_focus(&slots);

        Ok(Self {
            slots,
            layout_script: config.layout_script,
            local_emergency_stop,
            rt_handle,
            cancel,
            baseline_seq: AtomicU64::new(1),
            native_tracker: std::sync::OnceLock::new(),
            state: RwLock::new(state),
        })
    }

    /// Returns the currently active immutable [`SceneMap`].
    #[must_use]
    pub fn current_scene(&self) -> Arc<SceneMap> {
        Arc::clone(
            &self
                .state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .published
                .scene,
        )
    }

    /// Returns true if any registered tile is a local desktop source.
    #[must_use]
    pub fn has_local_desktop(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.surface.kind() == SurfaceKind::LocalDesktop)
    }

    /// Returns true if at least one registered tile supports explicit `surface_input`
    /// control (non-read-only external controller). Pure camera/read-only sessions
    /// return `false` so `surface_input` is not needlessly exposed (M6).
    #[must_use]
    pub fn has_controllable_tile(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.role == HitRole::Direct && s.surface.control().is_some())
    }

    /// When the entire surface plan consists of a single required `RemoteDesktop` tile
    /// that assembled directly into `TileState::Offline` (e.g. permission disabled or
    /// target absent/offline), returns `(tile_id, reason)` so callers can fail fast
    /// before initiating paid SkyDive signaling.
    #[must_use]
    pub fn sole_required_remote_offline(&self) -> Option<(String, String)> {
        if self.slots.len() != 1 {
            return None;
        }
        let slot = &self.slots[0];
        if slot.surface.kind() != SurfaceKind::RemoteDesktop {
            return None;
        }
        match slot.rx.borrow().as_ref() {
            TileState::Offline { reason, .. } => Some((slot.tile_id.0.clone(), reason.clone())),
            _ => None,
        }
    }

    /// Snapshot the latest published source frame proof for one tile (never the compositor
    /// redraw sequence). Returns `(observation_id_str, numeric_id, is_placeholder_or_stale)`.
    #[must_use]
    pub fn operator_tile_snapshot(&self, tile_id: &str) -> Option<(String, Option<u64>, bool)> {
        self.operator_tile_snapshot_with_image(tile_id)
            .map(|(id, num, stale, _)| (id, num, stale))
    }

    /// Map each registered tile short ID (e.g. `P1`, `R1`, `D1`) to its canonical
    /// target identifier (`phone:<serial>`, `pve:...`, `display:...`) for accurate
    /// per-tile action delivery attribution on mixed-screen sessions.
    #[must_use]
    pub fn tile_target_map(&self) -> HashMap<String, String> {
        self.slots
            .iter()
            .map(|s| {
                let raw = s.surface.surface_id().as_str().trim();
                let canonical = if let Some(rest) = raw.strip_prefix("remote:") {
                    let lower = rest.to_ascii_lowercase();
                    if lower.starts_with("uu:")
                        || lower.starts_with("uu-device:")
                        || lower.starts_with("uuyc:")
                        || lower.starts_with("pve:")
                        || lower.starts_with("v42:")
                        || lower.starts_with("vnc:")
                    {
                        rest.to_owned()
                    } else {
                        raw.to_owned()
                    }
                } else {
                    raw.to_owned()
                };
                (s.tile_id.0.clone(), canonical)
            })
            .collect()
    }

    /// Attempt a high-resolution native PNG capture from the backing tile source
    /// (e.g. Android `adb exec-out screencap -p` instead of scaled H.264 stream frames).
    /// Returns `None` when the tile is missing, does not support native PNG capture,
    /// or native capture fails.
    pub async fn capture_tile_native_png(
        &self,
        tile_id: &str,
        cancel: CancellationToken,
    ) -> Option<Vec<u8>> {
        let surface = self
            .slots
            .iter()
            .find(|s| s.tile_id.0 == tile_id)
            .map(|s| Arc::clone(&s.surface))?;
        surface.capture_native_png(cancel).await
    }

    /// Snapshot the latest published source frame proof AND decoded live RGBA image for one tile.
    /// Returns `(observation_id_str, numeric_id, is_placeholder_or_stale, live_rgba)`.
    #[must_use]
    pub fn operator_tile_snapshot_with_image(
        &self,
        tile_id: &str,
    ) -> Option<(String, Option<u64>, bool, Option<Arc<RgbaImage>>)> {
        self.operator_tile_snapshot_with_meta(tile_id)
            .map(|(id, num, _at_ms, stale, img)| (id, num, stale, img))
    }

    /// Snapshot per-tile pre-action frame sequence watermarks (`tile_id -> seq`) for all tiles
    /// that received mutating input during this session (R4-10).
    #[must_use]
    pub fn tile_action_freshness_watermarks(&self) -> HashMap<String, u64> {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .tile_action_watermarks
            .iter()
            .map(|(tile, seq)| (tile.0.clone(), *seq))
            .collect()
    }

    fn record_tile_action_watermark(&self, tile_id: &TileId) {
        let seq = self
            .operator_tile_snapshot_with_meta(tile_id.as_str())
            .and_then(|(_, num, _, stale, _)| (!stale).then_some(num).flatten());
        if let Some(seq) = seq
            && let Ok(mut guard) = self.state.write()
        {
            let entry = guard
                .tile_action_watermarks
                .entry(tile_id.clone())
                .or_insert(seq);
            if seq > *entry {
                *entry = seq;
            }
        }
    }

    /// Snapshot the latest published source frame proof, true capture timestamp (`captured_at_ms`),
    /// and decoded live RGBA image for one tile without stamping `now` onto stale keepalives (R4-10).
    /// Returns `(observation_id_str, numeric_id, captured_at_ms, is_placeholder_or_stale, live_rgba)`.
    #[must_use]
    pub fn operator_tile_snapshot_with_meta(
        &self,
        tile_id: &str,
    ) -> Option<(String, Option<u64>, Option<u64>, bool, Option<Arc<RgbaImage>>)> {
        let slot = self.slots.iter().find(|s| s.tile_id.0 == tile_id)?;
        let raw_state = slot.rx.borrow().clone();
        let effective = apply_staleness_check(&raw_state, slot.stale_after, Instant::now());
        match effective.as_ref() {
            TileState::Live(frame) => {
                let (id_str, numeric) = match &frame.proof {
                    ProviderObservation::LocalE1 { observation_id, .. } => {
                        (observation_id.to_string(), Some(*observation_id))
                    }
                    ProviderObservation::AndroidPhone { serial, seq, .. } => {
                        (format!("phone:{serial}:{seq}"), Some(*seq))
                    }
                    ProviderObservation::RemoteBus {
                        target_id,
                        screenshot_id,
                        seq,
                        ..
                    } => (
                        screenshot_id
                            .clone()
                            .unwrap_or_else(|| format!("remote:{target_id}:{seq}")),
                        Some(*seq),
                    ),
                    ProviderObservation::Camera { seq } => (format!("camera:{seq}"), Some(*seq)),
                    ProviderObservation::Script { seq } => (format!("script:{seq}"), Some(*seq)),
                };
                Some((
                    id_str,
                    numeric,
                    Some(frame.captured_at_ms),
                    false,
                    Some(Arc::clone(&frame.image)),
                ))
            }
            _ => Some((String::new(), None, None, true, None)),
        }
    }

    /// Builds a concise, human-readable mosaic topology context snippet injected
    /// into SkyDive's bootstrap `context` (§5.2).
    #[must_use]
    pub fn build_context_summary(&self) -> String {
        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut lines = Vec::with_capacity(self.slots.len() + 3);
        lines.push(format!(
            "Multi-surface mosaic canvas ({}x{}, layout={}). Each tile has a top header tag [ID: Name].",
            guard.canvas.0,
            guard.canvas.1,
            guard.layout.as_str()
        ));
        for slot in &self.slots {
            let role_note = match slot.role {
                HitRole::Direct => match slot.surface.kind() {
                    SurfaceKind::LocalDesktop => "local desktop (mouse & keyboard)",
                    SurfaceKind::AndroidPhone => "Android phone (touch/tap/swipe & text)",
                    SurfaceKind::RemoteDesktop => "remote desktop (mouse & keyboard)",
                    SurfaceKind::Custom => "scripted interactive surface",
                    SurfaceKind::Camera => "read-only camera",
                },
                HitRole::ReadOnly => "READ-ONLY observation only (do not click)",
                HitRole::SelectOnly => "select-only thumbnail",
                HitRole::ProposalOnly => "proposal-only surface",
            };
            lines.push(format!(
                "- [{}] {} ({}): {}",
                slot.tile_id.as_str(),
                slot.label,
                slot.surface.kind().short_label(),
                role_note
            ));
        }
        let has_ext_input = self.has_controllable_tile();
        let has_any_direct = self.slots.iter().any(|s| s.role == HitRole::Direct);
        let rules = if !has_any_direct {
            "Rules: all tiles in this session are READ-ONLY observation surfaces (do not click or send input). \
             Use surface_manage(list/zoom/restore/reconnect) to inspect tiles."
        } else if has_ext_input {
            "Rules: clicks act ONLY inside a tile's active content (never on headers/borders/black bars). \
             Text/key input goes strictly to the tile marked KBD (click a controllable tile or call surface_manage focus first). \
             Gray tiles marked STALE/OFFLINE/HUMAN/RO are non-interactive. Use surface_manage(list/zoom/restore/focus) and surface_input when needed."
        } else {
            "Rules: clicks act ONLY inside a tile's active content (never on headers/borders/black bars). \
             Text/key input goes strictly to the tile marked KBD (click a controllable tile or call surface_manage focus first). \
             Gray tiles marked STALE/OFFLINE/HUMAN/RO are non-interactive. Use surface_manage(list/zoom/restore/focus) when needed."
        };
        lines.push(rules.to_owned());
        lines.join("\n")
    }

    /// Shuts down all background source tasks cleanly.
    pub async fn shutdown(&self) {
        self.cancel.cancel();
        for slot in &self.slots {
            slot.surface.shutdown().await;
        }
    }

    /// Composes one fresh mosaic frame synchronously from non-blocking `watch` slots.
    /// Slow, stale, or offline tiles render their in-place status badge without ever
    /// blocking healthy tiles or returning a global `focus_paused` sentinel (§3.3).
    fn compose_frame(
        &self,
        max_width: u32,
        max_height: u32,
        authoritative: bool,
    ) -> Result<CapturedVideoFrame, String> {
        let now = Instant::now();
        let mut live_states: Vec<Arc<TileState>> = Vec::with_capacity(self.slots.len());
        let mut decoded_images: HashMap<TileId, Arc<RgbaImage>> = HashMap::new();
        let mut status_notes: HashMap<TileId, String> = HashMap::new();

        for slot in &self.slots {
            let raw_state = slot.rx.borrow().clone();
            let effective_state = apply_staleness_check(&raw_state, slot.stale_after, now);
            if let Some(frame) = effective_state.latest_frame() {
                if let TileState::Stale { since, .. } = effective_state.as_ref() {
                    let secs = now.saturating_duration_since(*since).as_secs_f32();
                    status_notes.insert(slot.tile_id.clone(), format!("{secs:.1}s"));
                }
                // Zero-copy Arc clone: unzoomed tiles borrow directly into the composer.
                decoded_images.insert(slot.tile_id.clone(), Arc::clone(&frame.image));
            }
            live_states.push(effective_state);
        }

        let (scene, active_focus_id, obs_id, zoomed_crops, dropped_focus_tile) = {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            let target_w = max_width.min(guard.canvas.0).max(2) & !1;
            let target_h = max_height.min(guard.canvas.1).max(2) & !1;
            let canvas_changed = target_w != guard.canvas.0 || target_h != guard.canvas.1;
            let canvas = if canvas_changed {
                guard.canvas = (target_w, target_h);
                guard.frozen_slots.clear();
                (target_w, target_h)
            } else {
                guard.canvas
            };
            let use_frozen = guard.zoomed.is_none()
                && !canvas_changed
                && !guard.frozen_slots.is_empty()
                && guard.layout != SurfaceLayoutKind::Strip;

            let mut inputs = Vec::with_capacity(self.slots.len());
            let mut zoomed_crops: HashMap<TileId, (Rect, Rect)> = HashMap::new();
            let mut frame_proofs: HashMap<TileId, TileProofEntry> = HashMap::new();
            let mut geom_changed = false;
            let mut dropped_focus_tile: Option<TileId> = None;

            for (slot, state) in self.slots.iter().zip(live_states.iter()) {
                let status = state.status();
                let (binding, mut geom, proof, src_size) = if let Some(frame) = state.latest_frame()
                {
                    let sz = (frame.geometry.roi.width, frame.geometry.roi.height);
                    (
                        frame.binding.clone(),
                        (*frame.geometry).clone(),
                        Some(frame.proof.clone()),
                        sz,
                    )
                } else {
                    let fallback_sz = default_placeholder_size(slot.surface.kind());
                    (
                        TileBinding {
                            surface: slot.surface.surface_id().clone(),
                            domain: slot.surface.domain().clone(),
                            incarnation: 0,
                            geometry_rev: 0,
                        },
                        SourceGeometry::full_screen(fallback_sz.0, fallback_sz.1)
                            .with_rotation(slot.rotation),
                        None,
                        fallback_sz,
                    )
                };

                // Apply source-resolution zoom crop if this tile is currently zoomed (§3.2).
                if let Some((ref zoom_tid, ref region)) = guard.zoomed
                    && zoom_tid == &slot.tile_id
                {
                    let crop = resolve_zoom_region(geom.source_bounds, region.as_deref());
                    if crop != geom.source_bounds {
                        geom.roi = crop;
                        zoomed_crops.insert(slot.tile_id.clone(), (crop, geom.source_bounds));
                    }
                }

                // Compare full per-tile signature and ALWAYS store it (including Offline/Starting)
                // so a steadily offline tile never bumps `scene_rev` on subsequent frames (M6).
                let sig = TileLayoutSignature {
                    binding: binding.clone(),
                    status,
                    presented_size: geom.presented_size(),
                    roi: geom.roi,
                    rotation: geom.rotation,
                };
                if guard.last_tile_sigs.get(&slot.tile_id) != Some(&sig) {
                    geom_changed = true;
                    guard.last_tile_sigs.insert(slot.tile_id.clone(), sig);
                }
                if let Some(p) = proof {
                    frame_proofs.insert(
                        slot.tile_id.clone(),
                        TileProofEntry {
                            proof: p,
                            source_size: src_size,
                        },
                    );
                }

                // Clear focus if the focused tile is no longer live/direct (§3.3 & §4),
                // and remember it so any held inputs on that domain are released (M2).
                if guard
                    .active_focus
                    .as_ref()
                    .is_some_and(|f| f.tile == slot.tile_id)
                    && (status != TileStatus::Live || slot.role != HitRole::Direct)
                {
                    dropped_focus_tile = Some(slot.tile_id.clone());
                    guard.active_focus = None;
                    guard.native_keyboard_focus_allowed = false;
                    guard.focus_rev += 1;
                    geom_changed = true;
                }

                let (custom_rect, z, header_px) = if use_frozen
                    && let Some((r, sz, hp)) = guard.frozen_slots.get(&slot.tile_id)
                {
                    (Some(*r), *sz, *hp)
                } else if let Some((r, sz, hp)) = guard.script_rects.get(&slot.tile_id) {
                    (Some(*r), *sz, *hp)
                } else {
                    (slot.custom_rect, slot.z, slot.header_px)
                };

                inputs.push(TileLayoutInput {
                    tile: slot.tile_id.clone(),
                    label: slot.label.clone(),
                    kind: slot.surface.kind(),
                    binding,
                    role: slot.role,
                    status,
                    transform: ViewTransform::new(geom),
                    z,
                    custom_rect,
                    header_px,
                });
            }

            let obs_id = if authoritative {
                self.baseline_seq.fetch_add(1, Ordering::AcqRel) + 1
            } else {
                self.baseline_seq.load(Ordering::Acquire).max(1)
            };
            if geom_changed {
                guard.layout_rev += 1;
                guard.scene_rev += 1;
            }

            let (compile_layout, compile_main) = if let Some((ref z_tid, _)) = guard.zoomed {
                (SurfaceLayoutKind::Single, Some(z_tid.clone()))
            } else if use_frozen {
                (SurfaceLayoutKind::Custom, guard.main_tile.clone())
            } else {
                (guard.layout, guard.main_tile.clone())
            };

            let compile_opts = SceneCompileOptions {
                session: guard.session,
                layout_rev: guard.layout_rev,
                baseline_id: obs_id,
                canvas,
                layout: compile_layout,
                main_tile: compile_main,
                split_ratio: guard.split_ratio,
                border_px: guard.border_px,
                header_px: guard.header_px,
            };
            let scene = match compile_scene_map_checked(&inputs, &compile_opts) {
                Ok(mut s) => {
                    if use_frozen {
                        s.layout = guard.layout;
                    } else if guard.zoomed.is_none() && guard.frozen_slots.is_empty() {
                        guard.frozen_slots = capture_frozen_slots(&s, self.slots.len());
                    }
                    Arc::new(s)
                }
                Err(_) => Arc::clone(&guard.published.scene),
            };
            // Publish `(SceneMap, frame_proofs)` atomically so route_command never
            // pairs a SceneMap from frame N with an observation proof from frame N+1 (M1).
            guard.published = Arc::new(PublishedScene {
                scene: Arc::clone(&scene),
                proofs: frame_proofs,
            });
            guard.grant_initial_focus(&self.slots);
            let focus_id = guard.active_focus.as_ref().map(|f| f.tile.clone());
            (scene, focus_id, obs_id, zoomed_crops, dropped_focus_tile)
        };

        if let Some(dropped) = dropped_focus_tile {
            let _ = self.release_external_tile_if_held(&dropped);
        }

        // Apply source-resolution zoom crop mapped proportionally into the decoded image's
        // actual pixel grid so scaled thumbnails (e.g. 960x540 for a 1920x1080 logical source)
        // crop the exact matching sub-rectangle (M5).
        for (tid, (crop, source_bounds)) in zoomed_crops {
            if let Some(full_img) = decoded_images.get(&tid) {
                let (iw, ih) = full_img.dimensions();
                if iw > 0 && ih > 0 {
                    let sb_w = f64::from(source_bounds.width.max(1));
                    let sb_h = f64::from(source_bounds.height.max(1));
                    let rel_x = f64::from((crop.x - source_bounds.x).max(0)) / sb_w;
                    let rel_y = f64::from((crop.y - source_bounds.y).max(0)) / sb_h;
                    let rel_w = f64::from(crop.width.max(1)) / sb_w;
                    let rel_h = f64::from(crop.height.max(1)) / sb_h;
                    let sx = (rel_x * f64::from(iw))
                        .round()
                        .clamp(0.0, f64::from(iw.saturating_sub(1)))
                        as u32;
                    let sy = (rel_y * f64::from(ih))
                        .round()
                        .clamp(0.0, f64::from(ih.saturating_sub(1)))
                        as u32;
                    let sw = (rel_w * f64::from(iw))
                        .round()
                        .max(1.0)
                        .min(f64::from(iw.saturating_sub(sx)))
                        as u32;
                    let sh = (rel_h * f64::from(ih))
                        .round()
                        .max(1.0)
                        .min(f64::from(ih.saturating_sub(sy)))
                        as u32;
                    let cropped = imageops::crop_imm(full_img.as_ref(), sx, sy, sw, sh).to_image();
                    decoded_images.insert(tid, Arc::new(cropped));
                }
            }
        }

        let render_inputs: HashMap<TileId, MosaicTileRenderInput<'_>> = self
            .slots
            .iter()
            .map(|slot| {
                let img_ref = decoded_images.get(&slot.tile_id).map(Arc::as_ref);
                let note_ref = status_notes.get(&slot.tile_id).map(String::as_str);
                (
                    slot.tile_id.clone(),
                    MosaicTileRenderInput {
                        image: img_ref,
                        status_note: note_ref,
                    },
                )
            })
            .collect();

        let composed_rgba =
            MultiDisplayComposer::render_mosaic_rgba(&scene, &render_inputs, active_focus_id.as_ref());
        let (cw, ch) = composed_rgba.dimensions();
        let canvas_bounds = Rect {
            x: 0,
            y: 0,
            width: cw,
            height: ch,
        };

        let frame = if !authoritative {
            match rgba_to_i420(composed_rgba.as_raw(), cw, ch) {
                Ok(i420) => {
                    let mut f = CapturedVideoFrame::i420(0, canvas_bounds, cw, ch, i420);
                    f.observation_id = obs_id;
                    f.with_scene_map(scene)
                }
                Err(_) => {
                    let rgb = rgba_to_rgb24(composed_rgba.as_raw());
                    CapturedVideoFrame::rgb24(obs_id, canvas_bounds, cw, ch, rgb)
                        .with_scene_map(scene)
                }
            }
        } else {
            let rgb = rgba_to_rgb24(composed_rgba.as_raw());
            CapturedVideoFrame::rgb24(obs_id, canvas_bounds, cw, ch, rgb).with_scene_map(scene)
        };
        Ok(frame)
    }

    fn slot_by_id(&self, id: &TileId) -> Option<&RegisteredSurface> {
        self.slots
            .iter()
            .find(|s| s.tile_id.as_str().eq_ignore_ascii_case(id.as_str()))
    }

    fn mint_token(&self, scene: &SceneMap, tile: &TileMap, scene_rev: u64) -> Option<String> {
        if tile.role != HitRole::Direct || tile.status != TileStatus::Live {
            return None;
        }
        // Only mint explicit `surface_input` tokens for tiles backed by a live
        // `SurfaceControl` (local desktop tiles use native commands, read-only tiles
        // have no controller) (M6).
        let slot = self.slot_by_id(&tile.tile)?;
        slot.surface.control()?;
        let roi = tile.transform.source.roi;
        Some(format!(
            "s{}:r{}:t{}:i{}:g{}:{}x{}+{},{}",
            scene.session.0,
            scene_rev,
            tile.tile.as_str(),
            tile.binding.incarnation,
            tile.binding.geometry_rev,
            roi.width,
            roi.height,
            roi.x,
            roi.y
        ))
    }

    pub(crate) fn track_native_deliveries(&self, tracker: Arc<crate::tool_wiring::OperatorActionDeliveryTracker>) {
        let _ = self.native_tracker.set(tracker);
    }

    fn external_failure(command_id: &str, tile: &TileId, error: super::SurfaceError) -> SurfaceRouteDecision {
        if error.delivery == divekit_devices::DeliveryStatus::NotDispatched {
            return SurfaceRouteDecision::Rejected {
                result: CommandResult::failed(command_id, error.code).with_message(error.message),
                release_desktop_held: false,
            };
        }
        SurfaceRouteDecision::ExternalExecuted {
            result: CommandResult::interrupted(command_id, error.code)
                .with_message(error.message)
                .with_output(json!({ "tile": tile.as_str(), "delivery_status": error.delivery })),
            cursor: None,
            release_desktop_held: false,
        }
    }

    fn execute_external_action_sync(
        &self,
        command_id: &str,
        tile_id: &TileId,
        action: SurfaceAction,
        proof_entry: Option<&TileProofEntry>,
    ) -> Result<super::EffectReceipt, super::SurfaceError> {
        let slot = self.slot_by_id(tile_id).ok_or_else(|| {
            super::SurfaceError::new("unbound_surface", format!("tile {} not found", tile_id.as_str()))
        })?;
        let ctrl = slot.surface.control().ok_or_else(|| {
            super::SurfaceError::new(
                "read_only_surface",
                format!("tile {} has no input controller", tile_id.as_str()),
            )
        })?;
        let (proof, src_size) = match proof_entry {
            Some(entry) => (Some(entry.proof.clone()), entry.source_size),
            None => {
                let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                guard
                    .published
                    .proofs
                    .get(tile_id)
                    .map(|entry| (Some(entry.proof.clone()), entry.source_size))
                    .unwrap_or_else(|| (None, default_placeholder_size(slot.surface.kind())))
            }
        };
        let is_release = matches!(action, SurfaceAction::ReleaseAll);
        // M4: Record external tile as potentially holding state BEFORE invoking
        // `ctrl.execute` so an in-flight cancel/timeout still triggers `stop_owned`.
        if !is_release {
            self.record_tile_action_watermark(tile_id);
            if let Ok(mut guard) = self.state.write() {
                guard.held_external_tiles.insert(tile_id.clone(), proof.clone());
            }
        }
        let cancel = self.cancel.child_token();
        let res = self.block_on_surface(ctrl.execute(action, proof.as_ref(), src_size, cancel));
        if !is_release && let Some(tracker) = self.native_tracker.get() {
            use divekit_devices::DeliveryStatus;
            let (status, detail) = match &res {
                Ok(r) if r.accepted => (DeliveryStatus::Accepted, r.detail.clone()),
                Ok(r) => (DeliveryStatus::NotDispatched, r.detail.clone()),
                Err(err) => (err.delivery, Some(err.to_string())),
            };
            let target = match &proof {
                Some(ProviderObservation::AndroidPhone { serial, .. }) => format!("phone:{serial}"),
                Some(ProviderObservation::RemoteBus { target_id, .. }) => target_id.clone(),
                _ => slot.surface.surface_id().as_str().to_owned(),
            };
            tracker.record_device_delivery(command_id, &target, status, detail);
        }
        if is_release
            && res.is_ok()
            && !ctrl.has_held_state()
            && let Ok(mut guard) = self.state.write()
        {
            guard.held_external_tiles.remove(tile_id);
        }
        res
    }

    fn release_external_tile_if_held(&self, tile_id: &TileId) -> Result<bool, String> {
        let Some(slot) = self.slot_by_id(tile_id) else {
            return Ok(false);
        };
        let Some(ctrl) = slot.surface.control() else {
            return Ok(false);
        };
        let (proof, src_size) = {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            let held = guard.held_external_tiles.get(tile_id);
            if held.is_none() && !ctrl.has_held_state() {
                return Ok(false);
            }
            let size = guard.published.proofs.get(tile_id)
                .map(|e| e.source_size)
                .unwrap_or_else(|| default_placeholder_size(slot.surface.kind()));
            (held.cloned().flatten(), size)
        };
        match self.block_on_surface(ctrl.execute(
            SurfaceAction::ReleaseAll,
            proof.as_ref(),
            src_size,
            self.cancel.child_token(),
        )) {
            Ok(_) => {
                if !ctrl.has_held_state()
                    && let Ok(mut guard) = self.state.write()
                {
                    guard.held_external_tiles.remove(tile_id);
                }
                Ok(true)
            }
            Err(err) => Err(format!("{}: {}", tile_id.as_str(), err)),
        }
    }

    fn block_on_surface<F: std::future::Future>(&self, fut: F) -> F::Output {
        if Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| self.rt_handle.block_on(fut))
        } else {
            self.rt_handle.block_on(fut)
        }
    }
}

impl FrameSource for SurfaceRouter {
    fn capture_baseline(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        Box::pin(async move { self.compose_frame(max_width, max_height, true) })
    }

    fn capture_passive(
        &self,
        max_width: u32,
        max_height: u32,
    ) -> SessionFuture<'_, Result<CapturedVideoFrame, String>> {
        Box::pin(async move { self.compose_frame(max_width, max_height, false) })
    }

    fn switch_display(&self, monitor_id: &str) -> SessionFuture<'_, Result<(), String>> {
        let target = TileId::new(monitor_id);
        Box::pin(async move {
            let exists = self.slot_by_id(&target).is_some();
            if !exists {
                return Err(format!("unknown surface tile {:?}", target.as_str()));
            }
            let prev_focus = {
                self.state
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .active_focus
                    .as_ref()
                    .map(|f| f.tile.clone())
            };
            if let Some(prev) = prev_focus {
                self.release_external_tile_if_held(&prev)?;
            }
            {
                let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                guard.main_tile = Some(target.clone());
                guard.frozen_slots.clear();
                guard.active_pointer_hold = None;
                guard.active_focus = None;
                guard.native_keyboard_focus_allowed = false;
                guard.focus_rev += 1;
                guard.scene_rev += 1;
                guard.layout_rev += 1;
            }
            Ok(())
        })
    }
}

impl SurfaceDispatch for SurfaceRouter {
    fn sync_scene(&self, scene: Arc<SceneMap>) {
        if let Ok(mut guard) = self.state.write() {
            if !Arc::ptr_eq(&guard.published.scene, &scene) {
                let proofs = guard.published.proofs.clone();
                guard.published = Arc::new(PublishedScene { scene, proofs });
            }
        }
    }

    fn peek_local_binding(&self, parsed: &ParsedCommand, cursor: (i32, i32)) -> Option<String> {
        let (published, lease_rev, initial_scene, active_pointer_hold) = {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&guard.published),
                guard.lease_rev,
                Arc::clone(&guard.initial_scene),
                guard.active_pointer_hold.clone(),
            )
        };
        let scene = &published.scene;

        // Coordinate-free keyboard/text/release commands return None so any pending
        // local desktop batch segment flushes and settles focus BEFORE routing (M2).
        if is_keyboard_focus_command(parsed) || parsed.kind == CommandKind::Release {
            return None;
        }
        if parsed.kind == CommandKind::Drag {
            let points = parse_drag_points_unclamped(parsed, cursor);
            if points.len() < 2 {
                return None;
            }
            let (ticket, kind, _) = scene.hit_test_drag(&points, lease_rev).ok()?;
            if kind != SurfaceKind::LocalDesktop {
                return None;
            }
            if points
                .iter()
                .any(|&(px, py)| is_reassigned_point(&initial_scene, &ticket.tile, px, py))
            {
                return None;
            }
            let tile = scene.tile(ticket.tile.as_str())?;
            return Some(format!(
                "local:{}:{}",
                tile.tile.as_str(),
                tile.binding.geometry_rev
            ));
        }

        let (fx, fy) = extract_strict_xy(parsed, cursor)?;
        // M3: When a mouse hold is active, validate the streaming `move` segment against
        // higher-z PIP occluders so an occluded move flushes & rejects in place instead of
        // batching across the PIP!
        if parsed.kind == CommandKind::Move
            && let Some((ref held_tile, last_pos)) = active_pointer_hold
        {
            let Ok((ticket, kind, _)) = scene.hit_test_drag(&[last_pos, (fx, fy)], lease_rev) else {
                return None;
            };
            if kind != SurfaceKind::LocalDesktop
                || &ticket.tile != held_tile
                || is_reassigned_point(&initial_scene, &ticket.tile, fx, fy)
            {
                return None;
            }
            let tile = scene.tile(ticket.tile.as_str())?;
            return Some(format!(
                "local:{}:{}",
                tile.tile.as_str(),
                tile.binding.geometry_rev
            ));
        }

        match scene.hit_test(fx, fy, lease_rev) {
            Hit::Input { ticket, kind, .. } if kind == SurfaceKind::LocalDesktop => {
                if is_reassigned_point(&initial_scene, &ticket.tile, fx, fy) {
                    return None;
                }
                let tile = scene.tile(ticket.tile.as_str())?;
                Some(format!(
                    "local:{}:{}",
                    tile.tile.as_str(),
                    tile.binding.geometry_rev
                ))
            }
            _ => None,
        }
    }

    fn will_leave_local_desktop(&self, parsed: &ParsedCommand, cursor: (i32, i32)) -> bool {
        // Explicit `Release` is handled directly in `route_command` (returning either
        // `LocalDesktop` or `ExternalExecuted { release_desktop_held: true }`), so
        // returning false here avoids a duplicate MouseUp -> ReleaseAll -> MouseUp round-trip.
        if parsed.kind == CommandKind::Release || is_keyboard_focus_command(parsed) {
            return false;
        }
        let (published, lease_rev) = {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            (Arc::clone(&guard.published), guard.lease_rev)
        };
        let scene = &published.scene;
        if parsed.kind == CommandKind::Drag {
            let points = parse_drag_points_unclamped(parsed, cursor);
            if points.len() < 2 {
                return false;
            }
            return matches!(
                scene.hit_test_drag(&points, lease_rev),
                Ok((_, kind, _)) if kind != SurfaceKind::LocalDesktop
            );
        }
        if matches!(
            parsed.kind,
            CommandKind::Click | CommandKind::Hold | CommandKind::Scroll
        ) {
            let Some((fx, fy)) = extract_strict_xy(parsed, cursor) else {
                return false;
            };
            return match scene.hit_test(fx, fy, lease_rev) {
                Hit::Input { kind, .. } => kind != SurfaceKind::LocalDesktop,
                Hit::Select { .. } => parsed.kind == CommandKind::Click,
                Hit::Reject { .. } => false,
            };
        }
        false
    }

    fn route_command(
        &self,
        command_id: &str,
        parsed: &ParsedCommand,
        cursor: (i32, i32),
        clock: &MonotonicClock,
    ) -> SurfaceRouteDecision {
        let (
            published,
            lease_rev,
            current_focus,
            native_kbd_allowed,
            initial_scene,
            active_pointer_hold,
        ) = {
            let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(&guard.published),
                guard.lease_rev,
                guard.active_focus.clone(),
                guard.native_keyboard_focus_allowed,
                Arc::clone(&guard.initial_scene),
                guard.active_pointer_hold.clone(),
            )
        };
        let scene = &published.scene;
        let latest_proofs = &published.proofs;

        // 1) Coordinate-free keyboard/text/release commands obey strict ActiveFocus (§4).
        // Mouse-button `Hold` is NOT handled here — it flows into pointer hit-testing
        // so topmost z-order occlusion (PIP) is strictly enforced (M3).
        if parsed.kind == CommandKind::Release || is_keyboard_focus_command(parsed) {
            if parsed.kind == CommandKind::Release {
                if let Ok(mut guard) = self.state.write() {
                    guard.active_pointer_hold = None;
                }
                if let Err(err) = self.release_external_held_inputs() {
                    return SurfaceRouteDecision::Rejected {
                        result: CommandResult::failed(command_id, "release_failed")
                            .with_message(format!("Failed to release external held inputs: {err}")),
                        release_desktop_held: true,
                    };
                }
                if let Some(ref focus) = current_focus
                    && let Some(tile) = scene.tile(focus.tile.as_str())
                    && tile.kind == SurfaceKind::LocalDesktop
                    && let Some(entry) = latest_proofs.get(&tile.tile)
                    && let ProviderObservation::LocalE1 {
                        observation_id,
                        source_bounds,
                        ..
                    } = &entry.proof
                {
                    return SurfaceRouteDecision::LocalDesktop {
                        tile_id: tile.tile.clone(),
                        binding_key: format!(
                            "local:{}:{}",
                            tile.tile.as_str(),
                            tile.binding.geometry_rev
                        ),
                        e1_observation_id: *observation_id,
                        source_bounds: *source_bounds,
                        roi_bounds: tile.transform.source.roi,
                        content_rect: tile.content,
                        rotation: tile.transform.source.rotation,
                        cursor_hint: None,
                    };
                }
                return SurfaceRouteDecision::ExternalExecuted {
                    result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                        .with_message("Released external held inputs."),
                    cursor: None,
                    release_desktop_held: true,
                };
            }

            let Some(focus) = current_focus else {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::FocusRequired.code())
                        .with_message(
                            "No mosaic tile has keyboard focus (KBD). Click a controllable tile or call surface_manage(focus) first; refusing desktop fallback.",
                        ),
                    release_desktop_held: false,
                };
            };
            if !native_kbd_allowed {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::FocusRequired.code())
                        .with_message(
                            "Focus was acquired via explicit surface_input; use surface_input(key/text) or click / surface_manage(focus) before sending unaddressed native keyboard input.",
                        ),
                    release_desktop_held: false,
                };
            }

            let Some(tile) = scene.tile(focus.tile.as_str()) else {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::FocusRequired.code())
                        .with_message("Focused tile is no longer present in the active scene."),
                    release_desktop_held: true,
                };
            };
            if tile.role != HitRole::Direct {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::ReadOnlySurface.code())
                        .with_message("Focused tile is read-only; refusing keyboard input."),
                    release_desktop_held: true,
                };
            }
            if tile.status != TileStatus::Live {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(
                        command_id,
                        status_to_reject(tile.status).code(),
                    )
                    .with_message(format!(
                        "Focused tile {} is {:?}; refusing keyboard input.",
                        tile.tile.as_str(),
                        tile.status
                    )),
                    release_desktop_held: true,
                };
            }
            if tile.binding != focus.binding {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::StaleBinding.code())
                        .with_message("Focused tile binding changed; refocus before typing."),
                    release_desktop_held: true,
                };
            }

            if tile.kind == SurfaceKind::LocalDesktop {
                if let Some(entry) = latest_proofs.get(&tile.tile)
                    && let ProviderObservation::LocalE1 {
                        observation_id,
                        source_bounds,
                        ..
                    } = &entry.proof
                {
                    return SurfaceRouteDecision::LocalDesktop {
                        tile_id: tile.tile.clone(),
                        binding_key: format!(
                            "local:{}:{}",
                            tile.tile.as_str(),
                            tile.binding.geometry_rev
                        ),
                        e1_observation_id: *observation_id,
                        source_bounds: *source_bounds,
                        roi_bounds: tile.transform.source.roi,
                        content_rect: tile.content,
                        rotation: tile.transform.source.rotation,
                        cursor_hint: None,
                    };
                }
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, HitRejectReason::SurfaceStarting.code())
                        .with_message("Local desktop tile has not published an E1 observation yet."),
                    release_desktop_held: false,
                };
            }

            // External focused keyboard/text dispatch (phone/remote/script).
            let ext_action = match parsed.kind {
                CommandKind::Text => {
                    let text = parsed
                        .field("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    SurfaceAction::Text { text }
                }
                CommandKind::Press | CommandKind::Hold => {
                    let key = parsed
                        .field("key")
                        .or_else(|| parsed.field("keys"))
                        .and_then(|v| {
                            v.as_str().map(ToOwned::to_owned).or_else(|| {
                                v.as_array()
                                    .and_then(|a| a.first())
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned)
                            })
                        })
                        .unwrap_or_default();
                    if key.is_empty() {
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(command_id, "invalid_command")
                                .with_message("Keyboard press requires non-empty `key`."),
                            release_desktop_held: false,
                        };
                    }
                    SurfaceAction::Key { key }
                }
                CommandKind::Hotkey => {
                    let joined = parsed
                        .field("keys")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("+")
                        })
                        .or_else(|| parsed.field("key").and_then(Value::as_str).map(ToOwned::to_owned))
                        .unwrap_or_default();
                    if joined.is_empty() {
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(command_id, "invalid_command")
                                .with_message("Hotkey command requires non-empty `keys`."),
                            release_desktop_held: false,
                        };
                    }
                    SurfaceAction::Key { key: joined }
                }
                _ => unreachable!(),
            };

            return match self.execute_external_action_sync(
                command_id,
                &tile.tile,
                ext_action,
                latest_proofs.get(&tile.tile),
            ) {
                Ok(receipt) => SurfaceRouteDecision::ExternalExecuted {
                    result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                        .with_message(receipt.detail.unwrap_or_else(|| "external_key_ok".to_owned()))
                        .with_output(json!({
                            "tile": tile.tile.as_str(),
                            "effect": receipt.effect,
                            "forwarded_to_desktop": false,
                        })),
                    cursor: None,
                    release_desktop_held: false,
                },
                Err(err) => Self::external_failure(command_id, &tile.tile, err),
            };
        }

        // 2) Drag commands: share the single strict drag parser from `cua-brain` (AS1)
        // and validate every vertex + segment against higher-z occluders.
        if parsed.kind == CommandKind::Drag {
            let points = parse_drag_points_unclamped(parsed, cursor);
            if points.len() < 2 {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, "invalid_coordinates")
                        .with_message("Drag command missing valid integer coordinates."),
                    release_desktop_held: false,
                };
            }
            match scene.hit_test_drag(&points, lease_rev) {
                Ok((ticket, kind, mapped)) => {
                    if points
                        .iter()
                        .any(|&(px, py)| is_reassigned_point(&initial_scene, &ticket.tile, px, py))
                    {
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                "scene_reassigned_use_surface_input",
                            )
                            .with_message(format!(
                                "Drag coordinates overlap a region originally owned by another tile in this session; use explicit surface_input on tile {}.",
                                ticket.tile.as_str()
                            )),
                            release_desktop_held: false,
                        };
                    }
                    let prev_was_local = current_focus
                        .as_ref()
                        .and_then(|f| scene.tile(f.tile.as_str()))
                        .is_some_and(|t| t.kind == SurfaceKind::LocalDesktop);
                    if kind == SurfaceKind::LocalDesktop {
                        // Only release external domains that actually hold state (M4: zero broadcast; propagate errors).
                        if let Err(err) = self.release_external_held_inputs() {
                            // M2: Domain switch failed because previous external domain refused release;
                            // revoke unaddressed native keyboard eligibility so the next batch's bare text
                            // cannot leak back into the stale external focus.
                            if let Ok(mut guard) = self.state.write() {
                                guard.native_keyboard_focus_allowed = false;
                            }
                            return SurfaceRouteDecision::Rejected {
                                result: CommandResult::failed(command_id, "release_failed")
                                    .with_message(format!(
                                        "Failed to release held external input before switching to local desktop: {err}"
                                    )),
                                release_desktop_held: false,
                            };
                        }
                        if let Some(tile) = scene.tile(ticket.tile.as_str())
                            && let Some(entry) = latest_proofs.get(&tile.tile)
                            && let ProviderObservation::LocalE1 {
                                observation_id,
                                source_bounds,
                                ..
                            } = &entry.proof
                        {
                            return SurfaceRouteDecision::LocalDesktop {
                                tile_id: tile.tile.clone(),
                                binding_key: format!(
                                    "local:{}:{}",
                                    tile.tile.as_str(),
                                    tile.binding.geometry_rev
                                ),
                                e1_observation_id: *observation_id,
                                source_bounds: *source_bounds,
                                roi_bounds: tile.transform.source.roi,
                                content_rect: tile.content,
                                rotation: tile.transform.source.rotation,
                                cursor_hint: None,
                            };
                        }
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                HitRejectReason::SurfaceStarting.code(),
                            )
                            .with_message("Local desktop tile has no E1 observation yet."),
                            release_desktop_held: false,
                        };
                    }
                    // External tiles execute a straight start->end Swipe; if the caller
                    // passed a multi-point polyline, verify the executed straight chord
                    // does not cut through a higher-z PIP occluder (M3).
                    if points.len() > 2
                        && let Err((reason, occ_tile)) =
                            scene.hit_test_drag(&[points[0], *points.last().unwrap()], lease_rev)
                    {
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(command_id, reason.code()).with_message(
                                format!(
                                    "External straight-chord swipe rejected ({:?}, tile={:?}): direct path crosses an occluder.",
                                    reason,
                                    occ_tile.as_ref().map(TileId::as_str)
                                ),
                            ),
                            release_desktop_held: false,
                        };
                    }
                    let first = mapped[0];
                    let last = *mapped.last().unwrap_or(&first);
                    let duration_ms = parsed
                        .field("duration_ms")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(300);
                    match self.execute_external_action_sync(
                        command_id,
                        &ticket.tile,
                        SurfaceAction::Swipe {
                            x1: first.x,
                            y1: first.y,
                            x2: last.x,
                            y2: last.y,
                            duration_ms,
                        },
                        latest_proofs.get(&ticket.tile),
                    ) {
                        Ok(receipt) => {
                            self.grant_focus(&ticket, true);
                            SurfaceRouteDecision::ExternalExecuted {
                                result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                    .with_message(
                                        receipt.detail.unwrap_or_else(|| "external_drag_ok".to_owned()),
                                    )
                                    .with_output(json!({
                                        "tile": ticket.tile.as_str(),
                                        "effect": receipt.effect,
                                        "forwarded_to_desktop": false,
                                    })),
                                cursor: Some((last.canvas_x, last.canvas_y)),
                                release_desktop_held: prev_was_local,
                            }
                        }
                        Err(err) => Self::external_failure(command_id, &ticket.tile, err),
                    }
                }
                Err((reason, tile)) => SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, reason.code()).with_message(format!(
                        "Drag rejected ({:?}, tile={:?}); never forwarded across tiles or desktop.",
                        reason,
                        tile.as_ref().map(TileId::as_str)
                    )),
                    release_desktop_held: false,
                },
            }
        } else {
            // 3) Point commands: Move / Click / Scroll / mouse Hold — strict non-clamping coordinate extraction!
            let Some((fx, fy)) = extract_strict_xy(parsed, cursor) else {
                return SurfaceRouteDecision::Rejected {
                    result: CommandResult::failed(command_id, "invalid_coordinates")
                        .with_message("Pointer command contains missing or non-numeric coordinate."),
                    release_desktop_held: false,
                };
            };

            // M3: Streaming `hold -> move -> release` PIP occlusion guard!
            // If a mouse button is currently held on a tile, verify the segment from
            // `last_pos` to `(fx, fy)` never crosses a higher-z occluder or leaves the tile.
            if parsed.kind == CommandKind::Move
                && let Some((ref held_tile, last_pos)) = active_pointer_hold
            {
                match scene.hit_test_drag(&[last_pos, (fx, fy)], lease_rev) {
                    Ok((ticket, kind, _))
                        if &ticket.tile == held_tile
                            && kind == SurfaceKind::LocalDesktop
                            && !is_reassigned_point(&initial_scene, &ticket.tile, fx, fy) =>
                    {
                        if let Ok(mut guard) = self.state.write() {
                            guard.active_pointer_hold = Some((held_tile.clone(), (fx, fy)));
                        }
                    }
                    Ok(_) => {
                        if let Ok(mut guard) = self.state.write() {
                            guard.active_pointer_hold = None;
                        }
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                HitRejectReason::CrossTileDrag.code(),
                            )
                            .with_message(format!(
                                "Pointer move to ({fx}, {fy}) during active mouse hold left tile {} or hit a reassigned region; releasing held button in place.",
                                held_tile.as_str()
                            )),
                            release_desktop_held: true,
                        };
                    }
                    Err((reason, occ_tile)) => {
                        if let Ok(mut guard) = self.state.write() {
                            guard.active_pointer_hold = None;
                        }
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(command_id, reason.code()).with_message(
                                format!(
                                    "Pointer move from ({}, {}) to ({fx}, {fy}) during active mouse hold rejected ({:?}, tile={:?}); releasing held button in place.",
                                    last_pos.0,
                                    last_pos.1,
                                    reason,
                                    occ_tile.as_ref().map(TileId::as_str)
                                ),
                            ),
                            release_desktop_held: true,
                        };
                    }
                }
            }

            match scene.hit_test(fx, fy, lease_rev) {
                Hit::Select { tile, .. } => {
                    if parsed.kind == CommandKind::Click {
                        SurfaceRouteDecision::ViewChanged {
                            result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                .with_message(format!("Selected surface tile {}", tile.as_str()))
                                .with_output(json!({
                                    "selected_tile": tile.as_str(),
                                    "forwarded_to_desktop": false,
                                })),
                            target_tile: tile,
                            cursor: Some((fx, fy)),
                        }
                    } else if parsed.kind == CommandKind::Move {
                        SurfaceRouteDecision::ExternalExecuted {
                            result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                .with_message("Moved cursor over select-only thumbnail."),
                            cursor: Some((fx, fy)),
                            release_desktop_held: false,
                        }
                    } else {
                        SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                HitRejectReason::SelectOnlySurface.code(),
                            )
                            .with_message("Scroll/hold is not supported on select-only thumbnails."),
                            release_desktop_held: false,
                        }
                    }
                }
                Hit::Reject { reason, tile } => {
                    if parsed.kind == CommandKind::Move && scene.contains_canvas_point(fx, fy) {
                        return SurfaceRouteDecision::ExternalExecuted {
                            result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                .with_message("Moved virtual cursor inside mosaic canvas."),
                            cursor: Some((fx, fy)),
                            release_desktop_held: false,
                        };
                    }
                    SurfaceRouteDecision::Rejected {
                        result: CommandResult::failed(command_id, reason.code()).with_message(
                            format!(
                                "Pointer command at ({fx}, {fy}) rejected ({:?}, tile={:?}); no desktop fallback.",
                                reason,
                                tile.as_ref().map(TileId::as_str)
                            ),
                        ),
                        release_desktop_held: false,
                    }
                }
                Hit::Input {
                    ticket,
                    point,
                    kind,
                } => {
                    // M1 guard: within the same ControlSessionId, refuse raw native coordinates
                    // on pixels originally owned by a different tile after zoom/layout change.
                    if parsed.kind != CommandKind::Move
                        && is_reassigned_point(&initial_scene, &ticket.tile, fx, fy)
                    {
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                "scene_reassigned_use_surface_input",
                            )
                            .with_message(format!(
                                "Canvas point ({fx}, {fy}) originally belonged to a different tile in this session; use surface_input with a fresh token for tile {}.",
                                ticket.tile.as_str()
                            )),
                            release_desktop_held: false,
                        };
                    }

                    let prev_was_local = current_focus
                        .as_ref()
                        .and_then(|f| scene.tile(f.tile.as_str()))
                        .is_some_and(|t| t.kind == SurfaceKind::LocalDesktop);

                    if kind == SurfaceKind::LocalDesktop {
                        // M4: zero broadcast on ordinary desktop move/scroll; only release
                        // actual held external domains on focus-changing click/hold, propagating failure.
                        if matches!(parsed.kind, CommandKind::Click | CommandKind::Hold)
                            && let Err(err) = self.release_external_held_inputs()
                        {
                            // M2: Revoke unaddressed native keyboard eligibility when switching
                            // to desktop fails so subsequent bare text never leaks to old external focus.
                            if let Ok(mut guard) = self.state.write() {
                                guard.native_keyboard_focus_allowed = false;
                            }
                            return SurfaceRouteDecision::Rejected {
                                result: CommandResult::failed(command_id, "release_failed")
                                    .with_message(format!(
                                        "Failed to release held external input before switching to local desktop: {err}"
                                    )),
                                release_desktop_held: false,
                            };
                        }
                        if let Some(tile) = scene.tile(ticket.tile.as_str())
                            && let Some(entry) = latest_proofs.get(&tile.tile)
                            && let ProviderObservation::LocalE1 {
                                observation_id,
                                source_bounds,
                                ..
                            } = &entry.proof
                        {
                            if parsed.kind == CommandKind::Hold
                                && let Ok(mut guard) = self.state.write()
                            {
                                guard.active_pointer_hold = Some((tile.tile.clone(), (fx, fy)));
                            }
                            return SurfaceRouteDecision::LocalDesktop {
                                tile_id: tile.tile.clone(),
                                binding_key: format!(
                                    "local:{}:{}",
                                    tile.tile.as_str(),
                                    tile.binding.geometry_rev
                                ),
                                e1_observation_id: *observation_id,
                                source_bounds: *source_bounds,
                                roi_bounds: tile.transform.source.roi,
                                content_rect: tile.content,
                                rotation: tile.transform.source.rotation,
                                cursor_hint: None,
                            };
                        }
                        return SurfaceRouteDecision::Rejected {
                            result: CommandResult::failed(
                                command_id,
                                HitRejectReason::SurfaceStarting.code(),
                            )
                            .with_message("Local desktop tile has not published an E1 observation yet."),
                            release_desktop_held: false,
                        };
                    }

                    // Hover on touch/external devices only updates virtual cursor (no touch event, §4).
                    if parsed.kind == CommandKind::Move {
                        return SurfaceRouteDecision::ExternalExecuted {
                            result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                .with_message(format!(
                                    "Moved virtual cursor over tile {} ({}, {}).",
                                    ticket.tile.as_str(),
                                    point.x,
                                    point.y
                                )),
                            cursor: Some((fx, fy)),
                            release_desktop_held: false,
                        };
                    }

                    let action = match parsed.kind {
                        CommandKind::Click => {
                            let button = parsed
                                .field("button")
                                .and_then(Value::as_str)
                                .unwrap_or("left")
                                .to_owned();
                            let count = parsed
                                .field("clicks")
                                .or_else(|| parsed.field("count"))
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(1);
                            SurfaceAction::Tap {
                                x: point.x,
                                y: point.y,
                                button,
                                count,
                            }
                        }
                        CommandKind::Hold => {
                            let duration_ms = parsed
                                .field("duration_ms")
                                .and_then(Value::as_u64)
                                .and_then(|v| u32::try_from(v).ok())
                                .unwrap_or(650);
                            SurfaceAction::LongPress {
                                x: point.x,
                                y: point.y,
                                duration_ms,
                            }
                        }
                        CommandKind::Scroll => {
                            let dx = parsed
                                .field("scrollX")
                                .or_else(|| parsed.field("delta_x"))
                                .or_else(|| parsed.field("dx"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0) as i32;
                            let dy = parsed
                                .field("scrollY")
                                .or_else(|| parsed.field("delta_y"))
                                .or_else(|| parsed.field("dy"))
                                .and_then(Value::as_i64)
                                .unwrap_or(0) as i32;
                            SurfaceAction::Scroll {
                                x: point.x,
                                y: point.y,
                                delta_x: dx,
                                delta_y: dy,
                            }
                        }
                        _ => {
                            return SurfaceRouteDecision::Rejected {
                                result: CommandResult::failed(command_id, "unsupported_command")
                                    .with_message("Unsupported pointer command on external tile."),
                                release_desktop_held: false,
                            };
                        }
                    };

                    let grants_focus = matches!(parsed.kind, CommandKind::Click | CommandKind::Hold);
                    match self.execute_external_action_sync(
                        command_id,
                        &ticket.tile,
                        action,
                        latest_proofs.get(&ticket.tile),
                    ) {
                        Ok(receipt) => {
                            if grants_focus {
                                self.grant_focus(&ticket, true);
                            }
                            SurfaceRouteDecision::ExternalExecuted {
                                result: CommandResult::succeeded(command_id, clock.next_ntp_ms())
                                    .with_message(
                                        receipt.detail.unwrap_or_else(|| "external_action_ok".to_owned()),
                                    )
                                    .with_output(json!({
                                        "tile": ticket.tile.as_str(),
                                        "target_x": point.x,
                                        "target_y": point.y,
                                        "effect": receipt.effect,
                                        "forwarded_to_desktop": false,
                                    })),
                                cursor: Some((fx, fy)),
                                release_desktop_held: prev_was_local && grants_focus,
                            }
                        }
                        Err(err) => Self::external_failure(command_id, &ticket.tile, err),
                    }
                }
            }
        }
    }

    fn on_local_desktop_command_succeeded(&self, tile_id: &TileId, grants_focus: bool) {
        self.record_tile_action_watermark(tile_id);
        if !grants_focus {
            return;
        }
        let prev_external = {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(tile) = guard.published.scene.tile(tile_id.as_str()).cloned() {
                let changed = guard
                    .active_focus
                    .as_ref()
                    .is_none_or(|f| f.tile != tile.tile || f.binding != tile.binding);
                guard.native_keyboard_focus_allowed = true;
                if changed {
                    let prev = guard
                        .active_focus
                        .as_ref()
                        .filter(|f| f.tile != tile.tile)
                        .map(|f| f.tile.clone());
                    guard.focus_rev += 1;
                    guard.scene_rev += 1;
                    guard.active_focus = Some(ActiveFocus {
                        tile: tile.tile,
                        binding: tile.binding,
                        focus_rev: guard.focus_rev,
                        lease_rev: guard.lease_rev,
                    });
                    prev
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(prev) = prev_external {
            let _ = self.release_external_tile_if_held(&prev);
        }
    }

    fn on_local_desktop_command_failed(&self, _tile_id: &TileId, attempted_focus: bool) {
        let prev_external = {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            guard.active_pointer_hold = None;
            if attempted_focus {
                let prev = guard.active_focus.take().map(|f| f.tile);
                guard.native_keyboard_focus_allowed = false;
                guard.focus_rev += 1;
                guard.scene_rev += 1;
                prev
            } else {
                None
            }
        };
        if let Some(prev) = prev_external {
            let _ = self.release_external_tile_if_held(&prev);
        }
    }

    fn release_external_held_inputs(&self) -> Result<usize, String> {
        let mut count = 0usize;
        let mut errors = Vec::new();
        for slot in &self.slots {
            match self.release_external_tile_if_held(&slot.tile_id) {
                Ok(released) => count += usize::from(released),
                Err(err) => errors.push(format!("{}: {}", slot.tile_id.as_str(), err)),
            }
        }
        if errors.is_empty() {
            Ok(count)
        } else {
            Err(errors.join("; "))
        }
    }

    fn active_focus(&self) -> Option<ActiveFocus> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active_focus
            .clone()
    }
}

impl SurfaceRouter {
    fn grant_focus(
        &self,
        ticket: &cua_brain::skydive::RouteTicket,
        allow_native_keyboard: bool,
    ) -> u64 {
        let (prev_tile, rev) = {
            let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
            let changed = guard
                .active_focus
                .as_ref()
                .is_none_or(|f| f.tile != ticket.tile || f.binding != ticket.binding);
            guard.native_keyboard_focus_allowed = allow_native_keyboard;
            if changed {
                let prev = guard
                    .active_focus
                    .as_ref()
                    .filter(|f| f.tile != ticket.tile)
                    .map(|f| f.tile.clone());
                guard.focus_rev += 1;
                guard.scene_rev += 1;
                guard.active_focus = Some(ActiveFocus {
                    tile: ticket.tile.clone(),
                    binding: ticket.binding.clone(),
                    focus_rev: guard.focus_rev,
                    lease_rev: guard.lease_rev,
                });
                (prev, guard.scene_rev)
            } else {
                (None, guard.scene_rev)
            }
        };
        if let Some(prev) = prev_tile {
            let _ = self.release_external_tile_if_held(&prev);
        }
        rev
    }
}

impl SurfaceToolController for SurfaceRouter {
    fn manage(
        &self,
        req: SurfaceManageRequest,
    ) -> SessionFuture<'_, Result<Value, (String, String)>> {
        Box::pin(async move {
            match req.op.as_str() {
                "list" | "status" => {
                    let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                    let scene = Arc::clone(&guard.published.scene);
                    let rev = guard.scene_rev;
                    let focus = guard.active_focus.as_ref().map(|f| f.tile.as_str().to_owned());
                    let page_size = 8usize;
                    let page = req.page.unwrap_or(1).max(1) as usize;
                    let start = (page - 1) * page_size;
                    let view_ready = scene.tiles.iter().any(|t| t.status == TileStatus::Live);
                    let control_ready = scene.tiles.iter().any(|t| {
                        self.slot_by_id(&t.tile).is_some_and(|slot| {
                            is_tile_control_ready(slot, t, &scene, &guard.initial_scene)
                        })
                    });
                    let all_tiles: Vec<Value> = scene
                        .tiles
                        .iter()
                        .map(|t| {
                            let token = self.mint_token(&scene, t, rev);
                            json!({
                                "id": t.tile.as_str(),
                                "label": t.label,
                                "kind": t.kind.as_str(),
                                "role": t.role.as_str(),
                                "status": t.status.as_str(),
                                "rect": [t.content.x, t.content.y, t.content.width, t.content.height],
                                "token": token,
                            })
                        })
                        .collect();
                    let next_page = (start + page_size < all_tiles.len()).then_some(page + 1);
                    let slice: Vec<Value> = all_tiles
                        .into_iter()
                        .skip(start)
                        .take(page_size)
                        .collect();
                    Ok(json!({
                        "rev": rev,
                        "layout": guard.layout.as_str(),
                        "zoomed": guard.zoomed.as_ref().map(|(id, r)| json!({"tile": id.as_str(), "region": r})),
                        "view_ready": view_ready,
                        "control_ready": control_ready,
                        "focus": focus,
                        "next_page": next_page,
                        "tiles": slice,
                    }))
                }
                "focus" => {
                    let tile_name = req.tile.ok_or_else(|| {
                        ("invalid_arguments".to_owned(), "focus requires `tile`".to_owned())
                    })?;
                    let (expected_rev, prev_tile, tile) = {
                        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                        let expected = require_matching_rev(req.rev, guard.scene_rev)?;
                        let tile = guard
                            .published
                            .scene
                            .tile(&tile_name)
                            .cloned()
                            .ok_or_else(|| {
                                ("not_found".to_owned(), format!("unknown tile {tile_name:?}"))
                            })?;
                        if tile.role != HitRole::Direct {
                            return Err((
                                HitRejectReason::ReadOnlySurface.code().to_owned(),
                                format!("tile {tile_name:?} is not directly controllable"),
                            ));
                        }
                        if tile.status != TileStatus::Live {
                            return Err((
                                status_to_reject(tile.status).code().to_owned(),
                                format!("tile {tile_name:?} is {:?}", tile.status),
                            ));
                        }
                        let prev = guard
                            .active_focus
                            .as_ref()
                            .filter(|f| f.tile != tile.tile)
                            .map(|f| f.tile.clone());
                        (expected, prev, tile)
                    };
                    // M4: Release previous held external tile BEFORE committing the focus switch
                    // and propagate release failure loudly instead of swallowing it.
                    if let Some(prev) = prev_tile {
                        if let Err(err) = self.release_external_tile_if_held(&prev) {
                            if let Ok(mut guard) = self.state.write() {
                                guard.native_keyboard_focus_allowed = false;
                            }
                            return Err(("release_failed".to_owned(), err));
                        }
                    }
                    let (new_rev, token, ctrl_ready) = {
                        let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                        require_matching_rev(Some(expected_rev), guard.scene_rev)?;
                        guard.focus_rev += 1;
                        guard.scene_rev += 1;
                        guard.native_keyboard_focus_allowed = true;
                        guard.active_focus = Some(ActiveFocus {
                            tile: tile.tile.clone(),
                            binding: tile.binding.clone(),
                            focus_rev: guard.focus_rev,
                            lease_rev: guard.lease_rev,
                        });
                        let token = self.mint_token(&guard.published.scene, &tile, guard.scene_rev);
                        let ctrl_ready = self
                            .slot_by_id(&tile.tile)
                            .is_some_and(|slot| {
                                is_tile_control_ready(
                                    slot,
                                    &tile,
                                    &guard.published.scene,
                                    &guard.initial_scene,
                                )
                            });
                        (guard.scene_rev, token, ctrl_ready)
                    };
                    Ok(json!({
                        "rev": new_rev,
                        "view_ready": true,
                        "control_ready": ctrl_ready,
                        "focus": tile.tile.as_str(),
                        "token": token,
                    }))
                }
                "zoom" => {
                    let tile_name = req.tile.ok_or_else(|| {
                        ("invalid_arguments".to_owned(), "zoom requires `tile`".to_owned())
                    })?;
                    let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                    require_matching_rev(req.rev, guard.scene_rev)?;
                    let target = guard
                        .published
                        .scene
                        .tile(&tile_name)
                        .cloned()
                        .ok_or_else(|| {
                            ("not_found".to_owned(), format!("unknown tile {tile_name:?}"))
                        })?;
                    let next_zoomed = Some((target.tile.clone(), req.region.clone()));
                    let (inputs, proofs, sigs) = snapshot_tile_inputs_with_meta(
                        &self.slots,
                        next_zoomed.as_ref(),
                        &guard.script_rects,
                    );
                    let next_layout_rev = guard.layout_rev + 1;
                    let compile_opts = SceneCompileOptions {
                        session: guard.session,
                        layout_rev: next_layout_rev,
                        baseline_id: self.baseline_seq.load(Ordering::Acquire).max(1),
                        canvas: guard.canvas,
                        layout: SurfaceLayoutKind::Single,
                        main_tile: Some(target.tile.clone()),
                        split_ratio: guard.split_ratio,
                        border_px: guard.border_px,
                        header_px: guard.header_px,
                    };
                    let compiled = compile_scene_map_checked(&inputs, &compile_opts)
                        .map_err(|err| ("invalid_layout".to_owned(), err))?;
                    if guard.saved_before_zoom.is_none() {
                        guard.saved_before_zoom = Some(SavedLayoutSnapshot {
                            layout: guard.layout,
                            main_tile: guard.main_tile.clone(),
                            split_ratio: guard.split_ratio,
                            zoomed_tile: guard.zoomed.clone(),
                            frozen_slots: guard.frozen_slots.clone(),
                        });
                    }
                    guard.zoomed = next_zoomed;
                    guard.active_pointer_hold = None;
                    guard.layout_rev = next_layout_rev;
                    guard.scene_rev += 1;
                    guard.last_tile_sigs = sigs;
                    let control_ready = compiled.tiles.iter().any(|t| {
                        self.slot_by_id(&t.tile).is_some_and(|slot| {
                            is_tile_control_ready(slot, t, &compiled, &guard.initial_scene)
                        })
                    });
                    guard.published = Arc::new(PublishedScene {
                        scene: Arc::new(compiled),
                        proofs,
                    });
                    Ok(json!({
                        "rev": guard.scene_rev,
                        "view_ready": target.status == TileStatus::Live,
                        "control_ready": control_ready,
                        "zoomed_tile": target.tile.as_str(),
                        "region": req.region.unwrap_or_else(|| "full".to_owned()),
                    }))
                }
                "restore" => {
                    let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                    require_matching_rev(req.rev, guard.scene_rev)?;
                    let (next_layout, next_main, next_ratio, next_zoomed, next_frozen) =
                        if let Some(ref saved) = guard.saved_before_zoom {
                            (
                                saved.layout,
                                saved.main_tile.clone(),
                                saved.split_ratio,
                                saved.zoomed_tile.clone(),
                                saved.frozen_slots.clone(),
                            )
                        } else {
                            (
                                guard.layout,
                                guard.main_tile.clone(),
                                guard.split_ratio,
                                None,
                                guard.frozen_slots.clone(),
                            )
                        };
                    let use_frozen = next_zoomed.is_none()
                        && !next_frozen.is_empty()
                        && next_layout != SurfaceLayoutKind::Strip;
                    let (compile_layout, compile_main) = if let Some((ref z_tid, _)) = next_zoomed {
                        (SurfaceLayoutKind::Single, Some(z_tid.clone()))
                    } else if use_frozen {
                        (SurfaceLayoutKind::Custom, next_main.clone())
                    } else {
                        (next_layout, next_main.clone())
                    };
                    let effective_rects = if use_frozen {
                        &next_frozen
                    } else {
                        &guard.script_rects
                    };
                    let (inputs, proofs, sigs) = snapshot_tile_inputs_with_meta(
                        &self.slots,
                        next_zoomed.as_ref(),
                        effective_rects,
                    );
                    let next_layout_rev = guard.layout_rev + 1;
                    let compile_opts = SceneCompileOptions {
                        session: guard.session,
                        layout_rev: next_layout_rev,
                        baseline_id: self.baseline_seq.load(Ordering::Acquire).max(1),
                        canvas: guard.canvas,
                        layout: compile_layout,
                        main_tile: compile_main,
                        split_ratio: next_ratio,
                        border_px: guard.border_px,
                        header_px: guard.header_px,
                    };
                    let mut compiled = compile_scene_map_checked(&inputs, &compile_opts)
                        .map_err(|err| ("invalid_layout".to_owned(), err))?;
                    if use_frozen {
                        compiled.layout = next_layout;
                    }
                    guard.saved_before_zoom = None;
                    guard.layout = next_layout;
                    guard.main_tile = next_main;
                    guard.split_ratio = next_ratio;
                    guard.zoomed = next_zoomed;
                    guard.frozen_slots = if use_frozen {
                        next_frozen
                    } else {
                        capture_frozen_slots(&compiled, self.slots.len())
                    };
                    guard.active_pointer_hold = None;
                    guard.layout_rev = next_layout_rev;
                    guard.scene_rev += 1;
                    guard.last_tile_sigs = sigs;
                    let view_ready = compiled.tiles.iter().any(|t| t.status == TileStatus::Live);
                    let control_ready = compiled.tiles.iter().any(|t| {
                        self.slot_by_id(&t.tile).is_some_and(|slot| {
                            is_tile_control_ready(slot, t, &compiled, &guard.initial_scene)
                        })
                    });
                    guard.published = Arc::new(PublishedScene {
                        scene: Arc::new(compiled),
                        proofs,
                    });
                    Ok(json!({
                        "rev": guard.scene_rev,
                        "layout": guard.layout.as_str(),
                        "view_ready": view_ready,
                        "control_ready": control_ready,
                    }))
                }
                "layout" => {
                    let layout_str = req.layout.ok_or_else(|| {
                        ("invalid_arguments".to_owned(), "layout requires `layout`".to_owned())
                    })?;
                    let new_layout = SurfaceLayoutKind::parse(&layout_str).ok_or_else(|| {
                        (
                            "invalid_arguments".to_owned(),
                            format!("unsupported layout {layout_str:?}"),
                        )
                    })?;
                    // M6: Validate `rev` BEFORE running any `layout_script` so stale calls
                    // can never trigger external scripts or silently mutate state!
                    let (expected_rev, canvas, existing_script_rects) = {
                        let g = self.state.read().unwrap_or_else(|e| e.into_inner());
                        let expected = require_matching_rev(req.rev, g.scene_rev)?;
                        (expected, g.canvas, g.script_rects.clone())
                    };
                    let candidate_script_rects = if new_layout == SurfaceLayoutKind::Custom
                        && let Some(ref script_cfg) = self.layout_script
                    {
                        let inputs = snapshot_tile_inputs(&self.slots, None, &existing_script_rects);
                        let merged = execute_layout_script_cancellable(
                            script_cfg,
                            canvas,
                            &inputs,
                            &self.cancel,
                        )
                        .await
                        .map_err(|e| ("layout_script_failed".to_owned(), e))?;
                        let mut next_rects = HashMap::new();
                        for item in merged {
                            if let Some(r) = item.custom_rect {
                                next_rects.insert(item.tile, (r, item.z, item.header_px));
                            }
                        }
                        Some(next_rects)
                    } else {
                        None
                    };

                    let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                    // Re-verify rev under write lock in case a concurrent change raced with layout_script.
                    require_matching_rev(Some(expected_rev), guard.scene_rev)?;
                    let effective_rects = candidate_script_rects
                        .as_ref()
                        .unwrap_or(&guard.script_rects);
                    let (inputs, proofs, sigs) =
                        snapshot_tile_inputs_with_meta(&self.slots, None, effective_rects);
                    let next_main = req
                        .tile
                        .map(TileId::new)
                        .or_else(|| guard.main_tile.clone());
                    let next_layout_rev = guard.layout_rev + 1;
                    let compile_opts = SceneCompileOptions {
                        session: guard.session,
                        layout_rev: next_layout_rev,
                        baseline_id: self.baseline_seq.load(Ordering::Acquire).max(1),
                        canvas: guard.canvas,
                        layout: new_layout,
                        main_tile: next_main.clone(),
                        split_ratio: guard.split_ratio,
                        border_px: guard.border_px,
                        header_px: guard.header_px,
                    };
                    // Compile BEFORE mutating state via the single canonical compiler so invalid
                    // custom/script layouts keep the previous SceneMap intact and fail loudly (AS/M6).
                    // A08: If `layout_script` already ran before compilation failed, report
                    // `layout_script_invalid_layout` (post-dispatch uncertain) rather than
                    // reusing pre-dispatch `invalid_layout`.
                    let invalid_layout_code = if candidate_script_rects.is_some() {
                        "layout_script_invalid_layout"
                    } else {
                        "invalid_layout"
                    };
                    let compiled = compile_scene_map_checked(&inputs, &compile_opts)
                        .map_err(|err| (invalid_layout_code.to_owned(), err))?;
                    let resolved_layout = compiled.layout;
                    if let Some(next_rects) = candidate_script_rects {
                        guard.script_rects = next_rects;
                    }
                    guard.zoomed = None;
                    guard.saved_before_zoom = None;
                    guard.layout = resolved_layout;
                    guard.main_tile = next_main;
                    guard.frozen_slots = capture_frozen_slots(&compiled, self.slots.len());
                    guard.active_pointer_hold = None;
                    guard.layout_rev = next_layout_rev;
                    guard.scene_rev += 1;
                    guard.last_tile_sigs = sigs;
                    let view_ready = compiled.tiles.iter().any(|t| t.status == TileStatus::Live);
                    let control_ready = compiled.tiles.iter().any(|t| {
                        self.slot_by_id(&t.tile).is_some_and(|slot| {
                            is_tile_control_ready(slot, t, &compiled, &guard.initial_scene)
                        })
                    });
                    guard.published = Arc::new(PublishedScene {
                        scene: Arc::new(compiled),
                        proofs,
                    });
                    Ok(json!({
                        "rev": guard.scene_rev,
                        "layout": guard.layout.as_str(),
                        "view_ready": view_ready,
                        "control_ready": control_ready,
                    }))
                }
                "reconnect" => {
                    // M6: `reconnect` is a Transition op and MUST verify `rev` first so stale
                    // calls reject cleanly with `refresh_required`.
                    let (rev, initial_scene, scene) = {
                        let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                        let expected = require_matching_rev(req.rev, guard.scene_rev)?;
                        (
                            expected,
                            Arc::clone(&guard.initial_scene),
                            Arc::clone(&guard.published.scene),
                        )
                    };
                    let target_slots: Vec<&RegisteredSurface> = if let Some(tile_name) = req.tile {
                        let tid = TileId::new(tile_name);
                        let slot = self.slot_by_id(&tid).ok_or_else(|| {
                            ("not_found".to_owned(), format!("unknown tile {:?}", tid.as_str()))
                        })?;
                        vec![slot]
                    } else {
                        self.slots.iter().collect()
                    };
                    // M6: Only request refresh on adapters that support live refresh; static
                    // disabled/unavailable stubs honestly report `refresh_requested: false`.
                    let now = Instant::now();
                    let mut all_live = true;
                    let mut any_view_ready = false;
                    let mut any_control_ready = false;
                    let mut any_refresh_requested = false;
                    let mut tile_reports = Vec::with_capacity(target_slots.len());
                    for slot in target_slots {
                        let supports_refresh = slot.surface.supports_refresh();
                        if supports_refresh {
                            slot.surface.request_refresh(RefreshCause::Reconnect);
                            any_refresh_requested = true;
                        }
                        let raw = slot.rx.borrow().clone();
                        let eff = apply_staleness_check(&raw, slot.stale_after, now);
                        let status = eff.status();
                        let reason: Option<&str> = match eff.as_ref() {
                            TileState::Offline { reason, .. }
                            | TileState::Stale { reason, .. }
                            | TileState::HumanTakeover { reason, .. }
                            | TileState::Revoked { reason } => Some(reason.as_str()),
                            _ => None,
                        };
                        let tile_live = status == TileStatus::Live;
                        let tile_ctrl = tile_live
                            && scene.tile(slot.tile_id.as_str()).is_some_and(|t| {
                                is_tile_control_ready(slot, t, &scene, &initial_scene)
                            });
                        if !tile_live {
                            all_live = false;
                        }
                        any_view_ready |= tile_live;
                        any_control_ready |= tile_ctrl;
                        tile_reports.push(json!({
                            "id": slot.tile_id.as_str(),
                            "status": status.as_str(),
                            "refresh_requested": supports_refresh,
                            "reason": reason,
                            "view_ready": tile_live,
                            "control_ready": tile_ctrl,
                        }));
                    }
                    Ok(json!({
                        "rev": rev,
                        "refresh_requested": any_refresh_requested,
                        "reconnected": all_live,
                        "view_ready": any_view_ready,
                        "control_ready": any_control_ready,
                        "tiles": tile_reports,
                    }))
                }
                other => Err((
                    "invalid_arguments".to_owned(),
                    format!("unsupported surface_manage op {other:?}"),
                )),
            }
        })
    }

    fn input(
        &self,
        req: SurfaceInputRequest,
    ) -> SessionFuture<'_, Result<Value, (String, String)>> {
        Box::pin(async move {
            let (published, rev, lease_rev, focus) = {
                let guard = self.state.read().unwrap_or_else(|e| e.into_inner());
                (
                    Arc::clone(&guard.published),
                    guard.scene_rev,
                    guard.lease_rev,
                    guard.active_focus.clone(),
                )
            };
            let scene = &published.scene;

            let tile = scene.tile(&req.tile).cloned().ok_or_else(|| {
                ("not_found".to_owned(), format!("unknown tile {:?}", req.tile))
            })?;
            let expected_token = self.mint_token(scene, &tile, rev).ok_or_else(|| {
                (
                    HitRejectReason::ReadOnlySurface.code().to_owned(),
                    format!("tile {:?} is not controllable via surface_input in its current state", req.tile),
                )
            })?;
            if req.token != expected_token {
                return Err((
                    "refresh_required".to_owned(),
                    "tile token does not match the current scene revision/binding; call surface_manage(list)"
                        .to_owned(),
                ));
            }

            // Key / text via surface_input must match active keyboard focus (§6).
            if matches!(req.op.as_str(), "key" | "text")
                && focus.as_ref().is_none_or(|f| f.tile != tile.tile)
            {
                return Err((
                    HitRejectReason::FocusRequired.code().to_owned(),
                    format!(
                        "tile {:?} does not hold keyboard focus; call surface_manage(focus) first",
                        req.tile
                    ),
                ));
            }

            let grants_focus = matches!(req.op.as_str(), "tap" | "long_press" | "swipe");
            let action = match req.op.as_str() {
                "tap" => {
                    let (Some(nx), Some(ny)) = (req.x, req.y) else {
                        return Err((
                            "invalid_arguments".to_owned(),
                            "tap requires numeric x and y in [0, 1000]".to_owned(),
                        ));
                    };
                    let pt = tile
                        .unproject_norm1000(scene.canvas, nx, ny)
                        .map_err(|r| (r.code().to_owned(), "coordinates outside [0, 1000]".to_owned()))?;
                    if scene.is_tile_point_occluded(&tile.tile, pt.canvas_x, pt.canvas_y) {
                        return Err((
                            HitRejectReason::OccludedDrag.code().to_owned(),
                            "target point is occluded by a higher-z overlay tile".to_owned(),
                        ));
                    }
                    SurfaceAction::Tap {
                        x: pt.x,
                        y: pt.y,
                        button: "left".to_owned(),
                        count: 1,
                    }
                }
                "long_press" => {
                    let (Some(nx), Some(ny)) = (req.x, req.y) else {
                        return Err((
                            "invalid_arguments".to_owned(),
                            "long_press requires numeric x and y in [0, 1000]".to_owned(),
                        ));
                    };
                    let pt = tile
                        .unproject_norm1000(scene.canvas, nx, ny)
                        .map_err(|r| (r.code().to_owned(), "coordinates outside [0, 1000]".to_owned()))?;
                    if scene.is_tile_point_occluded(&tile.tile, pt.canvas_x, pt.canvas_y) {
                        return Err((
                            HitRejectReason::OccludedDrag.code().to_owned(),
                            "target point is occluded by a higher-z overlay tile".to_owned(),
                        ));
                    }
                    SurfaceAction::LongPress {
                        x: pt.x,
                        y: pt.y,
                        duration_ms: req.duration_ms.unwrap_or(650),
                    }
                }
                "swipe" => {
                    let (Some(nx1), Some(ny1), Some(nx2), Some(ny2)) =
                        (req.x, req.y, req.x2, req.y2)
                    else {
                        return Err((
                            "invalid_arguments".to_owned(),
                            "swipe requires numeric x, y, x2, y2 in [0, 1000]".to_owned(),
                        ));
                    };
                    let p1 = tile
                        .unproject_norm1000(scene.canvas, nx1, ny1)
                        .map_err(|r| (r.code().to_owned(), "start point outside [0, 1000]".to_owned()))?;
                    let p2 = tile
                        .unproject_norm1000(scene.canvas, nx2, ny2)
                        .map_err(|r| (r.code().to_owned(), "end point outside [0, 1000]".to_owned()))?;
                    // M3: Check full segment against higher-z PIP occluders, not just endpoints!
                    match scene.hit_test_drag(
                        &[(p1.canvas_x, p1.canvas_y), (p2.canvas_x, p2.canvas_y)],
                        lease_rev,
                    ) {
                        Ok((ticket, _, _)) if ticket.tile == tile.tile => {}
                        Ok(_) => {
                            return Err((
                                HitRejectReason::OccludedDrag.code().to_owned(),
                                "swipe path enters a different or higher-z overlay tile".to_owned(),
                            ));
                        }
                        Err((reason, _)) => {
                            return Err((
                                reason.code().to_owned(),
                                "swipe path is occluded by a higher-z overlay tile".to_owned(),
                            ));
                        }
                    }
                    SurfaceAction::Swipe {
                        x1: p1.x,
                        y1: p1.y,
                        x2: p2.x,
                        y2: p2.y,
                        duration_ms: req.duration_ms.unwrap_or(300),
                    }
                }
                "key" => {
                    let key = req.value.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                        ("invalid_arguments".to_owned(), "key op requires non-empty `value`".to_owned())
                    })?;
                    SurfaceAction::Key { key }
                }
                "text" => {
                    let text = req.value.ok_or_else(|| {
                        ("invalid_arguments".to_owned(), "text op requires `value`".to_owned())
                    })?;
                    SurfaceAction::Text { text }
                }
                other => {
                    return Err((
                        "unsupported_operation".to_owned(),
                        format!("surface_input op {other:?} is not supported on tile {:?}", req.tile),
                    ));
                }
            };

            let slot = self.slot_by_id(&tile.tile).ok_or_else(|| {
                ("not_found".to_owned(), format!("tile {:?} missing", req.tile))
            })?;
            let Some(ctrl) = slot.surface.control() else {
                return Err((
                    HitRejectReason::ReadOnlySurface.code().to_owned(),
                    format!(
                        "tile {:?} uses native desktop commands or is read-only",
                        req.tile
                    ),
                ));
            };
            let (proof, src_size) = published
                .proofs
                .get(&tile.tile)
                .map(|entry| (Some(entry.proof.clone()), entry.source_size))
                .unwrap_or_else(|| (None, default_placeholder_size(slot.surface.kind())));
            // M4: Mark tile held BEFORE dispatching external side-effect so cancellation
            // mid-flight still triggers `stop_owned` during emergency stop.
            self.record_tile_action_watermark(&tile.tile);
            if let Ok(mut guard) = self.state.write() {
                guard.held_external_tiles.insert(tile.tile.clone(), proof.clone());
            }
            let receipt = ctrl
                .execute(action, proof.as_ref(), src_size, self.cancel.child_token())
                .await
                .map_err(|e| match e.delivery {
                    divekit_devices::DeliveryStatus::Unknown => ("unknown_delivery".to_owned(), e.to_string()),
                    divekit_devices::DeliveryStatus::Accepted | divekit_devices::DeliveryStatus::ExecutedWithEvidence => {
                        ("delivered_cleanup_unconfirmed".to_owned(), e.to_string())
                    }
                    divekit_devices::DeliveryStatus::NotDispatched => (e.code, e.message),
                })?;
            // M2: Explicit tool `surface_input(tap/long_press/swipe)` transfers `active_focus`
            // for subsequent explicit `surface_input(key/text)` WITHOUT opening unaddressed
            // native keyboard routing to this tile (`allow_native_keyboard = false`).
            let final_rev = if grants_focus {
                let ticket = cua_brain::skydive::RouteTicket {
                    session: scene.session,
                    layout_rev: scene.layout_rev,
                    baseline_id: scene.baseline_id,
                    lease_rev,
                    focus_rev: focus.as_ref().map(|f| f.focus_rev),
                    tile: tile.tile.clone(),
                    binding: tile.binding.clone(),
                };
                self.grant_focus(&ticket, false)
            } else {
                rev
            };
            Ok(json!({
                "tile": tile.tile.as_str(),
                "rev": final_rev,
                "accepted": receipt.accepted,
                "effect": receipt.effect,
                "detail": receipt.detail,
            }))
        })
    }
}

impl EmergencyStopPort for SurfaceRouter {
    fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
        Box::pin(async move {
            let held_snapshot: HashSet<TileId> = {
                let mut guard = self.state.write().unwrap_or_else(|e| e.into_inner());
                guard.active_pointer_hold = None;
                guard.held_external_tiles.keys().cloned().collect()
            };

            // M4: Execute local E1 emergency stop IMMEDIATELY FIRST so slow or stuck
            // external action scripts can never delay releasing local desktop keys/mouse.
            let mut local_report = if let Some(ref local_stop) = self.local_emergency_stop {
                match local_stop.emergency_stop().await {
                    Ok(report) => Some(report),
                    Err(err) => Some(StopReport {
                        latched_epoch: divekit_contract::ExecutionEpoch(0),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: false,
                        cleanup_error: Some(format!("local_e1: {err}")),
                    }),
                }
            } else {
                None
            };

            // M4: Concurrently stop all external control domains that hold state or had
            // an in-flight action attempted/cancelled, propagating honest `confirmed` and
            // `in_flight_unknown`.
            let ext_futs: Vec<_> = self
                .slots
                .iter()
                .filter_map(|slot| {
                    let ctrl = slot.surface.control()?;
                    if ctrl.has_held_state() || held_snapshot.contains(&slot.tile_id) {
                        let tid = slot.tile_id.clone();
                        Some(async move { (tid, ctrl.stop_owned().await) })
                    } else {
                        None
                    }
                })
                .collect();
            let ext_results = futures::future::join_all(ext_futs).await;

            let mut errors = Vec::new();
            let mut confirmed_tiles = Vec::new();
            let mut any_in_flight_unknown = false;
            for (tid, res) in ext_results {
                match res {
                    Ok(receipt) => {
                        if receipt.in_flight_unknown {
                            any_in_flight_unknown = true;
                        }
                        if receipt.confirmed {
                            confirmed_tiles.push(tid);
                        } else {
                            errors.push(format!(
                                "{}: {}",
                                tid.as_str(),
                                receipt
                                    .detail
                                    .unwrap_or_else(|| "stop not confirmed".to_owned())
                            ));
                        }
                    }
                    Err(err) => {
                        any_in_flight_unknown = true;
                        errors.push(format!("{}: {err}", tid.as_str()));
                    }
                }
            }
            if !confirmed_tiles.is_empty()
                && let Ok(mut guard) = self.state.write()
            {
                for tid in confirmed_tiles {
                    guard.held_external_tiles.remove(&tid);
                }
            }

            if let Some(mut report) = local_report.take() {
                if any_in_flight_unknown {
                    report.in_flight_unknown = true;
                }
                if !errors.is_empty() {
                    report.cleanup_confirmed = false;
                    report.cleanup_error = Some(match report.cleanup_error {
                        Some(existing) => format!("{existing}; {}", errors.join("; ")),
                        None => errors.join("; "),
                    });
                }
                return Ok(report);
            }
            Ok(StopReport {
                latched_epoch: divekit_contract::ExecutionEpoch(0),
                applied_prefix: 0,
                in_flight_unknown: any_in_flight_unknown,
                cleanup_confirmed: errors.is_empty(),
                cleanup_error: (!errors.is_empty()).then(|| errors.join("; ")),
            })
        })
    }
}

fn require_matching_rev(req_rev: Option<u64>, current_rev: u64) -> Result<u64, (String, String)> {
    match req_rev {
        Some(expected) if expected == current_rev => Ok(expected),
        Some(expected) => Err((
            "refresh_required".to_owned(),
            format!("stale rev {expected}; current rev is {current_rev}"),
        )),
        None => Err((
            "refresh_required".to_owned(),
            format!("missing required `rev`; current rev is {current_rev}"),
        )),
    }
}

fn is_keyboard_focus_command(parsed: &ParsedCommand) -> bool {
    match parsed.kind {
        CommandKind::Press | CommandKind::Hotkey | CommandKind::Text => true,
        CommandKind::Hold => {
            // Mouse-button `Hold` (has `button`, or has no `key`/`keys`) is a pointer
            // command subject to topmost z-order hit-testing, NOT a keyboard focus command (M3).
            parsed.field("button").is_none()
                && (parsed.field("key").is_some() || parsed.field("keys").is_some())
        }
        _ => false,
    }
}

fn capture_frozen_slots(
    scene: &SceneMap,
    total_slots: usize,
) -> HashMap<TileId, (CustomTileRect, i32, Option<u32>)> {
    if scene.layout == SurfaceLayoutKind::Strip || scene.tiles.len() != total_slots {
        return HashMap::new();
    }
    scene
        .tiles
        .iter()
        .map(|t| {
            (
                t.tile.clone(),
                (
                    CustomTileRect::Pixels {
                        x: t.outer.x,
                        y: t.outer.y,
                        w: t.outer.width,
                        h: t.outer.height,
                    },
                    t.z,
                    Some(t.header.height),
                ),
            )
        })
        .collect()
}

fn is_tile_control_ready(
    slot: &RegisteredSurface,
    tile: &TileMap,
    current_scene: &SceneMap,
    initial_scene: &SceneMap,
) -> bool {
    if tile.role != HitRole::Direct || tile.status != TileStatus::Live {
        return false;
    }
    if tile.kind != SurfaceKind::LocalDesktop {
        return slot.surface.control().is_some();
    }
    if tile.content.width == 0 || tile.content.height == 0 {
        return false;
    }
    let cx = (tile.content.x + tile.content.width / 2) as i32;
    let cy = (tile.content.y + tile.content.height / 2) as i32;
    let x0 = tile.content.x as i32;
    let y0 = tile.content.y as i32;
    let x1 = (tile.content.x + tile.content.width - 1) as i32;
    let y1 = (tile.content.y + tile.content.height - 1) as i32;
    let samples = [(cx, cy), (x0, y0), (x1, y0), (x0, y1), (x1, y1)];
    samples.iter().any(|&(px, py)| {
        current_scene
            .topmost_tile_at(px, py)
            .is_some_and(|top| top.tile == tile.tile)
            && !is_reassigned_point(initial_scene, &tile.tile, px, py)
    })
}

fn is_reassigned_point(
    initial_scene: &SceneMap,
    current_tile: &TileId,
    x: i32,
    y: i32,
) -> bool {
    initial_scene
        .topmost_tile_at(x, y)
        .is_some_and(|orig| &orig.tile != current_tile)
}

fn snapshot_tile_inputs(
    slots: &[RegisteredSurface],
    zoomed: Option<&(TileId, Option<String>)>,
    script_rects: &HashMap<TileId, (CustomTileRect, i32, Option<u32>)>,
) -> Vec<TileLayoutInput> {
    snapshot_tile_inputs_with_meta(slots, zoomed, script_rects).0
}

fn snapshot_tile_inputs_with_meta(
    slots: &[RegisteredSurface],
    zoomed: Option<&(TileId, Option<String>)>,
    script_rects: &HashMap<TileId, (CustomTileRect, i32, Option<u32>)>,
) -> (
    Vec<TileLayoutInput>,
    HashMap<TileId, TileProofEntry>,
    HashMap<TileId, TileLayoutSignature>,
) {
    let mut inputs = Vec::with_capacity(slots.len());
    let mut proofs = HashMap::new();
    let mut sigs = HashMap::new();
    for slot in slots {
        let state = slot.rx.borrow().clone();
        let status = state.status();
        let (binding, mut geom, proof_opt, src_size) = if let Some(frame) = state.latest_frame() {
            let sz = (frame.geometry.roi.width, frame.geometry.roi.height);
            (
                frame.binding.clone(),
                (*frame.geometry).clone(),
                Some(frame.proof.clone()),
                sz,
            )
        } else {
            let sz = default_placeholder_size(slot.surface.kind());
            (
                TileBinding {
                    surface: slot.surface.surface_id().clone(),
                    domain: slot.surface.domain().clone(),
                    incarnation: 0,
                    geometry_rev: 0,
                },
                SourceGeometry::full_screen(sz.0, sz.1).with_rotation(slot.rotation),
                None,
                sz,
            )
        };
        if let Some((z_tid, region)) = zoomed
            && z_tid == &slot.tile_id
        {
            geom.roi = resolve_zoom_region(geom.source_bounds, region.as_deref());
        }
        sigs.insert(
            slot.tile_id.clone(),
            TileLayoutSignature {
                binding: binding.clone(),
                status,
                presented_size: geom.presented_size(),
                roi: geom.roi,
                rotation: geom.rotation,
            },
        );
        if let Some(p) = proof_opt {
            proofs.insert(
                slot.tile_id.clone(),
                TileProofEntry {
                    proof: p,
                    source_size: src_size,
                },
            );
        }
        let (custom_rect, z, header_px) = if let Some((r, sz, hp)) =
            script_rects.get(&slot.tile_id)
        {
            (Some(*r), *sz, *hp)
        } else {
            (slot.custom_rect, slot.z, slot.header_px)
        };
        inputs.push(TileLayoutInput {
            tile: slot.tile_id.clone(),
            label: slot.label.clone(),
            kind: slot.surface.kind(),
            binding,
            role: slot.role,
            status,
            transform: ViewTransform::new(geom),
            z,
            custom_rect,
            header_px,
        });
    }
    (inputs, proofs, sigs)
}

fn apply_staleness_check(
    state: &Arc<TileState>,
    stale_after: Option<Duration>,
    now: Instant,
) -> Arc<TileState> {
    if let TileState::Live(frame) = state.as_ref()
        && let Some(limit) = stale_after
        && now.saturating_duration_since(frame.received_at) > limit
    {
        return Arc::new(TileState::Stale {
            last_frame: Some(Arc::clone(frame)),
            reason: format!("no fresh frame for >{} ms", limit.as_millis()),
            since: frame.received_at,
        });
    }
    Arc::clone(state)
}

fn default_placeholder_size(kind: SurfaceKind) -> (u32, u32) {
    match kind {
        SurfaceKind::AndroidPhone => (1080, 2400),
        SurfaceKind::LocalDesktop | SurfaceKind::RemoteDesktop => (1920, 1080),
        SurfaceKind::Camera | SurfaceKind::Custom => (1280, 720),
    }
}

fn status_to_reject(status: TileStatus) -> HitRejectReason {
    match status {
        TileStatus::Starting => HitRejectReason::SurfaceStarting,
        TileStatus::Stale => HitRejectReason::SurfaceStale,
        TileStatus::Offline => HitRejectReason::SurfaceOffline,
        TileStatus::HumanTakeover => HitRejectReason::HumanTakeover,
        TileStatus::Revoked => HitRejectReason::SurfaceRevoked,
        TileStatus::Live => HitRejectReason::OutsideTileContent,
    }
}

fn rgba_to_rgb24(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((rgba.len() / 4) * 3);
    for px in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&px[..3]);
    }
    rgb
}

fn extract_strict_xy(parsed: &ParsedCommand, cursor: (i32, i32)) -> Option<(i32, i32)> {
    let x_val = parsed.field("x");
    let y_val = parsed.field("y");
    if x_val.is_none() && y_val.is_none() {
        return Some(cursor);
    }
    // Reject partial coordinates (missing one axis) or non-numeric strings (no silent clamping!).
    let x = value_to_strict_i32(x_val?)?;
    let y = value_to_strict_i32(y_val?)?;
    Some((x, y))
}

fn value_to_strict_i32(val: &Value) -> Option<i32> {
    if let Some(i) = val.as_i64() {
        i32::try_from(i).ok()
    } else if let Some(f) = val.as_f64() {
        f.is_finite().then_some(f.round() as i32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{SurfaceControl, TileFrame, TileSource};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use cua_brain::contracts::{E1ActionReceipt, E1ActionStatus};
    use cua_brain::skydive::{
        AutoElapsedConfirmation, ControlDomain, DispatcherConfig, E1ControlSink, ReadyCommand,
        SkydiveDispatcher, SkydiveToolExecutor, SurfaceId, SurfaceToolExecutor, ToolRouter,
    };
    use divekit_contract::{CoreAction, ExecutionEpoch};

    struct CountingE1Sink {
        calls: Arc<AtomicUsize>,
        frames: Arc<Mutex<Vec<Option<u64>>>>,
    }

    impl E1ControlSink for CountingE1Sink {
        fn execute(&mut self, epoch: ExecutionEpoch, _action: CoreAction) -> E1ActionReceipt {
            self.calls.fetch_add(1, Ordering::SeqCst);
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }

        fn execute_with_frame(
            &mut self,
            epoch: ExecutionEpoch,
            source_frame_id: Option<u64>,
            action: CoreAction,
        ) -> E1ActionReceipt {
            self.frames.lock().unwrap().push(source_frame_id);
            self.execute(epoch, action)
        }
    }

    struct MockPhoneSurface {
        id: SurfaceId,
        domain: ControlDomain,
        tx: watch::Sender<Arc<TileState>>,
        rx: watch::Receiver<Arc<TileState>>,
        actions: Arc<Mutex<Vec<SurfaceAction>>>,
    }

    impl MockPhoneSurface {
        fn new(name: &str, w: u32, h: u32) -> Self {
            let id = SurfaceId::new(format!("phone:{name}"));
            let domain = ControlDomain::new(format!("phone:{name}"));
            let frame = Arc::new(TileFrame {
                binding: TileBinding {
                    surface: id.clone(),
                    domain: domain.clone(),
                    incarnation: 1,
                    geometry_rev: 1,
                },
                seq: 1,
                received_at: Instant::now(),
                captured_at_ms: divekit_devices::now_unix_ms(),
                image: Arc::new(RgbaImage::from_pixel(w, h, image::Rgba([20, 40, 80, 255]))),
                geometry: Arc::new(SourceGeometry::full_screen(w, h)),
                proof: ProviderObservation::AndroidPhone {
                    serial: name.to_owned(),
                    seq: 1,
                    binding: None,
                    source_dims: (w, h),
                },
            });
            let (tx, rx) = watch::channel(Arc::new(TileState::Live(frame)));
            Self {
                id,
                domain,
                tx,
                rx,
                actions: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn set_offline(&self) {
            let _ = self.tx.send(Arc::new(TileState::Offline {
                reason: "usb_unplugged".to_owned(),
                since: Instant::now(),
            }));
        }

        fn set_size(&self, w: u32, h: u32, geom_rev: u64) {
            let frame = Arc::new(TileFrame {
                binding: TileBinding {
                    surface: self.id.clone(),
                    domain: self.domain.clone(),
                    incarnation: 1,
                    geometry_rev: geom_rev,
                },
                seq: geom_rev,
                received_at: Instant::now(),
                captured_at_ms: divekit_devices::now_unix_ms(),
                image: Arc::new(RgbaImage::from_pixel(w, h, image::Rgba([20, 40, 80, 255]))),
                geometry: Arc::new(SourceGeometry::full_screen(w, h)),
                proof: ProviderObservation::AndroidPhone {
                    serial: self.id.as_str().to_owned(),
                    seq: geom_rev,
                    binding: None,
                    source_dims: (w, h),
                },
            });
            let _ = self.tx.send(Arc::new(TileState::Live(frame)));
        }
    }

    impl TileSource for MockPhoneSurface {
        fn surface_id(&self) -> &SurfaceId {
            &self.id
        }
        fn kind(&self) -> SurfaceKind {
            SurfaceKind::AndroidPhone
        }
        fn default_label(&self) -> String {
            "SimPhone".to_owned()
        }
        fn default_role(&self) -> HitRole {
            HitRole::Direct
        }
        fn domain(&self) -> &ControlDomain {
            &self.domain
        }
        fn latest(&self) -> watch::Receiver<Arc<TileState>> {
            self.rx.clone()
        }
        fn request_refresh(&self, _cause: RefreshCause) {}
        fn shutdown(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    impl SurfaceControl for MockPhoneSurface {
        fn domain(&self) -> &ControlDomain {
            &self.domain
        }
        fn execute(
            &self,
            action: SurfaceAction,
            _obs: Option<&ProviderObservation>,
            _src: (u32, u32),
            _cancel: CancellationToken,
        ) -> SessionFuture<'_, Result<super::super::EffectReceipt, super::super::SurfaceError>>
        {
            self.actions.lock().unwrap().push(action);
            Box::pin(async { Ok(super::super::EffectReceipt::applied("mock_phone_ok")) })
        }
    }

    impl ControlSurface for MockPhoneSurface {
        fn control(&self) -> Option<&dyn SurfaceControl> {
            Some(self)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn first_live_frame_focus_is_single_direct_only_and_never_regranted() {
        for (count, switched) in [(1, false), (2, false), (1, true)] {
            let phones: Vec<_> = (0..count)
                .map(|i| Arc::new(MockPhoneSurface::new(&format!("sim{i}"), 100, 200)))
                .collect();
            let slots = phones.iter().enumerate().map(|(i, phone)| {
                phone.tx.send(Arc::new(TileState::Starting)).unwrap();
                RegisteredSurface {
                    tile_id: TileId::new(format!("P{}", i + 1)),
                    label: phone.default_label(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: None,
                    z: 0,
                    header_px: None,
                    stale_after: None,
                    surface: phone.clone(),
                    rx: phone.latest(),
                }
            }).collect();
            let cfg = SurfaceRouterConfig {
                canvas: (640, 360),
                layout: SurfaceLayoutKind::Grid,
                main_tile: None,
                split_ratio: None,
                border_px: DEFAULT_TILE_BORDER_PX,
                header_px: DEFAULT_TILE_HEADER_PX,
                layout_script: None,
            };
            let router = SurfaceRouter::new(cfg, slots, None, CancellationToken::new()).await.unwrap();
            assert!(router.active_focus().is_none());
            if switched {
                router.switch_display("P1").await.unwrap();
            }
            for phone in &phones {
                phone.set_size(100, 200, 2);
            }
            router.capture_baseline(640, 360).await.unwrap();
            let list = router.manage(serde_json::from_value(json!({"op": "list"})).unwrap()).await.unwrap();
            let request = serde_json::from_value(json!({
                "tile": "P1", "token": list["tiles"][0]["token"], "op": "key", "value": "KEYCODE_HOME"
            })).unwrap();
            let result = router.input(request).await;
            if count > 1 || switched {
                assert_eq!(result.unwrap_err().0, "focus_required");
                assert!(phones.iter().all(|p| p.actions.lock().unwrap().is_empty()));
            } else {
                result.unwrap();
                assert!(matches!(phones[0].actions.lock().unwrap().as_slice(),
                    [SurfaceAction::Key { key }] if key == "KEYCODE_HOME"));
                assert_eq!(router.active_focus().unwrap().focus_rev, 1);
                assert!(router.state.read().unwrap().native_keyboard_focus_allowed);
                phones[0].set_offline();
                router.capture_passive(640, 360).await.unwrap();
                phones[0].set_size(100, 200, 3);
                router.capture_baseline(640, 360).await.unwrap();
                assert!(router.active_focus().is_none());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn phone_only_plan_has_zero_e1_calls_and_offline_tile_never_blocks_or_falls_back() {
        let p1 = Arc::new(MockPhoneSurface::new("phone-sim-01", 1080, 2400));
        let p2 = Arc::new(MockPhoneSurface::new("phone-sim-02", 1080, 2400));

        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("P1"),
                label: "Phone-1".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&p1) as Arc<dyn ControlSurface>,
                rx: p1.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("P2"),
                label: "Phone-2".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&p2) as Arc<dyn ControlSurface>,
                rx: p2.latest(),
            },
        ];

        let cfg = SurfaceRouterConfig {
            canvas: (1280, 720),
            layout: SurfaceLayoutKind::Grid,
            main_tile: None,
            split_ratio: None,
            border_px: DEFAULT_TILE_BORDER_PX,
            header_px: DEFAULT_TILE_HEADER_PX,
            layout_script: None,
        };
        // Phone-only plan passes `local_emergency_stop = None` -> zero E1 stop!
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        assert!(!router.has_local_desktop());

        // Capture initial baseline.
        let frame = router.capture_baseline(1280, 720).await.expect("baseline");
        let scene = frame.scene_map.clone().expect("scene_map attached");
        assert_eq!(scene.tiles.len(), 2);

        let e1_calls = Arc::new(AtomicUsize::new(0));
        let e1_frames = Arc::new(Mutex::new(Vec::new()));
        let mut dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(
                1280,
                720,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                },
            ),
            Box::new(CountingE1Sink {
                calls: Arc::clone(&e1_calls),
                frames: Arc::clone(&e1_frames),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&router) as Arc<dyn SurfaceDispatch>);
        dispatcher.sync_surface_scene(Arc::clone(&scene));

        // Text BEFORE focusing any tile MUST reject with focus_required and NEVER hit E1!
        let pre_focus_text = ReadyCommand {
            command_id: "cmd_text_unfocused".to_owned(),
            command: json!({"type": "text", "text": "hello"}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 1,
            inbound_order: (1, 0),
            source_frame_id: None,
        };
        let r0 = dispatcher.dispatch_slice(&[pre_focus_text]);
        assert_eq!(r0[0].code.as_deref(), Some("focus_required"));
        assert_eq!(e1_calls.load(Ordering::SeqCst), 0);

        // Click P1 center -> hits P1 ONLY (positive control), grants focus, zero E1 calls.
        let p1_tile = scene.tile("P1").unwrap();
        let p1_cx = (p1_tile.content.x + p1_tile.content.width / 2) as i32;
        let p1_cy = (p1_tile.content.y + p1_tile.content.height / 2) as i32;
        let click_p1 = ReadyCommand {
            command_id: "cmd_click_p1".to_owned(),
            command: json!({"type": "click", "x": p1_cx, "y": p1_cy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 2,
            inbound_order: (2, 0),
            source_frame_id: None,
        };
        let r1 = dispatcher.dispatch_slice(&[click_p1]);
        assert_eq!(r1[0].status, cua_brain::skydive::CommandStatus::Succeeded);
        assert_eq!(p1.actions.lock().unwrap().len(), 1);
        assert_eq!(p2.actions.lock().unwrap().len(), 0);
        assert_eq!(e1_calls.load(Ordering::SeqCst), 0);

        // Unplug P2 -> P2 goes offline, composition still produces live frame for P1,
        // and clicking P2 rejects `surface_offline` without touching P1 or E1!
        p2.set_offline();
        let frame2 = router.capture_passive(1280, 720).await.expect("passive frame");
        assert!(frame2.focus_paused.is_none());
        let scene2 = frame2.scene_map.clone().expect("scene2");
        dispatcher.sync_surface_scene(Arc::clone(&scene2));
        let p2_tile = scene2.tile("P2").unwrap();
        let p2_cx = (p2_tile.content.x + p2_tile.content.width / 2) as i32;
        let p2_cy = (p2_tile.content.y + p2_tile.content.height / 2) as i32;
        let click_p2 = ReadyCommand {
            command_id: "cmd_click_p2_offline".to_owned(),
            command: json!({"type": "click", "x": p2_cx, "y": p2_cy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 3,
            inbound_order: (3, 0),
            source_frame_id: None,
        };
        let r2 = dispatcher.dispatch_slice(&[click_p2]);
        assert_eq!(r2[0].code.as_deref(), Some("surface_offline"));
        assert_eq!(p2.actions.lock().unwrap().len(), 0);
        assert_eq!(e1_calls.load(Ordering::SeqCst), 0);

        // Emergency stop on phone-only plan confirms cleanup without invoking local E1!
        let stop_report = router.emergency_stop().await.expect("stop");
        assert!(stop_report.cleanup_confirmed);
        assert_eq!(e1_calls.load(Ordering::SeqCst), 0);

        // Verify 8-slot mosaic tool projection keeps `surface_manage` + `surface_input`.
        let mut tool_router = ToolRouter::new();
        let surface_exec = Arc::new(SurfaceToolExecutor::new(
            Arc::clone(&router) as Arc<dyn SurfaceToolController>,
            true,
        ));
        tool_router
            .register_executor(surface_exec as Arc<dyn SkydiveToolExecutor>)
            .expect("register surface tools");
        tool_router.apply_wire_budget_with_profile(
            cua_brain::skydive::MAX_SKYDIVE_SESSION_TOOLS,
            cua_brain::tool_catalog::SkydiveToolProfile::SurfaceMosaic,
        );
        let names = tool_router.tool_names_for_profile(
            cua_brain::tool_catalog::SkydiveToolProfile::SurfaceMosaic,
        );
        assert!(names.contains(&"surface_manage".to_owned()));
        assert!(names.contains(&"surface_input".to_owned()));
        assert!(names.len() <= cua_brain::skydive::MAX_SKYDIVE_SESSION_TOOLS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zoom_restore_version_guard_and_cross_tile_focus_switch_releases_previous_domain() {
        let p1 = Arc::new(MockPhoneSurface::new("phone-sim-01", 1080, 2400));
        let p2 = Arc::new(MockPhoneSurface::new("phone-sim-02", 1080, 2400));
        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("P1"),
                label: "Phone-1".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&p1) as Arc<dyn ControlSurface>,
                rx: p1.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("P2"),
                label: "Phone-2".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&p2) as Arc<dyn ControlSurface>,
                rx: p2.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (1280, 720),
            layout: SurfaceLayoutKind::Grid,
            main_tile: None,
            split_ratio: None,
            border_px: DEFAULT_TILE_BORDER_PX,
            header_px: DEFAULT_TILE_HEADER_PX,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        let initial_frame = router.capture_baseline(1280, 720).await.expect("baseline");
        let initial_scene = initial_frame.scene_map.expect("initial scene");
        assert_eq!(initial_scene.tiles.len(), 2);

        // List initial scene to get current rev and P1 token.
        let list_initial = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list initial");
        let initial_rev = list_initial["rev"].as_u64().expect("initial rev");
        let stale_p1_token = list_initial["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "P1")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        // Focus P1, send an actual input to P1, then switch focus to P2 -> P1 receives
        // ReleaseAll so modifiers/held state on P1 never leak after domain transfer.
        let focus1 = router
            .manage(SurfaceManageRequest {
                op: "focus".to_owned(),
                tile: Some("P1".to_owned()),
                layout: None,
                region: None,
                rev: Some(initial_rev),
                page: None,
            })
            .await
            .expect("focus P1");
        let rev_after_focus1 = focus1["rev"].as_u64().expect("rev after focus1");
        let fresh_p1_token = focus1["token"].as_str().expect("focus1 token").to_owned();
        router
            .input(SurfaceInputRequest {
                tile: "P1".to_owned(),
                token: fresh_p1_token,
                op: "text".to_owned(),
                x: None,
                y: None,
                x2: None,
                y2: None,
                value: Some("hi".to_owned()),
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("P1 text input");
        let focus2 = router
            .manage(SurfaceManageRequest {
                op: "focus".to_owned(),
                tile: Some("P2".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev_after_focus1),
                page: None,
            })
            .await
            .expect("focus P2");
        let rev_after_focus2 = focus2["rev"].as_u64().expect("rev after focus2");
        assert!(
            p1.actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::ReleaseAll)),
            "switching focus from P1 to P2 must release held modifiers on P1"
        );

        // Zoom into P1 top_right quadrant -> single-tile zoomed scene with higher rev.
        let zoom_val = router
            .manage(SurfaceManageRequest {
                op: "zoom".to_owned(),
                tile: Some("P1".to_owned()),
                layout: None,
                region: Some("top_right".to_owned()),
                rev: Some(rev_after_focus2),
                page: None,
            })
            .await
            .expect("zoom P1");
        let zoomed_rev = zoom_val["rev"].as_u64().expect("zoom rev");
        assert!(zoomed_rev > rev_after_focus2);
        let zoomed_frame = router.capture_baseline(1280, 720).await.expect("zoomed frame");
        let zoomed_scene = zoomed_frame.scene_map.expect("zoomed scene");
        assert_eq!(zoomed_scene.tiles.len(), 1);
        assert_eq!(zoomed_scene.tiles[0].tile.as_str(), "P1");
        assert_eq!(zoomed_scene.tiles[0].transform.source.roi.x, 540);
        assert_eq!(zoomed_scene.tiles[0].transform.source.roi.y, 0);
        assert_eq!(zoomed_scene.tiles[0].transform.source.roi.width, 540);
        assert_eq!(zoomed_scene.tiles[0].transform.source.roi.height, 1200);

        // surface_input with stale token from before zoom MUST reject with refresh_required.
        let stale_err = router
            .input(SurfaceInputRequest {
                tile: "P1".to_owned(),
                token: stale_p1_token,
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            stale_err.0, "refresh_required",
            "expected refresh_required for stale token, got: {stale_err:?}"
        );

        // Fetch fresh token after zoom via surface_manage(list).
        let list_zoomed = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect("list zoomed");
        let fresh_p1_token = list_zoomed["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "P1")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();

        // surface_input with current token succeeds and maps center of top_right ROI (540..1080, 0..1200) -> ~(810, 600).
        p1.actions.lock().unwrap().clear();
        let tap_ok = router
            .input(SurfaceInputRequest {
                tile: "P1".to_owned(),
                token: fresh_p1_token,
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("zoomed surface_input tap");
        assert_eq!(tap_ok["accepted"], json!(true));
        let p1_acts = p1.actions.lock().unwrap();
        match p1_acts.last() {
            Some(SurfaceAction::Tap { x, y, .. }) => {
                assert!((*x - 810).abs() <= 2, "expected zoomed x~810, got {x}");
                assert!((*y - 600).abs() <= 2, "expected zoomed y~600, got {y}");
            }
            other => panic!("expected Tap action on P1, got {other:?}"),
        }
        drop(p1_acts);

        // Restore recovers the full 2-tile mosaic layout!
        // Note: successful `surface_input(tap)` on P1 transferred focus from P2 -> P1,
        // so use the updated `rev` returned in `tap_ok`.
        let rev_after_tap = tap_ok["rev"].as_u64().expect("rev after tap");
        assert!(rev_after_tap > zoomed_rev);
        router
            .manage(SurfaceManageRequest {
                op: "restore".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: Some(rev_after_tap),
                page: None,
            })
            .await
            .expect("restore");
        let restored = router.capture_baseline(1280, 720).await.expect("restored");
        let restored_scene = restored.scene_map.expect("restored scene");
        assert_eq!(restored_scene.tiles.len(), 2);
        assert_eq!(restored_scene.layout, SurfaceLayoutKind::Grid);
    }

    struct MockLocalDesktopSurface {
        id: SurfaceId,
        domain: ControlDomain,
        rx: watch::Receiver<Arc<TileState>>,
    }

    impl MockLocalDesktopSurface {
        fn new(
            bounds: Rect,
            img: RgbaImage,
            rotation: SurfaceRotation,
            obs_id: u64,
        ) -> Self {
            let id = SurfaceId::new("display:primary");
            let domain = ControlDomain::new("local:desktop");
            let geom = SourceGeometry {
                source_bounds: bounds,
                roi: bounds,
                display_scale_milli: 1000,
                rotation,
            };
            let frame = Arc::new(TileFrame {
                binding: TileBinding {
                    surface: id.clone(),
                    domain: domain.clone(),
                    incarnation: 1,
                    geometry_rev: 1,
                },
                seq: 1,
                received_at: Instant::now(),
                captured_at_ms: divekit_devices::now_unix_ms(),
                image: Arc::new(img),
                geometry: Arc::new(geom),
                proof: ProviderObservation::LocalE1 {
                    observation_id: obs_id,
                    source_bounds: bounds,
                    roi_bounds: bounds,
                },
            });
            let (_tx, rx) = watch::channel(Arc::new(TileState::Live(frame)));
            Self { id, domain, rx }
        }
    }

    impl TileSource for MockLocalDesktopSurface {
        fn surface_id(&self) -> &SurfaceId {
            &self.id
        }
        fn kind(&self) -> SurfaceKind {
            SurfaceKind::LocalDesktop
        }
        fn default_label(&self) -> String {
            "Desktop".to_owned()
        }
        fn default_role(&self) -> HitRole {
            HitRole::Direct
        }
        fn domain(&self) -> &ControlDomain {
            &self.domain
        }
        fn latest(&self) -> watch::Receiver<Arc<TileState>> {
            self.rx.clone()
        }
        fn request_refresh(&self, _cause: RefreshCause) {}
        fn shutdown(&self) -> SessionFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    impl ControlSurface for MockLocalDesktopSurface {
        fn control(&self) -> Option<&dyn SurfaceControl> {
            None
        }
    }

    struct RecordingE1Sink {
        actions: Arc<Mutex<Vec<CoreAction>>>,
        fail_next: Arc<std::sync::atomic::AtomicBool>,
    }

    impl E1ControlSink for RecordingE1Sink {
        fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
            self.actions.lock().unwrap().push(action);
            if self.fail_next.swap(false, Ordering::SeqCst) {
                return E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Failed,
                    code: Some("e1_simulated_fail".to_owned()),
                    detail: Some("simulated E1 failure".to_owned()),
                    output: None,
                    held_modifiers: Vec::new(),
                };
            }
            E1ActionReceipt {
                epoch,
                status: E1ActionStatus::Succeeded,
                code: None,
                detail: None,
                output: None,
                held_modifiers: Vec::new(),
            }
        }
    }

    fn flatten_core_actions(actions: &[CoreAction]) -> Vec<CoreAction> {
        let mut out = Vec::new();
        for a in actions {
            if let CoreAction::Batch { steps } = a {
                out.extend(flatten_core_actions(steps));
            } else {
                out.push(a.clone());
            }
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_m1_reassigned_pixels_after_zoom_reject_raw_click_and_allow_explicit_surface_input() {
        let a = Arc::new(MockPhoneSurface::new("dev-a", 640, 360));
        let b = Arc::new(MockPhoneSurface::new("dev-b", 640, 360));
        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("A"),
                label: "A".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&a) as Arc<dyn ControlSurface>,
                rx: a.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("B"),
                label: "B".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&b) as Arc<dyn ControlSurface>,
                rx: b.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (640, 360),
            layout: SurfaceLayoutKind::Split,
            main_tile: Some(TileId::new("A")),
            split_ratio: Some(0.5),
            border_px: 2,
            header_px: 20,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        let f1 = router.capture_baseline(640, 360).await.expect("f1");
        let s1 = f1.scene_map.clone().unwrap();
        let clock = MonotonicClock::new();

        // Pre-zoom: raw click at (160, 180) hits A (positive control).
        let click = cua_brain::skydive::protocol::parse_command(&json!({"type": "click", "x": 160, "y": 180})).unwrap();
        let d1 = router.route_command("c1", &click, (0, 0), &clock);
        assert!(matches!(d1, SurfaceRouteDecision::ExternalExecuted { .. }));
        assert_eq!(a.actions.lock().unwrap().len(), 1);
        assert_eq!(b.actions.lock().unwrap().len(), 0);

        // Zoom to B -> (160, 180) now lies inside B, which previously belonged to A!
        let rev1 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap()["rev"]
            .as_u64()
            .unwrap();
        router
            .manage(SurfaceManageRequest {
                op: "zoom".to_owned(),
                tile: Some("B".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev1),
                page: None,
            })
            .await
            .expect("zoom B");
        let _ = router.capture_baseline(640, 360).await.expect("f2");
        assert_eq!(s1.tiles.len(), 2);

        // M1: Same raw coordinate (160, 180) MUST NOT cross-deliver to B!
        let d2 = router.route_command("c2", &click, (0, 0), &clock);
        match d2 {
            SurfaceRouteDecision::Rejected { result, .. } => {
                assert_eq!(result.code.as_deref(), Some("scene_reassigned_use_surface_input"));
            }
            other => panic!("expected scene_reassigned_use_surface_input, got {other:?}"),
        }
        assert_eq!(b.actions.lock().unwrap().len(), 0);

        // Explicit `surface_input` with B's fresh token succeeds cleanly.
        let list2 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let b_token = list2["tiles"][0]["token"].as_str().unwrap().to_owned();
        let ok = router
            .input(SurfaceInputRequest {
                tile: "B".to_owned(),
                token: b_token,
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("explicit surface_input on B");
        assert_eq!(ok["accepted"], json!(true));
        assert_eq!(b.actions.lock().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_m2_batch_click_then_text_flushes_local_before_text_and_never_leaks_to_old_phone_focus() {
        let desktop_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s = Arc::new(MockLocalDesktopSurface::new(
            desktop_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([10, 20, 30, 255])),
            SurfaceRotation::Deg0,
            77,
        ));
        let p = Arc::new(MockPhoneSurface::new("phone-m2", 1080, 2400));
        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("S"),
                label: "Desktop".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&s) as Arc<dyn ControlSurface>,
                rx: s.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("P"),
                label: "Phone".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&p) as Arc<dyn ControlSurface>,
                rx: p.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (1280, 720),
            layout: SurfaceLayoutKind::Split,
            main_tile: Some(TileId::new("S")),
            split_ratio: Some(0.75),
            border_px: 2,
            header_px: 20,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        let frame = router.capture_baseline(1280, 720).await.expect("baseline");
        let scene = frame.scene_map.clone().unwrap();

        let e1_actions = Arc::new(Mutex::new(Vec::new()));
        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut dispatcher = SkydiveDispatcher::new(
            DispatcherConfig::new(1280, 720, desktop_bounds),
            Box::new(RecordingE1Sink {
                actions: Arc::clone(&e1_actions),
                fail_next: Arc::clone(&fail_next),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&router) as Arc<dyn SurfaceDispatch>);
        dispatcher.sync_surface_scene(Arc::clone(&scene));

        // Focus P first via click on P.
        let p_tile = scene.tile("P").unwrap();
        let p_cx = (p_tile.content.x + p_tile.content.width / 2) as i32;
        let p_cy = (p_tile.content.y + p_tile.content.height / 2) as i32;
        let _ = dispatcher.dispatch_slice(&[ReadyCommand {
            command_id: "click_p".to_owned(),
            command: json!({"type": "click", "x": p_cx, "y": p_cy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 1,
            inbound_order: (1, 0),
            source_frame_id: None,
        }]);
        assert_eq!(router.active_focus().unwrap().tile.as_str(), "P");

        // Move / Scroll on S must NOT steal focus from P!
        let s_tile = scene.tile("S").unwrap();
        let s_cx = (s_tile.content.x + s_tile.content.width / 2) as i32;
        let s_cy = (s_tile.content.y + s_tile.content.height / 2) as i32;
        let _ = dispatcher.dispatch_slice(&[ReadyCommand {
            command_id: "move_s".to_owned(),
            command: json!({"type": "move", "x": s_cx, "y": s_cy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 2,
            inbound_order: (2, 0),
            source_frame_id: None,
        }]);
        assert_eq!(
            router.active_focus().unwrap().tile.as_str(),
            "P",
            "hovering desktop S must not steal keyboard focus from P"
        );

        // Branch 1 (E1 fails on click(S)): single batch [click(S), text("secret")] must NOT leak text to P!
        p.actions.lock().unwrap().clear();
        e1_actions.lock().unwrap().clear();
        fail_next.store(true, Ordering::SeqCst);
        let res_fail = dispatcher.dispatch_slice(&[
            ReadyCommand {
                command_id: "click_s_fail".to_owned(),
                command: json!({"type": "click", "x": s_cx, "y": s_cy}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 3,
                inbound_order: (3, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "text_after_fail".to_owned(),
                command: json!({"type": "text", "text": "must_not_hit_phone"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 3,
                inbound_order: (3, 1),
                source_frame_id: None,
            },
        ]);
        assert_eq!(res_fail.len(), 2);
        assert_ne!(res_fail[0].status, cua_brain::skydive::CommandStatus::Succeeded);
        assert!(
            !p.actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::Text { .. })),
            "M2 regression: failed desktop click leaked subsequent text to old phone focus P"
        );

        // Branch 2 (E1 succeeds on click(S)): single batch [click(S), text("hello_desktop")]
        // flushes click(S) first, updates focus to S, and sends text to S (ZERO text on P!).
        p.actions.lock().unwrap().clear();
        e1_actions.lock().unwrap().clear();
        let res_ok = dispatcher.dispatch_slice(&[
            ReadyCommand {
                command_id: "click_s_ok".to_owned(),
                command: json!({"type": "click", "x": s_cx, "y": s_cy}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "text_after_ok".to_owned(),
                command: json!({"type": "text", "text": "hello_desktop"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 1),
                source_frame_id: None,
            },
        ]);
        assert_eq!(res_ok[0].status, cua_brain::skydive::CommandStatus::Succeeded);
        assert_eq!(res_ok[1].status, cua_brain::skydive::CommandStatus::Succeeded);
        assert_eq!(router.active_focus().unwrap().tile.as_str(), "S");
        assert!(
            !p.actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::Text { .. })),
            "M2 regression: text in [click(S), text] leaked to old phone focus P!"
        );
        let flat_e1 = flatten_core_actions(&e1_actions.lock().unwrap());
        assert!(
            flat_e1
                .iter()
                .any(|a| matches!(a, CoreAction::Text(text) if text == "hello_desktop")),
            "expected text to land on local desktop E1 after click(S) flushed, got: {flat_e1:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_m3_as1_mouse_hold_pip_occlusion_tool_swipe_occlusion_and_points_array_drag() {
        let a = Arc::new(MockPhoneSurface::new("bg-a", 640, 360));
        let b = Arc::new(MockPhoneSurface::new("pip-b", 120, 120));
        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("A"),
                label: "A".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: Some(CustomTileRect::Pixels {
                    x: 0,
                    y: 0,
                    w: 640,
                    h: 360,
                }),
                z: 0,
                header_px: Some(0),
                stale_after: None,
                surface: Arc::clone(&a) as Arc<dyn ControlSurface>,
                rx: a.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("B"),
                label: "PIP".to_owned(),
                role: HitRole::ReadOnly,
                rotation: SurfaceRotation::Deg0,
                custom_rect: Some(CustomTileRect::Pixels {
                    x: 260,
                    y: 120,
                    w: 120,
                    h: 120,
                }),
                z: 10,
                header_px: Some(0),
                stale_after: None,
                surface: Arc::clone(&b) as Arc<dyn ControlSurface>,
                rx: b.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (640, 360),
            layout: SurfaceLayoutKind::Custom,
            main_tile: Some(TileId::new("A")),
            split_ratio: None,
            border_px: 0,
            header_px: 0,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        let _ = router.capture_baseline(640, 360).await.expect("baseline");
        let clock = MonotonicClock::new();

        // M3 (1): Mouse hold (`button: "left"`) over read-only PIP B MUST be rejected even when A has focus!
        let hold_on_pip = cua_brain::skydive::protocol::parse_command(&json!({
            "type": "hold",
            "button": "left",
            "x": 320,
            "y": 180
        }))
        .unwrap();
        match router.route_command("h1", &hold_on_pip, (0, 0), &clock) {
            SurfaceRouteDecision::Rejected { result, .. } => {
                assert_eq!(result.code.as_deref(), Some("read_only_surface"));
            }
            other => panic!("expected read_only_surface for mouse hold over PIP, got {other:?}"),
        }
        assert_eq!(a.actions.lock().unwrap().len(), 0);

        // AS1: Native drag with `points: [[100,190],[170,190]]` clear of PIP MUST succeed on A!
        let points_drag = cua_brain::skydive::protocol::parse_command(&json!({
            "type": "drag",
            "points": [[100, 190], [170, 190]]
        }))
        .unwrap();
        assert!(matches!(
            router.route_command("d_ok", &points_drag, (0, 0), &clock),
            SurfaceRouteDecision::ExternalExecuted { .. }
        ));
        assert_eq!(a.actions.lock().unwrap().len(), 1);

        // M3 (2): Dog-leg multi-point drag around PIP whose flattened straight chord crosses PIP MUST reject!
        a.actions.lock().unwrap().clear();
        let dogleg = cua_brain::skydive::protocol::parse_command(&json!({
            "type": "drag",
            "points": [[100, 180], [100, 40], [540, 40], [540, 180]]
        }))
        .unwrap();
        assert!(matches!(
            router.route_command("d_chord", &dogleg, (0, 0), &clock),
            SurfaceRouteDecision::Rejected { .. }
        ));
        assert_eq!(a.actions.lock().unwrap().len(), 0);

        // M3 (3): `surface_input(swipe)` crossing PIP B (y=500, x=100->900) MUST reject;
        // parallel clear swipe (y=150, x=100->900) MUST succeed!
        let list = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let a_token = list["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "A")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let blocked = router
            .input(SurfaceInputRequest {
                tile: "A".to_owned(),
                token: a_token.clone(),
                op: "swipe".to_owned(),
                x: Some(100.0),
                y: Some(500.0),
                x2: Some(900.0),
                y2: Some(500.0),
                value: None,
                scale: None,
                duration_ms: Some(250),
            })
            .await
            .expect_err("swipe crossing PIP must reject");
        assert_eq!(blocked.0, "occluded_drag");
        assert_eq!(a.actions.lock().unwrap().len(), 0);

        let clear = router
            .input(SurfaceInputRequest {
                tile: "A".to_owned(),
                token: a_token,
                op: "swipe".to_owned(),
                x: Some(100.0),
                y: Some(150.0),
                x2: Some(900.0),
                y2: Some(150.0),
                value: None,
                scale: None,
                duration_ms: Some(250),
            })
            .await
            .expect("clear swipe above PIP must succeed");
        assert_eq!(clear["accepted"], json!(true));
        assert_eq!(a.actions.lock().unwrap().len(), 1);
    }

    struct StatefulStopSurface {
        inner: MockPhoneSurface,
        confirm_stop: bool,
    }

    impl TileSource for StatefulStopSurface {
        fn surface_id(&self) -> &SurfaceId {
            self.inner.surface_id()
        }
        fn kind(&self) -> SurfaceKind {
            SurfaceKind::Custom
        }
        fn default_label(&self) -> String {
            "Stateful".to_owned()
        }
        fn default_role(&self) -> HitRole {
            HitRole::Direct
        }
        fn domain(&self) -> &ControlDomain {
            TileSource::domain(&self.inner)
        }
        fn latest(&self) -> watch::Receiver<Arc<TileState>> {
            self.inner.latest()
        }
        fn request_refresh(&self, cause: RefreshCause) {
            self.inner.request_refresh(cause)
        }
        fn shutdown(&self) -> SessionFuture<'_, ()> {
            self.inner.shutdown()
        }
    }

    impl SurfaceControl for StatefulStopSurface {
        fn domain(&self) -> &ControlDomain {
            SurfaceControl::domain(&self.inner)
        }
        fn has_held_state(&self) -> bool {
            !self.inner.actions.lock().unwrap().is_empty()
        }
        fn execute(
            &self,
            action: SurfaceAction,
            obs: Option<&ProviderObservation>,
            src: (u32, u32),
            cancel: CancellationToken,
        ) -> SessionFuture<'_, Result<super::super::EffectReceipt, super::super::SurfaceError>>
        {
            self.inner.execute(action, obs, src, cancel)
        }
        fn stop_owned(&self) -> SessionFuture<'_, Result<super::super::StopOwnedReceipt, String>> {
            let confirmed = self.confirm_stop;
            Box::pin(async move {
                Ok(super::super::StopOwnedReceipt {
                    attempted: true,
                    confirmed,
                    in_flight_unknown: false,
                    detail: (!confirmed).then(|| "device refused release_all".to_owned()),
                })
            })
        }
    }

    impl ControlSurface for StatefulStopSurface {
        fn control(&self) -> Option<&dyn SurfaceControl> {
            Some(self)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_m4_desktop_actions_zero_broadcast_release_and_unconfirmed_stop_reports_false() {
        let desktop_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s = Arc::new(MockLocalDesktopSurface::new(
            desktop_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([10, 20, 30, 255])),
            SurfaceRotation::Deg0,
            88,
        ));
        let idle_ext = Arc::new(StatefulStopSurface {
            inner: MockPhoneSurface::new("idle-ext", 640, 360),
            confirm_stop: false,
        });
        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("S"),
                label: "Desktop".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&s) as Arc<dyn ControlSurface>,
                rx: s.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("E"),
                label: "Ext".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&idle_ext) as Arc<dyn ControlSurface>,
                rx: idle_ext.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (1280, 720),
            layout: SurfaceLayoutKind::Split,
            main_tile: Some(TileId::new("S")),
            split_ratio: Some(0.5),
            border_px: 2,
            header_px: 20,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );
        let frame = router.capture_baseline(1280, 720).await.expect("baseline");
        let scene = frame.scene_map.unwrap();
        let clock = MonotonicClock::new();

        // Desktop move + click must send ZERO ReleaseAll to untouched external tile E!
        let s_tile = scene.tile("S").unwrap();
        let sx = (s_tile.content.x + s_tile.content.width / 2) as i32;
        let sy = (s_tile.content.y + s_tile.content.height / 2) as i32;
        let _ = router.route_command(
            "m1",
            &cua_brain::skydive::protocol::parse_command(&json!({"type": "move", "x": sx, "y": sy})).unwrap(),
            (0, 0),
            &clock,
        );
        let _ = router.route_command(
            "c1",
            &cua_brain::skydive::protocol::parse_command(&json!({"type": "click", "x": sx, "y": sy})).unwrap(),
            (0, 0),
            &clock,
        );
        assert_eq!(
            idle_ext.inner.actions.lock().unwrap().len(),
            0,
            "M4 regression: desktop move/click broadcast ReleaseAll to idle external tile"
        );

        // Once E actually receives an action, emergency_stop MUST invoke E's stop_owned
        // and honestly propagate `cleanup_confirmed == false` when E refuses release!
        let e_tile = scene.tile("E").unwrap();
        let ex = (e_tile.content.x + e_tile.content.width / 2) as i32;
        let ey = (e_tile.content.y + e_tile.content.height / 2) as i32;
        let _ = router.route_command(
            "ce1",
            &cua_brain::skydive::protocol::parse_command(&json!({"type": "click", "x": ex, "y": ey})).unwrap(),
            (0, 0),
            &clock,
        );
        let stop = router.emergency_stop().await.expect("stop");
        assert!(
            !stop.cleanup_confirmed,
            "M4 regression: emergency_stop falsely reported cleanup_confirmed=true when E failed release"
        );
        assert!(
            stop.cleanup_error
                .as_deref()
                .is_some_and(|e| e.contains("refused release_all"))
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r1_m5_m6_m7_scaled_thumbnail_zoom_rotation_stable_offline_rev_and_disabled_permissions() {
        // 1) M5 scaled thumbnail zoom: logical 1920x1080 backed by 960x540 image
        //    (top half RED, bottom half GREEN). Zooming "bottom" must show GREEN, not RED!
        let mut split_img = RgbaImage::from_pixel(960, 540, image::Rgba([220, 20, 20, 255]));
        for y in 270..540 {
            for x in 0..960 {
                split_img.put_pixel(x, y, image::Rgba([20, 220, 40, 255]));
            }
        }
        let scaled_src = Arc::new(MockLocalDesktopSurface::new(
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            split_img,
            SurfaceRotation::Deg0,
            91,
        ));
        let healthy = Arc::new(MockPhoneSurface::new("healthy-a", 640, 360));
        let offline = Arc::new(MockPhoneSurface::new("offline-c", 640, 360));
        offline.set_offline();

        let slots = vec![
            RegisteredSurface {
                tile_id: TileId::new("S"),
                label: "Scaled".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&scaled_src) as Arc<dyn ControlSurface>,
                rx: scaled_src.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("A"),
                label: "Healthy".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&healthy) as Arc<dyn ControlSurface>,
                rx: healthy.latest(),
            },
            RegisteredSurface {
                tile_id: TileId::new("C"),
                label: "Offline".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: None,
                stale_after: None,
                surface: Arc::clone(&offline) as Arc<dyn ControlSurface>,
                rx: offline.latest(),
            },
        ];
        let cfg = SurfaceRouterConfig {
            canvas: (640, 360),
            layout: SurfaceLayoutKind::Grid,
            main_tile: None,
            split_ratio: None,
            border_px: 2,
            header_px: 20,
            layout_script: None,
        };
        let router = Arc::new(
            SurfaceRouter::new(cfg, slots, None, CancellationToken::new())
                .await
                .expect("router"),
        );

        // M6 (1): Steady Offline tile C must NOT bump scene_rev across passive ticks,
        // so healthy tile A's token stays valid!
        let _ = router.capture_baseline(640, 360).await.unwrap();
        let list1 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let rev1 = list1["rev"].as_u64().unwrap();
        let a_token = list1["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "A")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        // Local desktop tile S has no external SurfaceControl -> token must be null (M6).
        let s_entry = list1["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "S")
            .unwrap();
        assert!(s_entry["token"].is_null());

        for _ in 0..5 {
            let _ = router.capture_passive(640, 360).await.unwrap();
        }
        let list2 = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(
            list2["rev"].as_u64().unwrap(),
            rev1,
            "M6 regression: steady offline tile bumped scene_rev across passive frames"
        );
        let tap_ok = router
            .input(SurfaceInputRequest {
                tile: "A".to_owned(),
                token: a_token,
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("healthy A token must remain valid while C stays offline");
        assert_eq!(tap_ok["accepted"], json!(true));
        let rev_after_tap = tap_ok["rev"].as_u64().unwrap();

        // M6 (2): `reconnect` on offline tile C requires matching `rev` and honestly reports
        // `reconnected=false, control_ready=false`.
        let stale_rec = router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("C".to_owned()),
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .expect_err("reconnect without rev must reject");
        assert_eq!(stale_rec.0, "refresh_required");
        let rec = router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("C".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev_after_tap),
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(rec["refresh_requested"], json!(true));
        assert_eq!(rec["reconnected"], json!(false));
        assert_eq!(rec["control_ready"], json!(false));

        // M6 (3): Switching to `custom` with no custom rects fails loudly and keeps prior layout!
        let bad_custom = router
            .manage(SurfaceManageRequest {
                op: "layout".to_owned(),
                tile: None,
                layout: Some("custom".to_owned()),
                region: None,
                rev: Some(rev_after_tap),
                page: None,
            })
            .await
            .expect_err("custom without rects must fail");
        assert_eq!(bad_custom.0, "invalid_layout");

        // M5: Zoom into S "bottom" -> baseline RGB24 center pixel must be GREEN (from bottom half of 960x540)!
        router
            .manage(SurfaceManageRequest {
                op: "zoom".to_owned(),
                tile: Some("S".to_owned()),
                layout: None,
                region: Some("bottom".to_owned()),
                rev: Some(rev_after_tap),
                page: None,
            })
            .await
            .expect("zoom S bottom");
        let zframe = router.capture_baseline(640, 360).await.expect("zoomed frame");
        let cx = (zframe.frame_width / 2) as usize;
        let cy = (zframe.frame_height / 2) as usize;
        let idx = (cy * zframe.frame_width as usize + cx) * 3;
        let (r, g, b) = (zframe.data[idx], zframe.data[idx + 1], zframe.data[idx + 2]);
        assert!(
            g > 150 && r < 80,
            "M5 regression: zoom(bottom) on scaled 960x540 image rendered RGB=({r},{g},{b}) instead of GREEN"
        );

        // 2) M5 180° rotated LocalDesktop unprojection through SkydiveDispatcher:
        //    clicking near top-left of tile content must land near bottom-right of 1920x1080!
        let rot_src = Arc::new(MockLocalDesktopSurface::new(
            Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            RgbaImage::from_pixel(640, 360, image::Rgba([30, 30, 30, 255])),
            SurfaceRotation::Deg180,
            92,
        ));
        let rot_router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Single,
                    main_tile: Some(TileId::new("S180")),
                    split_ratio: None,
                    border_px: 0,
                    header_px: 0,
                    layout_script: None,
                },
                vec![RegisteredSurface {
                    tile_id: TileId::new("S180"),
                    label: "Rot180".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg180,
                    custom_rect: None,
                    z: 0,
                    header_px: Some(0),
                    stale_after: None,
                    surface: Arc::clone(&rot_src) as Arc<dyn ControlSurface>,
                    rx: rot_src.latest(),
                }],
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        let rframe = rot_router.capture_baseline(640, 360).await.unwrap();
        let rscene = rframe.scene_map.clone().unwrap();
        let e1_rot = Arc::new(Mutex::new(Vec::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(
                640,
                360,
                Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
            ),
            Box::new(RecordingE1Sink {
                actions: Arc::clone(&e1_rot),
                fail_next: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&rot_router) as Arc<dyn SurfaceDispatch>);
        disp.sync_surface_scene(rscene);
        let _ = disp.dispatch_slice(&[ReadyCommand {
            command_id: "rot_click".to_owned(),
            command: json!({"type": "click", "x": 64, "y": 36}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 1,
            inbound_order: (1, 0),
            source_frame_id: None,
        }]);
        let recorded_rot = flatten_core_actions(&e1_rot.lock().unwrap());
        let click_pos = recorded_rot.iter().find_map(|a| match a {
            CoreAction::Click {
                target: divekit_contract::Target::Point(pt),
                ..
            } => Some((pt.x, pt.y)),
            _ => None,
        });
        let (rx, ry) = click_pos.expect("E1 click recorded");
        assert!(
            rx > 0.85 && ry > 0.85,
            "M5 regression: 180° rotated top-left click (64,36) mapped to norm ({rx},{ry}), expected bottom-right (~0.90,~0.90)"
        );

        // 3) M7 disabled permissions: `android_enabled=false`, `remote_enabled=false` mount
        //    phone/remote as Offline read-only without aborting healthy camera:test:desk!
        let plan = super::super::SurfacePlan::from_spec_str(
            "phone:auto,remote:auto,camera:test:desk",
        )
        .unwrap();
        let assembled = super::super::assemble_surface_router(
            &plan,
            (640, 360),
            super::super::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: false,
                device_runtime: None,
                config_path: None,
                remote_providers: None,
                remote_bus_dir_override: None,
                lease_owner_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("disabled phone/remote must not abort healthy camera tile");
        assert!(
            !assembled.has_controllable_tile(),
            "M6/M7: all-disabled + camera mosaic must report has_controllable_tile=false"
        );
        let s_scene = assembled.current_scene();
        assert_eq!(s_scene.tile("P1").unwrap().role, HitRole::ReadOnly);
        assert_eq!(s_scene.tile("P1").unwrap().status, TileStatus::Offline);
        assert_eq!(s_scene.tile("R1").unwrap().role, HitRole::ReadOnly);
        assert_eq!(s_scene.tile("R1").unwrap().status, TileStatus::Offline);
        assembled.shutdown().await;
    }

    // -------------------------------------------------------------------------
    // R2 Closure Regression Suite (Items 1..6: exact counterexamples from R2)
    // -------------------------------------------------------------------------

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_m1_auto_custom_rects_preserved_rotation_frozen_slots_and_restore_recovers_desktop() {
        // 1a) AS / M1: All tiles provide explicit `custom_rect` while `layout` is omitted (`Auto`).
        //     Deleting the parallel `resolve_stable_layout` in router.rs ensures the single
        //     canonical compiler preserves exact custom rects instead of overwriting to `Grid`.
        let p1 = Arc::new(MockPhoneSurface::new("auto-custom-1", 1080, 2400));
        let p2 = Arc::new(MockPhoneSurface::new("auto-custom-2", 1080, 2400));
        let custom_router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (640, 360),
                layout: SurfaceLayoutKind::Auto,
                main_tile: None,
                split_ratio: None,
                border_px: 2,
                header_px: 20,
                layout_script: None,
            },
            vec![
                RegisteredSurface {
                    tile_id: TileId::new("P1"),
                    label: "P1".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: Some(CustomTileRect::Pixels {
                        x: 0,
                        y: 0,
                        w: 440,
                        h: 360,
                    }),
                    z: 0,
                    header_px: Some(20),
                    stale_after: None,
                    surface: Arc::clone(&p1) as Arc<dyn ControlSurface>,
                    rx: p1.latest(),
                },
                RegisteredSurface {
                    tile_id: TileId::new("P2"),
                    label: "P2".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: Some(CustomTileRect::Pixels {
                        x: 440,
                        y: 0,
                        w: 200,
                        h: 360,
                    }),
                    z: 0,
                    header_px: Some(20),
                    stale_after: None,
                    surface: Arc::clone(&p2) as Arc<dyn ControlSurface>,
                    rx: p2.latest(),
                },
            ],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("auto custom router");
        let custom_scene = custom_router.current_scene();
        assert_eq!(custom_scene.layout, SurfaceLayoutKind::Custom);
        assert_eq!(custom_scene.tile("P1").unwrap().outer.width, 440);
        assert_eq!(custom_scene.tile("P2").unwrap().outer.x, 440);
        assert_eq!(custom_scene.tile("P2").unwrap().outer.width, 200);

        // 1b) M1: 640x360 Split(0.5) with desktop A left + portrait B & C right.
        //     When B rotates mid-session from 1080x2400 -> 2400x1080, frozen tile slots keep
        //     B and C in their exact original outer rectangles so point (460, 280) NEVER
        //     cross-delivers to C!
        let desk_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let a_src = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            51,
        ));
        let b_src = Arc::new(MockPhoneSurface::new("rot-b", 1080, 2400));
        let c_src = Arc::new(MockPhoneSurface::new("rot-c", 1080, 2400));
        let split_router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Split,
                    main_tile: Some(TileId::new("A")),
                    split_ratio: Some(0.5),
                    border_px: 2,
                    header_px: 20,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("A"),
                        label: "Desktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&a_src) as Arc<dyn ControlSurface>,
                        rx: a_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("B"),
                        label: "PhoneB".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&b_src) as Arc<dyn ControlSurface>,
                        rx: b_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("C"),
                        label: "PhoneC".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&c_src) as Arc<dyn ControlSurface>,
                        rx: c_src.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("split router"),
        );
        let f0 = split_router.capture_baseline(640, 360).await.unwrap();
        let s0 = f0.scene_map.unwrap();
        let b_outer_before = s0.tile("B").unwrap().outer;
        let c_outer_before = s0.tile("C").unwrap().outer;
        assert!(
            b_outer_before.x == 320 && b_outer_before.width == 160 && b_outer_before.height == 360,
            "expected portrait B in left half of right pane, got {b_outer_before:?}"
        );
        assert!(
            c_outer_before.x == 480 && c_outer_before.width == 160 && c_outer_before.height == 360,
            "expected portrait C in right half of right pane, got {c_outer_before:?}"
        );

        // Rotate B mid-session from portrait (1080x2400) to landscape (2400x1080).
        b_src.set_size(2400, 1080, 2);
        let f1 = split_router.capture_baseline(640, 360).await.unwrap();
        let s1 = f1.scene_map.unwrap();
        assert_eq!(s1.layout, SurfaceLayoutKind::Split);
        assert_eq!(
            s1.tile("B").unwrap().outer,
            b_outer_before,
            "R2 M1 regression: B rotation shifted B outer slot"
        );
        assert_eq!(
            s1.tile("C").unwrap().outer,
            c_outer_before,
            "R2 M1 regression: B rotation shifted C outer slot"
        );
        let clock = MonotonicClock::new();
        let _ = split_router.route_command(
            "click_460_280",
            &cua_brain::skydive::protocol::parse_command(
                &json!({"type": "click", "x": 460, "y": 280}),
            )
            .unwrap(),
            (0, 0),
            &clock,
        );
        assert!(
            c_src.actions.lock().unwrap().is_empty(),
            "R2 M1 regression: click at (460,280) after B rotation leaked to C!"
        );

        // 1c) M1: `S + P` session: click(S) -> zoom(P) -> restore MUST restore native control
        //     on S (`control_ready == true` AND same-point click(S) succeeds in E1)!
        let s_src = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            61,
        ));
        let p_src = Arc::new(MockPhoneSurface::new("restore-p", 1080, 2400));
        let sp_router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Split,
                    main_tile: Some(TileId::new("S")),
                    split_ratio: Some(0.75),
                    border_px: 2,
                    header_px: 20,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("S"),
                        label: "Desktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&s_src) as Arc<dyn ControlSurface>,
                        rx: s_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("P"),
                        label: "Phone".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&p_src) as Arc<dyn ControlSurface>,
                        rx: p_src.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("sp router"),
        );
        let sp_f0 = sp_router.capture_baseline(640, 360).await.unwrap();
        let sp_s0 = sp_f0.scene_map.unwrap();
        let s_rect = sp_s0.tile("S").unwrap().content;
        let sx = (s_rect.x + s_rect.width / 2) as i32;
        let sy = (s_rect.y + s_rect.height / 2) as i32;
        let dec_before = sp_router.route_command(
            "click_s_before",
            &cua_brain::skydive::protocol::parse_command(&json!({"type": "click", "x": sx, "y": sy}))
                .unwrap(),
            (0, 0),
            &clock,
        );
        assert!(matches!(dec_before, SurfaceRouteDecision::LocalDesktop { .. }));

        let list0 = sp_router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let rev0 = list0["rev"].as_u64().unwrap();
        let zoom_res = sp_router
            .manage(SurfaceManageRequest {
                op: "zoom".to_owned(),
                tile: Some("P".to_owned()),
                layout: None,
                region: None,
                rev: Some(rev0),
                page: None,
            })
            .await
            .unwrap();
        let rev1 = zoom_res["rev"].as_u64().unwrap();
        // During zoom(P), raw click on S's old pixel (sx, sy) MUST still be rejected if it hits P.
        let p_zoomed_content = sp_router.current_scene().tile("P").unwrap().content;
        if p_zoomed_content.x <= sx as u32
            && (sx as u32) < p_zoomed_content.x + p_zoomed_content.width
            && p_zoomed_content.y <= sy as u32
            && (sy as u32) < p_zoomed_content.y + p_zoomed_content.height
        {
            let dec_zoom = sp_router.route_command(
                "click_during_zoom",
                &cua_brain::skydive::protocol::parse_command(
                    &json!({"type": "click", "x": sx, "y": sy}),
                )
                .unwrap(),
                (0, 0),
                &clock,
            );
            assert!(matches!(dec_zoom, SurfaceRouteDecision::Rejected { .. }));
        }
        // Restore back to S+P: S returns to its original slot -> control_ready=true & native click works!
        let restore_res = sp_router
            .manage(SurfaceManageRequest {
                op: "restore".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: Some(rev1),
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(restore_res["control_ready"], json!(true));
        let dec_after = sp_router.route_command(
            "click_s_after_restore",
            &cua_brain::skydive::protocol::parse_command(&json!({"type": "click", "x": sx, "y": sy}))
                .unwrap(),
            (0, 0),
            &clock,
        );
        assert!(
            matches!(dec_after, SurfaceRouteDecision::LocalDesktop { .. }),
            "R2 M1 regression: S stayed permanently locked out after zoom(P)->restore! got {dec_after:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_m4_emergency_stop_local_first_in_flight_cancel_release_and_no_startup_placeholder_release() {
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_err() {
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("actions.jsonl");
        let log_path_str = log_path.to_string_lossy().replace('\\', "/");

        // 2a) Sole Direct `Starting` ScriptSource: first `capture_baseline` MUST emit 0 `release_all`!
        let capture_slow = "import time; time.sleep(5)";
        let action_logger = format!(
            r#"import json, sys, time
req = json.load(sys.stdin)
with open("{log_path_str}", "a", encoding="utf-8") as f:
    f.write(json.dumps(req) + "\n")
    f.flush()
if req.get("op") == "tap":
    time.sleep(2.0)
    print(json.dumps({{"ok": True}}))
elif req.get("op") == "release_all":
    print(json.dumps({{"ok": False, "detail": "still_locked"}}))
else:
    print(json.dumps({{"ok": True}}))
"#
        );
        let script_src = Arc::new(
            super::super::ScriptSource::spawn(
                "SCR1",
                "script:r2m4",
                Some("R2Script".to_owned()),
                SurfaceRotation::Deg0,
                super::super::ScriptSourceConfig {
                    capture_cmd: python.to_owned(),
                    capture_args: vec!["-c".to_owned(), capture_slow.to_owned()],
                    action_cmd: Some(python.to_owned()),
                    action_args: vec!["-c".to_owned(), action_logger],
                    interval_ms: Some(5_000),
                    timeout_ms: Some(5_000),
                },
                None,
                false,
            )
            .expect("spawn script source"),
        );

        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        struct OrderedLocalStop {
            events: Arc<Mutex<Vec<String>>>,
        }
        impl EmergencyStopPort for OrderedLocalStop {
            fn emergency_stop(&self) -> SessionFuture<'_, Result<StopReport, String>> {
                let events = Arc::clone(&self.events);
                Box::pin(async move {
                    events.lock().unwrap().push("local_e1_stop".to_owned());
                    Ok(StopReport {
                        latched_epoch: divekit_contract::ExecutionEpoch(7),
                        applied_prefix: 0,
                        in_flight_unknown: false,
                        cleanup_confirmed: true,
                        cleanup_error: None,
                    })
                })
            }
        }

        struct SlowExtStop {
            inner: MockPhoneSurface,
            events: Arc<Mutex<Vec<String>>>,
            fail_release: bool,
        }
        impl TileSource for SlowExtStop {
            fn surface_id(&self) -> &SurfaceId {
                self.inner.surface_id()
            }
            fn kind(&self) -> SurfaceKind {
                self.inner.kind()
            }
            fn default_label(&self) -> String {
                "SlowExt".to_owned()
            }
            fn default_role(&self) -> HitRole {
                HitRole::Direct
            }
            fn domain(&self) -> &ControlDomain {
                TileSource::domain(&self.inner)
            }
            fn latest(&self) -> watch::Receiver<Arc<TileState>> {
                self.inner.latest()
            }
            fn request_refresh(&self, cause: RefreshCause) {
                self.inner.request_refresh(cause)
            }
            fn shutdown(&self) -> SessionFuture<'_, ()> {
                self.inner.shutdown()
            }
        }
        impl SurfaceControl for SlowExtStop {
            fn domain(&self) -> &ControlDomain {
                SurfaceControl::domain(&self.inner)
            }
            fn has_held_state(&self) -> bool {
                !self.inner.actions.lock().unwrap().is_empty()
            }
            fn execute(
                &self,
                action: SurfaceAction,
                obs: Option<&ProviderObservation>,
                src: (u32, u32),
                cancel: CancellationToken,
            ) -> SessionFuture<'_, Result<super::super::EffectReceipt, super::super::SurfaceError>>
            {
                if self.fail_release && matches!(action, SurfaceAction::ReleaseAll) {
                    return Box::pin(async {
                        Err(super::super::SurfaceError::new(
                            "release_err",
                            "ext refused ordinary release",
                        ))
                    });
                }
                self.inner.execute(action, obs, src, cancel)
            }
            fn stop_owned(&self) -> SessionFuture<'_, Result<super::super::StopOwnedReceipt, String>> {
                let events = Arc::clone(&self.events);
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(320)).await;
                    events.lock().unwrap().push("slow_ext_stop_done".to_owned());
                    Ok(super::super::StopOwnedReceipt {
                        attempted: true,
                        confirmed: true,
                        in_flight_unknown: false,
                        detail: None,
                    })
                })
            }
        }
        impl ControlSurface for SlowExtStop {
            fn control(&self) -> Option<&dyn SurfaceControl> {
                Some(self)
            }
        }

        // First test sole Direct Starting script: first capture_baseline emits ZERO release_all!
        let sole_router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (640, 360),
                layout: SurfaceLayoutKind::Single,
                main_tile: None,
                split_ratio: None,
                border_px: 0,
                header_px: 0,
                layout_script: None,
            },
            vec![RegisteredSurface {
                tile_id: TileId::new("SCR1"),
                label: "R2Script".to_owned(),
                role: HitRole::Direct,
                rotation: SurfaceRotation::Deg0,
                custom_rect: None,
                z: 0,
                header_px: Some(0),
                stale_after: None,
                surface: Arc::clone(&script_src) as Arc<dyn ControlSurface>,
                rx: script_src.latest(),
            }],
            None,
            CancellationToken::new(),
        )
        .await
        .expect("sole script router");
        let _ = sole_router.capture_baseline(640, 360).await.unwrap();
        assert!(
            !log_path.exists(),
            "R2 M4 regression: sole Starting Direct script fired spurious placeholder release_all on startup!"
        );

        // 2b) Trigger an in-flight script tap that writes state to disk and gets cancelled mid-flight!
        let cancel_tap = CancellationToken::new();
        let cancel_trigger = cancel_tap.clone();
        let log_watch = log_path.clone();
        tokio::spawn(async move {
            for _ in 0..100 {
                if log_watch.exists()
                    && std::fs::read_to_string(&log_watch)
                        .unwrap_or_default()
                        .contains("\"tap\"")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            cancel_trigger.cancel();
        });
        let tap_res = script_src
            .control()
            .unwrap()
            .execute(
                SurfaceAction::Tap {
                    x: 10,
                    y: 20,
                    button: "left".to_owned(),
                    count: 1,
                },
                None,
                (640, 360),
                cancel_tap,
            )
            .await;
        assert!(tap_res.is_err(), "in-flight tap must fail on cancel");
        assert!(
            script_src.control().unwrap().has_held_state(),
            "cancelled in-flight script MUST remain marked held for stop_owned"
        );

        let slow_ext = Arc::new(SlowExtStop {
            inner: MockPhoneSurface::new("slow-ext", 640, 360),
            events: Arc::clone(&events),
            fail_release: true,
        });
        // Mark slow_ext as having acted so emergency_stop stops it too.
        let _ = slow_ext
            .execute(
                SurfaceAction::Tap {
                    x: 5,
                    y: 5,
                    button: "left".to_owned(),
                    count: 1,
                },
                None,
                (640, 360),
                CancellationToken::new(),
            )
            .await
            .unwrap();

        let multi_router = SurfaceRouter::new(
            SurfaceRouterConfig {
                canvas: (640, 360),
                layout: SurfaceLayoutKind::Grid,
                main_tile: None,
                split_ratio: None,
                border_px: 2,
                header_px: 20,
                layout_script: None,
            },
            vec![
                RegisteredSurface {
                    tile_id: TileId::new("SCR1"),
                    label: "R2Script".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: None,
                    z: 0,
                    header_px: None,
                    stale_after: None,
                    surface: Arc::clone(&script_src) as Arc<dyn ControlSurface>,
                    rx: script_src.latest(),
                },
                RegisteredSurface {
                    tile_id: TileId::new("EXT"),
                    label: "SlowExt".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: None,
                    z: 0,
                    header_px: None,
                    stale_after: None,
                    surface: Arc::clone(&slow_ext) as Arc<dyn ControlSurface>,
                    rx: slow_ext.latest(),
                },
                RegisteredSurface {
                    tile_id: TileId::new("P2"),
                    label: "P2".to_owned(),
                    role: HitRole::Direct,
                    rotation: SurfaceRotation::Deg0,
                    custom_rect: None,
                    z: 0,
                    header_px: None,
                    stale_after: None,
                    surface: Arc::new(MockPhoneSurface::new("p2-other", 640, 360))
                        as Arc<dyn ControlSurface>,
                    rx: MockPhoneSurface::new("p2-other-rx", 640, 360).latest(),
                },
            ],
            Some(Arc::new(OrderedLocalStop {
                events: Arc::clone(&events),
            })),
            CancellationToken::new(),
        )
        .await
        .expect("multi router");

        // 2c) Ordinary transition (`focus` away from held EXT whose release fails) MUST fail loudly!
        let _ = multi_router.capture_baseline(640, 360).await.unwrap();
        let list_m = multi_router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let r_ext = multi_router
            .manage(SurfaceManageRequest {
                op: "focus".to_owned(),
                tile: Some("EXT".to_owned()),
                layout: None,
                region: None,
                rev: list_m["rev"].as_u64(),
                page: None,
            })
            .await
            .unwrap();
        let switch_err = multi_router
            .manage(SurfaceManageRequest {
                op: "focus".to_owned(),
                tile: Some("P2".to_owned()),
                layout: None,
                region: None,
                rev: r_ext["rev"].as_u64(),
                page: None,
            })
            .await
            .expect_err("focus transition away from failing ReleaseAll must NOT swallow error");
        assert_eq!(switch_err.0, "release_failed");

        // Now trigger emergency_stop: local E1 MUST fire BEFORE slow_ext finishes, AND
        // cancelled SCR1 must receive `release_all` and report `cleanup_confirmed=false, in_flight_unknown=true`!
        let report = multi_router.emergency_stop().await.expect("stop report");
        let seq = events.lock().unwrap().clone();
        assert_eq!(
            seq,
            vec!["local_e1_stop".to_owned(), "slow_ext_stop_done".to_owned()],
            "R2 M4 regression: local E1 stop did not execute ahead of slow external stop!"
        );
        let raw_log = std::fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            raw_log.contains("\"release_all\""),
            "R2 M4 regression: cancelled in-flight script never received release_all; log={raw_log}"
        );
        assert!(
            !report.cleanup_confirmed,
            "R2 M4 regression: unconfirmed script release_all reported cleanup_confirmed=true"
        );
        assert!(
            report.in_flight_unknown,
            "R2 M4 regression: cancelled in-flight script with unconfirmed release must set in_flight_unknown=true"
        );

        script_src.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_m2_failed_desktop_click_clears_focus_cross_domain_releases_modifiers_and_tool_focus_blocks_native_kbd() {
        let desk_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s_src = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            71,
        ));
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));

        struct TracedPhoneSurface {
            inner: MockPhoneSurface,
            trace: Arc<Mutex<Vec<String>>>,
        }
        impl TileSource for TracedPhoneSurface {
            fn surface_id(&self) -> &SurfaceId {
                self.inner.surface_id()
            }
            fn kind(&self) -> SurfaceKind {
                self.inner.kind()
            }
            fn default_label(&self) -> String {
                "Phone".to_owned()
            }
            fn default_role(&self) -> HitRole {
                HitRole::Direct
            }
            fn domain(&self) -> &ControlDomain {
                TileSource::domain(&self.inner)
            }
            fn latest(&self) -> watch::Receiver<Arc<TileState>> {
                self.inner.latest()
            }
            fn request_refresh(&self, cause: RefreshCause) {
                self.inner.request_refresh(cause)
            }
            fn shutdown(&self) -> SessionFuture<'_, ()> {
                self.inner.shutdown()
            }
        }
        impl SurfaceControl for TracedPhoneSurface {
            fn domain(&self) -> &ControlDomain {
                SurfaceControl::domain(&self.inner)
            }
            fn execute(
                &self,
                action: SurfaceAction,
                obs: Option<&ProviderObservation>,
                src: (u32, u32),
                cancel: CancellationToken,
            ) -> SessionFuture<'_, Result<super::super::EffectReceipt, super::super::SurfaceError>>
            {
                let tag = match &action {
                    SurfaceAction::Tap { .. } => "phone:tap",
                    SurfaceAction::Text { .. } => "phone:text",
                    SurfaceAction::ReleaseAll => "phone:release_all",
                    _ => "phone:other",
                };
                self.trace.lock().unwrap().push(tag.to_owned());
                self.inner.execute(action, obs, src, cancel)
            }
        }
        impl ControlSurface for TracedPhoneSurface {
            fn control(&self) -> Option<&dyn SurfaceControl> {
                Some(self)
            }
        }

        struct TracedE1Sink {
            trace: Arc<Mutex<Vec<String>>>,
            fail_next: Arc<std::sync::atomic::AtomicBool>,
        }
        impl E1ControlSink for TracedE1Sink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    self.trace.lock().unwrap().push("e1:failed".to_owned());
                    return E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Failed,
                        code: Some("desktop_rejected".to_owned()),
                        detail: Some("simulated E1 failure".to_owned()),
                        output: None,
                        held_modifiers: Vec::new(),
                    };
                }
                for flat in flatten_core_actions(&[action]) {
                    let tag = match flat {
                        CoreAction::KeyDown { .. } => "e1:key_down",
                        CoreAction::KeyUp { .. } => "e1:key_up",
                        CoreAction::ReleaseAll => "e1:release_all",
                        CoreAction::Click { .. } => "e1:click",
                        _ => "e1:other",
                    };
                    self.trace.lock().unwrap().push(tag.to_owned());
                }
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
        }

        let p_src = Arc::new(TracedPhoneSurface {
            inner: MockPhoneSurface::new("m2-phone", 1080, 2400),
            trace: Arc::clone(&trace),
        });
        let router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Split,
                    main_tile: Some(TileId::new("S")),
                    split_ratio: Some(0.5),
                    border_px: 2,
                    header_px: 20,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("S"),
                        label: "Desktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&s_src) as Arc<dyn ControlSurface>,
                        rx: s_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("P"),
                        label: "Phone".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&p_src) as Arc<dyn ControlSurface>,
                        rx: p_src.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("m2 router"),
        );
        let frame = router.capture_baseline(640, 360).await.unwrap();
        let scene = frame.scene_map.clone().unwrap();
        let s_rect = scene.tile("S").unwrap().content;
        let p_rect = scene.tile("P").unwrap().content;
        let (sx, sy) = ((s_rect.x + s_rect.width / 2) as i32, (s_rect.y + s_rect.height / 2) as i32);
        let (px, py) = ((p_rect.x + p_rect.width / 2) as i32, (p_rect.y + p_rect.height / 2) as i32);

        let fail_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(640, 360, desk_bounds),
            Box::new(TracedE1Sink {
                trace: Arc::clone(&trace),
                fail_next: Arc::clone(&fail_next),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&router) as Arc<dyn SurfaceDispatch>);
        disp.sync_surface_scene(scene);

        // 3a) Click P (focus=P) -> Click S fails in E1 -> next batch bare `text` MUST reject
        //     instead of leaking into stale phone focus P!
        let _ = disp.dispatch_slice(&[ReadyCommand {
            command_id: "c_p1".to_owned(),
            command: json!({"type": "click", "x": px, "y": py}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 1,
            inbound_order: (1, 0),
            source_frame_id: None,
        }]);
        fail_next.store(true, Ordering::SeqCst);
        let _ = disp.dispatch_slice(&[ReadyCommand {
            command_id: "c_s_fail".to_owned(),
            command: json!({"type": "click", "x": sx, "y": sy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 2,
            inbound_order: (2, 0),
            source_frame_id: None,
        }]);
        let text_after_fail = disp.dispatch_slice(&[ReadyCommand {
            command_id: "t_after_fail".to_owned(),
            command: json!({"type": "text", "text": "must_not_leak"}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 3,
            inbound_order: (3, 0),
            source_frame_id: None,
        }]);
        assert_eq!(text_after_fail[0].status, cua_brain::skydive::CommandStatus::Failed);
        assert_eq!(text_after_fail[0].code.as_deref(), Some("focus_required"));
        assert!(
            !p_src
                .inner
                .actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::Text { .. })),
            "R2 M2 regression: bare text leaked to old phone focus P after desktop click failed!"
        );

        // 3b) Cross-domain modifier release: click(S) + hold(Control) -> click(P) MUST release
        //     Ctrl on desktop BEFORE tap(P) executes!
        trace.lock().unwrap().clear();
        let _ = disp.dispatch_slice(&[
            ReadyCommand {
                command_id: "c_s_ok".to_owned(),
                command: json!({"type": "click", "x": sx, "y": sy}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "h_ctrl".to_owned(),
                command: json!({"type": "hold", "key": "Control"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 1),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "c_p_after_ctrl".to_owned(),
                command: json!({"type": "click", "x": px, "y": py}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 2),
                source_frame_id: None,
            },
        ]);
        let evs = trace.lock().unwrap().clone();
        let key_down_idx = evs.iter().position(|e| e == "e1:key_down").expect("KeyDown recorded");
        let release_idx = evs
            .iter()
            .position(|e| e == "e1:key_up" || e == "e1:release_all")
            .expect("modifier release recorded");
        let phone_tap_idx = evs.iter().position(|e| e == "phone:tap").expect("phone tap recorded");
        assert!(
            key_down_idx < release_idx && release_idx < phone_tap_idx,
            "R2 M2 regression: expected KeyDown < Release < phone:tap, got {evs:?}"
        );

        // 3c) Explicit `surface_input(P, tap)` allows `surface_input(P, text)` (positive),
        //     while blocking late unaddressed native `text` through SkydiveDispatcher!
        let list_cur = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let p_token = list_cur["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "P")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let tap_tool = router
            .input(SurfaceInputRequest {
                tile: "P".to_owned(),
                token: p_token,
                op: "tap".to_owned(),
                x: Some(500.0),
                y: Some(500.0),
                x2: None,
                y2: None,
                value: None,
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("surface_input tap P");
        let list_after_tool = router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let p_token2 = list_after_tool["tiles"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "P")
            .unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(tap_tool["accepted"] == json!(true));
        // Positive: explicit `surface_input(P, text)` works.
        router
            .input(SurfaceInputRequest {
                tile: "P".to_owned(),
                token: p_token2,
                op: "text".to_owned(),
                x: None,
                y: None,
                x2: None,
                y2: None,
                value: Some("explicit_ok".to_owned()),
                scale: None,
                duration_ms: None,
            })
            .await
            .expect("explicit surface_input text after tool tap succeeds");
        // Negative: unaddressed native `text` MUST be rejected!
        let native_after_tool = disp.dispatch_slice(&[ReadyCommand {
            command_id: "native_late_text".to_owned(),
            command: json!({"type": "text", "text": "native_leak"}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 5,
            inbound_order: (5, 0),
            source_frame_id: None,
        }]);
        assert_eq!(native_after_tool[0].status, cua_brain::skydive::CommandStatus::Failed);
        assert_eq!(native_after_tool[0].code.as_deref(), Some("focus_required"));
        assert!(
            !p_src
                .inner
                .actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::Text { text } if text == "native_leak")),
            "R2 M2 regression: unaddressed native text leaked into surface_input-focused tile!"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_m3_streaming_hold_move_release_rejects_pip_crossing_in_place_and_allows_clear_path() {
        let desk_bounds = Rect {
            x: 0,
            y: 0,
            width: 640,
            height: 360,
        };
        let s_src = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            81,
        ));
        let pip_src = Arc::new(MockPhoneSurface::new("pip-ro", 640, 360));
        let router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Custom,
                    main_tile: None,
                    split_ratio: None,
                    border_px: 0,
                    header_px: 0,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("S"),
                        label: "Desktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: Some(CustomTileRect::Pixels {
                            x: 0,
                            y: 0,
                            w: 640,
                            h: 360,
                        }),
                        z: 0,
                        header_px: Some(0),
                        stale_after: None,
                        surface: Arc::clone(&s_src) as Arc<dyn ControlSurface>,
                        rx: s_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("PIP"),
                        label: "ReadOnlyPIP".to_owned(),
                        role: HitRole::ReadOnly,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: Some(CustomTileRect::Pixels {
                            x: 195,
                            y: 130,
                            w: 90,
                            h: 90,
                        }),
                        z: 10,
                        header_px: Some(0),
                        stale_after: None,
                        surface: Arc::clone(&pip_src) as Arc<dyn ControlSurface>,
                        rx: pip_src.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("pip hold router"),
        );
        let frame = router.capture_baseline(640, 360).await.unwrap();
        let scene = frame.scene_map.clone().unwrap();
        let e1_log = Arc::new(Mutex::new(Vec::<CoreAction>::new()));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(640, 360, desk_bounds),
            Box::new(RecordingE1Sink {
                actions: Arc::clone(&e1_log),
                fail_next: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&router) as Arc<dyn SurfaceDispatch>);
        disp.sync_surface_scene(scene);

        // Negative: streaming hold(100,180) -> move(370,180) crosses PIP [195,285)x[130,220)!
        let blocked = disp.dispatch_slice(&[
            ReadyCommand {
                command_id: "h_bad".to_owned(),
                command: json!({"type": "hold", "button": "left", "x": 100, "y": 180}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 1,
                inbound_order: (1, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "m_bad".to_owned(),
                command: json!({"type": "move", "x": 370, "y": 180}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 1,
                inbound_order: (1, 1),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "r_bad".to_owned(),
                command: json!({"type": "release"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 1,
                inbound_order: (1, 2),
                source_frame_id: None,
            },
        ]);
        assert_eq!(
            blocked[0].status,
            cua_brain::skydive::CommandStatus::Succeeded,
            "initial hold at (100,180) on S succeeds"
        );
        assert!(
            blocked[1].status == cua_brain::skydive::CommandStatus::Failed
                && blocked[1].code.as_deref() == Some("occluded_drag"),
            "R2 M3 regression: move(370,180) crossing PIP must reject with occluded_drag, got {:?}",
            blocked[1]
        );
        let flat_bad = flatten_core_actions(&e1_log.lock().unwrap());
        let crossed_move = flat_bad.iter().any(|a| match a {
            CoreAction::Move {
                target: divekit_contract::Target::Point(pt),
            } => pt.x > 0.5,
            _ => false,
        });
        assert!(
            !crossed_move,
            "R2 M3 regression: E1 received Move past PIP occluder! actions={flat_bad:?}"
        );
        assert!(
            flat_bad
                .iter()
                .any(|a| matches!(a, CoreAction::MouseUp { .. } | CoreAction::ReleaseAll)),
            "R2 M3 regression: held button was not released in place after PIP crossing"
        );

        // Positive (symmetric): hold(100,50) -> move(370,50) -> release ABOVE the PIP succeeds!
        e1_log.lock().unwrap().clear();
        let clear = disp.dispatch_slice(&[
            ReadyCommand {
                command_id: "h_ok".to_owned(),
                command: json!({"type": "hold", "button": "left", "x": 100, "y": 50}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 2,
                inbound_order: (2, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "m_ok".to_owned(),
                command: json!({"type": "move", "x": 370, "y": 50}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 2,
                inbound_order: (2, 1),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "r_ok".to_owned(),
                command: json!({"type": "release"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 2,
                inbound_order: (2, 2),
                source_frame_id: None,
            },
        ]);
        assert!(
            clear[0].status == cua_brain::skydive::CommandStatus::Succeeded
                && clear[1].status == cua_brain::skydive::CommandStatus::Succeeded
                && clear[2].status == cua_brain::skydive::CommandStatus::Succeeded,
            "clear path must succeed: {clear:?}"
        );
        let flat_ok = flatten_core_actions(&e1_log.lock().unwrap());
        assert!(
            flat_ok.iter().any(|a| match a {
                CoreAction::Move {
                    target: divekit_contract::Target::Point(pt),
                } => pt.x > 0.5,
                _ => false,
            }),
            "positive check: clear unoccluded hold->move->release must reach right side"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_as3_m5_m6_case_insensitive_selectors_readonly_context_and_disabled_reconnect_rev_guard() {
        // 5a) Real loopback `kiki.cua.provider.v1` server hosting `uu:1` and `uu:2`:
        //     `Remote:uu:2` (uppercase `R`) MUST preserve `uu:2` and observe `uu:2`, NOT `uu:1`!
        let observed_targets = Arc::new(Mutex::new(Vec::<String>::new()));
        let obs_clone = Arc::clone(&observed_targets);
        let tiny_png = {
            let img = RgbaImage::from_pixel(16, 16, image::Rgba([0, 200, 0, 255]));
            let mut cursor = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, cursor.into_inner())
        };
        let png_clone = tiny_png.clone();
        let app = axum::Router::new()
            .route(
                "/v1/targets",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "ok": true,
                        "targets": [
                            {"id": "uu:1", "label": "First", "kind": "uu_remote", "online": true, "status": "ready"},
                            {"id": "uu:2", "label": "Second", "kind": "uu_remote", "online": true, "status": "ready"}
                        ]
                    }))
                }),
            )
            .route(
                "/v1/observe",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                    let obs = Arc::clone(&obs_clone);
                    let b64 = png_clone.clone();
                    async move {
                        if let Some(tid) = body.get("targetId").and_then(Value::as_str) {
                            obs.lock().unwrap().push(tid.to_owned());
                        }
                        axum::Json(json!({
                            "ok": true,
                            "screenshotId": "shot-uu2",
                            "imageBase64": b64,
                            "mimeType": "image/png",
                            "logicalSize": {"width": 16, "height": 16},
                            "takeoverActive": false
                        }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let now_ms = cua_targets::now_unix_ms();
        let lease_json = json!({
            "protocol": "kiki.cua.provider.v1",
            "providerId": "test-uu-bus",
            "displayName": "TestUU",
            "pid": std::process::id(),
            "endpoint": format!("http://127.0.0.1:{}", addr.port()),
            "authToken": "0123456789abcdef0123456789abcdef",
            "startedAtMs": now_ms,
            "updatedAtMs": now_ms,
            "ttlMs": 60000,
            "capabilities": ["observe", "act"]
        })
        .to_string();
        let lease = cua_targets::CuaProviderLease::parse_json(&lease_json, None).unwrap();
        let bus_client = Arc::new(cua_targets::UuRemoteBusClient::from_lease(lease).unwrap());

        let plan_remote = super::super::SurfacePlan::from_spec_str("Remote:uu:2").unwrap();
        let remote_router = super::super::assemble_surface_router(
            &plan_remote,
            (640, 360),
            super::super::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: true,
                device_runtime: None,
                config_path: None,
                remote_providers: Some(vec![bus_client]),
                remote_bus_dir_override: None,
                lease_owner_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("assemble Remote:uu:2");
        for _ in 0..40 {
            if !observed_targets.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let seen = observed_targets.lock().unwrap().clone();
        assert!(
            seen.iter().any(|t| t == "uu:2") && !seen.iter().any(|t| t == "uu:1"),
            "R2 AS3/M5 regression: Remote:uu:2 observed {seen:?}, expected strictly uu:2!"
        );
        // Positive context check: controllable external remote router mentions `surface_input`.
        assert!(
            remote_router.build_context_summary().contains("surface_input"),
            "controllable external router context should mention surface_input"
        );
        remote_router.shutdown().await;
        srv_handle.abort();

        // 5b) Mixed-case `Display:\\.\DISPLAY2` resolves secondary monitor (not active primary)!
        assert_eq!(
            super::super::plan::strip_prefix_ascii_ci(r"Display:\\.\DISPLAY2", "display:"),
            Some(r"\\.\DISPLAY2")
        );
        let monitors = vec![
            divekit_contract::MonitorInfo {
                id: r"\\.\DISPLAY1".to_owned(),
                primary: true,
                scale_factor: 1.0,
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                work_area: Some(Rect {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1040,
                }),
            },
            divekit_contract::MonitorInfo {
                id: r"\\.\DISPLAY2".to_owned(),
                primary: false,
                scale_factor: 1.0,
                bounds: Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                work_area: Some(Rect {
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1040,
                }),
            },
        ];
        let plan_disp = super::super::SurfacePlan::from_spec_str(r"Display:\\.\DISPLAY2").unwrap();
        let disp_router = super::super::assemble_surface_router(
            &plan_disp,
            (640, 360),
            super::super::SurfaceAssemblyContext {
                local_desktop: Some(super::super::LocalDesktopAssembly {
                    ipc_endpoint: std::path::PathBuf::from(r"\\.\pipe\kikidive-test-nonexistent"),
                    display_policy: cua_brain::skydive::DisplayPolicy::default(),
                    monitors,
                    active_monitor_id: r"\\.\DISPLAY1".to_owned(),
                    frame_interval: Duration::from_millis(200),
                    max_patch_budget: Some(2),
                    include_cursor: false,
                    input_enabled: false,
                    #[cfg(windows)]
                    focus_host: None,
                }),
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: false,
                device_runtime: None,
                config_path: None,
                remote_providers: None,
                remote_bus_dir_override: None,
                lease_owner_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("assemble Display:\\\\.\\DISPLAY2");
        assert_eq!(
            disp_router.current_scene().tile("S1").unwrap().status,
            TileStatus::Starting,
            "Display:\\\\.\\DISPLAY2 matched secondary monitor (Starting, not Offline unknown monitor)"
        );
        disp_router.shutdown().await;

        // 5c + 6) Pure read-only / disabled permissions router:
        //   - `build_context_summary()` MUST NOT mention `surface_input`;
        //   - `reconnect` MUST validate `rev` (`9999` -> `refresh_required`);
        //   - `reconnect` with valid `rev` on static disabled OfflineStubSource MUST return
        //     `refresh_requested: false` and explicit disabled reason!
        let plan_ro = super::super::SurfacePlan::from_spec_str("phone:auto,camera:test:desk").unwrap();
        let ro_router = super::super::assemble_surface_router(
            &plan_ro,
            (640, 360),
            super::super::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: false,
                device_runtime: None,
                config_path: None,
                remote_providers: None,
                remote_bus_dir_override: None,
                lease_owner_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("assemble ro router");
        assert!(
            !ro_router.build_context_summary().contains("surface_input"),
            "R2 AS3 regression: read-only router context mentioned non-existent surface_input!"
        );
        let list_ro = ro_router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let ro_rev = list_ro["rev"].as_u64().unwrap();
        let bad_rev_err = ro_router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("P1".to_owned()),
                layout: None,
                region: None,
                rev: Some(9999),
                page: None,
            })
            .await
            .expect_err("stale rev reconnect must fail");
        assert_eq!(bad_rev_err.0, "refresh_required");

        let rec_disabled = ro_router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("P1".to_owned()),
                layout: None,
                region: None,
                rev: Some(ro_rev),
                page: None,
            })
            .await
            .expect("valid rev reconnect on disabled tile");
        assert_eq!(
            rec_disabled["refresh_requested"],
            json!(false),
            "R2 M6 regression: static disabled stub falsely reported refresh_requested=true"
        );
        assert_eq!(rec_disabled["reconnected"], json!(false));
        assert!(
            rec_disabled["tiles"][0]["reason"]
                .as_str()
                .is_some_and(|r| r.contains("disabled")),
            "expected disabled reason in reconnect report: {rec_disabled}"
        );
        ro_router.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn r2_delta_overlay_z_topmost_immediate_in_flight_stop_release_failure_and_unavailable_camera_refresh() {
        // 1) AS / M1: Custom z-ordered overlay with desktop S (0,120,200,120, z=10) over
        //    full-canvas phone P (0,0,640,360, z=0). Initial AND post-restore clicks at (100,180)
        //    must route to S (`control_ready=true`), while zoom(P) rejects (100,180) as reassigned.
        let desk_bounds = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let s_src = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            95,
        ));
        let p_src = Arc::new(MockPhoneSurface::new("overlay-under-p", 640, 360));
        let overlay_router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Custom,
                    main_tile: None,
                    split_ratio: None,
                    border_px: 0,
                    header_px: 0,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("P"),
                        label: "UnderPhone".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: Some(CustomTileRect::Pixels {
                            x: 0,
                            y: 0,
                            w: 640,
                            h: 360,
                        }),
                        z: 0,
                        header_px: Some(0),
                        stale_after: None,
                        surface: Arc::clone(&p_src) as Arc<dyn ControlSurface>,
                        rx: p_src.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("S"),
                        label: "TopDesktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: Some(CustomTileRect::Pixels {
                            x: 0,
                            y: 120,
                            w: 200,
                            h: 120,
                        }),
                        z: 10,
                        header_px: Some(0),
                        stale_after: None,
                        surface: Arc::clone(&s_src) as Arc<dyn ControlSurface>,
                        rx: s_src.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("overlay router"),
        );
        let _ = overlay_router.capture_baseline(640, 360).await.unwrap();
        let clock = MonotonicClock::new();
        let click_100_180 = cua_brain::skydive::protocol::parse_command(
            &json!({"type": "click", "x": 100, "y": 180}),
        )
        .unwrap();
        let dec_init = overlay_router.route_command("init_s", &click_100_180, (0, 0), &clock);
        assert!(
            matches!(dec_init, SurfaceRouteDecision::LocalDesktop { ref tile_id, .. } if tile_id.as_str() == "S"),
            "R2-delta AS/M1 regression: top-z desktop S at (100,180) blocked by underlying P: {dec_init:?}"
        );
        let list_ov = overlay_router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(list_ov["control_ready"], json!(true));
        let z_p = overlay_router
            .manage(SurfaceManageRequest {
                op: "zoom".to_owned(),
                tile: Some("P".to_owned()),
                layout: None,
                region: None,
                rev: list_ov["rev"].as_u64(),
                page: None,
            })
            .await
            .unwrap();
        let dec_zoomed_p = overlay_router.route_command("zoomed_p", &click_100_180, (0, 0), &clock);
        assert!(
            matches!(dec_zoomed_p, SurfaceRouteDecision::Rejected { ref result, .. } if result.code.as_deref() == Some("scene_reassigned_use_surface_input")),
            "zoom(P) must still block raw click on S's original top-z pixel (100,180): {dec_zoomed_p:?}"
        );
        let rest_ov = overlay_router
            .manage(SurfaceManageRequest {
                op: "restore".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: z_p["rev"].as_u64(),
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(rest_ov["control_ready"], json!(true));
        let dec_rest = overlay_router.route_command("rest_s", &click_100_180, (0, 0), &clock);
        assert!(
            matches!(dec_rest, SurfaceRouteDecision::LocalDesktop { ref tile_id, .. } if tile_id.as_str() == "S"),
            "R2-delta AS/M1 regression: post-restore top-z desktop S at (100,180) rejected: {dec_rest:?}"
        );

        // 2) M2: (a) Domain switch to desktop rejected because P refuses release_all revokes
        //    native keyboard focus so next batch bare text does NOT leak into old P;
        //    (b) Cross-domain hold(Ctrl on S) -> click(P) aborts when E1 refuses KeyUp & ReleaseAll
        //        with ZERO tap sent to P;
        //    (c) Normal hold(left on S) -> release sends only ONE MouseUp (no extra duplicate round-trip).
        struct ReleaseRejectPhone {
            inner: MockPhoneSurface,
            reject_release: Arc<std::sync::atomic::AtomicBool>,
        }
        impl TileSource for ReleaseRejectPhone {
            fn surface_id(&self) -> &SurfaceId {
                self.inner.surface_id()
            }
            fn kind(&self) -> SurfaceKind {
                self.inner.kind()
            }
            fn default_label(&self) -> String {
                "RejectPhone".to_owned()
            }
            fn default_role(&self) -> HitRole {
                HitRole::Direct
            }
            fn domain(&self) -> &ControlDomain {
                TileSource::domain(&self.inner)
            }
            fn latest(&self) -> watch::Receiver<Arc<TileState>> {
                self.inner.latest()
            }
            fn request_refresh(&self, cause: RefreshCause) {
                self.inner.request_refresh(cause)
            }
            fn shutdown(&self) -> SessionFuture<'_, ()> {
                self.inner.shutdown()
            }
        }
        impl SurfaceControl for ReleaseRejectPhone {
            fn domain(&self) -> &ControlDomain {
                SurfaceControl::domain(&self.inner)
            }
            fn execute(
                &self,
                action: SurfaceAction,
                obs: Option<&ProviderObservation>,
                src: (u32, u32),
                cancel: CancellationToken,
            ) -> SessionFuture<'_, Result<super::super::EffectReceipt, super::super::SurfaceError>>
            {
                if matches!(action, SurfaceAction::ReleaseAll)
                    && self.reject_release.load(Ordering::SeqCst)
                {
                    return Box::pin(async {
                        Err(super::super::SurfaceError::new(
                            "release_denied",
                            "phone refused release_all",
                        ))
                    });
                }
                self.inner.execute(action, obs, src, cancel)
            }
        }
        impl ControlSurface for ReleaseRejectPhone {
            fn control(&self) -> Option<&dyn SurfaceControl> {
                Some(self)
            }
        }

        struct ReleaseFailE1Sink {
            actions: Arc<Mutex<Vec<CoreAction>>>,
            fail_releases: Arc<std::sync::atomic::AtomicBool>,
        }
        impl E1ControlSink for ReleaseFailE1Sink {
            fn execute(&mut self, epoch: ExecutionEpoch, action: CoreAction) -> E1ActionReceipt {
                let flats = flatten_core_actions(std::slice::from_ref(&action));
                self.actions.lock().unwrap().extend(flats.iter().cloned());
                let is_rel = flats.iter().any(|a| {
                    matches!(
                        a,
                        CoreAction::KeyUp { .. }
                            | CoreAction::MouseUp { .. }
                            | CoreAction::ReleaseAll
                    )
                });
                if is_rel && self.fail_releases.load(Ordering::SeqCst) {
                    return E1ActionReceipt {
                        epoch,
                        status: E1ActionStatus::Failed,
                        code: Some("e1_release_failed".to_owned()),
                        detail: Some("simulated release failure".to_owned()),
                        output: None,
                        held_modifiers: Vec::new(),
                    };
                }
                E1ActionReceipt {
                    epoch,
                    status: E1ActionStatus::Succeeded,
                    code: None,
                    detail: None,
                    output: None,
                    held_modifiers: Vec::new(),
                }
            }
        }

        let reject_p_rel = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let p_rel = Arc::new(ReleaseRejectPhone {
            inner: MockPhoneSurface::new("m2-delta-p", 1080, 2400),
            reject_release: Arc::clone(&reject_p_rel),
        });
        let s_rel = Arc::new(MockLocalDesktopSurface::new(
            desk_bounds,
            RgbaImage::from_pixel(640, 360, image::Rgba([20, 20, 20, 255])),
            SurfaceRotation::Deg0,
            96,
        ));
        let m2_router = Arc::new(
            SurfaceRouter::new(
                SurfaceRouterConfig {
                    canvas: (640, 360),
                    layout: SurfaceLayoutKind::Split,
                    main_tile: Some(TileId::new("S")),
                    split_ratio: Some(0.5),
                    border_px: 2,
                    header_px: 20,
                    layout_script: None,
                },
                vec![
                    RegisteredSurface {
                        tile_id: TileId::new("S"),
                        label: "Desktop".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&s_rel) as Arc<dyn ControlSurface>,
                        rx: s_rel.latest(),
                    },
                    RegisteredSurface {
                        tile_id: TileId::new("P"),
                        label: "Phone".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: None,
                        stale_after: None,
                        surface: Arc::clone(&p_rel) as Arc<dyn ControlSurface>,
                        rx: p_rel.latest(),
                    },
                ],
                None,
                CancellationToken::new(),
            )
            .await
            .expect("m2 delta router"),
        );
        let m2_frame = m2_router.capture_baseline(640, 360).await.unwrap();
        let m2_scene = m2_frame.scene_map.clone().unwrap();
        let sr = m2_scene.tile("S").unwrap().content;
        let pr = m2_scene.tile("P").unwrap().content;
        let (sx, sy) = ((sr.x + sr.width / 2) as i32, (sr.y + sr.height / 2) as i32);
        let (px, py) = ((pr.x + pr.width / 2) as i32, (pr.y + pr.height / 2) as i32);

        let e1_acts = Arc::new(Mutex::new(Vec::<CoreAction>::new()));
        let fail_e1_rel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut disp = SkydiveDispatcher::new(
            DispatcherConfig::new(640, 360, desk_bounds),
            Box::new(ReleaseFailE1Sink {
                actions: Arc::clone(&e1_acts),
                fail_releases: Arc::clone(&fail_e1_rel),
            }),
            Box::new(AutoElapsedConfirmation),
        )
        .with_surface_dispatch(Arc::clone(&m2_router) as Arc<dyn SurfaceDispatch>);
        disp.sync_surface_scene(m2_scene);

        // 2a) Click P (focus=P, P held) -> Click S fails with release_failed -> next bare text MUST reject!
        let _ = disp.dispatch_slice(&[ReadyCommand {
            command_id: "c_p".to_owned(),
            command: json!({"type": "click", "x": px, "y": py}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 1,
            inbound_order: (1, 0),
            source_frame_id: None,
        }]);
        let r_fail_sw = disp.dispatch_slice(&[ReadyCommand {
            command_id: "c_s_rel_fail".to_owned(),
            command: json!({"type": "click", "x": sx, "y": sy}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 2,
            inbound_order: (2, 0),
            source_frame_id: None,
        }]);
        assert_eq!(r_fail_sw[0].status, cua_brain::skydive::CommandStatus::Failed);
        assert_eq!(r_fail_sw[0].code.as_deref(), Some("release_failed"));
        let r_bare_text = disp.dispatch_slice(&[ReadyCommand {
            command_id: "t_no_leak".to_owned(),
            command: json!({"type": "text", "text": "leak_after_release_fail"}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 3,
            inbound_order: (3, 0),
            source_frame_id: None,
        }]);
        assert_eq!(r_bare_text[0].status, cua_brain::skydive::CommandStatus::Failed);
        assert_eq!(r_bare_text[0].code.as_deref(), Some("focus_required"));
        assert!(
            !p_rel
                .inner
                .actions
                .lock()
                .unwrap()
                .iter()
                .any(|a| matches!(a, SurfaceAction::Text { .. })),
            "R2-delta M2 regression: bare text leaked to old P after domain switch release_failed!"
        );

        // 2b) Hold Ctrl on S, then make E1 fail KeyUp & ReleaseAll -> tap(P) MUST fail & send 0 taps to P!
        reject_p_rel.store(false, Ordering::SeqCst);
        p_rel.inner.actions.lock().unwrap().clear();
        let _ = disp.dispatch_slice(&[
            ReadyCommand {
                command_id: "c_s_ok".to_owned(),
                command: json!({"type": "click", "x": sx, "y": sy}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "h_ctrl".to_owned(),
                command: json!({"type": "hold", "key": "Control"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 4,
                inbound_order: (4, 1),
                source_frame_id: None,
            },
        ]);
        fail_e1_rel.store(true, Ordering::SeqCst);
        p_rel.inner.actions.lock().unwrap().clear();
        let r_cross_fail = disp.dispatch_slice(&[ReadyCommand {
            command_id: "c_p_blocked".to_owned(),
            command: json!({"type": "click", "x": px, "y": py}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 5,
            inbound_order: (5, 0),
            source_frame_id: None,
        }]);
        assert_eq!(
            r_cross_fail[0].status,
            cua_brain::skydive::CommandStatus::Failed,
            "R2-delta M2 regression: cross-domain click succeeded even though desktop KeyUp/ReleaseAll failed!"
        );
        assert!(
            p_rel.inner.actions.lock().unwrap().is_empty(),
            "R2-delta M2 regression: P received tap despite failed desktop modifier release!"
        );

        // 2c) Normal hold(left on S) -> release emits ONLY a single MouseUp (no duplicate ReleaseAll -> MouseUp).
        fail_e1_rel.store(false, Ordering::SeqCst);
        let _ = disp.dispatch_slice(&[ReadyCommand {
            command_id: "rel_ctrl".to_owned(),
            command: json!({"type": "release"}),
            origin_epoch: ExecutionEpoch(1),
            batch_seq: 6,
            inbound_order: (6, 0),
            source_frame_id: None,
        }]);
        e1_acts.lock().unwrap().clear();
        let _ = disp.dispatch_slice(&[
            ReadyCommand {
                command_id: "h_btn".to_owned(),
                command: json!({"type": "hold", "button": "left", "x": sx, "y": sy}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 7,
                inbound_order: (7, 0),
                source_frame_id: None,
            },
            ReadyCommand {
                command_id: "r_btn".to_owned(),
                command: json!({"type": "release"}),
                origin_epoch: ExecutionEpoch(1),
                batch_seq: 7,
                inbound_order: (7, 1),
                source_frame_id: None,
            },
        ]);
        let mouse_ups = e1_acts
            .lock()
            .unwrap()
            .iter()
            .filter(|a| matches!(a, CoreAction::MouseUp { .. }))
            .count();
        assert_eq!(
            mouse_ups, 1,
            "R2-delta M2 regression: explicit release sent {mouse_ups} MouseUp calls instead of 1"
        );

        // 3) M4: Immediate emergency_stop after cancelling parent token WITHOUT awaiting in-flight
        //    `surface_input(tap)` future first MUST report `in_flight_unknown=true` when release_all refuses!
        let python = if cfg!(windows) { "python" } else { "python3" };
        let mut probe = tokio::process::Command::new(python);
        probe.arg("--version");
        super::super::configure_hidden_command(&mut probe);
        if probe.output().await.is_ok() {
            let dir = tempfile::tempdir().expect("tempdir");
            let latch_path = dir.path().join("latch.txt");
            let latch_str = latch_path.to_string_lossy().replace('\\', "/");
            let img_path = dir.path().join("frame.png");
            let img_str = img_path.to_string_lossy().replace('\\', "/");
            RgbaImage::from_pixel(32, 32, image::Rgba([0, 128, 255, 255]))
                .save(&img_path)
                .unwrap();
            let cap_py = format!(r#"import json; print(json.dumps({{"image_path": "{img_str}"}}))"#);
            let act_py = format!(
                r#"import json, sys, time
req = json.load(sys.stdin)
if req.get("op") == "tap":
    with open("{latch_str}", "w") as f:
        f.write("1")
        f.flush()
    time.sleep(3.0)
    print(json.dumps({{"ok": True}}))
else:
    print(json.dumps({{"ok": False, "detail": "refused_while_in_flight"}}))
"#
            );
            let scr = Arc::new(
                super::super::ScriptSource::spawn(
                    "Q",
                    "script:liveq",
                    Some("LiveQ".to_owned()),
                    SurfaceRotation::Deg0,
                    super::super::ScriptSourceConfig {
                        capture_cmd: python.to_owned(),
                        capture_args: vec!["-c".to_owned(), cap_py],
                        action_cmd: Some(python.to_owned()),
                        action_args: vec!["-c".to_owned(), act_py],
                        interval_ms: Some(100),
                        timeout_ms: Some(5_000),
                    },
                    None,
                    false,
                )
                .expect("spawn LiveQ"),
            );
            let parent_cancel = CancellationToken::new();
            let q_router = Arc::new(
                SurfaceRouter::new(
                    SurfaceRouterConfig {
                        canvas: (640, 360),
                        layout: SurfaceLayoutKind::Single,
                        main_tile: None,
                        split_ratio: None,
                        border_px: 0,
                        header_px: 0,
                        layout_script: None,
                    },
                    vec![RegisteredSurface {
                        tile_id: TileId::new("Q"),
                        label: "LiveQ".to_owned(),
                        role: HitRole::Direct,
                        rotation: SurfaceRotation::Deg0,
                        custom_rect: None,
                        z: 0,
                        header_px: Some(0),
                        stale_after: None,
                        surface: Arc::clone(&scr) as Arc<dyn ControlSurface>,
                        rx: scr.latest(),
                    }],
                    None,
                    parent_cancel.clone(),
                )
                .await
                .expect("q_router"),
            );
            // Wait until Q publishes a Live frame.
            for _ in 0..40 {
                let _ = q_router.capture_baseline(640, 360).await.unwrap();
                if q_router.current_scene().tile("Q").unwrap().status == TileStatus::Live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let list_q = q_router
                .manage(SurfaceManageRequest {
                    op: "list".to_owned(),
                    tile: None,
                    layout: None,
                    region: None,
                    rev: None,
                    page: None,
                })
                .await
                .unwrap();
            let q_token = list_q["tiles"][0]["token"].as_str().unwrap().to_owned();
            let q_bg = Arc::clone(&q_router);
            let tap_task = tokio::spawn(async move {
                q_bg.input(SurfaceInputRequest {
                    tile: "Q".to_owned(),
                    token: q_token,
                    op: "tap".to_owned(),
                    x: Some(500.0),
                    y: Some(500.0),
                    x2: None,
                    y2: None,
                    value: None,
                    scale: None,
                    duration_ms: None,
                })
                .await
            });
            for _ in 0..80 {
                if latch_path.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(latch_path.exists(), "in-flight script should have written latch=1");
            // Cancel parent token and IMMEDIATELY call emergency_stop WITHOUT awaiting tap_task first!
            parent_cancel.cancel();
            let stop_report = q_router.emergency_stop().await.expect("immediate stop report");
            assert!(
                !stop_report.cleanup_confirmed,
                "R2-delta M4: refused release_all must report cleanup_confirmed=false"
            );
            assert!(
                stop_report.in_flight_unknown,
                "R2-delta M4 regression: immediate emergency_stop before tap future unwound missed in_flight_unknown=true! report={stop_report:?}"
            );
            let _ = tap_task.await;
            q_router.shutdown().await;
        }

        // 4) M6: Static unavailable `camera:desk` reports `refresh_requested=false` on reconnect,
        //    while active `camera:test:desk` reports `refresh_requested=true`.
        let cam_plan = super::super::SurfacePlan::from_spec_str("camera:desk,camera:test:desk").unwrap();
        let cam_router = super::super::assemble_surface_router(
            &cam_plan,
            (640, 360),
            super::super::SurfaceAssemblyContext {
                local_desktop: None,
                local_emergency_stop: None,
                android_enabled: false,
                phone_adapter: None,
                wireless_phones: Vec::new(),
                remote_enabled: false,
                device_runtime: None,
                config_path: None,
                remote_providers: None,
                remote_bus_dir_override: None,
                lease_owner_id: None,
            },
            CancellationToken::new(),
        )
        .await
        .expect("cam router");
        let list_cam = cam_router
            .manage(SurfaceManageRequest {
                op: "list".to_owned(),
                tile: None,
                layout: None,
                region: None,
                rev: None,
                page: None,
            })
            .await
            .unwrap();
        let cam_rev = list_cam["rev"].as_u64();
        let rec_desk = cam_router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("CAM1".to_owned()),
                layout: None,
                region: None,
                rev: cam_rev,
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(
            rec_desk["refresh_requested"],
            json!(false),
            "R2-delta M6 regression: static unavailable camera:desk reported refresh_requested=true"
        );
        assert_eq!(rec_desk["tiles"][0]["refresh_requested"], json!(false));

        let rec_test = cam_router
            .manage(SurfaceManageRequest {
                op: "reconnect".to_owned(),
                tile: Some("CAM2".to_owned()),
                layout: None,
                region: None,
                rev: cam_rev,
                page: None,
            })
            .await
            .unwrap();
        assert_eq!(
            rec_test["refresh_requested"],
            json!(true),
            "positive check: active camera:test:desk must report refresh_requested=true"
        );
        cam_router.shutdown().await;
    }
}
