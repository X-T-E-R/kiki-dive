//! `dive.screen.v2` binary framing and per-consumer isolated fan-out streaming core.
//!
//! Fixed 32-byte Big-Endian media header (63A §6.1):
//! ```text
//! Offset  Size  Field
//! 0       2     magic       = *b"KD"
//! 2       1     version     = 2
//! 3       1     kind        (MediaKind: 1=Jpeg, 2=Png, 3=H264AnnexB, 4=RectV1, 5=RgbaRaw)
//! 4       2     flags       (bit0=CONFIG, bit1=KEYFRAME, bit2=FULL_FRAME, bit3=FRAGMENT_END)
//! 6       2     header_bytes= 32
//! 8       4     epoch       u32 BE
//! 12      4     geometry_rev u32 BE
//! 16      4     seq         u32 BE
//! 20      4     base_seq    u32 BE
//! 24      8     pts_us      u64 BE
//! ```
//! Payload bytes follow immediately (outer framing carries total byte length).

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cua_contract::Rect;
pub use cua_screen_wire::{
    DIVE_SCREEN_HEADER_BYTES, DIVE_SCREEN_MAGIC, DIVE_SCREEN_VERSION, MediaKind,
    SCREEN_HEADER_LEN, SCREEN_MAGIC, SCREEN_VERSION, ScreenFrameHeader, ScreenFramePacket,
    ScreenLost, ScreenOffer, StreamFrameError, generation_to_wire_epoch, media_flags,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::model::{Binding, ControlState, DeviceError, TargetGeometry};

/// Subscription negotiation receipt (`ready`) bound to `cua-devices` geometry/control types.
pub type ScreenReady = cua_screen_wire::ScreenReady<TargetGeometry, ControlState>;

/// Geometry / stream metadata update (`meta`) bound to `cua_contract::Rect`.
pub type ScreenMeta = cua_screen_wire::ScreenMeta<Rect>;

/// Events yielded to one [`ScreenSubscription`] consumer.
#[derive(Clone, Debug, PartialEq)]
pub enum ScreenEvent {
    Frame(ScreenFramePacket),
    Meta(ScreenMeta),
    Lost(ScreenLost),
    Takeover(ControlState),
    Closed { reason: String },
}

/// Observable per-consumer backpressure & resync counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerBackpressureStats {
    pub delivered_frames: u64,
    pub dropped_frames: u64,
    pub keyframe_requests: u64,
    pub full_frame_requests: u64,
}

/// Compact geometric signature used to block stale/ABA frames whose
/// crop, DPI, content rect, source dimensions, or origin diverged from a
/// consumer's subscribed geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GeometrySignature {
    source_px: (u32, u32),
    origin_px: (i32, i32),
    crop: Option<Rect>,
    content_rect: Rect,
    dpi_bits: u32,
    rotation: u16,
}

impl GeometrySignature {
    fn from_geometry(g: &TargetGeometry) -> Self {
        Self {
            source_px: g.source_px,
            origin_px: g.origin_px,
            crop: g.crop,
            content_rect: g.content_rect,
            dpi_bits: g.dpi.to_bits(),
            rotation: g.rotation,
        }
    }
}

/// Active negotiated consumer demand spec used by on-demand frame producers so
/// heterogeneous subscribers (e.g. PNG/320 + JPEG/160) are all served cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ActiveConsumerSpec {
    pub codec: MediaKind,
    pub max_edge: Option<u32>,
    pub fps: Option<u32>,
}

struct ConsumerQueue {
    codec: MediaKind,
    max_edge: Option<u32>,
    fps: Option<u32>,
    binding_generation: u64,
    binding_geometry_rev: u32,
    binding_geometry_sig: Option<GeometrySignature>,
    min_capture_seq: u64,
    max_frames: usize,
    max_bytes: usize,
    buffered_bytes: usize,
    events: VecDeque<ScreenEvent>,
    notify: Arc<Notify>,
    resync_notify: Arc<Notify>,
    resync_epoch: Arc<AtomicU64>,
    awaiting_h264_keyframe: bool,
    pending_h264_config: Option<ScreenFramePacket>,
    awaiting_rect_full: bool,
    last_rect_seq: Option<u32>,
    stats: ConsumerBackpressureStats,
    lost: bool,
    closed: bool,
}

impl ConsumerQueue {
    #[allow(clippy::too_many_arguments)]
    fn new(
        codec: MediaKind,
        max_edge: Option<u32>,
        fps: Option<u32>,
        binding_generation: u64,
        binding_geometry_rev: u32,
        binding_geometry_sig: Option<GeometrySignature>,
        min_capture_seq: u64,
        max_frames: usize,
        max_bytes: usize,
        resync_notify: Arc<Notify>,
        resync_epoch: Arc<AtomicU64>,
    ) -> Self {
        Self {
            codec,
            max_edge,
            fps,
            binding_generation,
            binding_geometry_rev,
            binding_geometry_sig,
            min_capture_seq,
            max_frames: max_frames.max(1),
            max_bytes,
            buffered_bytes: 0,
            events: VecDeque::new(),
            notify: Arc::new(Notify::new()),
            resync_notify,
            resync_epoch,
            awaiting_h264_keyframe: false,
            pending_h264_config: None,
            awaiting_rect_full: false,
            last_rect_seq: None,
            stats: ConsumerBackpressureStats::default(),
            lost: false,
            closed: false,
        }
    }

    fn push_control_event(&mut self, event: ScreenEvent) {
        // Control events (`Meta`, `Lost`, `Takeover`, `Closed`) are reliable and never dropped.
        self.events.push_back(event);
        self.notify.notify_one();
    }

    fn signal_resync(&self) {
        self.resync_epoch.fetch_add(1, Ordering::Release);
        self.resync_notify.notify_waiters();
    }

    fn evict_oldest_frame(&mut self) -> bool {
        if let Some(pos) = self
            .events
            .iter()
            .position(|e| matches!(e, ScreenEvent::Frame(_)))
        {
            if let Some(ScreenEvent::Frame(old)) = self.events.remove(pos) {
                self.buffered_bytes = self.buffered_bytes.saturating_sub(old.payload.len());
                self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                return true;
            }
        }
        false
    }

    fn clear_buffered_frames(&mut self) {
        let mut retained = VecDeque::with_capacity(self.events.len());
        while let Some(ev) = self.events.pop_front() {
            match ev {
                ScreenEvent::Frame(pkt) => {
                    self.buffered_bytes = self.buffered_bytes.saturating_sub(pkt.payload.len());
                    self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                }
                other => retained.push_back(other),
            }
        }
        self.events = retained;
    }

    fn buffered_frame_count(&self) -> usize {
        self.events
            .iter()
            .filter(|e| matches!(e, ScreenEvent::Frame(_)))
            .count()
    }

    fn push_frame(&mut self, packet: ScreenFramePacket) {
        if self.closed || self.lost || packet.header.kind != self.codec {
            return;
        }
        let kind = packet.header.kind;
        match kind {
            MediaKind::H264AnnexB => {
                if self.awaiting_h264_keyframe {
                    // F06b: Require paired CONFIG + KEYFRAME (IDR) to ungate after overflow!
                    // - Single packet with CONFIG|KEYFRAME ungates immediately.
                    // - CONFIG-only packet stashes config and keeps gate closed.
                    // - KEYFRAME-only packet ungates ONLY when paired with a stashed CONFIG.
                    // - Bare KEYFRAME without CONFIG or bare P-frame stays gated & requests resync.
                    let paired_inline = packet.header.has_config() && packet.header.is_keyframe();
                    let paired_with_stashed =
                        packet.header.is_keyframe() && self.pending_h264_config.is_some();
                    if paired_inline {
                        self.awaiting_h264_keyframe = false;
                        self.pending_h264_config = None;
                    } else if paired_with_stashed {
                        self.awaiting_h264_keyframe = false;
                        if let Some(cfg) = self.pending_h264_config.take() {
                            self.buffered_bytes =
                                self.buffered_bytes.saturating_add(cfg.payload.len());
                            self.events.push_back(ScreenEvent::Frame(cfg));
                        }
                        self.buffered_bytes =
                            self.buffered_bytes.saturating_add(packet.payload.len());
                        self.events.push_back(ScreenEvent::Frame(packet));
                        self.notify.notify_one();
                        return;
                    } else if packet.header.has_config() {
                        // CONFIG-only (SPS/PPS without IDR) MUST NOT release P-frame gate!
                        self.pending_h264_config = Some(packet);
                        return;
                    } else {
                        self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                        if packet.header.is_keyframe() {
                            self.stats.keyframe_requests =
                                self.stats.keyframe_requests.saturating_add(1);
                            self.signal_resync();
                        }
                        return;
                    }
                }
                let buffered_now = self.buffered_frame_count();
                let would_overflow = buffered_now >= self.max_frames
                    || (self.max_bytes > 0
                        && buffered_now > 0
                        && self.buffered_bytes.saturating_add(packet.payload.len())
                            > self.max_bytes);
                if would_overflow {
                    self.clear_buffered_frames();
                    self.pending_h264_config = None;
                    if packet.header.has_config() && packet.header.is_keyframe() {
                        self.awaiting_h264_keyframe = false;
                    } else {
                        if packet.header.has_config() {
                            self.pending_h264_config = Some(packet);
                        } else {
                            self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                        }
                        self.awaiting_h264_keyframe = true;
                        self.stats.keyframe_requests =
                            self.stats.keyframe_requests.saturating_add(1);
                        self.signal_resync();
                        return;
                    }
                }
            }
            MediaKind::RectV1 => {
                if packet.header.is_full_frame() {
                    self.awaiting_rect_full = false;
                    self.last_rect_seq = Some(packet.header.seq);
                    if self.buffered_frame_count() >= self.max_frames
                        || (self.max_bytes > 0
                            && self.buffered_frame_count() > 0
                            && self.buffered_bytes.saturating_add(packet.payload.len())
                                > self.max_bytes)
                    {
                        self.clear_buffered_frames();
                    }
                } else {
                    // Verify strict `base_seq` continuity for incremental dirty rects.
                    let broken_chain = self.awaiting_rect_full
                        || self.last_rect_seq != Some(packet.header.base_seq);
                    if broken_chain {
                        self.awaiting_rect_full = true;
                        self.last_rect_seq = None;
                        self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                        self.stats.full_frame_requests =
                            self.stats.full_frame_requests.saturating_add(1);
                        self.signal_resync();
                        return;
                    }
                    let buffered_now = self.buffered_frame_count();
                    let would_overflow = buffered_now >= self.max_frames
                        || (self.max_bytes > 0
                            && buffered_now > 0
                            && self.buffered_bytes.saturating_add(packet.payload.len())
                                > self.max_bytes);
                    if would_overflow {
                        // Evicting an older base frame would leave queued deltas orphaned;
                        // purge dependent frames and request a clean full framebuffer!
                        self.clear_buffered_frames();
                        self.awaiting_rect_full = true;
                        self.last_rect_seq = None;
                        self.stats.dropped_frames = self.stats.dropped_frames.saturating_add(1);
                        self.stats.full_frame_requests =
                            self.stats.full_frame_requests.saturating_add(1);
                        self.signal_resync();
                        return;
                    }
                    self.last_rect_seq = Some(packet.header.seq);
                }
            }
            MediaKind::Jpeg | MediaKind::Png | MediaKind::RgbaRaw => {
                // Stateless still frames: drop oldest, keep newest (always allow single frame into empty queue).
                while self.buffered_frame_count() >= self.max_frames
                    || (self.max_bytes > 0
                        && self.buffered_bytes.saturating_add(packet.payload.len()) > self.max_bytes
                        && self.buffered_frame_count() > 0)
                {
                    if !self.evict_oldest_frame() {
                        break;
                    }
                }
            }
        }
        self.buffered_bytes = self.buffered_bytes.saturating_add(packet.payload.len());
        self.events.push_back(ScreenEvent::Frame(packet));
        self.notify.notify_one();
    }

    fn pop(&mut self) -> Option<ScreenEvent> {
        let ev = self.events.pop_front()?;
        if let ScreenEvent::Frame(ref pkt) = ev {
            self.buffered_bytes = self.buffered_bytes.saturating_sub(pkt.payload.len());
            self.stats.delivered_frames = self.stats.delivered_frames.saturating_add(1);
        }
        Some(ev)
    }
}

struct TargetStreamState {
    /// Single authoritative monotonic generation/epoch synchronized with
    /// `DeviceRuntime` `connection.generation`.
    active_generation: u64,
    /// Monotonic capture-start watermark allocated BEFORE every adapter capture
    /// so late in-flight frames from an earlier subscription (`A1 -> B -> A2`)
    /// never leak into a newer subscription.
    capture_watermark: u64,
    last_seq: u32,
    lost: bool,
    last_frame: Option<ScreenFramePacket>,
    consumers: HashMap<Uuid, Arc<Mutex<ConsumerQueue>>>,
    resync_notify: Arc<Notify>,
    resync_epoch: Arc<AtomicU64>,
    subscriber_change_notify: Arc<Notify>,
}

impl Default for TargetStreamState {
    fn default() -> Self {
        Self {
            active_generation: 1,
            capture_watermark: 0,
            last_seq: 0,
            lost: false,
            last_frame: None,
            consumers: HashMap::new(),
            resync_notify: Arc::new(Notify::new()),
            resync_epoch: Arc::new(AtomicU64::new(0)),
            subscriber_change_notify: Arc::new(Notify::new()),
        }
    }
}

/// Multi-target, per-consumer isolated fan-out hub for `dive.screen.v2`.
pub struct ScreenHub {
    targets: Mutex<HashMap<String, TargetStreamState>>,
    total_keyframe_requests: AtomicU64,
    total_full_frame_requests: AtomicU64,
}

impl Default for ScreenHub {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenHub {
    #[must_use]
    pub fn new() -> Self {
        Self {
            targets: Mutex::new(HashMap::new()),
            total_keyframe_requests: AtomicU64::new(0),
            total_full_frame_requests: AtomicU64::new(0),
        }
    }

    /// Negotiate codec from consumer offer against target supported codecs.
    ///
    /// Returns an explicit [`DeviceError::UnsupportedCapability`] whenever the
    /// caller supplied non-empty `offer.offers` with zero intersection against
    /// `supported` (never silently falls back to an unrequested codec or PNG).
    pub fn negotiate_codec(
        offer: &ScreenOffer,
        supported: &[MediaKind],
    ) -> Result<MediaKind, DeviceError> {
        if supported.is_empty() {
            return Err(DeviceError::UnsupportedCapability {
                capability: "codec_negotiation_failed: target reports no supported codecs"
                    .to_owned(),
            });
        }
        if offer.offers.is_empty() {
            return Ok(supported[0]);
        }
        for wanted in &offer.offers {
            if supported.contains(wanted) {
                return Ok(*wanted);
            }
        }
        Err(DeviceError::UnsupportedCapability {
            capability: format!(
                "codec_negotiation_failed: no intersection between offered {:?} and supported {:?}",
                offer.offers, supported
            ),
        })
    }

    /// Allocate a monotonic capture-start sequence watermark for `target_key`
    /// BEFORE starting an adapter capture. Passing this sequence to
    /// [`Self::publish_frame_for_generation_with_capture`] prevents late in-flight
    /// captures from leaking into subscriptions created after capture began.
    #[must_use]
    pub fn begin_capture(&self, target_key: &str) -> u64 {
        let mut guard = self.targets.lock();
        let entry = guard.entry(target_key.to_owned()).or_default();
        entry.capture_watermark = entry.capture_watermark.saturating_add(1);
        entry.capture_watermark
    }

    /// Return the upstream resync notifier for `target_key` (signalled whenever
    /// an H.264 consumer needs a keyframe or a RectV1 consumer needs a full frame).
    #[must_use]
    pub fn resync_notify(&self, target_key: &str) -> Arc<Notify> {
        let mut guard = self.targets.lock();
        let entry = guard.entry(target_key.to_owned()).or_default();
        Arc::clone(&entry.resync_notify)
    }

    /// Monotonic counter incremented every time any consumer on `target_key`
    /// requests a keyframe or full-frame resync. Pairing this persistent epoch
    /// with [`Self::resync_notify`] prevents lost wakeups when overflow occurs
    /// while the producer is synchronously publishing frames outside `select!`.
    #[must_use]
    pub fn resync_epoch(&self, target_key: &str) -> u64 {
        self.targets
            .lock()
            .get(target_key)
            .map_or(0, |st| st.resync_epoch.load(Ordering::Acquire))
    }

    /// True when at least one active consumer in the `(target_key, codec, max_edge)`
    /// bucket is currently gated awaiting a full frame (`RectV1`) or keyframe (`H264AnnexB`).
    #[must_use]
    pub fn has_consumer_awaiting_full_frame(
        &self,
        target_key: &str,
        codec: MediaKind,
        max_edge: Option<u32>,
    ) -> bool {
        let guard = self.targets.lock();
        let Some(entry) = guard.get(target_key) else {
            return false;
        };
        entry.consumers.values().any(|q| {
            let locked = q.lock();
            !locked.lost
                && !locked.closed
                && locked.codec == codec
                && locked.max_edge == max_edge
                && match codec {
                    MediaKind::RectV1 => locked.awaiting_rect_full,
                    MediaKind::H264AnnexB => locked.awaiting_h264_keyframe,
                    _ => false,
                }
        })
    }

    /// Atomically rebind active consumers pinned to `generation` onto a newer
    /// `geometry.rev` (e.g. after RFB `DesktopSize` resize), purging any buffered
    /// old-geometry frames, resetting incremental/keyframe gates so the very first
    /// delivered frame under the new geometry is guaranteed to be a `FULL_FRAME` /
    /// `CONFIG|KEYFRAME`, and enqueuing a reliable [`ScreenEvent::Meta`] ahead of it.
    ///
    /// Same-rev geometry drift (where `geometry.rev <= q.binding_geometry_rev` and
    /// `q.binding_geometry_rev > 0`) is intentionally ignored so stale/diverged
    /// frames at the same revision remain strictly rejected.
    pub fn rebind_geometry_for_generation(
        &self,
        target_key: &str,
        generation: u64,
        geometry: &TargetGeometry,
    ) -> usize {
        let new_sig = GeometrySignature::from_geometry(geometry);
        let consumers: Vec<Arc<Mutex<ConsumerQueue>>> = {
            let guard = self.targets.lock();
            guard
                .get(target_key)
                .map(|st| st.consumers.values().cloned().collect())
                .unwrap_or_default()
        };
        let mut rebound = 0usize;
        for consumer in consumers {
            let mut q = consumer.lock();
            if q.lost || q.closed || q.binding_generation != generation {
                continue;
            }
            let advances_rev = geometry.rev > q.binding_geometry_rev;
            let binds_initial_sig =
                q.binding_geometry_rev == 0 && q.binding_geometry_sig != Some(new_sig);
            if !advances_rev && !binds_initial_sig {
                continue;
            }
            q.clear_buffered_frames();
            q.awaiting_rect_full = true;
            q.last_rect_seq = None;
            q.awaiting_h264_keyframe = true;
            q.pending_h264_config = None;
            q.binding_geometry_rev = geometry.rev;
            q.binding_geometry_sig = Some(new_sig);
            let codec = q.codec;
            q.push_control_event(ScreenEvent::Meta(ScreenMeta {
                epoch: generation_to_wire_epoch(generation),
                geometry_rev: geometry.rev,
                source_px: geometry.source_px,
                content_rect: geometry.content_rect,
                rotation: geometry.rotation,
                codec,
            }));
            rebound += 1;
        }
        rebound
    }

    /// Return a notifier woken whenever consumers subscribe or unsubscribe on `target_key`
    /// so push/pull screen producers wake immediately on last-subscriber departure even
    /// when the upstream device is idle.
    #[must_use]
    pub fn subscriber_change_notify(&self, target_key: &str) -> Arc<Notify> {
        let mut guard = self.targets.lock();
        let entry = guard.entry(target_key.to_owned()).or_default();
        Arc::clone(&entry.subscriber_change_notify)
    }

    /// Active non-closed, non-lost subscriber count for `(target_key, codec)`.
    #[must_use]
    pub fn subscriber_count_for_codec(&self, target_key: &str, codec: MediaKind) -> usize {
        let guard = self.targets.lock();
        let Some(entry) = guard.get(target_key) else {
            return 0;
        };
        entry
            .consumers
            .values()
            .filter(|q| {
                let locked = q.lock();
                !locked.lost && !locked.closed && locked.codec == codec
            })
            .count()
    }

    /// Deduplicated active consumer specs (`max_edge`, `fps`) for one `(target_key, codec)`.
    #[must_use]
    pub fn active_specs_for_codec(
        &self,
        target_key: &str,
        codec: MediaKind,
    ) -> Vec<ActiveConsumerSpec> {
        self.active_consumer_specs(target_key)
            .into_iter()
            .filter(|s| s.codec == codec)
            .collect()
    }

    /// Clear `lost` state on target reconnect/ready EVEN WHEN zero viewers are
    /// currently subscribed (so reconnected targets accept input without requiring a viewer).
    pub fn clear_lost(&self, target_key: &str, new_generation: u64) {
        let mut guard = self.targets.lock();
        let entry = guard.entry(target_key.to_owned()).or_default();
        entry.lost = false;
        entry.active_generation = new_generation;
    }

    /// Return currently subscribed consumer codecs for `target_key` (used by shared
    /// on-demand passive screen producers to encode only codecs with active viewers).
    #[must_use]
    pub fn active_consumer_codecs(&self, target_key: &str) -> Vec<MediaKind> {
        let guard = self.targets.lock();
        let Some(entry) = guard.get(target_key) else {
            return Vec::new();
        };
        let mut codecs = Vec::new();
        for q in entry.consumers.values() {
            let locked = q.lock();
            if !locked.lost && !locked.closed && !codecs.contains(&locked.codec) {
                codecs.push(locked.codec);
            }
        }
        codecs
    }

    /// Return deduplicated active `(codec, max_edge, max_fps)` consumer demands
    /// for `target_key` so shared producers dynamically serve EVERY active
    /// negotiated subscription instead of pinning to the first subscriber.
    #[must_use]
    pub fn active_consumer_specs(&self, target_key: &str) -> Vec<ActiveConsumerSpec> {
        let guard = self.targets.lock();
        let Some(entry) = guard.get(target_key) else {
            return Vec::new();
        };
        let mut specs: Vec<ActiveConsumerSpec> = Vec::new();
        for q in entry.consumers.values() {
            let locked = q.lock();
            if locked.lost || locked.closed {
                continue;
            }
            if let Some(existing) = specs
                .iter_mut()
                .find(|s| s.codec == locked.codec && s.max_edge == locked.max_edge)
            {
                existing.fps = match (existing.fps, locked.fps) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            } else {
                specs.push(ActiveConsumerSpec {
                    codec: locked.codec,
                    max_edge: locked.max_edge,
                    fps: locked.fps,
                });
            }
        }
        specs
    }

    /// Open a new consumer subscription pinned strictly to `binding.connection_generation`,
    /// `binding.geometry_rev`, `geometry`, and the current capture-start watermark.
    ///
    /// Dropping or closing the returned [`ScreenSubscription`] removes ONLY this
    /// consumer and never disconnects the underlying target device.
    pub fn subscribe(
        self: &Arc<Self>,
        binding: Binding,
        offer: &ScreenOffer,
        supported_codecs: &[MediaKind],
        geometry: Option<TargetGeometry>,
        control: ControlState,
    ) -> Result<ScreenSubscription, DeviceError> {
        let codec = Self::negotiate_codec(offer, supported_codecs)?;
        let sub_id = Uuid::new_v4();
        let geom_sig = geometry.as_ref().map(GeometrySignature::from_geometry);
        let max_edge = offer.max_edge.filter(|&e| e > 0);
        let fps = offer.fps.filter(|&f| f > 0);
        let (queue, epoch) = {
            let mut guard = self.targets.lock();
            let entry = guard.entry(binding.key.clone()).or_default();
            entry.active_generation = binding.connection_generation;
            // Single authoritative wire epoch conversion shared across Ready/Lost/Meta/Frame.
            let ep = generation_to_wire_epoch(binding.connection_generation);
            // Any capture that already began (`<= capture_watermark`) cannot leak into this new subscription.
            let min_capture_seq = entry.capture_watermark.saturating_add(1);
            let queue = Arc::new(Mutex::new(ConsumerQueue::new(
                codec,
                max_edge,
                fps,
                binding.connection_generation,
                binding.geometry_rev,
                geom_sig,
                min_capture_seq,
                offer.max_buffered_frames,
                offer.max_buffered_bytes,
                Arc::clone(&entry.resync_notify),
                Arc::clone(&entry.resync_epoch),
            )));
            entry.consumers.insert(sub_id, Arc::clone(&queue));
            entry.subscriber_change_notify.notify_waiters();
            (queue, ep)
        };

        let ready = ScreenReady {
            subscription_id: sub_id,
            binding: binding.clone(),
            epoch,
            actual_codec: codec,
            reason: None,
            geometry,
            control,
        };

        Ok(ScreenSubscription {
            hub: Arc::clone(self),
            target_key: binding.key,
            ready,
            queue,
        })
    }

    /// Active subscriber count for `target_key`.
    #[must_use]
    pub fn subscriber_count(&self, target_key: &str) -> usize {
        self.targets
            .lock()
            .get(target_key)
            .map_or(0, |st| st.consumers.len())
    }

    /// Frozen last frame retained for `target_key` (remains readable after `lost`).
    #[must_use]
    pub fn frozen_last_frame(&self, target_key: &str) -> Option<ScreenFramePacket> {
        self.targets
            .lock()
            .get(target_key)
            .and_then(|st| st.last_frame.clone())
    }

    /// True if `target_key` is currently marked lost (input on old geometry must be rejected).
    #[must_use]
    pub fn is_target_lost(&self, target_key: &str) -> bool {
        self.targets
            .lock()
            .get(target_key)
            .is_some_and(|st| st.lost)
    }

    /// Fan out a frame packet to every active consumer pinned to `generation` whose
    /// capture-start watermark (`capture_seq >= min_capture_seq`) and geometry
    /// (`geometry_rev`, `crop`, `dpi`, `content_rect`, `source_px`, `origin_px`)
    /// match this frame.
    pub fn publish_frame_for_generation_with_capture(
        &self,
        target_key: &str,
        generation: u64,
        capture_seq: u64,
        geometry: Option<&TargetGeometry>,
        packet: ScreenFramePacket,
    ) {
        self.publish_frame_for_generation_with_capture_and_size(
            target_key,
            generation,
            capture_seq,
            geometry,
            None,
            None,
            packet,
        );
    }

    /// Size-aware fan-out variant used by `observe` side-channel fan-out and
    /// multi-spec screen producers:
    /// - When `exact_max_edge` is `Some(spec_edge)`, delivers only to consumers
    ///   negotiated for that exact `max_edge` bucket (preventing multi-spec
    ///   producers from delivering duplicate/wrong-sized frames).
    /// - When `delivered_px` is `Some((w, h))`, never delivers a frame whose width
    ///   or height exceeds a consumer's negotiated `max_edge` (preventing 640x360
    ///   side-channel `observe` frames from leaking into a `max_edge=320` stream).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_frame_for_generation_with_capture_and_size(
        &self,
        target_key: &str,
        generation: u64,
        capture_seq: u64,
        geometry: Option<&TargetGeometry>,
        delivered_px: Option<(u32, u32)>,
        exact_max_edge: Option<Option<u32>>,
        packet: ScreenFramePacket,
    ) {
        let frame_geom_sig = geometry.map(GeometrySignature::from_geometry);
        let consumers: Vec<Arc<Mutex<ConsumerQueue>>> = {
            let mut guard = self.targets.lock();
            let entry = guard.entry(target_key.to_owned()).or_default();
            if entry.lost && generation <= entry.active_generation {
                return;
            }
            if generation < entry.active_generation {
                return;
            }
            entry.lost = false;
            entry.active_generation = generation;
            if capture_seq > entry.capture_watermark {
                entry.capture_watermark = capture_seq;
            }
            entry.last_seq = packet.header.seq;
            entry.last_frame = Some(packet.clone());
            entry.consumers.values().cloned().collect()
        };
        for consumer in consumers {
            let mut q = consumer.lock();
            if q.lost || q.closed || q.binding_generation != generation {
                continue;
            }
            if capture_seq < q.min_capture_seq {
                continue;
            }
            if q.binding_geometry_rev > 0
                && packet.header.geometry_rev > 0
                && packet.header.geometry_rev != q.binding_geometry_rev
            {
                continue;
            }
            if let (Some(expected), Some(actual)) = (q.binding_geometry_sig, frame_geom_sig)
                && expected != actual
            {
                continue;
            }
            if let Some(spec_edge) = exact_max_edge
                && q.max_edge != spec_edge
            {
                continue;
            }
            if let (Some(limit), Some((w, h))) = (q.max_edge, delivered_px)
                && (w > limit || h > limit)
            {
                continue;
            }
            let prev_kf = q.stats.keyframe_requests;
            let prev_ff = q.stats.full_frame_requests;
            q.push_frame(packet.clone());
            if q.stats.keyframe_requests > prev_kf {
                self.total_keyframe_requests.fetch_add(1, Ordering::Relaxed);
            }
            if q.stats.full_frame_requests > prev_ff {
                self.total_full_frame_requests.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Fan out a newly produced frame packet to every active consumer pinned to `generation`.
    pub fn publish_frame_for_generation(
        &self,
        target_key: &str,
        generation: u64,
        packet: ScreenFramePacket,
    ) {
        let capture_seq = self.begin_capture(target_key);
        self.publish_frame_for_generation_with_capture(
            target_key,
            generation,
            capture_seq,
            None,
            packet,
        );
    }

    /// Fan out a frame packet using `u64::from(packet.header.epoch)` as the binding generation.
    pub fn publish_frame(&self, target_key: &str, packet: ScreenFramePacket) {
        let generation = u64::from(packet.header.epoch);
        self.publish_frame_for_generation(target_key, generation, packet);
    }

    /// Broadcast a geometry/metadata update to active consumers of `target_key`.
    pub fn publish_meta(&self, target_key: &str, meta: ScreenMeta) {
        let consumers: Vec<Arc<Mutex<ConsumerQueue>>> = {
            let guard = self.targets.lock();
            guard
                .get(target_key)
                .map(|st| st.consumers.values().cloned().collect())
                .unwrap_or_default()
        };
        for consumer in consumers {
            let mut q = consumer.lock();
            if !q.lost && !q.closed {
                q.push_control_event(ScreenEvent::Meta(meta.clone()));
            }
        }
    }

    /// Broadcast a takeover state update to active consumers of `target_key`.
    pub fn publish_takeover(&self, target_key: &str, control: ControlState) {
        let consumers: Vec<Arc<Mutex<ConsumerQueue>>> = {
            let guard = self.targets.lock();
            guard
                .get(target_key)
                .map(|st| st.consumers.values().cloned().collect())
                .unwrap_or_default()
        };
        for consumer in consumers {
            let mut q = consumer.lock();
            if !q.lost && !q.closed {
                q.push_control_event(ScreenEvent::Takeover(control.clone()));
            }
        }
    }

    /// Mark `target_key` as lost, freeze its last frame, seal all existing consumers
    /// so they NEVER receive frames from any future reconnection, and deliver a
    /// reliable `ScreenEvent::Lost` to all active consumers.
    pub fn emit_lost(&self, target_key: &str, reason: impl Into<String>) -> ScreenLost {
        let reason = reason.into();
        let (lost_event, consumers): (ScreenLost, Vec<Arc<Mutex<ConsumerQueue>>>) = {
            let mut guard = self.targets.lock();
            let entry = guard.entry(target_key.to_owned()).or_default();
            entry.lost = true;
            let ev = ScreenLost {
                target_key: target_key.to_owned(),
                epoch: generation_to_wire_epoch(entry.active_generation),
                reason,
                last_seq: entry.last_seq,
            };
            let list = entry.consumers.values().cloned().collect();
            (ev, list)
        };
        for consumer in consumers {
            let mut q = consumer.lock();
            if !q.lost {
                q.lost = true;
                q.push_control_event(ScreenEvent::Lost(lost_event.clone()));
            }
        }
        lost_event
    }

    /// Gracefully close active consumers subscribed to `codec` on `target_key` without
    /// marking the target itself as `lost`. Used when a device downgrades video streaming
    /// (e.g. scrcpy -> ADB fallback) while remaining connected and writable.
    pub fn close_codec_consumers(&self, target_key: &str, codec: MediaKind, reason: impl Into<String>) {
        self.close_consumers(target_key, Some(codec), reason.into());
    }

    pub(crate) fn close_all_consumers(&self) {
        let keys: Vec<_> = self.targets.lock().keys().cloned().collect();
        for key in keys {
            self.close_consumers(&key, None, "device_host_disposed".into());
        }
    }

    fn close_consumers(&self, target_key: &str, codec: Option<MediaKind>, reason: String) {
        let (matching, notify): (Vec<Arc<Mutex<ConsumerQueue>>>, Option<Arc<Notify>>) = {
            let mut guard = self.targets.lock();
            let Some(entry) = guard.get_mut(target_key) else {
                return;
            };
            let mut matched_ids = Vec::new();
            let mut matched = Vec::new();
            for (&sub_id, consumer) in &entry.consumers {
                if codec.is_none_or(|kind| consumer.lock().codec == kind) {
                    matched_ids.push(sub_id);
                    matched.push(Arc::clone(consumer));
                }
            }
            for sub_id in matched_ids {
                entry.consumers.remove(&sub_id);
            }
            (matched, Some(Arc::clone(&entry.subscriber_change_notify)))
        };
        for consumer in matching {
            let mut q = consumer.lock();
            q.clear_buffered_frames();
            q.pending_h264_config = None;
            if !q.closed {
                q.closed = true;
                q.push_control_event(ScreenEvent::Closed {
                    reason: reason.clone(),
                });
            }
        }
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }

    /// Total upstream keyframe requests triggered by H.264 consumer backpressure.
    #[must_use]
    pub fn total_keyframe_requests(&self) -> u64 {
        self.total_keyframe_requests.load(Ordering::Relaxed)
    }

    /// Total upstream full-frame requests triggered by RectV1 `base_seq` gaps.
    #[must_use]
    pub fn total_full_frame_requests(&self) -> u64 {
        self.total_full_frame_requests.load(Ordering::Relaxed)
    }

    fn unsubscribe(&self, target_key: &str, sub_id: Uuid) {
        let notify = {
            let mut guard = self.targets.lock();
            if let Some(entry) = guard.get_mut(target_key) {
                entry.consumers.remove(&sub_id);
                Some(Arc::clone(&entry.subscriber_change_notify))
            } else {
                None
            }
        };
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }
}

/// Handle to one isolated `dive.screen.v2` consumer subscription.
pub struct ScreenSubscription {
    hub: Arc<ScreenHub>,
    target_key: String,
    ready: ScreenReady,
    queue: Arc<Mutex<ConsumerQueue>>,
}

impl ScreenSubscription {
    #[must_use]
    pub fn ready(&self) -> &ScreenReady {
        &self.ready
    }

    #[must_use]
    pub fn subscription_id(&self) -> Uuid {
        self.ready.subscription_id
    }

    #[must_use]
    pub fn codec(&self) -> MediaKind {
        self.queue.lock().codec
    }

    #[must_use]
    pub fn stats(&self) -> ConsumerBackpressureStats {
        self.queue.lock().stats
    }

    /// Non-blocking poll for the next event.
    pub fn try_recv(&self) -> Option<ScreenEvent> {
        self.queue.lock().pop()
    }

    /// Non-consuming wait until at least one event is queued (`true`) or the
    /// subscription is closed and completely drained (`false`) (R6-04).
    ///
    /// Never pops from the queue, enabling single-slot TSFN wakeups paired with
    /// explicit pull (`try_recv()` / `nextFrame()`).
    pub async fn wait_readable(&self) -> bool {
        loop {
            let notify = {
                let q = self.queue.lock();
                if !q.events.is_empty() {
                    return true;
                }
                if q.closed {
                    return false;
                }
                Arc::clone(&q.notify)
            };
            notify.notified().await;
        }
    }

    /// Await the next event (`Frame`, `Meta`, `Lost`, `Takeover`, or `Closed`).
    pub async fn recv(&self) -> Option<ScreenEvent> {
        loop {
            let notify = {
                let mut q = self.queue.lock();
                if let Some(ev) = q.pop() {
                    return Some(ev);
                }
                if q.closed {
                    return None;
                }
                Arc::clone(&q.notify)
            };
            notify.notified().await;
        }
    }

    /// Explicitly close this consumer subscription without disconnecting the target device,
    /// immediately purging all in-flight buffered frames.
    pub fn close(&self) {
        let mut q = self.queue.lock();
        q.clear_buffered_frames();
        q.pending_h264_config = None;
        if !q.closed {
            q.closed = true;
            q.push_control_event(ScreenEvent::Closed {
                reason: "consumer_closed".to_owned(),
            });
        } else {
            q.notify.notify_waiters();
        }
        drop(q);
        self.hub.unsubscribe(&self.target_key, self.ready.subscription_id);
    }
}

impl Drop for ScreenSubscription {
    fn drop(&mut self) {
        let mut q = self.queue.lock();
        q.clear_buffered_frames();
        q.pending_h264_config = None;
        q.events.clear();
        q.closed = true;
        drop(q);
        self.hub.unsubscribe(&self.target_key, self.ready.subscription_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_v2_32_byte_be_header_round_trip_and_rejection() {
        let hdr = ScreenFrameHeader::new(
            MediaKind::H264AnnexB,
            media_flags::CONFIG | media_flags::KEYFRAME,
            7,
            42,
            1001,
            1000,
            987_654_321,
        );
        let wire = hdr.encode();
        assert_eq!(wire.len(), 32);
        assert_eq!(&wire[0..2], b"KD");
        assert_eq!(wire[2], 2);
        assert_eq!(wire[3], MediaKind::H264AnnexB as u8);
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 32);
        let decoded = ScreenFrameHeader::decode(&wire).expect("valid 32B header");
        assert_eq!(decoded, hdr);

        // Corrupt magic
        let mut bad_magic = wire;
        bad_magic[0] = b'X';
        assert!(matches!(
            ScreenFrameHeader::decode(&bad_magic),
            Err(StreamFrameError::InvalidMagic([b'X', b'D']))
        ));

        // Wrong version
        let mut bad_ver = wire;
        bad_ver[2] = 1;
        assert!(matches!(
            ScreenFrameHeader::decode(&bad_ver),
            Err(StreamFrameError::UnsupportedVersion(1))
        ));

        // Short buffer
        assert!(matches!(
            ScreenFrameHeader::decode(&wire[..16]),
            Err(StreamFrameError::TooShort { len: 16 })
        ));
    }

    #[test]
    fn screen_wire_projection_round_trips_losslessly_with_cua_devices_types() {
        let ready = ScreenReady {
            subscription_id: Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap(),
            binding: Binding {
                runtime_instance: Uuid::parse_str("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee").unwrap(),
                key: "local:primary".into(),
                connection_generation: 4_294_967_296,
                geometry_rev: 3,
            },
            epoch: generation_to_wire_epoch(4_294_967_296),
            actual_codec: MediaKind::H264AnnexB,
            reason: None,
            geometry: Some(TargetGeometry {
                rev: 3,
                source_px: (3840, 2160),
                logical_px: (1920, 1080),
                origin_px: (-3840, -709),
                crop: Some(Rect {
                    x: 10,
                    y: 20,
                    width: 800,
                    height: 600,
                }),
                content_rect: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                rotation: 0,
                dpi: 2.0,
                display_id: Some(r"\\.\DISPLAY1".into()),
            }),
            control: ControlState {
                holder: crate::model::ControlHolder::Human,
                kind: crate::model::ControlKind::ManualLock,
                policy: crate::model::ControlPolicy::default(),
                epoch: 9,
                cause: Some("panel_lock".into()),
                owner_id: Some("human".into()),
            },
        };

        // JSON parity: cua-devices -> cua-screen-wire default WASM projection -> cua-devices.
        let ready_json = serde_json::to_string(&ready).unwrap();
        let wire_ready: cua_screen_wire::ScreenReady = serde_json::from_str(&ready_json).unwrap();
        assert_eq!(wire_ready.epoch, u32::MAX);
        assert_eq!(
            wire_ready.control.holder,
            cua_screen_wire::ScreenControlHolder::Human
        );
        let ready_back: ScreenReady =
            serde_json::from_str(&serde_json::to_string(&wire_ready).unwrap()).unwrap();
        assert_eq!(ready_back, ready);

        // MessagePack parity for ScreenMeta & ScreenLost.
        let meta = ScreenMeta {
            epoch: 7,
            geometry_rev: 3,
            source_px: (2560, 1600),
            content_rect: Rect {
                x: 3840,
                y: -709,
                width: 2560,
                height: 1600,
            },
            rotation: 90,
            codec: MediaKind::RectV1,
        };
        let meta_mp = rmp_serde::to_vec_named(&meta).unwrap();
        let wire_meta: cua_screen_wire::ScreenMeta = rmp_serde::from_slice(&meta_mp).unwrap();
        assert_eq!(wire_meta.content_rect.y, -709);
        let meta_back: ScreenMeta =
            rmp_serde::from_slice(&rmp_serde::to_vec_named(&wire_meta).unwrap()).unwrap();
        assert_eq!(meta_back, meta);

        // Transparent From<StreamFrameError> -> DeviceError keeps external code semantics.
        let dev_err: DeviceError = StreamFrameError::TooShort { len: 12 }.into();
        assert_eq!(dev_err.code(), "invalid_request");
        let err_json = serde_json::to_value(&dev_err).unwrap();
        assert_eq!(err_json["code"], "invalid_request");
        assert!(
            err_json["message"]
                .as_str()
                .unwrap()
                .contains("too short: 12")
        );
    }
}
