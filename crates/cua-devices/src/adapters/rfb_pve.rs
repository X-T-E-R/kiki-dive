//! Thin [`DeviceAdapter`] mounting `cua-devices-remote::rfb` (Proxmox VE VM RFB +
//! direct/SSH-tunneled VNC) and `cua-devices-remote::pve_qmp` onto [`crate::DeviceRuntime`].
//!
//! Credentials arrive exclusively via [`AdapterConnectContext::secret`] (consumed once
//! from [`crate::CredentialVault`] in RAM) and are handed directly to [`RfbSessionManager`]
//! wrapped in `SecretString` — never written to disk or logged.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cua_contract::{
    MouseButton, PhysicalDomainKey, canonical_domains_for_target, strip_prefix_ascii_ci,
};
use cua_devices_remote::error::RemoteDriverError;
use cua_devices_remote::pve_qmp::PveQmpBridge;
use cua_devices_remote::rfb::scancode::normalize_rfb_key_chord;
use cua_devices_remote::rfb::{
    DirtyRect, DirtyRectFrameOptions, DirtyRectRef, DirtyRegion, FramebufferDeltaView,
    PveGuestCapabilities, RfbAction, RfbActionBatch, RfbClient, RfbSessionInfo,
    RfbSessionManager, RfbStream, SharedFramebuffer, extract_rgba_subrect, pack_dirty_rect_frame,
    pack_dirty_rect_frame_borrowed,
};
use cua_devices_remote::types::{
    CanonicalRouteIdentity, ConnectionPhase as RemoteConnectionPhase, SecretString,
    parse_vnc_endpoint_host_port, validate_ssh_host_alias,
};
use futures::future::BoxFuture;
use parking_lot::Mutex as SyncMutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, NativeStreamGuard, WriteFence,
};
use crate::adapters::{
    build_target_geometry, downscale_rgba_for_max_edge, encode_rgba_for_observe,
    map_point_to_target_px,
};
use crate::model::{
    ActionStep, CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
    DeviceError, DeviceKind, FrameTransform, ObserveOptions, TargetGeometry, TargetOrigin,
    TargetPresence, TargetRecord, now_unix_ms,
};
use crate::store::DeviceStore;
use crate::stream::{
    MediaKind, ScreenFrameHeader, ScreenFramePacket, ScreenHub, generation_to_wire_epoch,
    media_flags,
};

/// Configurable runtime pacing for [`RfbPveDeviceAdapter`] (generous defaults, no hard ceilings).
#[derive(Clone, Debug)]
pub struct RfbPveAdapterConfig {
    /// Maximum wait before re-checking for an incremental RFB framebuffer update.
    pub frame_wait_timeout: Duration,
    /// Fallback duration when a `Drag` action omits `duration_ms`.
    pub default_drag_duration_ms: u64,
}

impl Default for RfbPveAdapterConfig {
    fn default() -> Self {
        Self {
            frame_wait_timeout: Duration::from_millis(500),
            default_drag_duration_ms: 200,
        }
    }
}

/// Per-route FIFO queue matching RFB `FramebufferUpdateRequest` watermarks to
/// incoming `FramebufferUpdate` frames so pre-subscription in-flight frames can
/// never be re-stamped onto a newer subscriber's watermark (F03).
#[derive(Default)]
struct RfbCaptureQueue {
    last_observed_seq: u64,
    last_observed_capture_seq: u64,
    pending: VecDeque<u64>,
}

impl RfbCaptureQueue {
    /// Drain any pending request watermarks whose frames already arrived while no
    /// stream task was polling, retaining the most recent popped watermark for
    /// `current_seq` so a concurrent stream task observing the same `frame_seq`
    /// keeps its exact watermark.
    fn sync_observed(&mut self, current_seq: u64) {
        while self.last_observed_seq < current_seq {
            self.last_observed_seq = self.last_observed_seq.saturating_add(1);
            if let Some(cap) = self.pending.pop_front() {
                self.last_observed_capture_seq = cap;
            }
        }
    }

    fn push_request(&mut self, capture_seq: u64) {
        self.pending.push_back(capture_seq);
    }

    /// Record an `observe()`-triggered incremental update request using sentinel
    /// watermark `0`. Consecutive `0` sentinels are coalesced idempotently so
    /// repeated static incremental polls on an RFC 6143 coalescing server occupy
    /// at most one slot and never accumulate linear latency on RectV1 switch,
    /// while non-zero subscriber watermarks are never merged or cleared (F03).
    fn push_observe_sentinel(&mut self) -> bool {
        if self.pending.back() == Some(&0) {
            false
        } else {
            self.pending.push_back(0);
            true
        }
    }

    /// Consume the oldest in-flight request watermark for a newly arrived frame at `frame_seq`.
    fn pop_for_frame(&mut self, frame_seq: u64, fallback_capture_seq: u64) -> u64 {
        if frame_seq < self.last_observed_seq {
            return fallback_capture_seq;
        }
        if frame_seq == self.last_observed_seq {
            return self.last_observed_capture_seq;
        }
        self.sync_observed(frame_seq);
        self.last_observed_capture_seq
    }
}

/// Verified per-spec receiver baseline for incremental `RectV1` emission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpecRectBaseline {
    last_frame_seq: u64,
    geometry_rev: u32,
    fb_width: u16,
    fb_height: u16,
    rotation: u16,
    generation: u64,
}

/// Packed `RectV1` frame ready for `ScreenHub` publication.
struct BuiltRectV1Packet {
    packet: ScreenFramePacket,
    dst_width: u32,
    dst_height: u32,
    #[cfg_attr(not(test), allow(dead_code))]
    emitted_full_frame: bool,
}

#[inline]
fn spec_needs_scale(width: u16, height: u16, max_edge: Option<u32>) -> bool {
    max_edge.is_some_and(|edge| edge > 0 && (u32::from(width) > edge || u32::from(height) > edge))
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn baseline_matches_delta(
    base: SpecRectBaseline,
    frame_seq: u64,
    prev_frame_seq: u64,
    effective_geom_rev: u32,
    width: u16,
    height: u16,
    rotation: u16,
    generation: u64,
) -> bool {
    base.last_frame_seq > 0
        && frame_seq == base.last_frame_seq.saturating_add(1)
        && prev_frame_seq == base.last_frame_seq
        && base.geometry_rev == effective_geom_rev
        && base.fb_width == width
        && base.fb_height == height
        && base.rotation == rotation
        && base.generation == generation
}

#[allow(clippy::too_many_arguments)]
fn pack_incremental_dirty_rects_packet(
    width: u16,
    height: u16,
    frame_seq: u64,
    base_frame_seq: u64,
    generation: u64,
    effective_geom_rev: u32,
    dirty_rects: &[DirtyRect],
    timestamp_us: u64,
) -> Option<BuiltRectV1Packet> {
    if dirty_rects.is_empty() {
        return None;
    }
    let opts = DirtyRectFrameOptions {
        frame_seq: frame_seq as u32,
        fb_width: width,
        fb_height: height,
        key_frame: false,
        takeover_active: false,
        stream_epoch: (generation & 0x3f) as u8,
    };
    let payload = pack_dirty_rect_frame(&opts, dirty_rects).ok()?;
    let hdr = ScreenFrameHeader::new(
        MediaKind::RectV1,
        media_flags::NONE,
        generation_to_wire_epoch(generation),
        effective_geom_rev,
        frame_seq as u32,
        base_frame_seq as u32,
        timestamp_us,
    );
    Some(BuiltRectV1Packet {
        packet: ScreenFramePacket {
            header: hdr,
            payload: Arc::from(payload),
        },
        dst_width: u32::from(width),
        dst_height: u32::from(height),
        emitted_full_frame: false,
    })
}

/// Phase-1 lock extraction result from [`RfbClient::wait_for_frame_after_with`].
enum ExtractedFramePayload {
    /// Unscaled incremental dirty sub-rectangles extracted directly under lock
    /// (zero full-frame RGBA allocation/copy).
    IncrementalOnly { dirty_rects: Vec<DirtyRect> },
    /// Full RGBA snapshot cloned once ONLY when at least one active spec requires
    /// `FULL_FRAME` or scaling.
    FullRgba {
        rgba: Arc<[u8]>,
        dirty_rects: Arc<[DirtyRegion]>,
    },
}

struct ExtractedRfbFrame {
    width: u16,
    height: u16,
    geometry_rev: u64,
    frame_seq: u64,
    prev_frame_seq: u64,
    pixel_ready: bool,
    requires_full_frame: bool,
    has_overlapping_copy_rect: bool,
    payload: ExtractedFramePayload,
}

#[allow(clippy::too_many_arguments)]
fn extract_rfb_frame_for_stream(
    view: FramebufferDeltaView<'_>,
    screen_hub: &ScreenHub,
    target_key: &str,
    generation: u64,
    initial_geometry_rev: u32,
    need_keyframe: bool,
    spec_baselines: &BTreeMap<Option<u32>, SpecRectBaseline>,
) -> ExtractedRfbFrame {
    if !view.pixel_ready || view.width == 0 || view.height == 0 || view.rgba.is_empty() {
        return ExtractedRfbFrame {
            width: view.width,
            height: view.height,
            geometry_rev: view.geometry_rev,
            frame_seq: view.frame_seq,
            prev_frame_seq: view.prev_frame_seq,
            pixel_ready: view.pixel_ready,
            requires_full_frame: view.requires_full_frame,
            has_overlapping_copy_rect: view.has_overlapping_copy_rect,
            payload: ExtractedFramePayload::IncrementalOnly {
                dirty_rects: Vec::new(),
            },
        };
    }

    let effective_geom_rev = (view.geometry_rev as u32).max(initial_geometry_rev);
    let specs = screen_hub.active_specs_for_codec(target_key, MediaKind::RectV1);
    let can_extract_incremental_only = !need_keyframe
        && !view.requires_full_frame
        && !view.has_overlapping_copy_rect
        && !view.dirty_rects.is_empty()
        && !specs.is_empty()
        && specs.iter().all(|spec| {
            !spec_needs_scale(view.width, view.height, spec.max_edge)
                && !screen_hub.has_consumer_awaiting_full_frame(
                    target_key,
                    MediaKind::RectV1,
                    spec.max_edge,
                )
                && spec_baselines.get(&spec.max_edge).copied().is_some_and(|base| {
                    baseline_matches_delta(
                        base,
                        view.frame_seq,
                        view.prev_frame_seq,
                        effective_geom_rev,
                        view.width,
                        view.height,
                        0,
                        generation,
                    )
                })
        });

    if can_extract_incremental_only {
        let mut dirty_rects = Vec::with_capacity(view.dirty_rects.len());
        let mut all_ok = true;
        for &region in view.dirty_rects {
            match extract_rgba_subrect(view.rgba, view.width, region) {
                Some(rgba) => dirty_rects.push(DirtyRect::rgba(
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    rgba,
                )),
                None => {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok && !dirty_rects.is_empty() {
            return ExtractedRfbFrame {
                width: view.width,
                height: view.height,
                geometry_rev: view.geometry_rev,
                frame_seq: view.frame_seq,
                prev_frame_seq: view.prev_frame_seq,
                pixel_ready: view.pixel_ready,
                requires_full_frame: view.requires_full_frame,
                has_overlapping_copy_rect: view.has_overlapping_copy_rect,
                payload: ExtractedFramePayload::IncrementalOnly { dirty_rects },
            };
        }
    }

    ExtractedRfbFrame {
        width: view.width,
        height: view.height,
        geometry_rev: view.geometry_rev,
        frame_seq: view.frame_seq,
        prev_frame_seq: view.prev_frame_seq,
        pixel_ready: view.pixel_ready,
        requires_full_frame: view.requires_full_frame,
        has_overlapping_copy_rect: view.has_overlapping_copy_rect,
        payload: ExtractedFramePayload::FullRgba {
            rgba: Arc::from(view.rgba),
            dirty_rects: Arc::from(view.dirty_rects),
        },
    }
}

/// Builds either an incremental `RectV1` dirty-rect packet (when unscaled, contiguous,
/// same-geometry, and safe against overlapping CopyRect) or a deterministic `FULL_FRAME`.
#[allow(clippy::too_many_arguments)]
fn build_rect_v1_packet_for_spec(
    fb: &SharedFramebuffer,
    max_edge: Option<u32>,
    generation: u64,
    effective_geom_rev: u32,
    rotation: u16,
    force_keyframe: bool,
    baseline: Option<SpecRectBaseline>,
    timestamp_us: u64,
) -> Option<BuiltRectV1Packet> {
    if fb.width == 0 || fb.height == 0 || fb.rgba.is_empty() {
        return None;
    }
    let needs_scale = spec_needs_scale(fb.width, fb.height, max_edge);

    let incremental_base = if !force_keyframe
        && !needs_scale
        && !fb.requires_full_frame
        && !fb.has_overlapping_copy_rect
        && !fb.dirty_rects.is_empty()
    {
        baseline.filter(|&base| {
            baseline_matches_delta(
                base,
                fb.frame_seq,
                fb.prev_frame_seq,
                effective_geom_rev,
                fb.width,
                fb.height,
                rotation,
                generation,
            )
        })
    } else {
        None
    };

    if let Some(base) = incremental_base {
        let mut dirty_rects: Vec<DirtyRect> = Vec::with_capacity(fb.dirty_rects.len());
        let mut all_extracted = true;
        for &region in fb.dirty_rects.iter() {
            match extract_rgba_subrect(&fb.rgba, fb.width, region) {
                Some(rgba) => {
                    dirty_rects.push(DirtyRect::rgba(
                        region.x,
                        region.y,
                        region.width,
                        region.height,
                        rgba,
                    ));
                }
                None => {
                    all_extracted = false;
                    break;
                }
            }
        }
        if all_extracted {
            if let Some(built) = pack_incremental_dirty_rects_packet(
                fb.width,
                fb.height,
                fb.frame_seq,
                base.last_frame_seq,
                generation,
                effective_geom_rev,
                &dirty_rects,
                timestamp_us,
            ) {
                return Some(built);
            }
        }
    }

    // Deterministic FULL_FRAME fallback (zero-copy borrow when unscaled).
    let flags = media_flags::FULL_FRAME | if force_keyframe { media_flags::KEYFRAME } else { 0 };
    if !needs_scale {
        let rect = DirtyRectRef::rgba(0, 0, fb.width, fb.height, &fb.rgba);
        let opts = DirtyRectFrameOptions {
            frame_seq: fb.frame_seq as u32,
            fb_width: fb.width,
            fb_height: fb.height,
            key_frame: true,
            takeover_active: false,
            stream_epoch: (generation & 0x3f) as u8,
        };
        let payload = pack_dirty_rect_frame_borrowed(&opts, &[rect]).ok()?;
        let hdr = ScreenFrameHeader::new(
            MediaKind::RectV1,
            flags,
            generation_to_wire_epoch(generation),
            effective_geom_rev,
            fb.frame_seq as u32,
            0,
            timestamp_us,
        );
        return Some(BuiltRectV1Packet {
            packet: ScreenFramePacket {
                header: hdr,
                payload: Arc::from(payload),
            },
            dst_width: u32::from(fb.width),
            dst_height: u32::from(fb.height),
            emitted_full_frame: true,
        });
    }

    let (scaled_rgba, dst_w, dst_h) = downscale_rgba_for_max_edge(
        &fb.rgba,
        u32::from(fb.width),
        u32::from(fb.height),
        max_edge,
    )?;
    let (Ok(w16), Ok(h16)) = (u16::try_from(dst_w), u16::try_from(dst_h)) else {
        return None;
    };
    let rect = DirtyRectRef::rgba(0, 0, w16, h16, &scaled_rgba);
    let opts = DirtyRectFrameOptions {
        frame_seq: fb.frame_seq as u32,
        fb_width: w16,
        fb_height: h16,
        key_frame: true,
        takeover_active: false,
        stream_epoch: (generation & 0x3f) as u8,
    };
    let payload = pack_dirty_rect_frame_borrowed(&opts, &[rect]).ok()?;
    let hdr = ScreenFrameHeader::new(
        MediaKind::RectV1,
        flags,
        generation_to_wire_epoch(generation),
        effective_geom_rev,
        fb.frame_seq as u32,
        0,
        timestamp_us,
    );
    Some(BuiltRectV1Packet {
        packet: ScreenFramePacket {
            header: hdr,
            payload: Arc::from(payload),
        },
        dst_width: dst_w,
        dst_height: dst_h,
        emitted_full_frame: true,
    })
}

/// Thin PVE/VNC RFB adapter backed directly by `cua-devices-remote::rfb::RfbSessionManager`
/// and optional `cua-devices-remote::pve_qmp::PveQmpBridge`.
pub struct RfbPveDeviceAdapter {
    manager: Arc<RfbSessionManager>,
    pve_bridge: Option<Arc<PveQmpBridge>>,
    store: Arc<dyn DeviceStore>,
    config: RfbPveAdapterConfig,
    /// Single authoritative `target_key -> CanonicalRouteIdentity` binding map populated on
    /// connect and cleared on disconnect so discover, observe, stream, act, release, and
    /// disconnect always resolve the exact same canonical route (including `vnc:...@ssh:...`
    /// and alias keys connected with explicit `address`/`ssh_host`).
    bound_routes: Arc<SyncMutex<HashMap<String, CanonicalRouteIdentity>>>,
    capture_queues: Arc<SyncMutex<HashMap<CanonicalRouteIdentity, RfbCaptureQueue>>>,
    obs_seq: AtomicU64,
}

impl RfbPveDeviceAdapter {
    #[must_use]
    pub fn new(store: Arc<dyn DeviceStore>) -> Self {
        Self::with_manager_and_bridge(store, RfbSessionManager::new(), None, RfbPveAdapterConfig::default())
    }

    #[must_use]
    pub fn with_pve_bridge(store: Arc<dyn DeviceStore>, bridge: Arc<PveQmpBridge>) -> Self {
        Self::with_manager_and_bridge(
            store,
            RfbSessionManager::new(),
            Some(bridge),
            RfbPveAdapterConfig::default(),
        )
    }

    /// Construct an RFB/PVE adapter wired to the real SSH-backed [`PveQmpBridge`]
    /// so Proxmox VE routes probe live `vdagent` & QGA capabilities automatically.
    #[must_use]
    pub fn with_real_pve_bridge(store: Arc<dyn DeviceStore>) -> Self {
        Self::with_pve_bridge(store, Arc::new(PveQmpBridge::with_real_transport()))
    }

    #[must_use]
    pub fn with_manager(store: Arc<dyn DeviceStore>, manager: RfbSessionManager) -> Self {
        Self::with_manager_and_bridge(store, manager, None, RfbPveAdapterConfig::default())
    }

    #[must_use]
    pub fn with_manager_and_bridge(
        store: Arc<dyn DeviceStore>,
        mut manager: RfbSessionManager,
        pve_bridge: Option<Arc<PveQmpBridge>>,
        config: RfbPveAdapterConfig,
    ) -> Self {
        if let Some(ref bridge) = pve_bridge {
            manager.set_pve_qmp_bridge(Arc::clone(bridge));
        }
        Self {
            manager: Arc::new(manager),
            pve_bridge,
            store,
            config,
            bound_routes: Arc::new(SyncMutex::new(HashMap::new())),
            capture_queues: Arc::new(SyncMutex::new(HashMap::new())),
            obs_seq: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn session_manager(&self) -> Arc<RfbSessionManager> {
        Arc::clone(&self.manager)
    }

    fn map_mouse_button(button: MouseButton) -> u8 {
        match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 4,
        }
    }

    fn map_remote_error(err: RemoteDriverError) -> DeviceError {
        match err {
            RemoteDriverError::Cancelled { operation } => DeviceError::Cancelled {
                reason: operation,
            },
            RemoteDriverError::Unsupported(msg) => DeviceError::UnsupportedCapability {
                capability: msg,
            },
            RemoteDriverError::InvalidArguments(msg) => DeviceError::InvalidRequest { message: msg },
            other => DeviceError::AdapterFailure {
                message: other.to_string(),
            },
        }
    }

    fn apply_ssh_override(
        route: CanonicalRouteIdentity,
        ssh_override: Option<&str>,
    ) -> Result<CanonicalRouteIdentity, DeviceError> {
        let Some(ssh_raw) = ssh_override else {
            return Ok(route);
        };
        let ssh_host = validate_ssh_host_alias(ssh_raw).map_err(Self::map_remote_error)?;
        Ok(match route {
            CanonicalRouteIdentity::DirectVnc { host, port } => {
                CanonicalRouteIdentity::SshTunnelVnc {
                    ssh_host,
                    vnc_host: host,
                    vnc_port: port,
                }
            }
            CanonicalRouteIdentity::SshTunnelVnc {
                vnc_host, vnc_port, ..
            } => CanonicalRouteIdentity::SshTunnelVnc {
                ssh_host,
                vnc_host,
                vnc_port,
            },
            CanonicalRouteIdentity::PveVncProxy { vmid, .. } => {
                CanonicalRouteIdentity::PveVncProxy { ssh_host, vmid }
            }
        })
    }

    /// Resolve a canonical route for `connect` strictly via donor parsers from
    /// `cua_devices_remote::types` (`CanonicalRouteIdentity::parse_target_id`,
    /// `parse_vnc_endpoint_host_port`, `validate_ssh_host_alias`) and
    /// `RfbSessionManager::resolve_route` (no parallel manual colon-splitting).
    fn build_connect_route(
        mgr: &RfbSessionManager,
        target_key: &str,
        ctx_address: Option<&str>,
        ctx_ssh_host: Option<&str>,
    ) -> Result<CanonicalRouteIdentity, DeviceError> {
        let addr_override = ctx_address.map(str::trim).filter(|s| !s.is_empty());
        let ssh_override = ctx_ssh_host.map(str::trim).filter(|s| !s.is_empty());

        if addr_override.is_none() && ssh_override.is_none() {
            return mgr.resolve_route(target_key).map_err(Self::map_remote_error);
        }

        if strip_prefix_ascii_ci(target_key, "pve:").is_some() {
            let base = CanonicalRouteIdentity::parse_target_id(target_key)
                .map_err(Self::map_remote_error)?;
            return Self::apply_ssh_override(base, ssh_override);
        }

        if strip_prefix_ascii_ci(target_key, "vnc:").is_some() {
            let base_route = match addr_override {
                Some(addr) if strip_prefix_ascii_ci(addr, "vnc:").is_some() => {
                    CanonicalRouteIdentity::parse_target_id(addr)
                        .map_err(Self::map_remote_error)?
                }
                Some(addr) => {
                    let (host, port) = parse_vnc_endpoint_host_port(addr, 5900)
                        .map_err(Self::map_remote_error)?;
                    CanonicalRouteIdentity::DirectVnc { host, port }
                }
                None => mgr.resolve_route(target_key).map_err(Self::map_remote_error)?,
            };
            return Self::apply_ssh_override(base_route, ssh_override);
        }

        Err(DeviceError::InvalidRequest {
            message: format!("unsupported RFB/PVE target key '{target_key}'"),
        })
    }

    /// Resolve the single active canonical route + client for `target_key` with NO direct fallback
    /// guessing (S01).
    fn resolve_active_client(
        &self,
        target_key: &str,
    ) -> Result<(CanonicalRouteIdentity, Arc<RfbClient<RfbStream>>), DeviceError> {
        let bound = self.bound_routes.lock().get(target_key).cloned();
        if let Some(route) = bound {
            if let Some(client) = self.manager.client(&route) {
                return Ok((route, client));
            }
            return Err(DeviceError::TargetNotFound {
                target: target_key.to_owned(),
            });
        }
        let route = self
            .manager
            .resolve_route(target_key)
            .map_err(Self::map_remote_error)?;
        let client = self
            .manager
            .client(&route)
            .ok_or_else(|| DeviceError::TargetNotFound {
                target: target_key.to_owned(),
            })?;
        Ok((route, client))
    }

    fn saved_route_for_device(
        mgr: &RfbSessionManager,
        dev: &crate::store::SavedDeviceRecord,
    ) -> Option<CanonicalRouteIdentity> {
        let saved_addr = dev.endpoints.first().map(|e| e.address.as_str());
        let saved_ssh = dev.endpoints.iter().find_map(|e| e.ssh_host.as_deref());
        Self::build_connect_route(mgr, &dev.key, saved_addr, saved_ssh).ok()
    }

    fn live_ref_for_info(info: &RfbSessionInfo) -> String {
        format!("{}#{}", info.route.target_id(), info.generation)
    }

    fn project_session_state(
        info: Option<&RfbSessionInfo>,
    ) -> (
        TargetPresence,
        ConnectionPhase,
        u64,
        Option<TargetGeometry>,
        Vec<String>,
        BTreeMap<String, String>,
    ) {
        let Some(info) = info else {
            let mut b = BTreeMap::new();
            b.insert("observe".to_owned(), "not_connected".to_owned());
            b.insert("act".to_owned(), "not_connected".to_owned());
            return (
                TargetPresence::Configured,
                ConnectionPhase::Detached,
                0,
                None,
                vec!["connect".to_owned()],
                b,
            );
        };
        let geometry = (info.width > 0 && info.height > 0).then(|| {
            build_target_geometry(
                u32::from(info.width),
                u32::from(info.height),
                (0, 0),
                None,
                (info.geometry_rev as u32).max(1),
            )
        });
        // Do NOT expose `RfbSessionManager`'s global monotonic ID as per-target
        // generation; `runtime::apply_adapter_discovery` preserves per-target
        // generation whenever `live_ref` (`<route>#<mgr_gen>`) is unchanged.
        match info.phase {
            RemoteConnectionPhase::Ready if info.ready => (
                TargetPresence::Online,
                ConnectionPhase::Ready,
                1,
                geometry,
                vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                ],
                BTreeMap::new(),
            ),
            RemoteConnectionPhase::Verifying => {
                let mut b = BTreeMap::new();
                b.insert("act".to_owned(), "awaiting_real_pixel_frame".to_owned());
                (
                    TargetPresence::Online,
                    ConnectionPhase::Verifying,
                    0,
                    geometry,
                    vec!["observe".to_owned()],
                    b,
                )
            }
            RemoteConnectionPhase::Connecting => {
                let mut b = BTreeMap::new();
                b.insert("observe".to_owned(), "connecting".to_owned());
                b.insert("act".to_owned(), "connecting".to_owned());
                (
                    TargetPresence::Configured,
                    ConnectionPhase::Connecting,
                    0,
                    geometry,
                    Vec::new(),
                    b,
                )
            }
            RemoteConnectionPhase::Degraded => {
                let mut b = BTreeMap::new();
                b.insert("act".to_owned(), "degraded".to_owned());
                (
                    TargetPresence::Online,
                    ConnectionPhase::Degraded,
                    1,
                    geometry,
                    vec!["observe".to_owned(), "connect".to_owned()],
                    b,
                )
            }
            RemoteConnectionPhase::Lost | RemoteConnectionPhase::Ready => {
                let mut b = BTreeMap::new();
                b.insert("observe".to_owned(), "connection_lost".to_owned());
                b.insert("act".to_owned(), "connection_lost".to_owned());
                (
                    TargetPresence::Offline,
                    ConnectionPhase::Lost,
                    0,
                    geometry,
                    vec!["connect".to_owned()],
                    b,
                )
            }
            RemoteConnectionPhase::Detached
            | RemoteConnectionPhase::NeedsAuth
            | RemoteConnectionPhase::Stopped
            | RemoteConnectionPhase::Ambiguous
            | RemoteConnectionPhase::Disconnecting => {
                let mut b = BTreeMap::new();
                b.insert("observe".to_owned(), "detached".to_owned());
                b.insert("act".to_owned(), "detached".to_owned());
                (
                    TargetPresence::Configured,
                    ConnectionPhase::Detached,
                    0,
                    geometry,
                    vec!["connect".to_owned()],
                    b,
                )
            }
        }
    }

    async fn probe_pve_capabilities(
        bridge: &PveQmpBridge,
        ssh_host: &str,
        vmid: u64,
        cancel: &CancellationToken,
    ) -> Result<PveGuestCapabilities, DeviceError> {
        let status_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(DeviceError::Cancelled {
                    reason: "pve status probe cancelled".to_owned(),
                });
            }
            res = bridge.probe_status(ssh_host, vmid, false) => res,
        };
        let qga_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(DeviceError::Cancelled {
                    reason: "pve qga probe cancelled".to_owned(),
                });
            }
            res = bridge.qga_probe(ssh_host, vmid) => res,
        };
        let mut caps = PveGuestCapabilities::default();
        if let Ok(st) = status_res {
            caps.vdagent_configured = st.vdagent_configured;
            caps.vdagent_connected = st.vdagent_connected;
        }
        if let Ok(qga) = qga_res {
            caps.qga_available = qga.available;
            caps.os_type = (!qga.os_type.trim().is_empty()).then_some(qga.os_type);
            caps.is_legacy_nt5 = qga.is_legacy_nt5;
        }
        Ok(caps)
    }

    fn build_rfb_actions_for_step(
        &self,
        step: &ActionStep,
        coordinate_mode: CoordinateMode,
        geom: &TargetGeometry,
        transform: Option<&FrameTransform>,
    ) -> Result<Vec<RfbAction>, (String, String)> {
        match step {
            ActionStep::Move { x, y } => {
                let (px, py) = map_point_to_target_px(*x, *y, coordinate_mode, geom, transform);
                Ok(vec![RfbAction::Move {
                    x: i64::from(px),
                    y: i64::from(py),
                }])
            }
            ActionStep::Click {
                x,
                y,
                button,
                count,
                modifiers,
            } => {
                let (px, py) = map_point_to_target_px(*x, *y, coordinate_mode, geom, transform);
                let mut actions = Vec::new();
                let mod_keys = if modifiers.is_empty() {
                    Vec::new()
                } else {
                    normalize_rfb_key_chord(&modifiers.join("+")).map_err(|err| {
                        (
                            "unsupported_modifier".to_owned(),
                            format!("unsupported click modifier(s) {modifiers:?}: {err}"),
                        )
                    })?
                };
                for k in &mod_keys {
                    actions.push(RfbAction::RawKey {
                        down: true,
                        keysym: k.keysym,
                        xt_scancode: k.xt_scancode,
                    });
                }
                actions.push(RfbAction::Click {
                    x: i64::from(px),
                    y: i64::from(py),
                    button: Self::map_mouse_button(*button),
                    count: (*count).max(1),
                });
                for k in mod_keys.iter().rev() {
                    actions.push(RfbAction::RawKey {
                        down: false,
                        keysym: k.keysym,
                        xt_scancode: k.xt_scancode,
                    });
                }
                Ok(actions)
            }
            ActionStep::MouseDown { x, y, button } => {
                let mapped = x
                    .zip(*y)
                    .map(|(x, y)| map_point_to_target_px(x, y, coordinate_mode, geom, transform));
                Ok(vec![RfbAction::MouseDown {
                    x: mapped.map(|(px, _)| i64::from(px)),
                    y: mapped.map(|(_, py)| i64::from(py)),
                    button: Self::map_mouse_button(*button),
                }])
            }
            ActionStep::MouseUp { x, y, button } => {
                let mapped = x
                    .zip(*y)
                    .map(|(x, y)| map_point_to_target_px(x, y, coordinate_mode, geom, transform));
                Ok(vec![RfbAction::MouseUp {
                    x: mapped.map(|(px, _)| i64::from(px)),
                    y: mapped.map(|(_, py)| i64::from(py)),
                    button: Self::map_mouse_button(*button),
                }])
            }
            ActionStep::Drag {
                start_x,
                start_y,
                end_x,
                end_y,
                button,
                duration_ms,
            } => {
                let (sx, sy) =
                    map_point_to_target_px(*start_x, *start_y, coordinate_mode, geom, transform);
                let (ex, ey) =
                    map_point_to_target_px(*end_x, *end_y, coordinate_mode, geom, transform);
                Ok(vec![RfbAction::Drag {
                    start_x: i64::from(sx),
                    start_y: i64::from(sy),
                    end_x: i64::from(ex),
                    end_y: i64::from(ey),
                    button: Self::map_mouse_button(*button),
                    duration_ms: duration_ms.unwrap_or(self.config.default_drag_duration_ms),
                }])
            }
            ActionStep::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let (px, py) = map_point_to_target_px(*x, *y, coordinate_mode, geom, transform);
                Ok(vec![RfbAction::Scroll {
                    x: Some(i64::from(px)),
                    y: Some(i64::from(py)),
                    delta_x: delta_x.round() as i32,
                    delta_y: delta_y.round() as i32,
                }])
            }
            ActionStep::Key { keys } => {
                if keys.is_empty() {
                    return Err((
                        "invalid_request".to_owned(),
                        "key step requires at least one key".to_owned(),
                    ));
                }
                Ok(vec![RfbAction::Key {
                    keys: keys.join("+"),
                }])
            }
            ActionStep::HoldKey { key, duration_ms } => Ok(vec![RfbAction::HoldKey {
                keys: key.clone(),
                duration_ms: *duration_ms,
            }]),
            ActionStep::Type { text, submit } => Ok(vec![RfbAction::Text {
                text: text.clone(),
                submit: *submit,
            }]),
            ActionStep::Wait { duration_ms } => Ok(vec![RfbAction::Wait {
                duration_ms: *duration_ms,
            }]),
            other => Err((
                "unsupported_step".to_owned(),
                format!("RFB adapter does not support step {other:?}"),
            )),
        }
    }
}

impl DeviceAdapter for RfbPveDeviceAdapter {
    fn adapter_id(&self) -> &'static str {
        "rfb-pve"
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["remote.rfb_pve.v1"]
    }

    fn owns_target(&self, target_key: &str) -> bool {
        strip_prefix_ascii_ci(target_key, "pve:").is_some()
            || strip_prefix_ascii_ci(target_key, "vnc:").is_some()
    }

    fn supported_codecs(&self) -> &'static [MediaKind] {
        &[
            MediaKind::RectV1,
            MediaKind::Jpeg,
            MediaKind::Png,
            MediaKind::RgbaRaw,
        ]
    }

    fn supported_codecs_for_target(&self, target_key: &str) -> Vec<MediaKind> {
        if self.has_active_session(target_key) {
            vec![
                MediaKind::RectV1,
                MediaKind::Jpeg,
                MediaKind::Png,
                MediaKind::RgbaRaw,
            ]
        } else {
            vec![MediaKind::Jpeg, MediaKind::Png]
        }
    }

    fn resolved_input_domains(&self, target_key: &str) -> Option<Vec<PhysicalDomainKey>> {
        if let Some(route) = self.bound_routes.lock().get(target_key).cloned() {
            return Some(canonical_domains_for_target(&route.target_id()));
        }
        if let Ok(devs) = self.store.load_devices()
            && let Some(dev) = devs.into_iter().find(|d| d.key == target_key)
            && let Some(route) = Self::saved_route_for_device(&self.manager, &dev)
        {
            return Some(canonical_domains_for_target(&route.target_id()));
        }
        self.manager
            .resolve_route(target_key)
            .ok()
            .map(|route| canonical_domains_for_target(&route.target_id()))
    }

    fn has_active_session(&self, target_key: &str) -> bool {
        let bound = self.bound_routes.lock().get(target_key).cloned();
        if let Some(route) = bound {
            return self.manager.client(&route).is_some_and(|c| c.is_connected());
        }
        if let Ok(route) = self.manager.resolve_route(target_key) {
            return self.manager.client(&route).is_some_and(|c| c.is_connected());
        }
        false
    }

    fn discover_targets(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DeviceError::Cancelled {
                    reason: "rfb discover cancelled".to_owned(),
                });
            }
            let saved = self.store.load_devices()?;
            let bound_snapshot: Vec<(String, CanonicalRouteIdentity)> = self
                .bound_routes
                .lock()
                .iter()
                .map(|(k, r)| (k.clone(), r.clone()))
                .collect();
            let mut records = Vec::new();
            let mut covered_routes: HashSet<CanonicalRouteIdentity> = HashSet::new();
            let mut covered_keys: HashSet<String> = HashSet::new();

            for dev in saved {
                if !self.owns_target(&dev.key) {
                    continue;
                }
                let route = bound_snapshot
                    .iter()
                    .find(|(k, _)| k == &dev.key)
                    .map(|(_, r)| r.clone())
                    .or_else(|| Self::saved_route_for_device(&self.manager, &dev));
                let info = match route.as_ref() {
                    Some(r) => {
                        covered_routes.insert(r.clone());
                        self.manager.session_info(r).await
                    }
                    None => None,
                };
                let (presence, phase, generation, geom, usable, blocked) =
                    Self::project_session_state(info.as_ref());
                let kind = if strip_prefix_ascii_ci(&dev.key, "pve:").is_some() {
                    DeviceKind::PveVm
                } else {
                    DeviceKind::VncDesktop
                };
                let input_domains = route
                    .as_ref()
                    .map(|r| canonical_domains_for_target(&r.target_id()))
                    .unwrap_or_else(|| canonical_domains_for_target(&dev.key));
                covered_keys.insert(dev.key.clone());
                records.push(TargetRecord {
                    key: dev.key.clone(),
                    aliases: dev.serial.into_iter().collect(),
                    kind,
                    label: dev.label,
                    origin: TargetOrigin::Saved,
                    saved: true,
                    endpoints: dev.endpoints,
                    presence,
                    connection: ConnectionState {
                        phase,
                        generation,
                        live_ref: info.as_ref().map(Self::live_ref_for_info),
                        transport: Some("rfb".to_owned()),
                        reason: None,
                    },
                    caps: CapabilityState {
                        supported: vec![
                            "connect".to_owned(),
                            "observe".to_owned(),
                            "act".to_owned(),
                            "stream".to_owned(),
                        ],
                        usable,
                        blocked_by: blocked,
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: geom,
                    input_domains,
                    control: ControlState::default(),
                    revision: 0,
                });
            }

            // F06: Project active unsaved sessions (both bound alias keys and direct routes)
            // so `Refresh` NEVER drops a live unsaved RFB session from the catalog.
            for (key, route) in &bound_snapshot {
                if covered_keys.contains(key) {
                    continue;
                }
                if let Some(info) = self.manager.session_info(route).await {
                    covered_routes.insert(route.clone());
                    covered_keys.insert(key.clone());
                    let (presence, phase, generation, geom, usable, blocked) =
                        Self::project_session_state(Some(&info));
                    let kind = match route {
                        CanonicalRouteIdentity::PveVncProxy { .. } => DeviceKind::PveVm,
                        _ => DeviceKind::VncDesktop,
                    };
                    records.push(TargetRecord {
                        key: key.clone(),
                        aliases: Vec::new(),
                        kind,
                        label: if info.desktop_name.is_empty() {
                            key.clone()
                        } else {
                            info.desktop_name.clone()
                        },
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence,
                        connection: ConnectionState {
                            phase,
                            generation,
                            live_ref: Some(Self::live_ref_for_info(&info)),
                            transport: Some("rfb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec![
                                "connect".to_owned(),
                                "observe".to_owned(),
                                "act".to_owned(),
                                "stream".to_owned(),
                            ],
                            usable,
                            blocked_by: blocked,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: geom,
                        input_domains: canonical_domains_for_target(&route.target_id()),
                        control: ControlState::default(),
                        revision: 0,
                    });
                }
            }

            for route in self.manager.active_routes() {
                if covered_routes.contains(&route) {
                    continue;
                }
                let key = route.target_id();
                if covered_keys.contains(&key) {
                    continue;
                }
                if let Some(info) = self.manager.session_info(&route).await {
                    let (presence, phase, generation, geom, usable, blocked) =
                        Self::project_session_state(Some(&info));
                    let kind = match route {
                        CanonicalRouteIdentity::PveVncProxy { .. } => DeviceKind::PveVm,
                        _ => DeviceKind::VncDesktop,
                    };
                    records.push(TargetRecord {
                        key: key.clone(),
                        aliases: Vec::new(),
                        kind,
                        label: if info.desktop_name.is_empty() {
                            key.clone()
                        } else {
                            info.desktop_name.clone()
                        },
                        origin: TargetOrigin::Discovered,
                        saved: false,
                        endpoints: Vec::new(),
                        presence,
                        connection: ConnectionState {
                            phase,
                            generation,
                            live_ref: Some(Self::live_ref_for_info(&info)),
                            transport: Some("rfb".to_owned()),
                            reason: None,
                        },
                        caps: CapabilityState {
                            supported: vec![
                                "connect".to_owned(),
                                "observe".to_owned(),
                                "act".to_owned(),
                                "stream".to_owned(),
                            ],
                            usable,
                            blocked_by: blocked,
                        },
                        last_verified_at_ms: Some(now_unix_ms()),
                        stale_since_ms: None,
                        geometry: geom,
                        input_domains: canonical_domains_for_target(&route.target_id()),
                        control: ControlState::default(),
                        revision: 0,
                    });
                }
            }

            Ok(records)
        })
    }

    fn connect(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        self.connect_with_context(target_key, AdapterConnectContext::default(), cancel)
    }

    fn connect_with_context(
        &self,
        target_key: &str,
        ctx: AdapterConnectContext,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DeviceError::Cancelled {
                    reason: "rfb connect cancelled".to_owned(),
                });
            }
            let saved_dev = self
                .store
                .load_devices()
                .ok()
                .and_then(|devs| devs.into_iter().find(|d| d.key == key));
            let saved_addr = saved_dev
                .as_ref()
                .and_then(|d| d.endpoints.first().map(|e| e.address.clone()));
            let saved_ssh = saved_dev
                .as_ref()
                .and_then(|d| d.endpoints.iter().find_map(|e| e.ssh_host.clone()));

            let route = Self::build_connect_route(
                &self.manager,
                &key,
                ctx.address.as_deref().or(saved_addr.as_deref()),
                ctx.ssh_host.as_deref().or(saved_ssh.as_deref()),
            )?;

            // S02: For PVE routes with a real bridge attached, probe live vdagent/QGA
            // capabilities BEFORE/DURING connect (respecting cancel) so Unicode/clipboard
            // routing uses real guest state instead of all-false defaults.
            let probed_pve_caps = if let (
                CanonicalRouteIdentity::PveVncProxy { ssh_host, vmid },
                Some(bridge),
            ) = (&route, self.pve_bridge.as_ref())
            {
                Some(Self::probe_pve_capabilities(bridge, ssh_host, *vmid, &cancel).await?)
            } else {
                None
            };

            let password = ctx
                .secret
                .map(|z| SecretString::new(z.as_str().to_owned()));

            if let Some(caps) = probed_pve_caps {
                self.manager.set_pve_guest_capabilities_shared(&route, caps);
            }
            // F01/F02: Connect without holding any family-wide lock so a slow initial-frame
            // handshake on target B NEVER blocks takeover / estop / release_inputs on target A.
            let connect_res = {
                let connect_fut = self.manager.connect_route_shared(&route, password);
                tokio::pin!(connect_fut);
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    res = &mut connect_fut => Some(res),
                }
            };
            let Some(connect_res) = connect_res else {
                let _ = self.manager.disconnect_shared(&route).await;
                self.bound_routes.lock().remove(&key);
                self.capture_queues.lock().remove(&route);
                return Err(DeviceError::Cancelled {
                    reason: "rfb connect cancelled during handshake/initial-frame wait".to_owned(),
                });
            };
            let info = match connect_res {
                Ok(info) => info,
                Err(err) => {
                    let _ = self.manager.disconnect_shared(&route).await;
                    self.bound_routes.lock().remove(&key);
                    self.capture_queues.lock().remove(&route);
                    return Err(Self::map_remote_error(err));
                }
            };

            // F06: Never falsely claim `Ready` when the donor session is still `Verifying`
            // (e.g. partial initial pixels) or already `Lost`.
            if !info.ready || info.phase != RemoteConnectionPhase::Ready {
                let _ = self.manager.disconnect_shared(&route).await;
                self.bound_routes.lock().remove(&key);
                self.capture_queues.lock().remove(&route);
                return Err(DeviceError::AdapterFailure {
                    message: format!(
                        "RFB session '{}' did not reach Ready (phase={:?}, awaiting complete initial pixel frame)",
                        info.target_id, info.phase
                    ),
                });
            }

            self.capture_queues.lock().remove(&route);
            self.bound_routes.lock().insert(key.clone(), route);
            let geom = (info.width > 0 && info.height > 0).then(|| {
                build_target_geometry(
                    u32::from(info.width),
                    u32::from(info.height),
                    (0, 0),
                    None,
                    (info.geometry_rev as u32).max(1),
                )
            });

            Ok(AdapterConnectOutput {
                live_ref: Some(Self::live_ref_for_info(&info)),
                transport: "rfb".to_owned(),
                geometry: geom,
                supported_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                ],
                usable_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                ],
                blocked_by: BTreeMap::new(),
            })
        })
    }

    fn disconnect(
        &self,
        target_key: &str,
        _cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            // S01: Disconnect ONLY the single canonical route bound to `key` (or resolved
            // via donor `resolve_route`), never guessing a second direct route.
            let bound = self.bound_routes.lock().remove(&key);
            let route = match bound {
                Some(r) => Some(r),
                None => self.manager.resolve_route(&key).ok(),
            };
            if let Some(route) = route {
                self.capture_queues.lock().remove(&route);
                self.manager
                    .disconnect_shared(&route)
                    .await
                    .map_err(Self::map_remote_error)?;
            }
            Ok(())
        })
    }

    fn observe(
        &self,
        target_key: &str,
        options: &ObserveOptions,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterObserveOutput, DeviceError>> {
        let key = target_key.to_owned();
        let opts = options.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DeviceError::Cancelled {
                    reason: "rfb observe cancelled".to_owned(),
                });
            }
            let (route, client) = self.resolve_active_client(&key)?;
            // F04: Actively request an incremental RFB framebuffer update so JPEG/PNG-only
            // polling subscribers (or after closing RectV1 while JPEG remains active) keep
            // receiving fresh frames instead of freezing on the initial cached framebuffer.
            let prev_seq = client.frame_seq().await;
            let pushed_sentinel = {
                let mut queues = self.capture_queues.lock();
                let q = queues.entry(route.clone()).or_default();
                q.sync_observed(prev_seq);
                // Tag this observe-triggered request with sentinel watermark `0` BEFORE
                // sending so an in-flight response can never be promoted onto a later
                // RectV1 subscriber's watermark, while reusing an already-in-flight `0`
                // incremental request 1:1 on the wire instead of sending duplicates (F03).
                q.push_observe_sentinel()
            };
            let update_sent = if pushed_sentinel {
                let ok = client.request_update(true).await.is_ok();
                if !ok {
                    let mut queues = self.capture_queues.lock();
                    if let Some(q) = queues.get_mut(&route)
                        && q.pending.back() == Some(&0)
                    {
                        let _ = q.pending.pop_back();
                    }
                }
                ok
            } else {
                // An unacknowledged observe-triggered incremental update is already in
                // flight on this connection; reuse it directly to preserve a strict 1:1
                // correspondence between wire requests and `RfbCaptureQueue::pending`.
                client.is_connected()
            };
            let (fb_width, fb_height, fb_geom_rev, fb_frame_seq, fb_rgba) = if update_sent {
                let wait_timeout = self
                    .config
                    .frame_wait_timeout
                    .min(Duration::from_millis(120));
                let refreshed = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(DeviceError::Cancelled {
                            reason: "rfb observe cancelled".to_owned(),
                        });
                    }
                    frame = client.wait_for_frame_after_with(prev_seq, wait_timeout, |view| {
                        (
                            view.width,
                            view.height,
                            view.geometry_rev,
                            view.frame_seq,
                            view.rgba.to_vec(),
                        )
                    }) => frame,
                };
                match refreshed {
                    Some(new_fb) => {
                        let mut queues = self.capture_queues.lock();
                        queues.entry(route).or_default().sync_observed(new_fb.3);
                        new_fb
                    }
                    None => {
                        let cur = client
                            .with_framebuffer(|rgba, meta| {
                                (
                                    meta.width,
                                    meta.height,
                                    meta.geometry_rev,
                                    meta.frame_seq,
                                    rgba.to_vec(),
                                )
                            })
                            .await;
                        let mut queues = self.capture_queues.lock();
                        queues.entry(route).or_default().sync_observed(cur.3);
                        cur
                    }
                }
            } else {
                client
                    .with_framebuffer(|rgba, meta| {
                        (
                            meta.width,
                            meta.height,
                            meta.geometry_rev,
                            meta.frame_seq,
                            rgba.to_vec(),
                        )
                    })
                    .await
            };
            if !client.is_ready().await || fb_width == 0 || fb_height == 0 || fb_rgba.is_empty() {
                return Err(DeviceError::AdapterFailure {
                    message: format!("RFB session '{key}' has no ready framebuffer yet"),
                });
            }
            let encoded = encode_rgba_for_observe(
                fb_rgba,
                u32::from(fb_width),
                u32::from(fb_height),
                &opts,
            )?;
            let geometry = build_target_geometry(
                u32::from(fb_width),
                u32::from(fb_height),
                (0, 0),
                None,
                (fb_geom_rev as u32).max(1),
            );
            let obs_id = if opts.passive {
                self.obs_seq.load(Ordering::Relaxed)
            } else {
                self.obs_seq.fetch_add(1, Ordering::Relaxed) + 1
            };
            Ok(AdapterObserveOutput {
                observation_id: obs_id,
                source_seq: fb_frame_seq,
                captured_at_ms: now_unix_ms(),
                encoding: encoded.encoding,
                width: encoded.width,
                height: encoded.height,
                geometry,
                bytes: encoded.bytes,
                pointer: None,
                active_window_title: None,
                crop_applied: encoded.crop_applied,
            })
        })
    }

    fn start_native_stream(
        &self,
        target_key: &str,
        generation: u64,
        geometry_rev: u32,
        codec: MediaKind,
        screen_hub: Arc<ScreenHub>,
        cancel: CancellationToken,
        guard: NativeStreamGuard,
    ) -> bool {
        if codec != MediaKind::RectV1 {
            return false;
        }
        let manager = Arc::clone(&self.manager);
        let bound_routes = Arc::clone(&self.bound_routes);
        let capture_queues = Arc::clone(&self.capture_queues);
        let frame_wait_timeout = self.config.frame_wait_timeout;
        let key = target_key.to_owned();
        tokio::spawn(async move {
            // F04: Move RAII guard into the push task so exiting for ANY reason clears
            // `native_screen_producers[(key, RectV1)]` immediately for subsequent re-subscribes.
            let _guard = guard;
            let resolved = {
                let bound = bound_routes.lock().get(&key).cloned();
                let route = bound.or_else(|| manager.resolve_route(&key).ok());
                route.and_then(|r| manager.client(&r).map(|c| (r, c)))
            };
            let Some((route, client)) = resolved else {
                return;
            };

            let mut last_seq = client.frame_seq().await;
            {
                let mut queues = capture_queues.lock();
                queues.entry(route.clone()).or_default().sync_observed(last_seq);
            }
            let mut need_keyframe = true;
            let mut spec_baselines: BTreeMap<Option<u32>, SpecRectBaseline> = BTreeMap::new();
            let mut last_published_geom: Option<(u16, u16, u32)> = None;
            let resync = screen_hub.resync_notify(&key);
            let mut last_resync_epoch = screen_hub.resync_epoch(&key);
            let sub_change = screen_hub.subscriber_change_notify(&key);

            // Helper: enqueue a new RFB update request tagged with a fresh post-subscribe
            // capture watermark so pre-subscribe cached or in-flight responses are strictly
            // filtered out by `ScreenHub` (F03).
            let send_tagged_request = |incremental: bool| {
                let cap = screen_hub.begin_capture(&key);
                {
                    let mut queues = capture_queues.lock();
                    queues.entry(route.clone()).or_default().push_request(cap);
                }
                let client = Arc::clone(&client);
                async move {
                    let _ = client.request_update(incremental).await;
                    cap
                }
            };

            // Trigger an immediate fresh full-frame request for the initial subscriber(s)
            // rather than re-stamping the pre-subscribe cached connect framebuffer.
            let mut keyframe_target_cap = send_tagged_request(false).await;

            while !cancel.is_cancelled()
                && screen_hub.subscriber_count_for_codec(&key, MediaKind::RectV1) > 0
            {
                let cur_resync_epoch = screen_hub.resync_epoch(&key);
                if cur_resync_epoch != last_resync_epoch {
                    last_resync_epoch = cur_resync_epoch;
                    need_keyframe = true;
                    spec_baselines.clear();
                    let _ = send_tagged_request(false).await;
                }

                let has_pending = {
                    let queues = capture_queues.lock();
                    queues
                        .get(&route)
                        .is_some_and(|q| !q.pending.is_empty())
                };
                if !has_pending {
                    let _ = send_tagged_request(!need_keyframe).await;
                }

                let extracted = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = sub_change.notified() => {
                        if screen_hub.subscriber_count_for_codec(&key, MediaKind::RectV1) == 0 {
                            break;
                        }
                        // A new RectV1 subscriber joined: invalidate all incremental baselines
                        // and request a fresh post-subscribe full frame WITHOUT overwriting
                        // earlier in-flight request watermarks.
                        need_keyframe = true;
                        spec_baselines.clear();
                        last_published_geom = None;
                        keyframe_target_cap = send_tagged_request(false).await;
                        continue;
                    }
                    _ = resync.notified() => {
                        last_resync_epoch = screen_hub.resync_epoch(&key);
                        need_keyframe = true;
                        spec_baselines.clear();
                        let _ = send_tagged_request(false).await;
                        continue;
                    }
                    frame = client.wait_for_frame_after_with(last_seq, frame_wait_timeout, |view| {
                        extract_rfb_frame_for_stream(
                            view,
                            &screen_hub,
                            &key,
                            generation,
                            geometry_rev,
                            need_keyframe,
                            &spec_baselines,
                        )
                    }) => frame,
                };

                let Some(extracted) = extracted else {
                    if !client.is_connected() {
                        let _ = screen_hub.emit_lost(&key, "rfb_disconnected");
                        break;
                    }
                    if need_keyframe {
                        // A coalescing server may have merged an earlier request; re-issue
                        // a fresh non-incremental request on timeout WITHOUT clearing
                        // `pending`, so any still-in-flight pre-subscribe response keeps
                        // its original older watermark and cannot be promoted to A2 (F03).
                        let _ = send_tagged_request(false).await;
                    }
                    continue;
                };
                if extracted.width == 0 || extracted.height == 0 {
                    last_seq = extracted.frame_seq;
                    continue;
                }
                last_seq = extracted.frame_seq;
                let (capture_seq, remaining_pending) = {
                    let mut queues = capture_queues.lock();
                    let q = queues.entry(route.clone()).or_default();
                    let cap = q.pop_for_frame(extracted.frame_seq, 0);
                    (cap, q.pending.len())
                };

                // Standalone `DesktopSize` / `ExtendedDesktopSize` resize without pixel
                // rectangles yet: never publish an uninitialized black canvas; request a
                // fresh non-incremental full frame at the new dimensions immediately.
                if !extracted.pixel_ready {
                    need_keyframe = true;
                    spec_baselines.clear();
                    let _ = send_tagged_request(false).await;
                    continue;
                }

                let specs = screen_hub.active_specs_for_codec(&key, MediaKind::RectV1);
                if specs.is_empty() {
                    break;
                }
                let active_edges: HashSet<Option<u32>> =
                    specs.iter().map(|s| s.max_edge).collect();
                spec_baselines.retain(|edge, _| active_edges.contains(edge));

                let effective_geom_rev = (extracted.geometry_rev as u32).max(geometry_rev);
                let geom = build_target_geometry(
                    u32::from(extracted.width),
                    u32::from(extracted.height),
                    (0, 0),
                    None,
                    effective_geom_rev,
                );

                // D03: On source geometry/rev change, atomically rebind active consumers
                // on this generation (purging stale old-geometry buffered frames, gating
                // on FULL_FRAME, and enqueuing reliable ScreenEvent::Meta ahead of it).
                if last_published_geom != Some((extracted.width, extracted.height, effective_geom_rev))
                {
                    let rebound =
                        screen_hub.rebind_geometry_for_generation(&key, generation, &geom);
                    if rebound > 0 || last_published_geom.is_some() {
                        spec_baselines.clear();
                    }
                    last_published_geom =
                        Some((extracted.width, extracted.height, effective_geom_rev));
                }

                let is_key = need_keyframe;
                let frame_satisfies_keyframe = !need_keyframe || capture_seq >= keyframe_target_cap;
                let timestamp_us = now_unix_ms().saturating_mul(1000);
                let (mut full_fb_cache, incremental_only_rects): (
                    Option<SharedFramebuffer>,
                    Option<Vec<DirtyRect>>,
                ) = match extracted.payload {
                    ExtractedFramePayload::FullRgba { rgba, dirty_rects } => (
                        Some(SharedFramebuffer {
                            width: extracted.width,
                            height: extracted.height,
                            rgba,
                            geometry_rev: extracted.geometry_rev,
                            frame_seq: extracted.frame_seq,
                            prev_frame_seq: extracted.prev_frame_seq,
                            requires_full_frame: extracted.requires_full_frame,
                            has_overlapping_copy_rect: extracted.has_overlapping_copy_rect,
                            dirty_rects,
                        }),
                        None,
                    ),
                    ExtractedFramePayload::IncrementalOnly { dirty_rects } => {
                        (None, Some(dirty_rects))
                    }
                };

                for spec in specs {
                    let spec_needs_full = is_key
                        || screen_hub.has_consumer_awaiting_full_frame(
                            &key,
                            MediaKind::RectV1,
                            spec.max_edge,
                        );
                    let baseline = if frame_satisfies_keyframe && !spec_needs_full {
                        spec_baselines.get(&spec.max_edge).copied()
                    } else {
                        None
                    };

                    let built = if let (Some(dirty_rects), Some(base)) =
                        (incremental_only_rects.as_deref(), baseline)
                        && !spec_needs_full
                        && !spec_needs_scale(extracted.width, extracted.height, spec.max_edge)
                        && baseline_matches_delta(
                            base,
                            extracted.frame_seq,
                            extracted.prev_frame_seq,
                            effective_geom_rev,
                            extracted.width,
                            extracted.height,
                            geom.rotation,
                            generation,
                        )
                    {
                        pack_incremental_dirty_rects_packet(
                            extracted.width,
                            extracted.height,
                            extracted.frame_seq,
                            base.last_frame_seq,
                            generation,
                            effective_geom_rev,
                            dirty_rects,
                            timestamp_us,
                        )
                    } else {
                        let fb_ref = match full_fb_cache.as_ref() {
                            Some(fb) => fb,
                            None => {
                                let snap = client.shared_framebuffer().await;
                                full_fb_cache.insert(snap)
                            }
                        };
                        build_rect_v1_packet_for_spec(
                            fb_ref,
                            spec.max_edge,
                            generation,
                            effective_geom_rev,
                            geom.rotation,
                            spec_needs_full,
                            baseline,
                            timestamp_us,
                        )
                    };

                    let Some(built) = built else {
                        continue;
                    };
                    screen_hub.publish_frame_for_generation_with_capture_and_size(
                        &key,
                        generation,
                        capture_seq,
                        Some(&geom),
                        Some((built.dst_width, built.dst_height)),
                        Some(spec.max_edge),
                        built.packet,
                    );
                    if frame_satisfies_keyframe {
                        spec_baselines.insert(
                            spec.max_edge,
                            SpecRectBaseline {
                                last_frame_seq: extracted.frame_seq,
                                geometry_rev: effective_geom_rev,
                                fb_width: extracted.width,
                                fb_height: extracted.height,
                                rotation: geom.rotation,
                                generation,
                            },
                        );
                    }
                }

                // D04: Check persistent resync epoch immediately after synchronous
                // fan-out so slow-consumer overflows that occurred outside `select!`
                // deterministically trigger a fresh full frame without waiting for
                // another subscriber to join.
                let post_resync_epoch = screen_hub.resync_epoch(&key);
                if post_resync_epoch != last_resync_epoch {
                    last_resync_epoch = post_resync_epoch;
                    need_keyframe = true;
                    spec_baselines.clear();
                    let _ = send_tagged_request(false).await;
                } else if need_keyframe && capture_seq < keyframe_target_cap {
                    // Consumed an older pre-keyframe watermark (e.g., a coalesced static
                    // `observe()` sentinel `0` or a delayed pre-subscribe request).
                    // Immediately send a fresh non-incremental request so coalescing
                    // servers deliver the subscriber's first frame right away instead of
                    // waiting `frame_wait_timeout` (500ms).
                    let _ = send_tagged_request(false).await;
                } else if frame_satisfies_keyframe {
                    if need_keyframe {
                        need_keyframe = false;
                        // Clear any redundant coalescing-retry watermarks (`>= keyframe_target_cap`)
                        // now that a post-keyframe FULL_FRAME has been delivered, so the loop
                        // immediately transitions to incremental updates without stalling.
                        let mut queues = capture_queues.lock();
                        if let Some(q) = queues.get_mut(&route) {
                            q.pending.retain(|&c| c < keyframe_target_cap);
                        }
                    }
                } else if remaining_pending == 0 {
                    need_keyframe = false;
                }
            }
        });
        true
    }

    fn execute_steps(
        &self,
        target_key: &str,
        geometry: &TargetGeometry,
        _observation_id: u64,
        frame_transform: Option<&FrameTransform>,
        write_fence: Option<&WriteFence>,
        coordinate_mode: CoordinateMode,
        steps: &[ActionStep],
        cancel: CancellationToken,
    ) -> BoxFuture<'_, AdapterStepOutcome> {
        let key = target_key.to_owned();
        let geom = geometry.clone();
        let transform = frame_transform.cloned();
        let fence = write_fence.cloned();
        let steps_vec = steps.to_vec();

        Box::pin(async move {
            let (route, client) = match self.resolve_active_client(&key) {
                Ok(pair) => pair,
                Err(err) => {
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: "target_not_found".to_owned(),
                        error_message: err.to_string(),
                    };
                }
            };

            // F01: Bridge `cancel` into a `watch::Receiver<bool>` observed by
            // `RfbClient::execute_actions_in_geometry_rev_with_abort` at every wire
            // segment & drag sleep so Human ManualLock / EmergencyStop halts mid-drag
            // immediately and releases held buttons in-place.
            let (abort_tx, abort_rx) = watch::channel(cancel.is_cancelled());
            let cancel_for_watch = cancel.clone();
            let abort_watcher = tokio::spawn(async move {
                cancel_for_watch.cancelled().await;
                let _ = abort_tx.send(true);
            });

            let mut completed = 0usize;
            let outcome = 'steps: {
                for step in &steps_vec {
                    if cancel.is_cancelled() {
                        let _ = client.release_all_inputs().await;
                        break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "cancelled".to_owned(),
                            error_message: "RFB action batch cancelled".to_owned(),
                        };
                    }
                    if let Some(ref f) = fence
                        && let Err(err) = f.verify_live()
                    {
                        let _ = client.release_all_inputs().await;
                        break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "lease_revoked".to_owned(),
                            error_message: err.to_string(),
                        };
                    }

                    if matches!(step, ActionStep::ReleaseAll) {
                        if let Err(err) = client.release_all_inputs().await {
                            break 'steps AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "rfb_release_failed".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                        completed += 1;
                        continue;
                    }

                    let rfb_actions = match self.build_rfb_actions_for_step(
                        step,
                        coordinate_mode,
                        &geom,
                        transform.as_ref(),
                    ) {
                        Ok(actions) => actions,
                        Err((code, msg)) => {
                            break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: code,
                                error_message: msg,
                            };
                        }
                    };

                    let batch = RfbActionBatch::new(rfb_actions);
                    let res = self
                        .manager
                        .execute_actions_with_abort(&route, &batch, abort_rx.clone())
                        .await;
                    match res {
                        Ok(_) => completed += 1,
                        // F08: Preserve pre-dispatch rejections (including `UnicodeInputUnsupported`,
                        // `InvalidArguments`, `Unsupported`, and `NotDispatched`) honestly as
                        // `FailedBeforeDispatch` — NEVER turn them into `Unknown`.
                        Err(RemoteDriverError::NotDispatched { reason }) => {
                            break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: if reason.contains("control_revoked") {
                                    "control_revoked".to_owned()
                                } else {
                                    "rfb_not_dispatched".to_owned()
                                },
                                error_message: reason,
                            };
                        }
                        Err(err @ RemoteDriverError::UnicodeInputUnsupported { .. }) => {
                            break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "unicode_input_unsupported".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                        Err(RemoteDriverError::InvalidArguments(msg)) => {
                            break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "invalid_arguments".to_owned(),
                                error_message: msg,
                            };
                        }
                        Err(RemoteDriverError::Unsupported(msg)) => {
                            break 'steps AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "unsupported".to_owned(),
                                error_message: msg,
                            };
                        }
                        Err(RemoteDriverError::UnknownDelivery { reason, .. }) => {
                            let _ = client.release_all_inputs().await;
                            break 'steps AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: if reason.contains("control_revoked") {
                                    "control_revoked".to_owned()
                                } else {
                                    "rfb_dispatch_failed".to_owned()
                                },
                                error_message: reason,
                            };
                        }
                        Err(err) => {
                            let _ = client.release_all_inputs().await;
                            break 'steps AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "rfb_dispatch_failed".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                    }
                }

                AdapterStepOutcome::Executed {
                    completed_steps: completed,
                }
            };

            abort_watcher.abort();
            outcome
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async move {
            let clients: Vec<Arc<RfbClient<RfbStream>>> = self
                .manager
                .active_routes()
                .into_iter()
                .filter_map(|route| self.manager.client(&route))
                .collect();
            let mut first_err = None;
            for client in clients {
                if let Err(err) = client.release_all_inputs().await
                    && first_err.is_none()
                {
                    first_err = Some(Self::map_remote_error(err));
                }
            }
            match first_err {
                Some(err) => Err(err),
                None => Ok(()),
            }
        })
    }

    fn release_inputs_for_target(
        &self,
        target_key: &str,
        _owner_id: Option<&str>,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            // F01: Release ONLY the single client bound to `key` (or whose canonical route
            // matches `key`); NEVER disturb any other active RFB route or block behind
            // another route's handshake.
            let client = {
                let bound = {
                    let map = self.bound_routes.lock();
                    map.get(&key).cloned().or_else(|| {
                        map.values()
                            .find(|r| r.target_id() == key)
                            .cloned()
                    })
                };
                let route = bound.or_else(|| self.manager.resolve_route(&key).ok());
                route.and_then(|r| self.manager.client(&r))
            };
            let Some(client) = client else {
                return Ok(());
            };
            client
                .release_all_inputs()
                .await
                .map_err(Self::map_remote_error)
        })
    }
}

#[cfg(test)]
mod incremental_rect_v1_tests {
    use super::*;
    use cua_devices_remote::rfb::{
        apply_dirty_rect_packet, merge_dirty_regions, unpack_dirty_rect_frame,
    };

    fn paint_rect(fb: &mut [u8], fb_w: u16, x: u16, y: u16, w: u16, h: u16, color: [u8; 4]) {
        for row in y..(y + h) {
            for col in x..(x + w) {
                let idx = (usize::from(row) * usize::from(fb_w) + usize::from(col)) * 4;
                fb[idx..idx + 4].copy_from_slice(&color);
            }
        }
    }

    fn scroll_up_in_place(fb: &mut [u8], fb_w: u16, fb_h: u16, lines: u16, fill: [u8; 4]) {
        let stride = usize::from(fb_w) * 4;
        let shift = usize::from(lines);
        let kept_rows = usize::from(fb_h).saturating_sub(shift);
        fb.copy_within((shift * stride)..(usize::from(fb_h) * stride), 0);
        for row in kept_rows..usize::from(fb_h) {
            for col in 0..usize::from(fb_w) {
                let idx = row * stride + col * 4;
                fb[idx..idx + 4].copy_from_slice(&fill);
            }
        }
    }

    fn make_shared(
        rgba: &[u8],
        w: u16,
        h: u16,
        geometry_rev: u64,
        frame_seq: u64,
        prev_frame_seq: u64,
        dirty: &[DirtyRegion],
        requires_full_frame: bool,
        has_overlapping_copy_rect: bool,
    ) -> SharedFramebuffer {
        let (merged, area_full) = if requires_full_frame || has_overlapping_copy_rect {
            (Vec::new(), true)
        } else {
            merge_dirty_regions(dirty, w, h)
        };
        SharedFramebuffer {
            width: w,
            height: h,
            rgba: Arc::from(rgba),
            geometry_rev,
            frame_seq,
            prev_frame_seq,
            requires_full_frame: requires_full_frame || has_overlapping_copy_rect || area_full,
            has_overlapping_copy_rect,
            dirty_rects: Arc::from(merged),
        }
    }

    #[test]
    fn incremental_scroll_and_dirty_readback_matches_full_framebuffer_pixel_for_pixel() {
        let (w, h) = (64u16, 48u16);
        let mut ground_truth = vec![0u8; usize::from(w) * usize::from(h) * 4];
        for y in 0..h {
            for x in 0..w {
                let idx = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
                ground_truth[idx..idx + 4].copy_from_slice(&[
                    (x * 3) as u8,
                    (y * 5) as u8,
                    ((x ^ y) * 7) as u8,
                    255,
                ]);
            }
        }

        let mut receiver_canvas = Vec::new();
        let mut recv_w = 0u16;
        let mut recv_h = 0u16;
        let mut baseline: Option<SpecRectBaseline> = None;

        // Frame 1: initial keyframe (FULL_FRAME | KEYFRAME).
        let fb1 = make_shared(&ground_truth, w, h, 1, 1, 0, &[], true, false);
        let b1 = build_rect_v1_packet_for_spec(&fb1, None, 1, 1, 0, true, baseline, 1000)
            .expect("frame 1");
        assert!(b1.emitted_full_frame);
        assert!(b1.packet.header.is_full_frame());
        assert_eq!(b1.packet.header.base_seq, 0);
        let p1 = unpack_dirty_rect_frame(&b1.packet.payload).expect("unpack 1");
        apply_dirty_rect_packet(&mut receiver_canvas, &mut recv_w, &mut recv_h, &p1).unwrap();
        assert_eq!(receiver_canvas, ground_truth, "initial full frame must match pixel-for-pixel");
        baseline = Some(SpecRectBaseline {
            last_frame_seq: 1,
            geometry_rev: 1,
            fb_width: w,
            fb_height: h,
            rotation: 0,
            generation: 1,
        });

        // Frames 2..=6: incremental dirty-rect updates (simulated UI edits & partial scroll strips).
        for step in 2u64..=6 {
            let x = ((step as u16) * 5) % (w - 10);
            let y = ((step as u16) * 4) % (h - 8);
            let color = [(step * 37) as u8, (step * 71) as u8, (step * 19) as u8, 255];
            paint_rect(&mut ground_truth, w, x, y, 8, 6, color);
            let dirty = [DirtyRegion { x, y, width: 8, height: 6 }];
            let fb = make_shared(&ground_truth, w, h, 1, step, step - 1, &dirty, false, false);
            let built = build_rect_v1_packet_for_spec(&fb, None, 1, 1, 0, false, baseline, step * 1000)
                .expect("incremental frame");
            assert!(
                !built.emitted_full_frame && !built.packet.header.is_full_frame(),
                "unscaled contiguous dirty update #{step} must emit incremental RectV1"
            );
            assert_eq!(built.packet.header.seq, step as u32);
            assert_eq!(built.packet.header.base_seq, (step - 1) as u32);
            assert!(
                built.packet.payload.len() < b1.packet.payload.len(),
                "incremental payload ({}) should be smaller than full frame ({})",
                built.packet.payload.len(),
                b1.packet.payload.len()
            );
            let unpacked = unpack_dirty_rect_frame(&built.packet.payload).expect("unpack delta");
            assert!(!unpacked.key_frame);
            apply_dirty_rect_packet(&mut receiver_canvas, &mut recv_w, &mut recv_h, &unpacked)
                .unwrap();
            assert_eq!(
                receiver_canvas, ground_truth,
                "receiver canvas after incremental frame #{step} must match ground truth pixel-for-pixel"
            );
            baseline.as_mut().unwrap().last_frame_seq = step;
        }

        // Frame 7: overlapping scroll CopyRect -> MUST fall back to FULL_FRAME and keep exact pixels!
        scroll_up_in_place(&mut ground_truth, w, h, 8, [12, 34, 56, 255]);
        let fb7 = make_shared(&ground_truth, w, h, 1, 7, 6, &[], false, true);
        let b7 = build_rect_v1_packet_for_spec(&fb7, None, 1, 1, 0, false, baseline, 7000)
            .expect("overlapping copy fallback");
        assert!(b7.emitted_full_frame && b7.packet.header.is_full_frame());
        assert_eq!(b7.packet.header.base_seq, 0);
        let p7 = unpack_dirty_rect_frame(&b7.packet.payload).expect("unpack 7");
        apply_dirty_rect_packet(&mut receiver_canvas, &mut recv_w, &mut recv_h, &p7).unwrap();
        assert_eq!(
            receiver_canvas, ground_truth,
            "receiver canvas after overlapping scroll CopyRect fallback must match pixel-for-pixel"
        );
    }

    #[test]
    fn incremental_rect_v1_deterministically_falls_back_on_all_safety_invariants() {
        let (w, h) = (64u16, 48u16);
        let rgba = vec![42u8; usize::from(w) * usize::from(h) * 4];
        let dirty = [DirtyRegion { x: 4, y: 4, width: 8, height: 8 }];
        let fb = make_shared(&rgba, w, h, 1, 5, 4, &dirty, false, false);
        let valid_base = SpecRectBaseline {
            last_frame_seq: 4,
            geometry_rev: 1,
            fb_width: w,
            fb_height: h,
            rotation: 0,
            generation: 10,
        };

        // Control: exact valid conditions emit incremental (proves test isn't vacuously full-frame).
        let ok = build_rect_v1_packet_for_spec(&fb, None, 10, 1, 0, false, Some(valid_base), 5000)
            .unwrap();
        assert!(!ok.emitted_full_frame && !ok.packet.header.is_full_frame());
        assert_eq!(ok.packet.header.base_seq, 4);

        // 1. Scaling active (max_edge=32 < 64) -> FULL_FRAME.
        let scaled = build_rect_v1_packet_for_spec(
            &fb,
            Some(32),
            10,
            1,
            0,
            false,
            Some(valid_base),
            5000,
        )
        .unwrap();
        assert!(scaled.emitted_full_frame && scaled.packet.header.is_full_frame());
        assert_eq!((scaled.dst_width, scaled.dst_height), (32, 24));

        // 2. Late subscriber / missing baseline -> FULL_FRAME.
        let late = build_rect_v1_packet_for_spec(&fb, None, 10, 1, 0, false, None, 5000).unwrap();
        assert!(late.emitted_full_frame && late.packet.header.is_full_frame());

        // 3. Dropped frame / sequence gap (baseline at 3, frame at 5) -> FULL_FRAME.
        let mut gapped_base = valid_base;
        gapped_base.last_frame_seq = 3;
        let gapped =
            build_rect_v1_packet_for_spec(&fb, None, 10, 1, 0, false, Some(gapped_base), 5000)
                .unwrap();
        assert!(gapped.emitted_full_frame && gapped.packet.header.is_full_frame());

        // 4. Resolution / geometry change -> FULL_FRAME.
        let mut resized_base = valid_base;
        resized_base.geometry_rev = 2;
        let resized =
            build_rect_v1_packet_for_spec(&fb, None, 10, 1, 0, false, Some(resized_base), 5000)
                .unwrap();
        assert!(resized.emitted_full_frame && resized.packet.header.is_full_frame());

        // 5. Rotation change -> FULL_FRAME.
        let rotated =
            build_rect_v1_packet_for_spec(&fb, None, 10, 1, 90, false, Some(valid_base), 5000)
                .unwrap();
        assert!(rotated.emitted_full_frame && rotated.packet.header.is_full_frame());

        // 6. Reconnect / generation change -> FULL_FRAME.
        let reconnected =
            build_rect_v1_packet_for_spec(&fb, None, 11, 1, 0, false, Some(valid_base), 5000)
                .unwrap();
        assert!(reconnected.emitted_full_frame && reconnected.packet.header.is_full_frame());
    }
}
