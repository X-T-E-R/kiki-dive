//! Thin [`DeviceAdapter`] mounting `cua-devices-android` (ADB + scrcpy v4 H.264
//! zero-copy stream + Tier-S VisionGuard + BottomEdgePolicy humanized touch) onto
//! [`crate::DeviceRuntime`].

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cua_contract::{
    MouseButton, PhysicalDomainKey, canonical_domains_for_target, strip_prefix_ascii_ci,
};
use cua_devices_android::adb::{
    AdbDiscoveryOptions, AndroidAdbClient, AndroidTransportKind, resolve_phone_target,
};
use cua_devices_android::error::AndroidError;
use cua_devices_android::input::AndroidInputRouter;
use cua_devices_android::scrcpy::assets::{ScrcpyAssetDiscoveryOptions, resolve_scrcpy_v4_asset};
use cua_devices_android::scrcpy::protocol::{ScrcpyLaunchConfig, has_sps_nalu};
use cua_devices_android::scrcpy::session::{ScrcpyV4Session, SubscriberConfig};
use cua_devices_android::vision_guard::{ForegroundState, VisionGuard, VisionPolicy};
use futures::future::BoxFuture;
use parking_lot::Mutex as SyncMutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, NativeStreamGuard, WriteFence,
};
use crate::adapters::{
    build_target_geometry_full, map_point_to_target_px, transcode_image_bytes_for_observe,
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

/// Configurable gesture and timeout defaults for [`AndroidDeviceAdapter`].
#[derive(Clone, Debug)]
pub struct AndroidAdapterConfig {
    /// Duration (ms) used when translating `ActionStep::Scroll` into an Android swipe.
    pub scroll_duration_ms: u32,
    /// Clipboard/text ACK timeout (ms) forwarded to `AndroidInputRouter::type_text`.
    pub text_ack_timeout_ms: u64,
    /// Forward raw (non-humanized) touch coordinates when `true`.
    pub raw_touch_mode: bool,
    /// Whether `ActionStep::Wake` should also attempt swipe-unlock.
    pub wake_unlock: bool,
}

impl Default for AndroidAdapterConfig {
    fn default() -> Self {
        Self {
            scroll_duration_ms: 280,
            text_ack_timeout_ms: 800,
            raw_touch_mode: false,
            wake_unlock: false,
        }
    }
}

struct ActivePhoneSession {
    canonical_target_key: String,
    transport_serial: String,
    scrcpy: Option<Arc<ScrcpyV4Session>>,
    input: Arc<AndroidInputRouter>,
    wireless_addr: Option<String>,
}

/// Thin Android phone device adapter backed directly by `cua-devices-android`.
pub struct AndroidDeviceAdapter {
    adb: Arc<AsyncMutex<Option<AndroidAdbClient>>>,
    discovery_opts: AdbDiscoveryOptions,
    scrcpy_asset_opts: ScrcpyAssetDiscoveryOptions,
    scrcpy_launch_cfg: ScrcpyLaunchConfig,
    vision_guard: Arc<VisionGuard>,
    config: AndroidAdapterConfig,
    sessions: Arc<SyncMutex<HashMap<String, ActivePhoneSession>>>,
    obs_seq: AtomicU64,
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
        Self {
            adb: Arc::new(AsyncMutex::new(None)),
            discovery_opts: AdbDiscoveryOptions::default(),
            scrcpy_asset_opts: ScrcpyAssetDiscoveryOptions::default(),
            scrcpy_launch_cfg: ScrcpyLaunchConfig::default(),
            vision_guard: Arc::new(VisionGuard::new(VisionPolicy::default())),
            config,
            sessions: Arc::new(SyncMutex::new(HashMap::new())),
            obs_seq: AtomicU64::new(0),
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

    /// Attach a pre-constructed [`ScrcpyV4Session`] onto a target session (useful in
    /// deterministic scrcpy H.264 stream recovery tests without needing a physical phone).
    pub fn attach_scrcpy_session_for_test(
        &self,
        target_key: &str,
        transport_serial: impl Into<String>,
        adb: AndroidAdbClient,
        scrcpy: Arc<ScrcpyV4Session>,
    ) {
        let serial = transport_serial.into();
        let canonical_target_key = format!("phone:{serial}");
        let ctrl = scrcpy.control().cloned();
        let input = Arc::new(AndroidInputRouter::new(serial.clone(), adb, ctrl));
        self.sessions.lock().insert(
            target_key.to_owned(),
            ActivePhoneSession {
                canonical_target_key,
                transport_serial: serial,
                scrcpy: Some(scrcpy),
                input,
                wireless_addr: None,
            },
        );
    }

    #[must_use]
    pub fn vision_guard(&self) -> Arc<VisionGuard> {
        Arc::clone(&self.vision_guard)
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
        if let Some((resolved_key, serial)) = self
            .sessions
            .lock()
            .get(canonical_key)
            .map(|s| (s.canonical_target_key.clone(), s.transport_serial.clone()))
        {
            return Ok((resolved_key, serial, None));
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

    /// Map a logical key name to an Android `KEYCODE_*` string.
    ///
    /// Accepts explicit `KEYCODE_*` tokens, standard aliases, and single ASCII alphanumeric
    /// characters; rejects unknown keys honestly instead of sending `KEYCODE_UNKNOWN` (F08).
    fn key_name_to_android_keycode(key: &str) -> Result<String, String> {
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
            return Ok(upper);
        }
        let mapped = match trimmed.to_ascii_lowercase().as_str() {
            "home" => Some("KEYCODE_HOME"),
            "back" | "escape" | "esc" => Some("KEYCODE_BACK"),
            "enter" | "return" => Some("KEYCODE_ENTER"),
            "backspace" | "del" => Some("KEYCODE_DEL"),
            "delete" | "forward_del" => Some("KEYCODE_FORWARD_DEL"),
            "tab" => Some("KEYCODE_TAB"),
            "space" => Some("KEYCODE_SPACE"),
            "up" | "arrowup" => Some("KEYCODE_DPAD_UP"),
            "down" | "arrowdown" => Some("KEYCODE_DPAD_DOWN"),
            "left" | "arrowleft" => Some("KEYCODE_DPAD_LEFT"),
            "right" | "arrowright" => Some("KEYCODE_DPAD_RIGHT"),
            "volumeup" | "vol_up" => Some("KEYCODE_VOLUME_UP"),
            "volumedown" | "vol_down" => Some("KEYCODE_VOLUME_DOWN"),
            "power" => Some("KEYCODE_POWER"),
            "recents" | "appswitch" => Some("KEYCODE_APP_SWITCH"),
            "menu" => Some("KEYCODE_MENU"),
            "search" => Some("KEYCODE_SEARCH"),
            "pageup" => Some("KEYCODE_PAGE_UP"),
            "pagedown" => Some("KEYCODE_PAGE_DOWN"),
            _ => None,
        };
        if let Some(kc) = mapped {
            return Ok(kc.to_owned());
        }
        if trimmed.len() == 1 {
            let ch = trimmed.as_bytes()[0];
            if ch.is_ascii_alphabetic() {
                return Ok(format!("KEYCODE_{}", (ch as char).to_ascii_uppercase()));
            }
            if ch.is_ascii_digit() {
                return Ok(format!("KEYCODE_{}", ch as char));
            }
        }
        Err(format!("unsupported Android key '{trimmed}'"))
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
        let has_live_scrcpy = self
            .sessions
            .lock()
            .get(target_key)
            .and_then(|s| s.scrcpy.as_ref())
            .is_some_and(|s| !s.is_closed());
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
                .sessions
                .lock()
                .get(target_key)
                .and_then(|s| s.scrcpy.as_ref())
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
        self.sessions
            .lock()
            .get(target_key)
            .map(|s| canonical_domains_for_target(&s.canonical_target_key))
    }

    fn has_active_session(&self, target_key: &str) -> bool {
        self.sessions.lock().contains_key(target_key)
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
                .discover_canonical_devices(cancel)
                .await
                .map_err(Self::map_android_error)?;
            let active_serials: HashMap<String, String> = self
                .sessions
                .lock()
                .iter()
                .map(|(k, v)| (k.clone(), v.transport_serial.clone()))
                .collect();

            let mut out = Vec::new();
            for dev in devices {
                let any_online = dev.is_online();
                let active_live = active_serials.get(&dev.target_key);
                let transport = if dev
                    .endpoints
                    .iter()
                    .any(|e| e.transport == AndroidTransportKind::Usb && e.state.is_online())
                {
                    "usb"
                } else {
                    "wireless"
                };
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
                let geom = dev.display_size.map(|(w, h)| {
                    build_target_geometry_full(w, h, (w, h), (0, 0), None, 0, 160.0, None, 1)
                });
                let phase = if any_online {
                    ConnectionPhase::Ready
                } else {
                    ConnectionPhase::Detached
                };
                let (usable, blocked) = if any_online {
                    (
                        vec![
                            "observe".to_owned(),
                            "act".to_owned(),
                            "stream".to_owned(),
                            "shell".to_owned(),
                        ],
                        BTreeMap::new(),
                    )
                } else {
                    let mut b = BTreeMap::new();
                    b.insert("observe".to_owned(), "device_offline".to_owned());
                    b.insert("act".to_owned(), "device_offline".to_owned());
                    (vec!["connect".to_owned(), "pair".to_owned()], b)
                };
                let preferred_serial = dev.preferred_online_serial().map(str::to_owned);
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
                        reason: None,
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

            let (canonical_target_key, transport_serial, wireless_addr, transport_label, discovered_dims) =
                if let Some(addr) = ctx.address.as_deref().filter(|s| !s.trim().is_empty()) {
                    let receipt = adb
                        .connect_wireless(addr, cancel.clone())
                        .await
                        .map_err(Self::map_android_error)?;
                    let canon = format!("phone:{}", receipt.address);
                    (canon, receipt.address.clone(), Some(receipt.address), "wireless", None)
                } else {
                    // S03 + F06: Resolve via donor `discover_canonical_devices` + `resolve_phone_target`
                    // so offline/missing/ambiguous targets fail honestly instead of silently attaching
                    // a nonexistent serial into the USB map.
                    let (resolved_key, serial, dims) = self
                        .resolve_verified_transport_serial(&adb, &key, cancel.clone())
                        .await?;
                    adb.attach_usb_session(&serial);
                    (resolved_key, serial, None, "usb", dims)
                };

            if cancel.is_cancelled() {
                if let Some(ref addr) = wireless_addr {
                    let _ = adb.disconnect_wireless(addr, CancellationToken::new()).await;
                } else {
                    let _ = adb.detach_usb_session(&transport_serial);
                }
                return Err(DeviceError::Cancelled {
                    reason: "android connect cancelled".to_owned(),
                });
            }

            let display_res = adb
                .query_display_size(&transport_serial, cancel.clone())
                .await;
            let scrcpy = if let Ok(asset) = resolve_scrcpy_v4_asset(&self.scrcpy_asset_opts) {
                ScrcpyV4Session::start_device_session(
                    &adb,
                    &transport_serial,
                    &asset.path,
                    self.scrcpy_launch_cfg.clone(),
                    cancel.clone(),
                )
                .await
                .ok()
                .map(Arc::new)
            } else {
                None
            };

            if cancel.is_cancelled() {
                if let Some(s) = scrcpy {
                    s.shutdown().await;
                }
                if let Some(ref addr) = wireless_addr {
                    let _ = adb.disconnect_wireless(addr, CancellationToken::new()).await;
                } else {
                    let _ = adb.detach_usb_session(&transport_serial);
                }
                return Err(DeviceError::Cancelled {
                    reason: "android connect cancelled".to_owned(),
                });
            }

            // F06: Require real live verification — if both display query and scrcpy failed
            // and discovery had no display geometry, fail honestly instead of faking Ready.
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
                if let Some(ref addr) = wireless_addr {
                    let _ = adb.disconnect_wireless(addr, CancellationToken::new()).await;
                } else {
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
            let input = Arc::new(AndroidInputRouter::new(
                transport_serial.clone(),
                adb.clone(),
                scrcpy_ctrl,
            ));

            let geom = display.map(|(w, h)| {
                build_target_geometry_full(w, h, (w, h), (0, 0), None, 0, 160.0, None, 1)
            });
            let transport = if scrcpy.is_some() {
                format!("{transport_label}+scrcpy-v4")
            } else {
                format!("{transport_label}+adb")
            };

            let replaced = self.sessions.lock().insert(
                key,
                ActivePhoneSession {
                    canonical_target_key,
                    transport_serial: transport_serial.clone(),
                    scrcpy,
                    input,
                    wireless_addr,
                },
            );
            if let Some(old_scrcpy) = replaced.and_then(|s| s.scrcpy) {
                old_scrcpy.shutdown().await;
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
                usable_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                    "shell".to_owned(),
                ],
                blocked_by: BTreeMap::new(),
            })
        })
    }

    fn disconnect(
        &self,
        target_key: &str,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            let removed = self.sessions.lock().remove(&key);
            if let Some(sess) = removed {
                let _ = sess.input.release_all().await;
                if let Some(scrcpy) = sess.scrcpy {
                    scrcpy.shutdown().await;
                }
                if let Some(adb) = self.resolve_adb().await {
                    if let Some(addr) = sess.wireless_addr {
                        let _ = adb.disconnect_wireless(&addr, cancel).await;
                    } else {
                        let _ = adb.detach_usb_session(&sess.transport_serial);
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
            let (_resolved, serial, _) = self
                .resolve_verified_transport_serial(&adb, &key, cancel.clone())
                .await?;

            // S03: Query primary display foreground state via donor
            // `AndroidAdbClient::current_foreground` (which scopes to `mDisplayId=0`
            // and distinguishes `mCurrentFocus` vs `mFocusedApp` transitions).
            let fg = if opts.include_accessibility || !opts.passive {
                adb.current_foreground(&serial, cancel.clone())
                    .await
                    .unwrap_or(ForegroundState::Unknown)
            } else {
                ForegroundState::Unknown
            };
            if opts.include_accessibility {
                self.vision_guard
                    .check_a11y_allowed(&fg)
                    .map_err(Self::map_android_error)?;
            }

            let shot = adb
                .screenshot_png(&serial, cancel)
                .await
                .map_err(Self::map_android_error)?;
            let (encoded, src_w, src_h) =
                transcode_image_bytes_for_observe(&shot.png_bytes, &opts)?;
            let geometry = build_target_geometry_full(
                src_w,
                src_h,
                (src_w, src_h),
                (0, 0),
                None,
                0,
                160.0,
                None,
                1,
            );
            let obs_id = if opts.passive {
                self.obs_seq.load(Ordering::Relaxed)
            } else {
                self.obs_seq.fetch_add(1, Ordering::Relaxed) + 1
            };
            Ok(AdapterObserveOutput {
                observation_id: obs_id,
                source_seq: obs_id,
                captured_at_ms: now_unix_ms(),
                encoding: encoded.encoding,
                width: encoded.width,
                height: encoded.height,
                geometry,
                bytes: encoded.bytes,
                pointer: None,
                active_window_title: fg.package().map(str::to_owned),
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
        let scrcpy = self
            .sessions
            .lock()
            .get(&key)
            .and_then(|s| s.scrcpy.clone())
            .filter(|s| !s.is_closed());
        let Some(scrcpy) = scrcpy else {
            return false;
        };

        tokio::spawn(async move {
            // F04: Move RAII guard into spawned push task so exiting clears the runtime slot.
            let _guard = guard;
            let mut sub = scrcpy.subscribe_video(SubscriberConfig::default());
            let sub_change = screen_hub.subscriber_change_notify(&key);
            let current_geom_rev = geometry_rev.max(1);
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
                    let _ = screen_hub.emit_lost(&key, "scrcpy_stream_closed");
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
        let cfg = self.config.clone();

        Box::pin(async move {
            let Some(adb) = self.resolve_adb().await else {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "adb_unavailable".to_owned(),
                    error_message: "adb executable not found on this host".to_owned(),
                };
            };
            let (serial, input) = {
                let existing = self
                    .sessions
                    .lock()
                    .get(&key)
                    .map(|s| (s.transport_serial.clone(), Arc::clone(&s.input)));
                if let Some(pair) = existing {
                    pair
                } else {
                    match self
                        .resolve_verified_transport_serial(&adb, &key, cancel.clone())
                        .await
                    {
                        Ok((_, serial, _)) => {
                            let router = Arc::new(AndroidInputRouter::new(
                                serial.clone(),
                                adb.clone(),
                                None,
                            ));
                            (serial, router)
                        }
                        Err(err) => {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: 0,
                                error_code: "target_not_found".to_owned(),
                                error_message: err.to_string(),
                            };
                        }
                    }
                }
            };

            let (sw, sh) = (geom.source_px.0.max(1), geom.source_px.1.max(1));
            let mut completed = 0usize;

            for step in &steps_vec {
                if cancel.is_cancelled() {
                    let _ = input.release_all().await;
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "cancelled".to_owned(),
                        error_message: "Android action batch cancelled".to_owned(),
                    };
                }
                if let Some(ref f) = fence
                    && let Err(err) = f.verify_live()
                {
                    let _ = input.release_all().await;
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "lease_revoked".to_owned(),
                        error_message: err.to_string(),
                    };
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
                                let _ = input.release_all().await;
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
                        let _ = input.release_all().await;
                        Ok(())
                    }
                    ActionStep::Click { x, y, count, .. } => {
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        let mut r = Ok(());
                        for _ in 0..(*count).max(1) {
                            if cancel.is_cancelled() {
                                r = Err(AndroidError::Cancelled {
                                    operation: "android_tap".to_owned(),
                                });
                                break;
                            }
                            if let Err(e) = input
                                .tap(px, py, sw, sh, None, cfg.raw_touch_mode, cancel.clone())
                                .await
                            {
                                r = Err(e);
                                break;
                            }
                        }
                        r
                    }
                    ActionStep::LongPress { x, y, duration_ms } => {
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        input
                            .long_press(
                                px,
                                py,
                                sw,
                                sh,
                                (*duration_ms).min(u64::from(u32::MAX)) as u32,
                                cfg.raw_touch_mode,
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
                        input
                            .swipe(
                                sx,
                                sy,
                                ex,
                                ey,
                                sw,
                                sh,
                                duration_ms.map(|d| d.min(u64::from(u32::MAX)) as u32),
                                None,
                                cfg.raw_touch_mode,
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
                        let (sx, sy) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        let ex = (sx - delta_x.round() as i32).clamp(0, sw as i32 - 1);
                        let ey = (sy - delta_y.round() as i32).clamp(0, sh as i32 - 1);
                        input
                            .swipe(
                                sx,
                                sy,
                                ex,
                                ey,
                                sw,
                                sh,
                                Some(cfg.scroll_duration_ms),
                                None,
                                cfg.raw_touch_mode,
                                cancel.clone(),
                            )
                            .await
                            .map(|_| ())
                    }
                    ActionStep::Type { text, submit } => {
                        match input
                            .type_text(
                                text,
                                false,
                                Duration::from_millis(cfg.text_ack_timeout_ms),
                                cancel.clone(),
                            )
                            .await
                        {
                            Ok(_) if *submit => {
                                adb.input_keyevent(&serial, "KEYCODE_ENTER", cancel.clone())
                                    .await
                            }
                            Ok(_) => Ok(()),
                            Err(e) => Err(e),
                        }
                    }
                    ActionStep::Key { keys } => {
                        let mut r = Ok(());
                        for k in keys {
                            let kc = match Self::key_name_to_android_keycode(k) {
                                Ok(v) => v,
                                Err(msg) => {
                                    r = Err(AndroidError::InvalidArguments(msg));
                                    break;
                                }
                            };
                            if let Err(e) = adb.input_keyevent(&serial, &kc, cancel.clone()).await {
                                r = Err(e);
                                break;
                            }
                        }
                        r
                    }
                    ActionStep::Wake => adb
                        .wake(&serial, cfg.wake_unlock, cancel.clone())
                        .await
                        .map(|_| ()),
                    ActionStep::Sleep => adb.sleep(&serial, cancel.clone()).await.map(|_| ()),
                    ActionStep::Launch { value } => {
                        adb.launch_app(&serial, value, cancel.clone()).await
                    }
                    ActionStep::OpenUrl { value } => {
                        adb.open_url(&serial, value, cancel.clone()).await
                    }
                    ActionStep::Shell { argv, root } => {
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
                    Err(err) => {
                        let _ = input.release_all().await;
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
            let routers: Vec<Arc<AndroidInputRouter>> = self
                .sessions
                .lock()
                .values()
                .map(|s| Arc::clone(&s.input))
                .collect();
            for router in routers {
                let _ = router.release_all().await;
            }
            Ok(())
        })
    }

    fn release_inputs_for_target(
        &self,
        target_key: &str,
        _owner_id: Option<&str>,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        let key = target_key.to_owned();
        Box::pin(async move {
            // F01: Release ONLY the phone session(s) resolving to `key` (covering both
            // direct key match and alias/canonical `phone:<serial>` match).
            let routers: Vec<Arc<AndroidInputRouter>> = {
                let sessions = self.sessions.lock();
                if let Some(s) = sessions.get(&key) {
                    vec![Arc::clone(&s.input)]
                } else {
                    sessions
                        .values()
                        .filter(|s| {
                            s.canonical_target_key == key
                                || format!("phone:{}", s.transport_serial) == key
                        })
                        .map(|s| Arc::clone(&s.input))
                        .collect()
                }
            };
            for router in routers {
                let _ = router.release_all().await;
            }
            Ok(())
        })
    }
}
