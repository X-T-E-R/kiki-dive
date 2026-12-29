//! Thin [`DeviceAdapter`] mounting `cua-devices-android` (ADB + scrcpy v4 H.264
//! zero-copy stream + shared on-demand OpenH264 RGBA decoder + L1–L4 anti-detect
//! touch/clipboard/vision pipeline) onto [`crate::DeviceRuntime`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use cua_contract::{
    MouseButton, PhysicalDomainKey, Rect, canonical_domains_for_target, strip_prefix_ascii_ci,
};
use cua_devices_android::adb::{
    AdbDiscoveryOptions, AndroidAdbClient, AndroidScreenState, AndroidTransportKind,
    CanonicalAndroidDevice, resolve_phone_target,
};
use cua_devices_android::error::AndroidError;
use cua_devices_android::input::{
    AndroidInputRouter, BottomEdgePolicy, ClipboardRestorePolicy, HumanInputConfig,
    HumanizeProfile, LongPressOptions, SwipeKind, SwipeOptions, TapOptions, TextInputChannel,
    TouchTransport,
};
use cua_devices_android::scrcpy::assets::{ScrcpyAssetDiscoveryOptions, resolve_scrcpy_v4_asset};
use cua_devices_android::scrcpy::protocol::{KeyAction, ScrcpyLaunchConfig, has_sps_nalu};
use cua_devices_android::scrcpy::session::{ScrcpyV4Session, SubscriberConfig};
use cua_devices_android::scrcpy::uhid::UhidTouchCapability;
use cua_devices_android::vision_guard::{
    ForegroundState, RiskWallDecision, RiskWallKind, VisionGuard, VisionMode, VisionPolicy,
};
use futures::future::BoxFuture;
use parking_lot::{Mutex as SyncMutex, RwLock as SyncRwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, NativeStreamGuard, WriteFence,
};
use crate::adapters::{
    build_target_geometry_full, encode_rgba_for_observe, map_point_to_target_px,
    transcode_image_bytes_for_observe,
};
use crate::model::{
    ActionStep, CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
    DeviceError, DeviceKind, FrameTransform, ObserveOptions, TargetEndpoint, TargetGeometry,
    TargetOrigin, TargetPresence, TargetRecord, now_unix_ms,
};
use crate::stream::{
    MediaKind, ScreenFrameHeader, ScreenFramePacket, ScreenHub, ScreenOffer,
    generation_to_wire_epoch, media_flags,
};

/// Configurable gesture, anti-detect, vision, and timeout defaults for [`AndroidDeviceAdapter`].
#[derive(Clone, Debug)]
pub struct AndroidAdapterConfig {
    /// Optional explicit duration override (ms) when translating `ActionStep::Scroll`.
    /// `None` (default) lets the active [`HumanizeProfile`] (`Fast`/`Balanced`/`Stealth`/`Raw`)
    /// choose its natural duration instead of clobbering `Fast` with a hardcoded 280 ms floor.
    pub scroll_duration_ms: Option<u32>,
    /// Clipboard/text ACK timeout (ms) forwarded to `AndroidInputRouter::type_text`.
    pub text_ack_timeout_ms: u64,
    /// Legacy compatibility flag: when `true`, selects [`HumanizeProfile::Raw`] (never forces ADB).
    pub raw_touch_mode: bool,
    /// Whether `ActionStep::Wake` should also attempt swipe-unlock.
    pub wake_unlock: bool,
    /// Motion humanization tier (`Stealth` / `Balanced` / `Fast` / `Raw`).
    pub humanize_profile: HumanizeProfile,
    /// Touch transport preference (`Auto` / `ScrcpyTouch` / `UhidTouch` / `Adb`).
    pub touch_transport: TouchTransport,
    /// Clipboard restoration policy after non-ASCII paste (`IfUnchanged` / `Off`).
    pub clipboard_restore: ClipboardRestorePolicy,
    /// Opt-in per-device bottom-edge ADB routing policy (disabled by default).
    pub bottom_edge: BottomEdgePolicy,
    /// Pure-vision & Tier-S policy (defaults to [`VisionPolicy::strict_vision_only`]).
    pub vision_policy: VisionPolicy,
    /// Post-action wait budget (ms) for a fresh decoded scrcpy frame before falling back (`0` disables wait).
    pub new_frame_budget_ms: u64,
    /// Optional override for the cross-process/cross-config `DeviceSessionLock` directory.
    pub lock_dir_override: Option<PathBuf>,
    /// Explicit opt-in to force `adb shell input` fallback (strictly separate from `raw_touch_mode`).
    pub force_adb_fallback: bool,
    /// Per-device preference overrides keyed by canonical target key (`phone:<serial>`), table key,
    /// or transport serial. Modifying one device's overrides never mutates global or sibling devices.
    pub device_overrides: BTreeMap<String, BTreeMap<String, String>>,
}

impl Default for AndroidAdapterConfig {
    fn default() -> Self {
        Self {
            scroll_duration_ms: None,
            text_ack_timeout_ms: 800,
            raw_touch_mode: false,
            wake_unlock: false,
            humanize_profile: HumanizeProfile::Balanced,
            touch_transport: TouchTransport::Auto,
            clipboard_restore: ClipboardRestorePolicy::IfUnchanged,
            bottom_edge: BottomEdgePolicy::disabled(),
            vision_policy: VisionPolicy::strict_vision_only(),
            new_frame_budget_ms: 250,
            lock_dir_override: None,
            force_adb_fallback: false,
            device_overrides: BTreeMap::new(),
        }
    }
}

impl AndroidAdapterConfig {
    /// Applies user-persisted key/value preferences (e.g. from `[targets.devices.*]` metadata
    /// or `[android]` TOML table) onto this config without failing on unknown keys.
    pub fn apply_preferences_map(&mut self, prefs: &BTreeMap<String, String>) {
        if let Some(v) = prefs.get("humanize_profile").or_else(|| prefs.get("profile")) {
            match v.trim().to_ascii_lowercase().as_str() {
                "stealth" => {
                    self.humanize_profile = HumanizeProfile::Stealth;
                    self.raw_touch_mode = false;
                }
                "balanced" => {
                    self.humanize_profile = HumanizeProfile::Balanced;
                    self.raw_touch_mode = false;
                }
                "fast" => {
                    self.humanize_profile = HumanizeProfile::Fast;
                    self.raw_touch_mode = false;
                }
                "raw" => {
                    self.humanize_profile = HumanizeProfile::Raw;
                    self.raw_touch_mode = true;
                }
                _ => {}
            }
        }
        if let Some(v) = prefs.get("raw_touch_mode")
            && let Ok(b) = v.trim().parse::<bool>()
        {
            self.raw_touch_mode = b;
        }
        if let Some(v) = prefs.get("touch_transport").or_else(|| prefs.get("transport")) {
            match v.trim().to_ascii_lowercase().as_str() {
                "auto" => self.touch_transport = TouchTransport::Auto,
                "scrcpy" | "scrcpy_touch" | "scrcpy_inject" => {
                    self.touch_transport = TouchTransport::ScrcpyTouch;
                }
                "uhid" | "uhid_touch" => self.touch_transport = TouchTransport::UhidTouch,
                "adb" => self.touch_transport = TouchTransport::Adb,
                _ => {}
            }
        }
        if let Some(v) = prefs.get("clipboard_restore") {
            match v.trim().to_ascii_lowercase().as_str() {
                "if_unchanged" => self.clipboard_restore = ClipboardRestorePolicy::IfUnchanged,
                "off" | "disabled" => self.clipboard_restore = ClipboardRestorePolicy::Off,
                _ => {}
            }
        }
        if let Some(v) = prefs.get("bottom_edge_enabled")
            && let Ok(enabled) = v.trim().parse::<bool>()
        {
            if enabled {
                if !self.bottom_edge.enabled {
                    self.bottom_edge = BottomEdgePolicy::hyperos_compat();
                }
            } else {
                self.bottom_edge = BottomEdgePolicy::disabled();
            }
        }
        if let Some(v) = prefs.get("scroll_duration_ms") {
            if let Ok(ms) = v.trim().parse::<u32>() {
                self.scroll_duration_ms = (ms > 0).then_some(ms);
            }
        }
        if let Some(v) = prefs.get("text_ack_timeout_ms")
            && let Ok(ms) = v.trim().parse::<u64>()
        {
            self.text_ack_timeout_ms = ms;
        }
        if let Some(v) = prefs.get("new_frame_budget_ms")
            && let Ok(ms) = v.trim().parse::<u64>()
        {
            self.new_frame_budget_ms = ms;
        }
        if let Some(v) = prefs.get("wake_unlock")
            && let Ok(b) = v.trim().parse::<bool>()
        {
            self.wake_unlock = b;
        }
        if let Some(v) = prefs.get("force_adb_fallback")
            && let Ok(b) = v.trim().parse::<bool>()
        {
            self.force_adb_fallback = b;
        }
        if let Some(v) = prefs.get("vision_mode") {
            match v.trim().to_ascii_lowercase().as_str() {
                "vision_only" | "strict_vision_only" => {
                    self.vision_policy.mode = VisionMode::VisionOnly;
                    self.vision_policy.allow_a11y_tree = false;
                }
                "hybrid" | "auto" | "auto_by_foreground" => {
                    self.vision_policy.mode = VisionMode::AutoByForeground;
                    self.vision_policy.allow_a11y_tree = true;
                }
                "standard" => {
                    self.vision_policy.mode = VisionMode::Standard;
                    self.vision_policy.allow_a11y_tree = true;
                }
                _ => {}
            }
        }
        if let Some(v) = prefs.get("tier_s_packages") {
            let pkgs: Vec<String> = v
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if !pkgs.is_empty() {
                self.vision_policy.tier_s_packages = pkgs;
            }
        }
    }

    /// Loads real user-configured Android anti-detect / vision / touch preferences from
    /// `config_path` (`[android]` / `[targets.android]` TOML tables) and any saved
    /// [`DeviceKind::AndroidPhone`] device metadata in `store`.
    #[must_use]
    pub fn load_from_config_and_store(
        config_path: &std::path::Path,
        store: &dyn crate::store::DeviceStore,
    ) -> Self {
        let mut cfg = Self::default();
        let mut prefs = BTreeMap::<String, String>::new();

        if let Ok(raw) = std::fs::read_to_string(config_path)
            && let Ok(doc) = raw.parse::<toml_edit::DocumentMut>()
        {
            let collect_table =
                |tbl: &toml_edit::Table, out: &mut BTreeMap<String, String>| {
                    for (k, item) in tbl.iter() {
                        let Some(v) = item.as_value() else {
                            continue;
                        };
                        let s = if let Some(s) = v.as_str() {
                            s.to_owned()
                        } else if let Some(n) = v.as_integer() {
                            n.to_string()
                        } else if let Some(b) = v.as_bool() {
                            b.to_string()
                        } else if let Some(arr) = v.as_array() {
                            arr.iter()
                                .filter_map(|x| x.as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        } else {
                            continue;
                        };
                        out.insert(k.to_owned(), s);
                    }
                };
            if let Some(tbl) = doc.get("android").and_then(toml_edit::Item::as_table) {
                collect_table(tbl, &mut prefs);
            }
            if let Some(tbl) = doc
                .get("targets")
                .and_then(|t| t.get("android"))
                .and_then(toml_edit::Item::as_table)
            {
                collect_table(tbl, &mut prefs);
            }
        }

        if let Ok(saved) = store.load_devices() {
            for rec in saved {
                if rec.kind == DeviceKind::AndroidPhone && !rec.metadata.is_empty() {
                    cfg.device_overrides
                        .insert(rec.key.clone(), rec.metadata.clone());
                    if let Some(serial) = rec.serial.as_deref().filter(|s| !s.trim().is_empty()) {
                        let canonical = format!("phone:{serial}");
                        if canonical != rec.key {
                            cfg.device_overrides
                                .entry(canonical)
                                .or_insert_with(|| rec.metadata.clone());
                        }
                    }
                }
            }
        }

        if !prefs.is_empty() {
            cfg.apply_preferences_map(&prefs);
        }
        cfg
    }

    /// Computes the effective configuration for one specific Android device by layering any
    /// per-device `[targets.devices.<id>.metadata]` override on top of global defaults without
    /// leaking into sibling devices.
    #[must_use]
    pub fn effective_config_for_device(&self, target_key: &str, serial: &str) -> Self {
        let mut effective = self.clone();
        let canonical = format!("phone:{serial}");
        let stripped = strip_prefix_ascii_ci(target_key, "phone:")
            .or_else(|| strip_prefix_ascii_ci(target_key, "android:"))
            .unwrap_or(target_key);
        let candidates = [serial, stripped, canonical.as_str(), target_key];
        for cand in candidates {
            if let Some(overrides) = self.device_overrides.get(cand) {
                effective.apply_preferences_map(overrides);
            }
        }
        effective
    }
    /// Effective [`HumanizeProfile`], honoring legacy `raw_touch_mode = true` as `Raw`.
    #[must_use]
    pub const fn effective_profile(&self) -> HumanizeProfile {
        if self.raw_touch_mode {
            HumanizeProfile::Raw
        } else {
            self.humanize_profile
        }
    }

    /// Effective [`TouchTransport`], honoring explicit `force_adb_fallback = true`.
    #[must_use]
    pub const fn effective_transport(&self) -> TouchTransport {
        if self.force_adb_fallback {
            TouchTransport::Adb
        } else {
            self.touch_transport
        }
    }

    /// Builds a complete [`HumanInputConfig`] from this adapter configuration.
    #[must_use]
    pub fn to_human_input_config(&self) -> HumanInputConfig {
        let mut h = HumanInputConfig::for_profile(self.effective_profile());
        h.transport = self.effective_transport();
        h.clipboard_restore = self.clipboard_restore;
        h
    }
}

/// Shared handle to a live, single-session Android phone binding owned by [`AndroidDeviceAdapter`].
#[derive(Clone)]
pub struct PhoneSessionHandle {
    pub canonical_target_key: String,
    pub transport_serial: String,
    pub display_size: Option<(u32, u32)>,
    pub scrcpy: Option<Arc<ScrcpyV4Session>>,
    pub input: Arc<AndroidInputRouter>,
    pub adb: AndroidAdbClient,
}

type CoalescedScreencapRx = tokio::sync::watch::Receiver<
    Option<Result<Arc<cua_devices_android::adb::AndroidScreenshot>, String>>,
>;

struct ActivePhoneSession {
    canonical_target_key: String,
    transport_serial: String,
    display_size: Option<(u32, u32)>,
    rotation_deg: Arc<AtomicU16>,
    geometry_rev: Arc<AtomicU32>,
    scrcpy: Option<Arc<ScrcpyV4Session>>,
    control_enabled: bool,
    preview_upgradeable: bool,
    negotiated_usable_caps: Vec<String>,
    negotiated_blocked_by: BTreeMap<String, String>,
    negotiated_transport: Option<String>,
    session_cancel: CancellationToken,
    input: Arc<AndroidInputRouter>,
    wireless_addr: Option<String>,
    last_pointer_px: Arc<SyncMutex<(i32, i32)>>,
    action_barrier_seq: Arc<AtomicU64>,
    action_barrier_at_ms: Arc<AtomicU64>,
    action_barrier_instant: Arc<SyncMutex<Option<Instant>>>,
    in_flight_screencap: Arc<SyncMutex<Option<CoalescedScreencapRx>>>,
    active_owner_epochs: Arc<SyncMutex<HashMap<String, u64>>>,
    last_batch_owner: Arc<SyncMutex<Option<String>>>,
    last_tree_skipped: Arc<AtomicBool>,
    risk_wall_reason: Arc<SyncMutex<Option<String>>>,
}

/// Thin Android phone device adapter backed directly by `cua-devices-android`.
pub struct AndroidDeviceAdapter {
    adb: Arc<AsyncMutex<Option<AndroidAdbClient>>>,
    discovery_opts: AdbDiscoveryOptions,
    scrcpy_asset_opts: ScrcpyAssetDiscoveryOptions,
    scrcpy_launch_cfg: ScrcpyLaunchConfig,
    vision_guard: Arc<VisionGuard>,
    config: Arc<SyncRwLock<AndroidAdapterConfig>>,
    sessions: Arc<SyncMutex<HashMap<String, ActivePhoneSession>>>,
    pinned_auto_target: Arc<SyncMutex<Option<String>>>,
    upgrading_targets: Arc<SyncMutex<HashSet<String>>>,
    session_swap_notify: Arc<Notify>,
    scrcpy_loopback_addrs: Arc<SyncMutex<std::collections::VecDeque<std::net::SocketAddr>>>,
    obs_seq: AtomicU64,
    source_frame_seq: AtomicU64,
    last_screencap_hash: Arc<SyncMutex<HashMap<String, (u64, u64)>>>,
    latched_risk_walls: Arc<SyncMutex<HashMap<String, String>>>,
}

impl Default for AndroidDeviceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AndroidDeviceAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(AndroidAdapterConfig::default())
    }

    #[must_use]
    pub fn with_config(config: AndroidAdapterConfig) -> Self {
        let vision_policy = config.vision_policy.clone();
        Self {
            adb: Arc::new(AsyncMutex::new(None)),
            discovery_opts: AdbDiscoveryOptions::default(),
            scrcpy_asset_opts: ScrcpyAssetDiscoveryOptions::default(),
            scrcpy_launch_cfg: ScrcpyLaunchConfig::active_control(),
            vision_guard: Arc::new(VisionGuard::new(vision_policy)),
            config: Arc::new(SyncRwLock::new(config)),
            sessions: Arc::new(SyncMutex::new(HashMap::new())),
            pinned_auto_target: Arc::new(SyncMutex::new(None)),
            upgrading_targets: Arc::new(SyncMutex::new(HashSet::new())),
            session_swap_notify: Arc::new(Notify::new()),
            scrcpy_loopback_addrs: Arc::new(SyncMutex::new(std::collections::VecDeque::new())),
            obs_seq: AtomicU64::new(0),
            source_frame_seq: AtomicU64::new(0),
            last_screencap_hash: Arc::new(SyncMutex::new(HashMap::new())),
            latched_risk_walls: Arc::new(SyncMutex::new(HashMap::new())),
        }
    }

    /// Construct an adapter backed by an explicit [`AndroidAdbClient`] (e.g. mock ADB
    /// executor in deterministic unit/contract tests).
    #[must_use]
    pub fn with_adb_client(client: AndroidAdbClient) -> Self {
        Self {
            adb: Arc::new(AsyncMutex::new(Some(client))),
            ..Self::new()
        }
    }

    /// Construct an adapter backed by an explicit [`AndroidAdbClient`] and [`AndroidAdapterConfig`].
    #[must_use]
    pub fn with_adb_client_and_config(
        client: AndroidAdbClient,
        config: AndroidAdapterConfig,
    ) -> Self {
        Self {
            adb: Arc::new(AsyncMutex::new(Some(client))),
            ..Self::with_config(config)
        }
    }

    /// Overrides the [`ScrcpyAssetDiscoveryOptions`] used when resolving `scrcpy-server`.
    #[must_use]
    pub fn with_scrcpy_asset_options(mut self, opts: ScrcpyAssetDiscoveryOptions) -> Self {
        self.scrcpy_asset_opts = opts;
        self
    }

    /// Returns a snapshot of the active [`AndroidAdapterConfig`].
    #[must_use]
    pub fn config(&self) -> AndroidAdapterConfig {
        self.config.read().clone()
    }

    /// Hot-updates [`AndroidAdapterConfig`], immediately propagating new L1–L4 policies to
    /// [`VisionGuard`] and every active [`AndroidInputRouter`] session (per-device isolated)
    /// without restarting scrcpy.
    pub fn update_config(&self, new_config: AndroidAdapterConfig) {
        let vision_policy = new_config.vision_policy.clone();
        let snapshot = new_config.clone();
        *self.config.write() = new_config;
        self.vision_guard.set_policy(vision_policy);

        let targets: Vec<(String, String, Arc<AndroidInputRouter>)> = self
            .sessions
            .lock()
            .values()
            .map(|s| {
                (
                    s.canonical_target_key.clone(),
                    s.transport_serial.clone(),
                    Arc::clone(&s.input),
                )
            })
            .collect();
        for (canon, serial, router) in targets {
            let dev_cfg = snapshot.effective_config_for_device(&canon, &serial);
            router.set_human_config(dev_cfg.to_human_input_config());
            router.set_bottom_edge_policy(dev_cfg.bottom_edge);
        }
    }

    /// Propagates receiver-verified [`UhidTouchCapability`] evidence to a target session's
    /// active [`AndroidInputRouter`] (or all active sessions if `target_key` is `None`).
    pub fn set_uhid_capability(
        &self,
        target_key: Option<&str>,
        capability: Option<UhidTouchCapability>,
    ) {
        let routers: Vec<Arc<AndroidInputRouter>> = {
            let sessions = self.sessions.lock();
            match target_key {
                Some(key) => Self::lookup_session(&sessions, key)
                    .map(|s| vec![Arc::clone(&s.input)])
                    .unwrap_or_default(),
                None => sessions.values().map(|s| Arc::clone(&s.input)).collect(),
            }
        };
        for router in routers {
            router.set_uhid_capability(capability.clone());
        }
    }

    /// Enqueue a loopback scrcpy dual-socket TCP endpoint for deterministic production
    /// connect/upgrade contract tests (never used when empty in production).
    #[doc(hidden)]
    pub fn enqueue_scrcpy_loopback_addr_for_test(&self, addr: std::net::SocketAddr) {
        self.scrcpy_loopback_addrs.lock().push_back(addr);
    }

    /// Attach a pre-constructed [`ScrcpyV4Session`] onto a target session (useful in
    /// deterministic scrcpy H.264 stream and decoded-RGBA tests without a physical phone).
    pub fn attach_scrcpy_session_for_test(
        &self,
        target_key: &str,
        transport_serial: impl Into<String>,
        adb: AndroidAdbClient,
        scrcpy: Arc<ScrcpyV4Session>,
    ) {
        self.attach_scrcpy_session_with_cancel_for_test(
            target_key,
            transport_serial,
            adb,
            scrcpy,
            CancellationToken::new(),
        );
    }

    /// Attach a pre-constructed [`ScrcpyV4Session`] sharing the exact parent `session_cancel`
    /// token with the session's TCP writer/reader tasks (matching production wiring).
    #[doc(hidden)]
    pub fn attach_scrcpy_session_with_cancel_for_test(
        &self,
        target_key: &str,
        transport_serial: impl Into<String>,
        adb: AndroidAdbClient,
        scrcpy: Arc<ScrcpyV4Session>,
        session_cancel: CancellationToken,
    ) {
        let serial = transport_serial.into();
        let canonical_target_key = format!("phone:{serial}");
        let cfg = self
            .config()
            .effective_config_for_device(&canonical_target_key, &serial);
        let ctrl = scrcpy.control().cloned();
        let control_enabled = ctrl.is_some();
        let input = Arc::new(
            AndroidInputRouter::new(serial.clone(), adb, ctrl)
                .with_device_key(canonical_target_key.clone())
                .with_server_sha256(scrcpy.info().server_sha256.clone())
                .with_human_config(cfg.to_human_input_config())
                .with_bottom_edge_policy(cfg.bottom_edge)
                .with_session_epoch(scrcpy.session_epoch()),
        );
        let vg = scrcpy.video_geometry();
        let display_size = (vg.width > 0 && vg.height > 0).then_some((vg.width, vg.height));
        let preview_upgradeable = !control_enabled;
        let latched_rw = self
            .latched_risk_walls
            .lock()
            .get(&canonical_target_key)
            .cloned();
        let negotiated_transport = Some(if control_enabled {
            "usb+scrcpy-v4".to_owned()
        } else {
            "usb+scrcpy-v4-preview".to_owned()
        });
        self.sessions.lock().insert(
            target_key.to_owned(),
            ActivePhoneSession {
                canonical_target_key,
                transport_serial: serial,
                display_size,
                rotation_deg: Arc::new(AtomicU16::new(0)),
                geometry_rev: Arc::new(AtomicU32::new(
                    vg.geometry_rev.max(1).min(u64::from(u32::MAX)) as u32,
                )),
                scrcpy: Some(scrcpy),
                control_enabled,
                preview_upgradeable,
                negotiated_usable_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "shell".to_owned(),
                    "stream".to_owned(),
                ],
                negotiated_blocked_by: BTreeMap::new(),
                negotiated_transport,
                session_cancel,
                input,
                wireless_addr: None,
                last_pointer_px: Arc::new(SyncMutex::new((0, 0))),
                action_barrier_seq: Arc::new(AtomicU64::new(0)),
                action_barrier_at_ms: Arc::new(AtomicU64::new(0)),
                action_barrier_instant: Arc::new(SyncMutex::new(None)),
                in_flight_screencap: Arc::new(SyncMutex::new(None)),
                active_owner_epochs: Arc::new(SyncMutex::new(HashMap::new())),
                last_batch_owner: Arc::new(SyncMutex::new(None)),
                last_tree_skipped: Arc::new(AtomicBool::new(false)),
                risk_wall_reason: Arc::new(SyncMutex::new(latched_rw)),
            },
        );
    }

    fn canonicalize_risk_key(target_key: &str) -> String {
        if let Some(rest) = strip_prefix_ascii_ci(target_key, "phone:") {
            format!("phone:{rest}")
        } else if let Some(rest) = strip_prefix_ascii_ci(target_key, "android:") {
            format!("phone:{rest}")
        } else {
            format!("phone:{target_key}")
        }
    }

    fn detect_risk_wall_from_foreground(fg: &ForegroundState) -> Option<RiskWallKind> {
        let ForegroundState::Settled { package, activity } = fg else {
            return None;
        };
        let combined = format!(
            "{} {}",
            package.to_ascii_lowercase(),
            activity.as_deref().unwrap_or_default().to_ascii_lowercase()
        );
        if combined.contains("baxia") || combined.contains("punish") {
            return Some(RiskWallKind::BaxiaOrPunish);
        }
        if combined.contains("captcha")
            || combined.contains("sliderverify")
            || combined.contains("geetest")
        {
            return Some(RiskWallKind::SliderCaptcha);
        }
        if combined.contains("forcedlogin")
            || combined.contains("loginwall")
            || combined.contains("authwall")
        {
            return Some(RiskWallKind::ForcedLoginWall);
        }
        if combined.contains("riskcontrol")
            || combined.contains("abnormal")
            || combined.contains("antispam")
            || combined.contains("securitycheck")
        {
            return Some(RiskWallKind::AbnormalEnvironment);
        }
        None
    }

    /// Reports a confirmed visual/foreground risk wall (CAPTCHA, verification, payment prompt)
    /// to [`VisionGuard::handle_risk_wall_for`], immediately pausing automated actions on
    /// `target_key` for human handoff with `cooldown_secs = 0`.
    pub fn report_risk_wall(
        &self,
        target_key: &str,
        package: Option<&str>,
        kind: RiskWallKind,
        attempts_so_far: u32,
    ) -> RiskWallDecision {
        let fg = match package.map(str::trim).filter(|s| !s.is_empty()) {
            Some(pkg) => ForegroundState::settled(pkg.to_owned()),
            None => ForegroundState::Unknown,
        };
        let decision = self
            .vision_guard
            .handle_risk_wall_for(&fg, kind, attempts_so_far);
        if decision.require_human_handoff {
            let mut canon_key = Self::canonicalize_risk_key(target_key);
            {
                let sessions = self.sessions.lock();
                if let Some(sess) = Self::lookup_session(&sessions, target_key) {
                    canon_key = sess.canonical_target_key.clone();
                    if let Some(ctrl) = sess.input.scrcpy_control() {
                        ctrl.revoke_write_epoch();
                    }
                    *sess.risk_wall_reason.lock() = Some(decision.reason.clone());
                }
            }
            self.latched_risk_walls
                .lock()
                .insert(canon_key, decision.reason.clone());
        }
        decision
    }

    /// Clears a latched risk-wall handoff notice after the user resolves it (0 cooldown).
    pub fn clear_risk_wall(&self, target_key: &str) {
        let mut canon_key = Self::canonicalize_risk_key(target_key);
        {
            let sessions = self.sessions.lock();
            if let Some(sess) = Self::lookup_session(&sessions, target_key) {
                canon_key = sess.canonical_target_key.clone();
                *sess.risk_wall_reason.lock() = None;
            }
        }
        self.latched_risk_walls.lock().remove(&canon_key);
    }

    /// Returns whether the most recent `observe(..., include_accessibility=true)` skipped
    /// accessibility tree extraction under pure-vision policy while still returning the screenshot.
    #[must_use]
    pub fn last_observe_tree_skipped(&self, target_key: &str) -> bool {
        let sessions = self.sessions.lock();
        Self::lookup_session(&sessions, target_key)
            .is_some_and(|s| s.last_tree_skipped.load(Ordering::Acquire))
    }

    /// Returns whether `target_key` currently has an active scrcpy control channel attached
    /// (false for cold `video_only_preview` or ADB-only sessions).
    #[must_use]
    pub fn has_control_session(&self, target_key: &str) -> bool {
        let sessions = self.sessions.lock();
        Self::lookup_session(&sessions, target_key).is_some_and(|s| s.control_enabled)
    }

    #[must_use]
    pub fn vision_guard(&self) -> Arc<VisionGuard> {
        Arc::clone(&self.vision_guard)
    }

    /// Returns the live [`ScrcpyV4Session`] for `target_key` (or matching alias/serial) if open.
    #[must_use]
    pub fn active_scrcpy_session(&self, target_key: &str) -> Option<Arc<ScrcpyV4Session>> {
        let sessions = self.sessions.lock();
        Self::lookup_session(&sessions, target_key)
            .and_then(|s| s.scrcpy.clone())
            .filter(|s| !s.is_closed())
    }

    /// Returns the live [`AndroidInputRouter`] for `target_key` (or matching alias/serial) if present.
    #[must_use]
    pub fn active_input_router(&self, target_key: &str) -> Option<Arc<AndroidInputRouter>> {
        let sessions = self.sessions.lock();
        Self::lookup_session(&sessions, target_key).map(|s| Arc::clone(&s.input))
    }

    /// Returns the underlying [`AndroidAdbClient`] (discovering it on first call).
    pub async fn adb_client(&self) -> Result<AndroidAdbClient, DeviceError> {
        self.resolve_adb()
            .await
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: "adb executable not found on this host".to_owned(),
            })
    }

    /// Discovers canonical Android devices via the shared [`AndroidAdbClient`].
    pub async fn discover_canonical_phones(
        &self,
        cancel: CancellationToken,
    ) -> Result<Vec<CanonicalAndroidDevice>, DeviceError> {
        let adb = self.adb_client().await?;
        adb.discover_canonical_devices(cancel)
            .await
            .map_err(Self::map_android_error)
    }

    /// Queries live power / awake / keyguard state for `target_key`.
    pub async fn query_screen_state(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> Result<AndroidScreenState, DeviceError> {
        let adb = self.adb_client().await?;
        let (_, serial, _) = self
            .resolve_verified_transport_serial(&adb, target_key, cancel.clone())
            .await?;
        adb.screen_state(&serial, cancel)
            .await
            .map_err(Self::map_android_error)
    }

    /// Ensures a single live Android phone session exists for `target_hint` (or `phone:auto` when
    /// omitted), reusing an already-healthy live session rather than spawning a second scrcpy
    /// process on the same device.
    ///
    /// For `phone:auto` / `auto`, ALWAYS verifies live online discovery first so two online
    /// phones fail honestly with `AmbiguousTarget` rather than silently binding a single cached
    /// session.
    pub async fn ensure_phone_session(
        &self,
        target_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<PhoneSessionHandle, DeviceError> {
        let adb = self.adb_client().await?;
        let hint = target_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("phone:auto");
        let is_auto = hint.eq_ignore_ascii_case("auto") || hint.eq_ignore_ascii_case("phone:auto");

        // Fast reuse ONLY for explicit non-`auto` target keys.
        if !is_auto
            && let Some(handle) = self.try_reuse_live_session(hint, &adb)
        {
            return Ok(handle);
        }

        let (canonical_key, _serial, _dims) = self
            .resolve_target_with_auto_pin(&adb, hint, None, cancel.clone())
            .await?;

        if let Some(handle) = self.try_reuse_live_session(&canonical_key, &adb) {
            return Ok(handle);
        }

        self.connect_session_inner(
            &canonical_key,
            AdapterConnectContext::default(),
            false,
            cancel,
        )
        .await?;

        self.try_reuse_live_session(&canonical_key, &adb)
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: format!(
                    "Android session for '{canonical_key}' vanished immediately after connect"
                ),
            })
    }

    fn try_reuse_live_session(
        &self,
        hint: &str,
        adb: &AndroidAdbClient,
    ) -> Option<PhoneSessionHandle> {
        let is_auto = hint.eq_ignore_ascii_case("auto") || hint.eq_ignore_ascii_case("phone:auto");
        if is_auto {
            // Never short-circuit `auto` from cache alone — live discovery must confirm
            // there is no two-phone ambiguity.
            return None;
        }
        let sessions = self.sessions.lock();
        let sess = Self::lookup_session(&sessions, hint)?;

        if let Some(ref scrcpy) = sess.scrcpy
            && scrcpy.is_closed()
        {
            return None;
        }
        Some(PhoneSessionHandle {
            canonical_target_key: sess.canonical_target_key.clone(),
            transport_serial: sess.transport_serial.clone(),
            display_size: sess.display_size,
            scrcpy: sess.scrcpy.clone(),
            input: Arc::clone(&sess.input),
            adb: adb.clone(),
        })
    }

    fn lookup_session<'a>(
        sessions: &'a HashMap<String, ActivePhoneSession>,
        target_key: &str,
    ) -> Option<&'a ActivePhoneSession> {
        if let Some(s) = sessions.get(target_key) {
            return Some(s);
        }
        let stripped = strip_prefix_ascii_ci(target_key, "phone:")
            .or_else(|| strip_prefix_ascii_ci(target_key, "android:"))
            .unwrap_or(target_key);
        sessions.values().find(|s| {
            s.canonical_target_key == target_key
                || s.transport_serial == target_key
                || s.transport_serial == stripped
                || strip_prefix_ascii_ci(&s.canonical_target_key, "phone:") == Some(stripped)
        })
    }

    fn remove_matching_sessions(
        sessions: &mut HashMap<String, ActivePhoneSession>,
        key: &str,
        canonical_key: &str,
        transport_serial: &str,
    ) -> Vec<ActivePhoneSession> {
        let matching_keys: Vec<String> = sessions
            .iter()
            .filter(|(k, s)| {
                k.as_str() == key
                    || k.as_str() == canonical_key
                    || s.canonical_target_key == canonical_key
                    || s.transport_serial == transport_serial
            })
            .map(|(k, _)| k.clone())
            .collect();
        let mut removed = Vec::with_capacity(matching_keys.len());
        for mk in matching_keys {
            if let Some(s) = sessions.remove(&mk) {
                removed.push(s);
            }
        }
        removed
    }

    async fn resolve_adb(&self) -> Option<AndroidAdbClient> {
        let mut guard = self.adb.lock().await;
        if let Some(ref client) = *guard {
            return Some(client.clone());
        }
        if let Some((client, _)) = AndroidAdbClient::discover(&self.discovery_opts) {
            *guard = Some(client.clone());
            return Some(client);
        }
        None
    }

    fn map_android_error(err: AndroidError) -> DeviceError {
        match err {
            AndroidError::Cancelled { operation } => DeviceError::Cancelled {
                reason: operation,
            },
            AndroidError::InvalidArguments(msg) => DeviceError::InvalidRequest { message: msg },
            AndroidError::AmbiguousTarget { candidates, .. } => DeviceError::InvalidRequest {
                message: format!(
                    "ambiguous Android target; specify one of: {}",
                    candidates.join(", ")
                ),
            },
            AndroidError::Offline { target_id, reason } => DeviceError::TargetNotFound {
                target: format!("{target_id} ({reason})"),
            },
            AndroidError::DeviceBusy { target_id, reason } => DeviceError::AdapterFailure {
                message: format!("device_busy:{target_id}: {reason}"),
            },
            AndroidError::TierSBlocked {
                reason,
                foreground_package,
            } => DeviceError::UnsupportedCapability {
                capability: format!(
                    "accessibility_blocked_tier_s:{}:{reason}",
                    foreground_package.as_deref().unwrap_or("unknown")
                ),
            },
            other => DeviceError::AdapterFailure {
                message: other.to_string(),
            },
        }
    }

    /// Resolve the verified online ADB transport serial strictly via donor
    /// `AndroidAdbClient::discover_canonical_devices` + `resolve_phone_target` (S03).
    ///
    /// Never passes literal `"auto"` to ADB and never falls back to an unverified raw
    /// string when the device is offline or ambiguous.
    async fn resolve_verified_transport_serial(
        &self,
        adb: &AndroidAdbClient,
        canonical_key: &str,
        cancel: CancellationToken,
    ) -> Result<(String, String, Option<(u32, u32)>), DeviceError> {
        if let Some((resolved_key, serial, dims)) = {
            let sessions = self.sessions.lock();
            Self::lookup_session(&sessions, canonical_key).map(|s| {
                (
                    s.canonical_target_key.clone(),
                    s.transport_serial.clone(),
                    s.display_size,
                )
            })
        } {
            return Ok((resolved_key, serial, dims));
        }
        let devices = adb
            .discover_canonical_devices(cancel)
            .await
            .map_err(Self::map_android_error)?;
        let dev = resolve_phone_target(canonical_key, &devices, None, None)
            .map_err(Self::map_android_error)?;
        let serial = dev
            .preferred_online_serial()
            .ok_or_else(|| DeviceError::TargetNotFound {
                target: dev.target_key.clone(),
            })?
            .to_owned();
        Ok((dev.target_key.clone(), serial, dev.display_size))
    }

    /// Map a logical key name to an Android `(KEYCODE_*, numeric_keycode)` pair.
    ///
    /// Accepts explicit `KEYCODE_*` tokens, standard aliases, and single ASCII alphanumeric
    /// characters; rejects unknown keys honestly instead of sending `KEYCODE_UNKNOWN` (F08).
    /// Distinguishes `Backspace` (`KEYCODE_DEL = 67`) from `Delete` (`KEYCODE_FORWARD_DEL = 112`).
    fn key_name_to_android_keycode(key: &str) -> Result<(String, Option<i32>), String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Err("empty Android key name".to_owned());
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("KEYCODE_")
            && upper.len() > "KEYCODE_".len()
            && upper
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            let code = Self::keycode_name_to_numeric(&upper);
            return Ok((upper, code));
        }
        let mapped: Option<(&'static str, i32)> = match trimmed.to_ascii_lowercase().as_str() {
            "home" => Some(("KEYCODE_HOME", 3)),
            "back" | "escape" | "esc" => Some(("KEYCODE_BACK", 4)),
            "enter" | "return" => Some(("KEYCODE_ENTER", 66)),
            "backspace" | "del" => Some(("KEYCODE_DEL", 67)),
            "delete" | "forward_del" => Some(("KEYCODE_FORWARD_DEL", 112)),
            "tab" => Some(("KEYCODE_TAB", 61)),
            "space" => Some(("KEYCODE_SPACE", 62)),
            "up" | "arrowup" => Some(("KEYCODE_DPAD_UP", 19)),
            "down" | "arrowdown" => Some(("KEYCODE_DPAD_DOWN", 20)),
            "left" | "arrowleft" => Some(("KEYCODE_DPAD_LEFT", 21)),
            "right" | "arrowright" => Some(("KEYCODE_DPAD_RIGHT", 22)),
            "volumeup" | "vol_up" => Some(("KEYCODE_VOLUME_UP", 24)),
            "volumedown" | "vol_down" => Some(("KEYCODE_VOLUME_DOWN", 25)),
            "power" => Some(("KEYCODE_POWER", 26)),
            "recents" | "appswitch" => Some(("KEYCODE_APP_SWITCH", 187)),
            "menu" => Some(("KEYCODE_MENU", 82)),
            "search" => Some(("KEYCODE_SEARCH", 84)),
            "pageup" => Some(("KEYCODE_PAGE_UP", 92)),
            "pagedown" => Some(("KEYCODE_PAGE_DOWN", 93)),
            _ => None,
        };
        if let Some((kc, num)) = mapped {
            return Ok((kc.to_owned(), Some(num)));
        }
        if trimmed.len() == 1 {
            let ch = trimmed.as_bytes()[0];
            if ch.is_ascii_alphabetic() {
                let up = ch.to_ascii_uppercase();
                let num = 29 + i32::from(up - b'A');
                return Ok((format!("KEYCODE_{}", up as char), Some(num)));
            }
            if ch.is_ascii_digit() {
                let num = 7 + i32::from(ch - b'0');
                return Ok((format!("KEYCODE_{}", ch as char), Some(num)));
            }
        }
        Err(format!("unsupported Android key '{trimmed}'"))
    }

    fn keycode_name_to_numeric(upper: &str) -> Option<i32> {
        match upper {
            "KEYCODE_HOME" => Some(3),
            "KEYCODE_BACK" => Some(4),
            "KEYCODE_DPAD_UP" => Some(19),
            "KEYCODE_DPAD_DOWN" => Some(20),
            "KEYCODE_DPAD_LEFT" => Some(21),
            "KEYCODE_DPAD_RIGHT" => Some(22),
            "KEYCODE_VOLUME_UP" => Some(24),
            "KEYCODE_VOLUME_DOWN" => Some(25),
            "KEYCODE_POWER" => Some(26),
            "KEYCODE_TAB" => Some(61),
            "KEYCODE_SPACE" => Some(62),
            "KEYCODE_ENTER" => Some(66),
            "KEYCODE_DEL" => Some(67),
            "KEYCODE_MENU" => Some(82),
            "KEYCODE_SEARCH" => Some(84),
            "KEYCODE_PAGE_UP" => Some(92),
            "KEYCODE_PAGE_DOWN" => Some(93),
            "KEYCODE_FORWARD_DEL" => Some(112),
            "KEYCODE_APP_SWITCH" => Some(187),
            "KEYCODE_WAKEUP" => Some(224),
            "KEYCODE_SLEEP" => Some(223),
            _ => {
                let rest = upper.strip_prefix("KEYCODE_")?;
                if rest.len() == 1 {
                    let b = rest.as_bytes()[0];
                    if b.is_ascii_uppercase() {
                        return Some(29 + i32::from(b - b'A'));
                    }
                    if b.is_ascii_digit() {
                        return Some(7 + i32::from(b - b'0'));
                    }
                }
                None
            }
        }
    }

    /// Sends one Android key via scrcpy `INJECT_KEYCODE` when a live writable control channel is
    /// available and the key has a known Android numeric keycode, falling back to ADB otherwise.
    async fn dispatch_keycode(
        input: &AndroidInputRouter,
        adb: &AndroidAdbClient,
        serial: &str,
        kc_name: &str,
        kc_num: Option<i32>,
        cancel: CancellationToken,
    ) -> Result<(), AndroidError> {
        if let (Some(ctrl), Some(code)) = (input.scrcpy_control(), kc_num)
            && !ctrl.is_closed()
            && !ctrl.is_inject_events_blocked()
            && ctrl.send_keycode(KeyAction::Down, code, 0, 0).is_ok()
        {
            ctrl.send_keycode(KeyAction::Up, code, 0, 0)?;
            return Ok(());
        }
        adb.input_keyevent(serial, kc_name, cancel).await
    }

    fn scale_roi_to_video(roi: Rect, src_w: u32, src_h: u32, vid_w: u32, vid_h: u32) -> Rect {
        if src_w == 0 || src_h == 0 || (src_w == vid_w && src_h == vid_h) {
            return roi;
        }
        let sx = f64::from(vid_w) / f64::from(src_w);
        let sy = f64::from(vid_h) / f64::from(src_h);
        Rect {
            x: (f64::from(roi.x) * sx).round() as i32,
            y: (f64::from(roi.y) * sy).round() as i32,
            width: ((f64::from(roi.width) * sx).round() as u32).max(1),
            height: ((f64::from(roi.height) * sy).round() as u32).max(1),
        }
    }

    fn is_auto_key(target_key: &str) -> bool {
        let trimmed = target_key.trim();
        trimmed.eq_ignore_ascii_case("auto") || trimmed.eq_ignore_ascii_case("phone:auto")
    }

    async fn shutdown_session(sess: ActivePhoneSession) {
        // A07: Flush touch UP (13) and UHID_DESTROY (14) BEFORE cancelling the outer session
        // token so the scrcpy control TCP writer stays alive until teardown packets hit the wire.
        if let Some(scrcpy) = sess.scrcpy {
            scrcpy.shutdown().await;
        } else {
            let _ = sess.input.release_all().await;
        }
        sess.session_cancel.cancel();
    }

    async fn resolve_target_with_auto_pin(
        &self,
        adb: &AndroidAdbClient,
        requested_key: &str,
        fence: Option<&WriteFence>,
        cancel: CancellationToken,
    ) -> Result<(String, String, Option<(u32, u32)>), DeviceError> {
        if !Self::is_auto_key(requested_key) {
            return self
                .resolve_verified_transport_serial(adb, requested_key, cancel)
                .await;
        }
        let fence_pinned = fence.and_then(|f| {
            f.domains.iter().find_map(|d| match d {
                PhysicalDomainKey::Phone(serial)
                    if !serial.trim().is_empty() && !serial.eq_ignore_ascii_case("auto") =>
                {
                    Some(format!("phone:{serial}"))
                }
                _ => None,
            })
        });
        let adapter_pinned = self.pinned_auto_target.lock().clone();
        // Always run live discovery first so 2+ online phones reject `phone:auto` as ambiguous.
        let (resolved_key, serial, dims) = self
            .resolve_verified_transport_serial(adb, requested_key, cancel)
            .await?;
        let expected = fence_pinned.or(adapter_pinned);
        if let Some(pinned) = expected {
            if pinned != resolved_key {
                return Err(DeviceError::TargetNotFound {
                    target: format!(
                        "{pinned} (bound phone:auto target is offline; refusing silent drift to {resolved_key})"
                    ),
                });
            }
        } else {
            *self.pinned_auto_target.lock() = Some(resolved_key.clone());
        }
        Ok((resolved_key, serial, dims))
    }

    /// Updates cached `rotation_deg` for `target_key`; when rotation changes (specifically catching
    /// same-dimensions `0° ↔ 180°` flips), invalidates `scrcpy.invalidate_geometry_rev()` and
    /// increments the session's `geometry_rev` so downstream geometry-fenced observers see a
    /// bumped `geometry_rev` even on ADB-only sessions.
    pub fn notify_display_rotation(&self, target_key: &str, new_rotation_deg: u16) -> Option<u64> {
        let normalized = match new_rotation_deg % 360 {
            90 => 90,
            180 => 180,
            270 => 270,
            _ => 0,
        };
        let sessions = self.sessions.lock();
        let sess = Self::lookup_session(&sessions, target_key)?;
        let prev = sess.rotation_deg.swap(normalized, Ordering::AcqRel);
        if prev != normalized {
            let local_rev = sess.geometry_rev.fetch_add(1, Ordering::AcqRel) + 1;
            let scrcpy_rev = sess
                .scrcpy
                .as_ref()
                .map(|scrcpy| scrcpy.invalidate_geometry_rev())
                .unwrap_or(0);
            return Some(u64::from(local_rev).max(scrcpy_rev));
        }
        let local_rev = u64::from(sess.geometry_rev.load(Ordering::Acquire));
        let scrcpy_rev = sess
            .scrcpy
            .as_ref()
            .map(|s| s.video_geometry().geometry_rev)
            .unwrap_or(0);
        Some(local_rev.max(scrcpy_rev).max(1))
    }

    async fn connect_session_inner(
        &self,
        key: &str,
        ctx: AdapterConnectContext,
        want_control: bool,
        cancel: CancellationToken,
    ) -> Result<AdapterConnectOutput, DeviceError> {
        if cancel.is_cancelled() {
            return Err(DeviceError::Cancelled {
                reason: "android connect cancelled".to_owned(),
            });
        }
        let adb = self
            .resolve_adb()
            .await
            .ok_or_else(|| DeviceError::AdapterFailure {
                message: "adb executable not found on this host".to_owned(),
            })?;

        let (
            canonical_target_key,
            transport_serial,
            wireless_addr,
            transport_label,
            discovered_dims,
        ) = if let Some(addr) = ctx.address.as_deref().filter(|s| !s.trim().is_empty()) {
            let receipt = adb
                .connect_wireless(addr, cancel.clone())
                .await
                .map_err(Self::map_android_error)?;
            // Resolve hardware canonical identity when available so USB and verified wireless
            // endpoints share ONE canonical target key and ONE `DeviceSessionLock` key.
            let mut canon = format!("phone:{}", receipt.address);
            let mut dims = None;
            if let Ok(devices) = adb.discover_canonical_devices(cancel.clone()).await
                && let Some(dev) = devices.into_iter().find(|d| {
                    d.endpoints
                        .iter()
                        .any(|e| e.adb_serial == receipt.address && e.state.is_online())
                })
            {
                canon = dev.target_key;
                dims = dev.display_size;
            }
            (
                canon,
                receipt.address.clone(),
                Some(receipt.address),
                "wireless",
                dims,
            )
        } else {
            let (resolved_key, serial, dims) = self
                .resolve_target_with_auto_pin(&adb, key, None, cancel.clone())
                .await?;
            let wireless = (serial.contains(':') || serial.contains("_adb-tls-connect._tcp"))
                .then(|| serial.clone());
            if wireless.is_none() {
                adb.attach_usb_session(&serial);
            }
            let tlabel = if wireless.is_some() {
                "wireless"
            } else {
                "usb"
            };
            (resolved_key, serial, wireless, tlabel, dims)
        };

        if cancel.is_cancelled() {
            if wireless_addr.is_none() {
                let _ = adb.detach_usb_session(&transport_serial);
            }
            return Err(DeviceError::Cancelled {
                reason: "android connect cancelled".to_owned(),
            });
        }

        // Cleanly close any existing session owned by THIS adapter for the same device BEFORE
        // spawning the new scrcpy server so our own `DeviceSessionLock` releases cleanly.
        let old_sessions = {
            let mut sessions = self.sessions.lock();
            Self::remove_matching_sessions(
                &mut sessions,
                key,
                &canonical_target_key,
                &transport_serial,
            )
        };
        for old in old_sessions {
            Self::shutdown_session(old).await;
        }

        let cfg = self
            .config()
            .effective_config_for_device(&canonical_target_key, &transport_serial);
        let display_res = adb
            .query_display_size(&transport_serial, cancel.clone())
            .await;
        let rotation_deg = adb
            .query_display_rotation(&transport_serial, cancel.clone())
            .await
            .ok()
            .flatten()
            .unwrap_or(0);
        let android_build = adb
            .query_android_build(&transport_serial, cancel.clone())
            .await
            .unwrap_or_default();

        // Build launch config: cold preview reads use `video_only_preview()`, while first write
        // upgrades once to `active_control()`.
        let mut launch_cfg = if want_control {
            ScrcpyLaunchConfig::active_control()
        } else {
            ScrcpyLaunchConfig::video_only_preview()
        };
        launch_cfg.max_size = self.scrcpy_launch_cfg.max_size;
        launch_cfg.max_fps = self.scrcpy_launch_cfg.max_fps;
        launch_cfg.video_bit_rate = self.scrcpy_launch_cfg.video_bit_rate;
        launch_cfg.control = want_control && self.scrcpy_launch_cfg.control;
        launch_cfg.codec_options = self.scrcpy_launch_cfg.codec_options.clone();

        let session_cancel = CancellationToken::new();
        let mut scrcpy_blocked_reason: Option<String> = None;

        let loopback_override = self.scrcpy_loopback_addrs.lock().pop_front();
        let scrcpy = if let Some(addr) = loopback_override {
            let start_fut = ScrcpyV4Session::connect_dual_socket_tcp(
                &transport_serial,
                addr,
                launch_cfg,
                Duration::from_secs(3),
                session_cancel.clone(),
            );
            let start_res = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    session_cancel.cancel();
                    Err(AndroidError::Cancelled {
                        operation: "android_scrcpy_connect".to_owned(),
                    })
                }
                res = start_fut => res,
            };
            match start_res {
                Ok(session) => Some(Arc::new(session)),
                Err(err @ AndroidError::Cancelled { .. }) => {
                    session_cancel.cancel();
                    if wireless_addr.is_none() {
                        let _ = adb.detach_usb_session(&transport_serial);
                    }
                    return Err(Self::map_android_error(err));
                }
                Err(err) => {
                    scrcpy_blocked_reason = Some(format!("scrcpy_unavailable: {err}"));
                    None
                }
            }
        } else {
            match resolve_scrcpy_v4_asset(&self.scrcpy_asset_opts) {
                Ok(asset) => {
                    // Race handshake against caller `cancel`, while binding the surviving live
                    // session to `session_cancel` so cancelling a single caller/tile never kills
                    // the shared device session.
                    let start_fut = ScrcpyV4Session::start_device_session_with_lock_key(
                        &adb,
                        &transport_serial,
                        &canonical_target_key,
                        &asset.path,
                        launch_cfg,
                        cfg.lock_dir_override.as_deref(),
                        session_cancel.clone(),
                    );
                    let start_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            session_cancel.cancel();
                            Err(AndroidError::Cancelled {
                                operation: "android_scrcpy_connect".to_owned(),
                            })
                        }
                        res = start_fut => res,
                    };
                    match start_res {
                        Ok(session) => Some(Arc::new(session)),
                        // A02: On `DeviceBusy`, NEVER call `adb.disconnect_wireless(...)` — another
                        // active process/session owns that wireless endpoint!
                        Err(err @ AndroidError::DeviceBusy { .. }) => {
                            session_cancel.cancel();
                            if wireless_addr.is_none() {
                                let _ = adb.detach_usb_session(&transport_serial);
                            }
                            return Err(Self::map_android_error(err));
                        }
                        Err(err @ AndroidError::Cancelled { .. }) => {
                            session_cancel.cancel();
                            if wireless_addr.is_none() {
                                let _ = adb.detach_usb_session(&transport_serial);
                            }
                            return Err(Self::map_android_error(err));
                        }
                        Err(err) => {
                            scrcpy_blocked_reason = Some(format!("scrcpy_unavailable: {err}"));
                            None
                        }
                    }
                }
                Err(err) => {
                    scrcpy_blocked_reason = Some(format!("scrcpy_asset_missing: {err}"));
                    None
                }
            }
        };

        if cancel.is_cancelled() {
            session_cancel.cancel();
            if let Some(s) = scrcpy {
                s.shutdown().await;
            }
            if wireless_addr.is_none() {
                let _ = adb.detach_usb_session(&transport_serial);
            }
            return Err(DeviceError::Cancelled {
                reason: "android connect cancelled".to_owned(),
            });
        }

        let display = match (&display_res, discovered_dims, scrcpy.as_ref()) {
            (Ok((w, h)), _, _) if *w > 0 && *h > 0 => Some((*w, *h)),
            (_, Some((w, h)), _) if w > 0 && h > 0 => Some((w, h)),
            (_, _, Some(s)) => {
                let vg = s.video_geometry();
                (vg.width > 0 && vg.height > 0).then_some((vg.width, vg.height))
            }
            _ => None,
        };
        if display.is_none() && scrcpy.is_none() {
            session_cancel.cancel();
            if wireless_addr.is_none() {
                let _ = adb.detach_usb_session(&transport_serial);
            }
            return Err(match display_res {
                Err(err) => Self::map_android_error(err),
                Ok(_) => DeviceError::AdapterFailure {
                    message: format!(
                        "Android device '{transport_serial}' did not report valid display geometry and scrcpy is unavailable"
                    ),
                },
            });
        }

        let scrcpy_ctrl = scrcpy.as_ref().and_then(|s| s.control().cloned());
        let control_enabled = scrcpy_ctrl.is_some();
        let preview_upgradeable = !want_control && scrcpy.is_some() && !control_enabled;
        let mut input_router = AndroidInputRouter::new(
            transport_serial.clone(),
            adb.clone(),
            scrcpy_ctrl,
        )
        .with_device_key(canonical_target_key.clone())
        .with_android_build(android_build)
        .with_human_config(cfg.to_human_input_config())
        .with_bottom_edge_policy(cfg.bottom_edge);
        if let Some(ref s) = scrcpy {
            input_router = input_router
                .with_session_epoch(s.session_epoch())
                .with_server_sha256(s.info().server_sha256.clone());
        }
        let input = Arc::new(input_router);

        let geom = display.map(|(w, h)| {
            build_target_geometry_full(w, h, (w, h), (0, 0), None, rotation_deg, 160.0, None, 1)
        });
        let transport = if scrcpy.is_some() {
            if control_enabled {
                format!("{transport_label}+scrcpy-v4")
            } else {
                format!("{transport_label}+scrcpy-v4-preview")
            }
        } else {
            format!("{transport_label}+adb")
        };

        let store_key = if Self::is_auto_key(key) {
            *self.pinned_auto_target.lock() = Some(canonical_target_key.clone());
            canonical_target_key.clone()
        } else {
            key.to_owned()
        };
        let has_scrcpy = scrcpy.is_some();
        let mut usable_caps = vec!["observe".to_owned(), "act".to_owned(), "shell".to_owned()];
        let mut blocked_by = BTreeMap::new();
        if has_scrcpy {
            usable_caps.push("stream".to_owned());
        } else if let Some(reason) = scrcpy_blocked_reason {
            blocked_by.insert("stream".to_owned(), reason);
        }
        let latched_rw = self
            .latched_risk_walls
            .lock()
            .get(&canonical_target_key)
            .cloned();
        let replaced = self.sessions.lock().insert(
            store_key,
            ActivePhoneSession {
                canonical_target_key,
                transport_serial: transport_serial.clone(),
                display_size: display,
                rotation_deg: Arc::new(AtomicU16::new(rotation_deg)),
                geometry_rev: Arc::new(AtomicU32::new(1)),
                scrcpy,
                control_enabled,
                preview_upgradeable,
                negotiated_usable_caps: usable_caps.clone(),
                negotiated_blocked_by: blocked_by.clone(),
                negotiated_transport: Some(transport.clone()),
                session_cancel,
                input,
                wireless_addr,
                last_pointer_px: Arc::new(SyncMutex::new((0, 0))),
                action_barrier_seq: Arc::new(AtomicU64::new(0)),
                action_barrier_at_ms: Arc::new(AtomicU64::new(0)),
                action_barrier_instant: Arc::new(SyncMutex::new(None)),
                in_flight_screencap: Arc::new(SyncMutex::new(None)),
                active_owner_epochs: Arc::new(SyncMutex::new(HashMap::new())),
                last_batch_owner: Arc::new(SyncMutex::new(None)),
                last_tree_skipped: Arc::new(AtomicBool::new(false)),
                risk_wall_reason: Arc::new(SyncMutex::new(latched_rw)),
            },
        );
        if let Some(old) = replaced {
            Self::shutdown_session(old).await;
        }

        Ok(AdapterConnectOutput {
            live_ref: Some(transport_serial),
            transport,
            geometry: geom,
            supported_caps: vec![
                "observe".to_owned(),
                "act".to_owned(),
                "stream".to_owned(),
                "shell".to_owned(),
            ],
            usable_caps,
            blocked_by,
        })
    }

    async fn coalesced_screencap(
        adb: &AndroidAdbClient,
        serial: &str,
        slot: Option<&Arc<SyncMutex<Option<CoalescedScreencapRx>>>>,
        cancel: CancellationToken,
    ) -> Result<Arc<cua_devices_android::adb::AndroidScreenshot>, AndroidError> {
        let Some(slot_arc) = slot else {
            return adb.screenshot_png(serial, cancel).await.map(Arc::new);
        };

        // Either join an already in-flight screencap or become the single leader.
        enum ScreencapRole {
            Waiter(CoalescedScreencapRx),
            Leader(
                tokio::sync::watch::Sender<
                    Option<Result<Arc<cua_devices_android::adb::AndroidScreenshot>, String>>,
                >,
            ),
        }
        let role = {
            let mut guard = slot_arc.lock();
            if let Some(rx) = guard.as_ref() {
                ScreencapRole::Waiter(rx.clone())
            } else {
                let (tx, rx) = tokio::sync::watch::channel(None);
                *guard = Some(rx);
                ScreencapRole::Leader(tx)
            }
        };

        let leader_tx = match role {
            ScreencapRole::Waiter(mut wait_rx) => {
                loop {
                    if let Some(res) = wait_rx.borrow().clone() {
                        return res.map_err(AndroidError::ExecutionFailed);
                    }
                    let changed = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            return Err(AndroidError::Cancelled {
                                operation: "android_coalesced_screencap".to_owned(),
                            });
                        }
                        r = wait_rx.changed() => r,
                    };
                    if changed.is_err() {
                        break;
                    }
                }
                // Leader exited without sending (e.g. cancelled); fall back to fresh call.
                return adb.screenshot_png(serial, cancel).await.map(Arc::new);
            }
            ScreencapRole::Leader(tx) => tx,
        };

        struct ClearSlotGuard(Arc<SyncMutex<Option<CoalescedScreencapRx>>>);
        impl Drop for ClearSlotGuard {
            fn drop(&mut self) {
                *self.0.lock() = None;
            }
        }
        let _clear = ClearSlotGuard(Arc::clone(slot_arc));

        match adb.screenshot_png(serial, cancel).await {
            Ok(shot) => {
                let arc = Arc::new(shot);
                let _ = leader_tx.send(Some(Ok(Arc::clone(&arc))));
                Ok(arc)
            }
            Err(err) => {
                let _ = leader_tx.send(Some(Err(err.to_string())));
                Err(err)
            }
        }
    }
}

impl DeviceAdapter for AndroidDeviceAdapter {
    fn adapter_id(&self) -> &'static str {
        "android-phone"
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["phone.android.v1"]
    }

    fn owns_target(&self, target_key: &str) -> bool {
        strip_prefix_ascii_ci(target_key, "phone:").is_some()
            || strip_prefix_ascii_ci(target_key, "android:").is_some()
    }

    fn supported_codecs(&self) -> &'static [MediaKind] {
        // Static baseline without live scrcpy: honest JPEG/PNG screenshot codecs.
        // Live scrcpy targets dynamically add `MediaKind::H264AnnexB` in
        // `supported_codecs_for_target` (F05).
        &[MediaKind::Jpeg, MediaKind::Png]
    }

    fn supported_codecs_for_target(&self, target_key: &str) -> Vec<MediaKind> {
        let has_live_scrcpy = self.active_scrcpy_session(target_key).is_some();
        if has_live_scrcpy {
            vec![MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png]
        } else {
            vec![MediaKind::Jpeg, MediaKind::Png]
        }
    }

    fn supported_codecs_for_offer(
        &self,
        target_key: &str,
        offer: &ScreenOffer,
    ) -> Vec<MediaKind> {
        let mut codecs = self.supported_codecs_for_target(target_key);
        if let Some(max_edge) = offer.max_edge.filter(|&e| e > 0)
            && codecs.contains(&MediaKind::H264AnnexB)
        {
            let max_video_edge = self
                .active_scrcpy_session(target_key)
                .map(|s| {
                    let vg = s.video_geometry();
                    let dim = vg.width.max(vg.height);
                    if dim > 0 {
                        dim
                    } else {
                        self.scrcpy_launch_cfg.max_size
                    }
                })
                .unwrap_or(0);
            if max_video_edge > max_edge {
                // F05: Raw H.264 Annex-B cannot be transcoded down to `offer.max_edge`
                // on the fly; fall back cleanly to JPEG/PNG which scales to `max_edge`.
                codecs.retain(|c| *c != MediaKind::H264AnnexB);
            }
        }
        codecs
    }

    fn resolved_input_domains(&self, target_key: &str) -> Option<Vec<PhysicalDomainKey>> {
        let sessions = self.sessions.lock();
        if let Some(s) = Self::lookup_session(&sessions, target_key) {
            return Some(canonical_domains_for_target(&s.canonical_target_key));
        }
        if Self::is_auto_key(target_key) {
            if let Some(pinned) = self.pinned_auto_target.lock().as_ref() {
                return Some(canonical_domains_for_target(pinned));
            }
            if sessions.len() == 1 {
                return sessions
                    .values()
                    .next()
                    .map(|s| canonical_domains_for_target(&s.canonical_target_key));
            }
        }
        None
    }

    fn has_active_session(&self, target_key: &str) -> bool {
        let sessions = self.sessions.lock();
        Self::lookup_session(&sessions, target_key).is_some()
    }

    fn discover_targets(
        &self,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<Vec<TargetRecord>, DeviceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DeviceError::Cancelled {
                    reason: "android discover cancelled".to_owned(),
                });
            }
            let Some(adb) = self.resolve_adb().await else {
                // Clean host with no ADB binary legitimately has zero Android targets.
                return Ok(Vec::new());
            };
            // F06: Propagate real ADB discovery errors rather than masquerading as an empty catalog.
            let devices = adb
                .discover_canonical_devices(cancel.clone())
                .await
                .map_err(Self::map_android_error)?;
            struct ActiveDiscoverInfo {
                live_ref: String,
                dims: Option<(u32, u32)>,
                rotation_deg: u16,
                geometry_rev: u32,
                usable_caps: Vec<String>,
                blocked_by: BTreeMap<String, String>,
                transport: Option<String>,
            }
            let active_sessions_info: HashMap<String, ActiveDiscoverInfo> = self
                .sessions
                .lock()
                .values()
                .map(|v| {
                    let scrcpy_rev = v
                        .scrcpy
                        .as_ref()
                        .map(|s| s.video_geometry().geometry_rev.min(u64::from(u32::MAX)) as u32)
                        .unwrap_or(0);
                    let geom_rev = v.geometry_rev.load(Ordering::Acquire).max(scrcpy_rev).max(1);
                    (
                        v.canonical_target_key.clone(),
                        ActiveDiscoverInfo {
                            live_ref: v.transport_serial.clone(),
                            dims: v.display_size,
                            rotation_deg: v.rotation_deg.load(Ordering::Acquire),
                            geometry_rev: geom_rev,
                            usable_caps: v.negotiated_usable_caps.clone(),
                            blocked_by: v.negotiated_blocked_by.clone(),
                            transport: v.negotiated_transport.clone(),
                        },
                    )
                })
                .collect();

            let mut out = Vec::new();
            for dev in devices {
                let any_online = dev.is_online();
                let active_info = active_sessions_info.get(&dev.target_key);
                let active_live = active_info.map(|i| &i.live_ref);
                let active_dims = active_info.and_then(|i| i.dims);
                let fallback_transport = if dev
                    .endpoints
                    .iter()
                    .any(|e| e.transport == AndroidTransportKind::Usb && e.state.is_online())
                {
                    "usb"
                } else {
                    "wireless"
                };
                let transport = active_info
                    .and_then(|i| i.transport.as_deref())
                    .unwrap_or(fallback_transport);
                let endpoints: Vec<TargetEndpoint> = dev
                    .endpoints
                    .iter()
                    .map(|e| TargetEndpoint {
                        kind: match e.transport {
                            AndroidTransportKind::Usb => "usb".to_owned(),
                            AndroidTransportKind::WirelessTcp
                            | AndroidTransportKind::WirelessMdns => "wireless".to_owned(),
                        },
                        address: e.adb_serial.clone(),
                        ssh_host: None,
                        route_id: None,
                    })
                    .collect();
                let preferred_serial = dev.preferred_online_serial().map(str::to_owned);
                let mut current_rot = active_info.map_or(0, |i| i.rotation_deg);
                let mut current_geom_rev = active_info.map_or(1, |i| i.geometry_rev);
                if any_online
                    && let Some(ref serial) = preferred_serial
                    && let Ok(Some(rot)) = adb.query_display_rotation(serial, cancel.clone()).await
                {
                    current_rot = rot;
                    if let Some(bumped) = self.notify_display_rotation(&dev.target_key, rot) {
                        current_geom_rev =
                            current_geom_rev.max(bumped.min(u64::from(u32::MAX)) as u32);
                    }
                }
                let geom = dev.display_size.or(active_dims).map(|(w, h)| {
                    build_target_geometry_full(
                        w,
                        h,
                        (w, h),
                        (0, 0),
                        None,
                        current_rot,
                        160.0,
                        None,
                        current_geom_rev.max(1),
                    )
                });
                let phase = if any_online {
                    ConnectionPhase::Ready
                } else {
                    ConnectionPhase::Detached
                };
                let screen_off_reason = if any_online {
                    if let Some(ref serial) = preferred_serial {
                        match adb.screen_state(serial, cancel.clone()).await {
                            Ok(st)
                                if st.screen_on == Some(false)
                                    || (!st.awake && st.wakefulness != "Unknown") =>
                            {
                                Some("screen_off".to_owned())
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let (usable, blocked) = if any_online {
                    if let Some(info) = active_info {
                        (info.usable_caps.clone(), info.blocked_by.clone())
                    } else {
                        (
                            vec![
                                "observe".to_owned(),
                                "act".to_owned(),
                                "stream".to_owned(),
                                "shell".to_owned(),
                            ],
                            BTreeMap::new(),
                        )
                    }
                } else {
                    let mut b = BTreeMap::new();
                    b.insert("observe".to_owned(), "device_offline".to_owned());
                    b.insert("act".to_owned(), "device_offline".to_owned());
                    (vec!["connect".to_owned(), "pair".to_owned()], b)
                };
                out.push(TargetRecord {
                    key: dev.target_key.clone(),
                    aliases: vec![dev.canonical_serial.clone()],
                    kind: DeviceKind::AndroidPhone,
                    label: dev.model.unwrap_or_else(|| dev.target_key.clone()),
                    origin: TargetOrigin::Discovered,
                    saved: false,
                    endpoints,
                    presence: if any_online {
                        TargetPresence::Online
                    } else {
                        TargetPresence::Offline
                    },
                    connection: ConnectionState {
                        phase,
                        generation: u64::from(phase == ConnectionPhase::Ready),
                        live_ref: active_live.cloned().or(preferred_serial),
                        transport: Some(transport.to_owned()),
                        reason: screen_off_reason,
                    },
                    caps: CapabilityState {
                        supported: vec![
                            "pair".to_owned(),
                            "connect".to_owned(),
                            "observe".to_owned(),
                            "act".to_owned(),
                            "stream".to_owned(),
                            "shell".to_owned(),
                        ],
                        usable,
                        blocked_by: blocked,
                    },
                    last_verified_at_ms: Some(now_unix_ms()),
                    stale_since_ms: None,
                    geometry: geom,
                    input_domains: canonical_domains_for_target(&dev.target_key),
                    control: ControlState::default(),
                    revision: 0,
                });
            }
            Ok(out)
        })
    }

    fn pair(
        &self,
        _target_key: &str,
        ctx: AdapterConnectContext,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<AdapterConnectOutput, DeviceError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(DeviceError::Cancelled {
                    reason: "android pair cancelled".to_owned(),
                });
            }
            let adb = self
                .resolve_adb()
                .await
                .ok_or_else(|| DeviceError::AdapterFailure {
                    message: "adb executable not found on this host".to_owned(),
                })?;
            let address = ctx.address.as_deref().ok_or_else(|| DeviceError::InvalidRequest {
                message: "Android wireless pair requires address (<host>:<port>)".to_owned(),
            })?;
            let secret = ctx.secret.ok_or_else(|| DeviceError::InvalidRequest {
                message: "Android wireless pair requires a transient credential_ref pairing code"
                    .to_owned(),
            })?;
            let receipt = adb
                .pair(address, secret.as_str(), cancel)
                .await
                .map_err(Self::map_android_error)?;
            Ok(AdapterConnectOutput {
                live_ref: Some(receipt.address),
                transport: "wireless-paired".to_owned(),
                geometry: None,
                supported_caps: vec!["connect".to_owned(), "pair".to_owned()],
                usable_caps: vec!["connect".to_owned()],
                blocked_by: BTreeMap::new(),
            })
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
            // Cold connect starts in `video_only_preview` (`want_control = false`); the first
            // mutating action in `execute_steps` upgrades once to `active_control`.
            self.connect_session_inner(&key, ctx, false, cancel).await
        })
    }

    fn disconnect(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            let effective_key = if Self::is_auto_key(&key) {
                self.pinned_auto_target
                    .lock()
                    .take()
                    .unwrap_or_else(|| key.clone())
            } else {
                let mut pinned = self.pinned_auto_target.lock();
                if pinned.as_deref() == Some(key.as_str()) {
                    *pinned = None;
                }
                key.clone()
            };
            let removed = {
                let mut sessions = self.sessions.lock();
                if let Some(s) = sessions.remove(&effective_key) {
                    vec![s]
                } else {
                    let stripped = strip_prefix_ascii_ci(&effective_key, "phone:")
                        .or_else(|| strip_prefix_ascii_ci(&effective_key, "android:"))
                        .unwrap_or(&effective_key);
                    Self::remove_matching_sessions(
                        &mut sessions,
                        &effective_key,
                        &effective_key,
                        stripped,
                    )
                }
            };
            for sess in removed {
                let wireless_addr = sess.wireless_addr.clone();
                let transport_serial = sess.transport_serial.clone();
                Self::shutdown_session(sess).await;
                if let Some(adb) = self.resolve_adb().await {
                    if let Some(addr) = wireless_addr {
                        let _ = adb.disconnect_wireless(&addr, cancel.clone()).await;
                    } else {
                        let _ = adb.detach_usb_session(&transport_serial);
                    }
                }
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
                    reason: "android observe cancelled".to_owned(),
                });
            }
            let adb = self
                .resolve_adb()
                .await
                .ok_or_else(|| DeviceError::AdapterFailure {
                    message: "adb executable not found on this host".to_owned(),
                })?;
            let (resolved, serial, discovered_dims) = self
                .resolve_target_with_auto_pin(&adb, &key, None, cancel.clone())
                .await?;
            let cfg = self
                .config()
                .effective_config_for_device(&resolved, &serial);

            // L4 StrictVisionOnly + A03 禁树不禁图 + 生产风险墙检测:
            // Query lightweight WindowManager focus (`dumpsys window displays`, NOT a11y tree)
            // on active observes or explicit a11y requests so confirmed risk walls latch
            // immediately and normal settled foregrounds clear them with 0 cooldown.
            let fg = if opts.include_accessibility || !opts.passive {
                adb.current_foreground(&serial, cancel.clone())
                    .await
                    .unwrap_or(ForegroundState::Unknown)
            } else {
                ForegroundState::Unknown
            };
            if let Some(rw_kind) = Self::detect_risk_wall_from_foreground(&fg) {
                let _ = self.report_risk_wall(&resolved, fg.package(), rw_kind, 0);
            } else if matches!(fg, ForegroundState::Settled { .. }) {
                self.clear_risk_wall(&resolved);
            }
            if !opts.passive
                && let Ok(Some(rot)) = adb.query_display_rotation(&serial, cancel.clone()).await
            {
                let _ = self.notify_display_rotation(&resolved, rot);
            }

            let mut tree_skipped_tag: Option<String> = None;
            if opts.include_accessibility {
                let device_blocked = cfg.vision_policy.is_vision_only(&fg);
                if device_blocked {
                    if self.vision_guard.check_a11y_allowed(&fg).is_ok() {
                        // Record per-device block on the shared VisionGuard counter too.
                        let _ = self
                            .vision_guard
                            .check_a11y_allowed(&ForegroundState::Unknown);
                    }
                    tree_skipped_tag = Some(format!(
                        "tree_skipped:{}",
                        fg.package().unwrap_or("vision_only")
                    ));
                }
            }

            let session_meta = {
                let sessions = self.sessions.lock();
                Self::lookup_session(&sessions, &resolved)
                    .or_else(|| Self::lookup_session(&sessions, &key))
                    .map(|s| {
                        s.last_tree_skipped
                            .store(tree_skipped_tag.is_some(), Ordering::Release);
                        (
                            s.scrcpy.clone(),
                            s.display_size,
                            Arc::clone(&s.rotation_deg),
                            Arc::clone(&s.geometry_rev),
                            Arc::clone(&s.action_barrier_seq),
                            Arc::clone(&s.action_barrier_at_ms),
                            Arc::clone(&s.action_barrier_instant),
                            Arc::clone(&s.in_flight_screencap),
                        )
                    })
            };

            let active_title = tree_skipped_tag.or_else(|| fg.package().map(str::to_owned));

            // Zero-`adb screencap` steady-state path: reuse the shared refcounted on-demand
            // OpenH264 RGBA frame from the single live `ScrcpyV4Session` whenever it satisfies
            // resolution & post-action freshness requirements.
            if let Some((
                Some(scrcpy),
                sess_dims,
                rot_arc,
                sess_geom_rev_arc,
                barrier_seq_arc,
                _barrier_at_ms_arc,
                barrier_instant_arc,
                _,
            )) = session_meta.as_ref()
                && !scrcpy.is_closed()
            {
                let (phys_w, phys_h) = sess_dims
                    .or(discovered_dims)
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .unwrap_or((0, 0));
                let vg = scrcpy.video_geometry();
                // A05: When caller asks for native full resolution (`max_size == None`) and the
                // physical display is strictly higher resolution than the downscaled scrcpy video
                // stream, bypass downscaled video and capture native full-resolution via coalesced
                // `adb screencap`.
                let video_undersized_for_native = opts.max_size.is_none()
                    && phys_w > 0
                    && phys_h > 0
                    && vg.width > 0
                    && vg.height > 0
                    && (vg.width < phys_w || vg.height < phys_h);

                if !video_undersized_for_native {
                    // Refcounted subscription: dropping `_pixel_sub` stops OpenH264 when 0
                    // pixel consumers remain.
                    let mut pixel_sub = scrcpy.ensure_pixel_decoder();
                    let barrier_instant = *barrier_instant_arc.lock();
                    let barrier_seq = barrier_seq_arc.load(Ordering::Acquire);
                    // A05: NEVER exempt stale pre-action frames after 2000ms; as long as an
                    // action barrier is pending, require a genuinely newer post-action frame or
                    // fall through to coalesced `adb screencap`.
                    let need_post_action_frame = !opts.passive && barrier_instant.is_some();

                    let is_frame_fresh =
                        |f: &cua_devices_android::scrcpy::session::LatestDecodedFrame| -> bool {
                            if !need_post_action_frame {
                                return true;
                            }
                            f.seq > barrier_seq
                                && barrier_instant.is_none_or(|b| f.received_at >= b)
                        };

                    let mut decoded_frame = scrcpy.latest_decoded_frame();
                    let should_wait = match &decoded_frame {
                        Some(f) => !is_frame_fresh(f),
                        None => cfg.new_frame_budget_ms > 0,
                    };
                    if should_wait && cfg.new_frame_budget_ms > 0 {
                        let wait_ms = if need_post_action_frame {
                            cfg.new_frame_budget_ms
                        } else {
                            cfg.new_frame_budget_ms.min(120)
                        };
                        let deadline =
                            tokio::time::Instant::now() + Duration::from_millis(wait_ms);
                        while tokio::time::Instant::now() < deadline {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            let step = tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    return Err(DeviceError::Cancelled {
                                        reason: "android observe cancelled".to_owned(),
                                    });
                                }
                                res = tokio::time::timeout(remaining, pixel_sub.changed()) => res,
                            };
                            match step {
                                Ok(Ok(())) => {
                                    if let Some(candidate) = scrcpy.latest_decoded_frame() {
                                        let fresh = is_frame_fresh(&candidate);
                                        decoded_frame = Some(candidate);
                                        if fresh {
                                            break;
                                        }
                                    }
                                }
                                _ => break,
                            }
                        }
                    }

                    // A05: Only serve the decoded video frame if it is genuinely fresh (never
                    // forge `now_unix_ms()` or `frame.seq.max(obs_id)` on a stale pre-action
                    // frame — fall through to coalesced `adb screencap` when budget expires!).
                    if let Some(frame) = decoded_frame
                        && frame.video_width > 0
                        && frame.video_height > 0
                        && is_frame_fresh(&frame)
                        && !(opts.max_size.is_none()
                            && phys_w > 0
                            && phys_h > 0
                            && (frame.video_width < phys_w || frame.video_height < phys_h))
                    {
                        if need_post_action_frame {
                            *barrier_instant_arc.lock() = None;
                        }
                        let (src_w, src_h) = if phys_w > 0 && phys_h > 0 {
                            (phys_w, phys_h)
                        } else {
                            (frame.video_width, frame.video_height)
                        };
                        let mut effective_opts = opts.clone();
                        if let Some(roi) = opts.roi {
                            effective_opts.roi = Some(Self::scale_roi_to_video(
                                roi,
                                src_w,
                                src_h,
                                frame.video_width,
                                frame.video_height,
                            ));
                        }
                        let encoded = encode_rgba_for_observe(
                            frame.rgba.as_raw().to_vec(),
                            frame.video_width,
                            frame.video_height,
                            &effective_opts,
                        )?;
                        let current_rot = rot_arc.load(Ordering::Acquire);
                        let live_geom_rev = scrcpy
                            .video_geometry()
                            .geometry_rev
                            .max(frame.geometry_rev)
                            .max(u64::from(sess_geom_rev_arc.load(Ordering::Acquire)))
                            .max(1);
                        let geometry = build_target_geometry_full(
                            src_w,
                            src_h,
                            (src_w, src_h),
                            (0, 0),
                            None,
                            current_rot,
                            160.0,
                            None,
                            live_geom_rev.min(u64::from(u32::MAX)) as u32,
                        );
                        let obs_id = if opts.passive {
                            self.obs_seq.load(Ordering::Relaxed)
                        } else {
                            self.obs_seq.fetch_add(1, Ordering::Relaxed) + 1
                        };
                        let captured_at_ms = now_unix_ms()
                            .saturating_sub(frame.received_at.elapsed().as_millis() as u64);
                        return Ok(AdapterObserveOutput {
                            observation_id: obs_id,
                            source_seq: frame.seq,
                            captured_at_ms,
                            encoding: encoded.encoding,
                            width: encoded.width,
                            height: encoded.height,
                            geometry,
                            bytes: encoded.bytes,
                            pointer: None,
                            active_window_title: active_title,
                            crop_applied: opts.roi.and(encoded.crop_applied).map(|_| {
                                opts.roi.unwrap_or(Rect {
                                    x: 0,
                                    y: 0,
                                    width: src_w,
                                    height: src_h,
                                })
                            }),
                        });
                    }
                }
            }

            // Fallback `adb screencap` path (true coalesced single-flight per device).
            let slot_ref = session_meta.as_ref().map(|m| &m.7);
            let shot = match Self::coalesced_screencap(&adb, &serial, slot_ref, cancel.clone())
                .await
            {
                Ok(s) => s,
                Err(err) => {
                    if let Ok(st) = adb.screen_state(&serial, cancel).await
                        && (st.screen_on == Some(false)
                            || (!st.awake && st.wakefulness != "Unknown"))
                    {
                        return Err(DeviceError::AdapterFailure {
                            message: format!(
                                "screen_off: Android device '{serial}' screen is off (wakefulness={})",
                                st.wakefulness
                            ),
                        });
                    }
                    return Err(Self::map_android_error(err));
                }
            };
            // A05: Do NOT clear `action_barrier_instant` when serving an `adb screencap` fallback!
            // The cached scrcpy video frame is still pre-action until a genuinely newer post-action
            // video frame arrives and clears the barrier in the video branch above.
            let (encoded, src_w, src_h) =
                transcode_image_bytes_for_observe(&shot.png_bytes, &opts)?;
            let current_rot = session_meta
                .as_ref()
                .map(|m| m.2.load(Ordering::Acquire))
                .unwrap_or(0);
            let local_geom_rev = session_meta
                .as_ref()
                .map(|m| m.3.load(Ordering::Acquire))
                .unwrap_or(1);
            let scrcpy_geom_rev = session_meta
                .as_ref()
                .and_then(|m| m.0.as_ref())
                .map(|s| s.video_geometry().geometry_rev.max(1).min(u64::from(u32::MAX)) as u32)
                .unwrap_or(1);
            let geom_rev = local_geom_rev.max(scrcpy_geom_rev).max(1);
            let geometry = build_target_geometry_full(
                src_w,
                src_h,
                (src_w, src_h),
                (0, 0),
                None,
                current_rot,
                160.0,
                None,
                geom_rev,
            );
            let obs_id = if opts.passive {
                self.obs_seq.load(Ordering::Relaxed)
            } else {
                self.obs_seq.fetch_add(1, Ordering::Relaxed) + 1
            };
            // A05: Track content-hashed `source_seq` independently from writer `obs_seq` so
            // passive streams never freeze after the first active observe, while identical frames
            // keep their prior `source_seq` instead of fabricating new frame numbers.
            let content_hash = xxhash_rust::xxh3::xxh3_64(&shot.png_bytes);
            let source_seq = {
                let mut hashes = self.last_screencap_hash.lock();
                match hashes.get(&resolved).copied() {
                    Some((prev_hash, prev_seq)) if prev_hash == content_hash && prev_seq > 0 => {
                        prev_seq
                    }
                    _ => {
                        let next_seq = self.source_frame_seq.fetch_add(1, Ordering::Relaxed) + 1;
                        hashes.insert(resolved.clone(), (content_hash, next_seq));
                        next_seq
                    }
                }
            };
            Ok(AdapterObserveOutput {
                observation_id: obs_id,
                source_seq,
                captured_at_ms: now_unix_ms(),
                encoding: encoded.encoding,
                width: encoded.width,
                height: encoded.height,
                geometry,
                bytes: encoded.bytes,
                pointer: None,
                active_window_title: active_title,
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
        if codec != MediaKind::H264AnnexB {
            return false;
        }
        let key = target_key.to_owned();
        let Some(initial_scrcpy) = self.active_scrcpy_session(&key) else {
            return false;
        };
        let sessions_ref = Arc::clone(&self.sessions);
        let upgrading_ref = Arc::clone(&self.upgrading_targets);
        let swap_notify = Arc::clone(&self.session_swap_notify);

        tokio::spawn(async move {
            // F04: Move RAII guard into spawned push task so exiting clears the runtime slot.
            let _guard = guard;
            let mut scrcpy = initial_scrcpy;
            let mut sub = scrcpy.subscribe_video(SubscriberConfig::default());
            let sub_change = screen_hub.subscriber_change_notify(&key);
            let current_geom_rev = geometry_rev.max(1);
            let lookup_live_scrcpy = |sessions: &SyncMutex<HashMap<String, ActivePhoneSession>>,
                                      k: &str|
             -> Option<Arc<ScrcpyV4Session>> {
                let guard = sessions.lock();
                AndroidDeviceAdapter::lookup_session(&guard, k)
                    .and_then(|s| s.scrcpy.clone())
                    .filter(|s| !s.is_closed())
            };
            let is_target_upgrading =
                |upgrading: &SyncMutex<HashSet<String>>, k: &str| -> bool {
                    let g = upgrading.lock();
                    if g.contains(k) {
                        return true;
                    }
                    let stripped = strip_prefix_ascii_ci(k, "phone:")
                        .or_else(|| strip_prefix_ascii_ci(k, "android:"))
                        .unwrap_or(k);
                    g.contains(stripped) || g.contains(&format!("phone:{stripped}"))
                };

            while !cancel.is_cancelled()
                && screen_hub.subscriber_count_for_codec(&key, MediaKind::H264AnnexB) > 0
            {
                // F03: Allocate capture-start watermark BEFORE awaiting the next video frame.
                let capture_seq = screen_hub.begin_capture(&key);
                let frame = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    // F04: Wake immediately when last H.264 subscriber unsubscribes even if idle.
                    _ = sub_change.notified() => {
                        if screen_hub.subscriber_count_for_codec(&key, MediaKind::H264AnnexB) == 0 {
                            break;
                        }
                        continue;
                    }
                    frame = sub.recv() => frame,
                };
                let Some(frame) = frame else {
                    // A02: During cold-preview -> active_control upgrade, seamlessly wait for
                    // `UpgradeSlotGuard` to finish without emitting `Lost`.
                    let mut swapped = false;
                    if let Some(next) = lookup_live_scrcpy(&sessions_ref, &key)
                        && !Arc::ptr_eq(&next, &scrcpy)
                    {
                        scrcpy = next;
                        sub = scrcpy.subscribe_video(SubscriberConfig::default());
                        swapped = true;
                    } else if is_target_upgrading(&upgrading_ref, &key) {
                        while is_target_upgrading(&upgrading_ref, &key) {
                            let notified = swap_notify.notified();
                            if !is_target_upgrading(&upgrading_ref, &key) {
                                break;
                            }
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => break,
                                _ = sub_change.notified() => {
                                    if screen_hub.subscriber_count_for_codec(&key, MediaKind::H264AnnexB) == 0 {
                                        break;
                                    }
                                }
                                _ = notified => {}
                            }
                        }
                        if let Some(next) = lookup_live_scrcpy(&sessions_ref, &key)
                            && !Arc::ptr_eq(&next, &scrcpy)
                        {
                            scrcpy = next;
                            sub = scrcpy.subscribe_video(SubscriberConfig::default());
                            swapped = true;
                        }
                    }
                    if swapped {
                        continue;
                    }
                    // A02: If the device downgraded to a live ADB-only session (`scrcpy: None`),
                    // close ONLY the H.264 video stream cleanly (`ScreenEvent::Closed`) without
                    // marking the whole target `Lost`, so subsequent observe/act over ADB stay Ready.
                    let adb_downgrade_reason = {
                        let g = sessions_ref.lock();
                        Self::lookup_session(&g, &key).and_then(|s| {
                            if s.scrcpy.is_none() {
                                Some(
                                    s.negotiated_blocked_by
                                        .get("stream")
                                        .cloned()
                                        .unwrap_or_else(|| "scrcpy_downgraded_to_adb".to_owned()),
                                )
                            } else {
                                None
                            }
                        })
                    };
                    if let Some(reason) = adb_downgrade_reason {
                        screen_hub.close_codec_consumers(&key, MediaKind::H264AnnexB, reason);
                    } else {
                        let _ = screen_hub.emit_lost(&key, "scrcpy_stream_closed");
                    }
                    break;
                };
                // F05: Real scrcpy v4 merges SPS/PPS config into IDR keyframes
                // (`scrcpy/protocol.rs:760-789`). Mark `CONFIG | KEYFRAME` whenever
                // SPS NALU is present so `ScreenHub` backpressure recovery succeeds.
                let mut flags = 0u16;
                if frame.is_keyframe {
                    flags |= media_flags::KEYFRAME;
                }
                if has_sps_nalu(&frame.annex_b) {
                    flags |= media_flags::CONFIG;
                }
                let hdr = ScreenFrameHeader::new(
                    MediaKind::H264AnnexB,
                    flags,
                    generation_to_wire_epoch(generation),
                    current_geom_rev,
                    frame.seq as u32,
                    0,
                    frame.pts_us,
                );
                // F05: Do NOT overwrite logical device geometry (e.g. 1080x2400) with
                // downscaled scrcpy video dimensions (e.g. 486x1080): pass `None` for
                // `frame_geometry` and report the actual encoded video size via
                // `delivered_px` so `ScreenHub` enforces `max_edge` without dropping
                // frames on `GeometrySignature` mismatch.
                let delivered_px =
                    (frame.width > 0 && frame.height > 0).then_some((frame.width, frame.height));
                screen_hub.publish_frame_for_generation_with_capture_and_size(
                    &key,
                    generation,
                    capture_seq,
                    None,
                    delivered_px,
                    None,
                    ScreenFramePacket {
                        header: hdr,
                        payload: Arc::clone(&frame.annex_b),
                    },
                );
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
        let cfg = self.config();

        Box::pin(async move {
            let Some(adb) = self.resolve_adb().await else {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "adb_unavailable".to_owned(),
                    error_message: "adb executable not found on this host".to_owned(),
                };
            };

            // A01 + A02: Never construct an ad-hoc `control=None` router bypassing the single
            // session owner. Reuse an already-writable live session, upgrade a `video_only_preview`
            // session once to `active_control`, or connect cleanly with `want_control = true`.
            // For `phone:auto` / `auto`, always resolve via `resolve_verified_transport_serial`
            // first so 2+ online phones still reject `auto` as ambiguous instead of blindly
            // picking a cached session, while a unique phone resolves cleanly to its canonical
            // session stored under `phone:<serial>`.
            let effective_key = if Self::is_auto_key(&key) {
                match self
                    .resolve_target_with_auto_pin(&adb, &key, fence.as_ref(), cancel.clone())
                    .await
                {
                    Ok((resolved_key, _, _)) => resolved_key,
                    Err(err) => {
                        let error_code = match &err {
                            DeviceError::TargetNotFound { .. } => "target_not_found",
                            DeviceError::InvalidRequest { message }
                                if message.contains("ambiguous") =>
                            {
                                "ambiguous_target"
                            }
                            DeviceError::Cancelled { .. } => "cancelled",
                            _ => "connect_failed",
                        };
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: 0,
                            error_code: error_code.to_owned(),
                            error_message: err.to_string(),
                        };
                    }
                }
            } else {
                key.clone()
            };

            let is_release_only = !steps_vec.is_empty()
                && steps_vec.iter().all(|s| matches!(s, ActionStep::ReleaseAll));
            let needs_connect_or_upgrade: Option<(String, Option<String>, bool)> = {
                let sessions = self.sessions.lock();
                match Self::lookup_session(&sessions, &effective_key) {
                    Some(_) if is_release_only => None,
                    Some(s) if s.preview_upgradeable => {
                        Some((s.canonical_target_key.clone(), s.wireless_addr.clone(), true))
                    }
                    Some(s) if s.scrcpy.as_ref().is_some_and(|sc| sc.is_closed()) => {
                        Some((s.canonical_target_key.clone(), s.wireless_addr.clone(), false))
                    }
                    Some(_) => None,
                    None => Some((effective_key.clone(), None, false)),
                }
            };

            if let Some((connect_key, wireless_addr, is_preview_upgrade)) = needs_connect_or_upgrade
            {
                struct UpgradeSlotGuard {
                    set: Arc<SyncMutex<HashSet<String>>>,
                    notify: Arc<Notify>,
                    keys: Vec<String>,
                }
                impl Drop for UpgradeSlotGuard {
                    fn drop(&mut self) {
                        {
                            let mut g = self.set.lock();
                            for k in &self.keys {
                                g.remove(k);
                            }
                        }
                        self.notify.notify_waiters();
                    }
                }
                let _upgrade_guard = if is_preview_upgrade {
                    let mut keys = vec![connect_key.clone()];
                    if key != connect_key {
                        keys.push(key.clone());
                    }
                    {
                        let mut g = self.upgrading_targets.lock();
                        for k in &keys {
                            g.insert(k.clone());
                        }
                    }
                    Some(UpgradeSlotGuard {
                        set: Arc::clone(&self.upgrading_targets),
                        notify: Arc::clone(&self.session_swap_notify),
                        keys,
                    })
                } else {
                    None
                };

                let ctx = AdapterConnectContext {
                    address: wireless_addr,
                    ..AdapterConnectContext::default()
                };
                if let Err(err) = self
                    .connect_session_inner(&connect_key, ctx, true, cancel.clone())
                    .await
                {
                    let error_code = match &err {
                        DeviceError::TargetNotFound { .. } => "target_not_found",
                        DeviceError::InvalidRequest { message }
                            if message.contains("ambiguous") =>
                        {
                            "ambiguous_target"
                        }
                        DeviceError::AdapterFailure { message }
                            if message.contains("device_busy") =>
                        {
                            "device_busy"
                        }
                        DeviceError::Cancelled { .. } => "cancelled",
                        _ => "connect_failed",
                    };
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: error_code.to_owned(),
                        error_message: err.to_string(),
                    };
                }
            }

            let Some((
                canonical_key,
                serial,
                input,
                scrcpy_opt,
                last_ptr,
                barrier_seq_arc,
                barrier_at_ms_arc,
                barrier_instant_arc,
                active_owner_epochs,
                last_batch_owner,
                risk_wall_reason,
            )) = ({
                let sessions = self.sessions.lock();
                Self::lookup_session(&sessions, &effective_key).map(|s| {
                    (
                        s.canonical_target_key.clone(),
                        s.transport_serial.clone(),
                        Arc::clone(&s.input),
                        s.scrcpy.clone(),
                        Arc::clone(&s.last_pointer_px),
                        Arc::clone(&s.action_barrier_seq),
                        Arc::clone(&s.action_barrier_at_ms),
                        Arc::clone(&s.action_barrier_instant),
                        Arc::clone(&s.active_owner_epochs),
                        Arc::clone(&s.last_batch_owner),
                        Arc::clone(&s.risk_wall_reason),
                    )
                })
            }) else {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "target_not_found".to_owned(),
                    error_message: format!("Android session for '{key}' unavailable after connect"),
                };
            };

            let cfg = cfg.effective_config_for_device(&canonical_key, &serial);

            // A03: If a confirmed risk wall is latched on this device, stop automated steps and
            // hand control back to the human immediately (0 cooldown). Authenticated human manual
            // takeover (`trusted_human_passthrough == true`) MUST pass through so the user can
            // solve the CAPTCHA/verification page.
            let is_trusted_human = fence.as_ref().is_some_and(|f| f.trusted_human_passthrough);
            if !is_trusted_human {
                let latched_reason = risk_wall_reason
                    .lock()
                    .clone()
                    .or_else(|| self.latched_risk_walls.lock().get(&canonical_key).cloned());
                if let Some(reason) = latched_reason {
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: 0,
                        error_code: "risk_wall_human_handoff".to_owned(),
                        error_message: reason,
                    };
                }
            }

            // A04: Assign a distinct write_epoch whenever the owning principal changes so queued
            // packets from a revoked owner are dropped before TCP write AND late owner-scoped
            // `release_inputs_for_target` / explicit `ActionStep::ReleaseAll` never drops a
            // different owner's held pointers/keys. For a fenced release-only batch, do NOT bump
            // the session's `write_epoch` or overwrite `last_batch_owner`.
            // Note: do NOT eagerly overwrite `active_owner_epochs` before step 0 so a batch like
            // `[ReleaseAll, MouseDown]` first releases the owner's previous epoch (if any) and
            // then re-registers `owner -> batch_epoch` on the subsequent input step.
            let batch_epoch: Option<u64> = if let Some(ctrl) = input.scrcpy_control() {
                if let Some(ref f) = fence {
                    if is_release_only {
                        active_owner_epochs.lock().get(&f.owner_id).copied()
                    } else {
                        let mut last_owner = last_batch_owner.lock();
                        let ep = if last_owner.as_deref() != Some(f.owner_id.as_str()) {
                            let next_ep = ctrl.revoke_write_epoch();
                            *last_owner = Some(f.owner_id.clone());
                            next_ep
                        } else {
                            ctrl.current_write_epoch()
                        };
                        Some(ep)
                    }
                } else {
                    Some(ctrl.current_write_epoch())
                }
            } else {
                None
            };
            let ensure_owner_epoch_registered = || {
                if let (Some(f), Some(ep)) = (fence.as_ref(), batch_epoch) {
                    active_owner_epochs.lock().insert(f.owner_id.clone(), ep);
                }
            };

            let (sw, sh) = (geom.source_px.0.max(1), geom.source_px.1.max(1));
            let rot = geom.rotation;
            let eff_profile = cfg.effective_profile();
            let eff_transport = cfg.effective_transport();
            let mut completed = 0usize;
            let mut barrier_recorded = false;

            let record_pre_action_barrier = |recorded: &mut bool| {
                if !*recorded {
                    let pre_seq = scrcpy_opt
                        .as_ref()
                        .and_then(|s| s.latest_decoded_frame())
                        .map(|f| f.seq)
                        .unwrap_or(0);
                    barrier_seq_arc.store(pre_seq, Ordering::Release);
                    barrier_at_ms_arc.store(now_unix_ms(), Ordering::Release);
                    *barrier_instant_arc.lock() = Some(Instant::now());
                    *recorded = true;
                }
            };

            for step in &steps_vec {
                if cancel.is_cancelled() {
                    if let Some(ctrl) = input.scrcpy_control() {
                        ctrl.revoke_write_epoch();
                    }
                    let _ = input.release_all_for_epoch(batch_epoch).await;
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "cancelled".to_owned(),
                        error_message: "Android action batch cancelled".to_owned(),
                    };
                }
                if let Some(ref f) = fence
                    && let Err(err) = f.verify_live()
                {
                    if let Some(ctrl) = input.scrcpy_control() {
                        ctrl.revoke_write_epoch();
                    }
                    let _ = input.release_all_for_epoch(batch_epoch).await;
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "lease_revoked".to_owned(),
                        error_message: err.to_string(),
                    };
                }
                if !is_trusted_human {
                    let latched_rw = risk_wall_reason.lock().clone();
                    if let Some(reason) = latched_rw {
                        if let Some(ctrl) = input.scrcpy_control() {
                            ctrl.revoke_write_epoch();
                        }
                        let _ = input.release_all_for_epoch(batch_epoch).await;
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "risk_wall_human_handoff".to_owned(),
                            error_message: reason,
                        };
                    }
                }

                // F08: Validate unsupported semantics BEFORE dispatching any input.
                match step {
                    ActionStep::Click {
                        button, modifiers, ..
                    } => {
                        if *button != MouseButton::Left || !modifiers.is_empty() {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "unsupported_touch_modifier".to_owned(),
                                error_message: format!(
                                    "Android touch does not support button={button:?} or modifiers={modifiers:?}"
                                ),
                            };
                        }
                    }
                    ActionStep::MouseDown { button, .. } | ActionStep::MouseUp { button, .. } => {
                        if *button != MouseButton::Left {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "unsupported_touch_modifier".to_owned(),
                                error_message: format!(
                                    "Android pointer does not support button={button:?}"
                                ),
                            };
                        }
                    }
                    ActionStep::Key { keys } => {
                        if keys.is_empty() {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "invalid_request".to_owned(),
                                error_message: "Android key step requires at least one key"
                                    .to_owned(),
                            };
                        }
                        for k in keys {
                            if let Err(msg) = Self::key_name_to_android_keycode(k) {
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: "unsupported_key".to_owned(),
                                    error_message: msg,
                                };
                            }
                        }
                    }
                    _ => {}
                }

                let step_res: Result<(), AndroidError> = match step {
                    ActionStep::Wait { duration_ms } => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                if let Some(ctrl) = input.scrcpy_control() {
                                    ctrl.revoke_write_epoch();
                                }
                                let _ = input.release_all_for_epoch(batch_epoch).await;
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: "cancelled".to_owned(),
                                    error_message: "Android wait cancelled".to_owned(),
                                };
                            }
                            _ = tokio::time::sleep(Duration::from_millis(*duration_ms)) => Ok(()),
                        }
                    }
                    ActionStep::ReleaseAll => {
                        let receipt = if let Some(ref f) = fence {
                            // A04: Fenced explicit ReleaseAll scopes strictly to this owner's
                            // recorded active write_epoch. If this owner has no recorded epoch,
                            // return a clean no-op and NEVER fall back to unconditional global
                            // release (only `fence == None` global emergency stop releases all).
                            let owner_epoch = active_owner_epochs.lock().remove(&f.owner_id);
                            if let Some(ep) = owner_epoch {
                                input.release_all_for_epoch(Some(ep)).await
                            } else {
                                cua_devices_android::scrcpy::session::ReleaseAllReceipt {
                                    delivered: true,
                                    unknown_delivery: false,
                                    released_pointer_slots: Vec::new(),
                                    released_keycodes: Vec::new(),
                                }
                            }
                        } else {
                            // Global emergency / unfenced stop releases all held inputs unconditionally.
                            input.release_all().await
                        };
                        if !receipt.delivered || receipt.unknown_delivery {
                            return AdapterStepOutcome::UncertainAfterDispatch {
                                completed_steps: completed,
                                first_unknown_step: completed,
                                error_code: "release_unconfirmed".to_owned(),
                                error_message: format!(
                                    "Android release_all could not confirm delivery for {} pointer(s) and {} key(s)",
                                    receipt.released_pointer_slots.len(),
                                    receipt.released_keycodes.len()
                                ),
                            };
                        }
                        Ok(())
                    }
                    ActionStep::Click { x, y, count, .. } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        *last_ptr.lock() = (px, py);
                        let mut r = Ok(());
                        for _ in 0..(*count).max(1) {
                            if cancel.is_cancelled() {
                                r = Err(AndroidError::Cancelled {
                                    operation: "android_tap".to_owned(),
                                });
                                break;
                            }
                            if let Some(ref f) = fence
                                && f.verify_live().is_err()
                            {
                                r = Err(AndroidError::Cancelled {
                                    operation: "android_tap_lease_revoked".to_owned(),
                                });
                                break;
                            }
                            if let Err(e) = input
                                .tap_with_options(
                                    px,
                                    py,
                                    sw,
                                    sh,
                                    TapOptions {
                                        profile: Some(eff_profile),
                                        transport: Some(eff_transport),
                                        hold_ms: None,
                                        bounds: None,
                                        rotation_deg: rot,
                                    },
                                    cancel.clone(),
                                )
                                .await
                            {
                                r = Err(e);
                                break;
                            }
                        }
                        r
                    }
                    ActionStep::MouseDown { x, y, .. } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (px, py) = match (x, y) {
                            (Some(xv), Some(yv)) => {
                                let pt = map_point_to_target_px(
                                    *xv,
                                    *yv,
                                    coordinate_mode,
                                    &geom,
                                    transform.as_ref(),
                                );
                                *last_ptr.lock() = pt;
                                pt
                            }
                            _ => *last_ptr.lock(),
                        };
                        input
                            .pointer_down(0, px, py, sw, sh, cfg.force_adb_fallback)
                            .map(|_| ())
                    }
                    ActionStep::Move { x, y } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        *last_ptr.lock() = (px, py);
                        input.pointer_move(0, px, py).map(|_| ())
                    }
                    ActionStep::MouseUp { x, y, .. } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (px, py) = match (x, y) {
                            (Some(xv), Some(yv)) => {
                                let pt = map_point_to_target_px(
                                    *xv,
                                    *yv,
                                    coordinate_mode,
                                    &geom,
                                    transform.as_ref(),
                                );
                                *last_ptr.lock() = pt;
                                pt
                            }
                            _ => *last_ptr.lock(),
                        };
                        input
                            .pointer_up(0, px, py, cancel.clone())
                            .await
                            .map(|_| ())
                    }
                    ActionStep::LongPress { x, y, duration_ms } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        *last_ptr.lock() = (px, py);
                        input
                            .long_press_with_options(
                                px,
                                py,
                                sw,
                                sh,
                                (*duration_ms).min(u64::from(u32::MAX)) as u32,
                                LongPressOptions {
                                    profile: Some(eff_profile),
                                    transport: Some(eff_transport),
                                    rotation_deg: rot,
                                },
                                cancel.clone(),
                            )
                            .await
                            .map(|_| ())
                    }
                    ActionStep::Drag {
                        start_x,
                        start_y,
                        end_x,
                        end_y,
                        duration_ms,
                        ..
                    } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (sx, sy) = map_point_to_target_px(
                            *start_x,
                            *start_y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        let (ex, ey) = map_point_to_target_px(
                            *end_x,
                            *end_y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        *last_ptr.lock() = (ex, ey);
                        input
                            .swipe_with_options(
                                sx,
                                sy,
                                ex,
                                ey,
                                sw,
                                sh,
                                SwipeOptions {
                                    kind: SwipeKind::Drag,
                                    profile: Some(eff_profile),
                                    transport: Some(eff_transport),
                                    duration_ms: duration_ms
                                        .map(|d| d.min(u64::from(u32::MAX)) as u32),
                                    rotation_deg: rot,
                                },
                                cancel.clone(),
                            )
                            .await
                            .map(|_| ())
                    }
                    ActionStep::Scroll {
                        x,
                        y,
                        delta_x,
                        delta_y,
                    } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let (sx, sy) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        let ex = (sx - delta_x.round() as i32).clamp(0, sw as i32 - 1);
                        let ey = (sy - delta_y.round() as i32).clamp(0, sh as i32 - 1);
                        *last_ptr.lock() = (ex, ey);
                        input
                            .swipe_with_options(
                                sx,
                                sy,
                                ex,
                                ey,
                                sw,
                                sh,
                                SwipeOptions {
                                    kind: SwipeKind::Read,
                                    profile: Some(eff_profile),
                                    transport: Some(eff_transport),
                                    duration_ms: cfg.scroll_duration_ms,
                                    rotation_deg: rot,
                                },
                                cancel.clone(),
                            )
                            .await
                            .map(|_| ())
                    }
                    ActionStep::Type { text, submit } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        match input
                            .type_text(
                                text,
                                false,
                                Duration::from_millis(cfg.text_ack_timeout_ms),
                                cancel.clone(),
                            )
                            .await
                        {
                            Ok(receipt) => {
                                // Unacked clipboard paste MUST NEVER report Executed or send Enter
                                // (regardless of whether `submit` is true or false).
                                if receipt.channel == TextInputChannel::ScrcpyClipboardPaste
                                    && !receipt.acked
                                {
                                    return AdapterStepOutcome::UncertainAfterDispatch {
                                        completed_steps: completed,
                                        first_unknown_step: completed,
                                        error_code: "clipboard_paste_unacked".to_owned(),
                                        error_message: "clipboard paste ACK timed out; delivery is unconfirmed".to_owned(),
                                    };
                                }
                                if *submit {
                                    Self::dispatch_keycode(
                                        &input,
                                        &adb,
                                        &serial,
                                        "KEYCODE_ENTER",
                                        Some(66),
                                        cancel.clone(),
                                    )
                                    .await
                                } else {
                                    Ok(())
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                    ActionStep::Key { keys } => {
                        ensure_owner_epoch_registered();
                        record_pre_action_barrier(&mut barrier_recorded);
                        let mut r = Ok(());
                        for k in keys {
                            if let Some(ref f) = fence
                                && f.verify_live().is_err()
                            {
                                r = Err(AndroidError::Cancelled {
                                    operation: "android_key_lease_revoked".to_owned(),
                                });
                                break;
                            }
                            let (kc_name, kc_num) = match Self::key_name_to_android_keycode(k) {
                                Ok(v) => v,
                                Err(msg) => {
                                    r = Err(AndroidError::InvalidArguments(msg));
                                    break;
                                }
                            };
                            if let Err(e) = Self::dispatch_keycode(
                                &input,
                                &adb,
                                &serial,
                                &kc_name,
                                kc_num,
                                cancel.clone(),
                            )
                            .await
                            {
                                r = Err(e);
                                break;
                            }
                        }
                        r
                    }
                    ActionStep::Wake => {
                        record_pre_action_barrier(&mut barrier_recorded);
                        adb.wake(&serial, cfg.wake_unlock, cancel.clone())
                            .await
                            .map(|_| ())
                    }
                    ActionStep::Sleep => {
                        record_pre_action_barrier(&mut barrier_recorded);
                        adb.sleep(&serial, cancel.clone()).await.map(|_| ())
                    }
                    ActionStep::Launch { value } => {
                        record_pre_action_barrier(&mut barrier_recorded);
                        adb.launch_app(&serial, value, cancel.clone()).await
                    }
                    ActionStep::OpenUrl { value } => {
                        record_pre_action_barrier(&mut barrier_recorded);
                        adb.open_url(&serial, value, cancel.clone()).await
                    }
                    ActionStep::Shell { argv, root } => {
                        record_pre_action_barrier(&mut barrier_recorded);
                        adb.shell(&serial, argv, *root, cancel.clone())
                            .await
                            .map(|_| ())
                    }
                    other => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "unsupported_step".to_owned(),
                            error_message: format!(
                                "Android adapter does not support step {other:?}"
                            ),
                        };
                    }
                };

                match step_res {
                    Ok(()) => completed += 1,
                    Err(AndroidError::InvalidArguments(msg)) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "android_invalid_args".to_owned(),
                            error_message: msg,
                        };
                    }
                    Err(err @ AndroidError::UnsupportedUnicodeText { .. }) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "unicode_input_unsupported".to_owned(),
                            error_message: err.to_string(),
                        };
                    }
                    Err(err) => {
                        if let Some(ctrl) = input.scrcpy_control() {
                            ctrl.revoke_write_epoch();
                        }
                        let _ = input.release_all_for_epoch(batch_epoch).await;
                        return AdapterStepOutcome::UncertainAfterDispatch {
                            completed_steps: completed,
                            first_unknown_step: completed,
                            error_code: if matches!(err, AndroidError::Cancelled { .. }) {
                                "control_revoked".to_owned()
                            } else {
                                "android_dispatch_failed".to_owned()
                            },
                            error_message: err.to_string(),
                        };
                    }
                }
            }

            AdapterStepOutcome::Executed {
                completed_steps: completed,
            }
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async move {
            let routers: Vec<(String, Arc<AndroidInputRouter>)> = self
                .sessions
                .lock()
                .values()
                .map(|s| (s.canonical_target_key.clone(), Arc::clone(&s.input)))
                .collect();
            let mut unconfirmed = Vec::new();
            for (target_key, router) in routers {
                if let Some(ctrl) = router.scrcpy_control() {
                    ctrl.revoke_write_epoch();
                }
                let receipt = router.release_all().await;
                if receipt.unknown_delivery {
                    unconfirmed.push(format!(
                        "{target_key} (pointers={}, keys={})",
                        receipt.released_pointer_slots.len(),
                        receipt.released_keycodes.len()
                    ));
                }
            }
            if !unconfirmed.is_empty() {
                return Err(DeviceError::AdapterFailure {
                    message: format!("release_unconfirmed: {}", unconfirmed.join("; ")),
                });
            }
            Ok(())
        })
    }

    fn release_inputs_for_target(
        &self,
        target_key: &str,
        owner_id: Option<&str>,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        let owner = owner_id.map(str::to_owned);
        Box::pin(async move {
            // F01 + A04: Release ONLY the phone session resolving to `key`. When `owner_id` is
            // supplied, release ONLY inputs tagged with that owner's write_epoch so late cleanup
            // for an evicted owner NEVER releases a new owner's held fingers/keys.
            let target_info = {
                let sessions = self.sessions.lock();
                Self::lookup_session(&sessions, &key).map(|s| {
                    let only_epoch = owner
                        .as_deref()
                        .and_then(|oid| s.active_owner_epochs.lock().remove(oid));
                    (
                        s.canonical_target_key.clone(),
                        Arc::clone(&s.input),
                        only_epoch,
                    )
                })
            };
            let Some((canon, router, only_epoch)) = target_info else {
                return Ok(());
            };
            // When owner_id is explicitly specified but never dispatched on this session (or
            // already cleaned up), do NOT blindly tear down another active owner's inputs.
            if owner.is_some() && only_epoch.is_none() {
                return Ok(());
            }
            if owner.is_none()
                && let Some(ctrl) = router.scrcpy_control()
            {
                ctrl.revoke_write_epoch();
            }
            let receipt = router.release_all_for_epoch(only_epoch).await;
            if receipt.unknown_delivery {
                return Err(DeviceError::AdapterFailure {
                    message: format!(
                        "release_unconfirmed:{canon} (pointers={}, keys={})",
                        receipt.released_pointer_slots.len(),
                        receipt.released_keycodes.len()
                    ),
                });
            }
            Ok(())
        })
    }
}
