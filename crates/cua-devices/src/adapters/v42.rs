//! Thin [`DeviceAdapter`] mounting `cua-devices-remote::v42` (Vibe42 remote desktop
//! control + H.264 Annex-B `v42 desktop stream`) onto [`crate::DeviceRuntime`].

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use cua_contract::{MouseButton, canonical_domains_for_target, strip_prefix_ascii_ci};
use cua_devices_remote::error::RemoteDriverError;
use cua_devices_remote::v42::{
    V42CliProbe, V42ComputerCatalog, V42ControlConfig, V42ControlSession, V42DesktopStream,
    V42GlobalOptions, V42StreamConfig, list_computers,
};
use futures::future::BoxFuture;
use parking_lot::Mutex as SyncMutex;
use tokio_util::sync::CancellationToken;

use crate::adapter::{
    AdapterConnectContext, AdapterConnectOutput, AdapterObserveOutput, AdapterStepOutcome,
    DeviceAdapter, NativeStreamGuard, WriteFence,
};
use crate::adapters::{
    build_target_geometry, map_point_to_target_px, transcode_image_bytes_for_observe,
};
use crate::model::{
    ActionStep, CapabilityState, ConnectionPhase, ConnectionState, ControlState, CoordinateMode,
    DeviceError, DeviceKind, FrameTransform, ObserveOptions, TargetGeometry, TargetOrigin,
    TargetPresence, TargetRecord, now_unix_ms,
};
use crate::stream::{
    MediaKind, ScreenFrameHeader, ScreenFramePacket, ScreenHub, generation_to_wire_epoch,
    media_flags,
};

/// Configurable runtime budgets for [`V42DeviceAdapter`].
#[derive(Clone, Debug)]
pub struct V42AdapterConfig {
    /// Timeout for `v42 computer list` discovery calls (milliseconds).
    pub list_timeout_ms: u64,
    /// Interpolation step count for `v42` drag operations.
    pub default_drag_steps: u32,
}

impl Default for V42AdapterConfig {
    fn default() -> Self {
        Self {
            list_timeout_ms: 8_000,
            default_drag_steps: 10,
        }
    }
}

#[derive(Clone)]
struct LiveV42Session {
    context: V42GlobalOptions,
    computer_id: String,
    session: Arc<V42ControlSession>,
}

/// Thin Vibe42 remote desktop adapter delegating CLI probing, NDJSON control,
/// and H.264 Annex-B desktop streaming directly to `cua-devices-remote::v42`.
pub struct V42DeviceAdapter {
    probe: V42CliProbe,
    global_opts: V42GlobalOptions,
    config: V42AdapterConfig,
    /// Donor-parsed catalog mapping `target_id -> (V42GlobalOptions, computer_id)` (S06).
    known_targets: Arc<SyncMutex<HashMap<String, (V42GlobalOptions, String)>>>,
    sessions: Arc<SyncMutex<HashMap<String, LiveV42Session>>>,
    obs_seq: AtomicU64,
}

impl Default for V42DeviceAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl V42DeviceAdapter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(
            V42CliProbe::new(),
            V42GlobalOptions::default(),
            V42AdapterConfig::default(),
        )
    }

    #[must_use]
    pub fn with_probe(probe: V42CliProbe, global_opts: V42GlobalOptions) -> Self {
        Self::with_config(probe, global_opts, V42AdapterConfig::default())
    }

    #[must_use]
    pub fn with_config(
        probe: V42CliProbe,
        global_opts: V42GlobalOptions,
        config: V42AdapterConfig,
    ) -> Self {
        Self {
            probe,
            global_opts,
            config,
            known_targets: Arc::new(SyncMutex::new(HashMap::new())),
            sessions: Arc::new(SyncMutex::new(HashMap::new())),
            obs_seq: AtomicU64::new(0),
        }
    }

    /// Attach a pre-constructed [`V42ControlSession`] (e.g. backed by `tokio::io::duplex`
    /// via `V42ControlSession::from_stdio`) for deterministic contract testing without
    /// spawning an external `v42` CLI process.
    pub fn attach_session_for_test(
        &self,
        target_key: &str,
        computer_id: impl Into<String>,
        session: Arc<V42ControlSession>,
    ) {
        let cid = computer_id.into();
        let ctx = self.global_opts.clone();
        self.known_targets
            .lock()
            .insert(target_key.to_owned(), (ctx.clone(), cid.clone()));
        self.sessions.lock().insert(
            target_key.to_owned(),
            LiveV42Session {
                context: ctx,
                computer_id: cid,
                session,
            },
        );
    }

    /// Resolve the donor `(V42GlobalOptions, computer_id)` pair for `target_key` (S06).
    ///
    /// Uses the donor-discovered catalog first; for directly addressed canonical keys
    /// matching `RemoteTargetKey::V42Desktop::canonical_id` (`v42:[<namespace>/]<computer_id>:desktop`),
    /// reconstructs the exact namespace options (`profile:`, `team:`, `companion:`, `data_dir:`)
    /// and pure `computer_id` without guessing by last colon.
    fn resolve_context_and_computer_id(
        &self,
        target_key: &str,
    ) -> Result<(V42GlobalOptions, String), DeviceError> {
        if let Some(live) = self.sessions.lock().get(target_key) {
            return Ok((live.context.clone(), live.computer_id.clone()));
        }
        if let Some(known) = self.known_targets.lock().get(target_key) {
            return Ok(known.clone());
        }

        let rest = strip_prefix_ascii_ci(target_key, "v42:").ok_or_else(|| {
            DeviceError::InvalidRequest {
                message: format!("invalid V42 target key '{target_key}'"),
            }
        })?;
        let body = rest.trim();
        let without_suffix = body.strip_suffix(":desktop").unwrap_or(body).trim();
        if without_suffix.is_empty() {
            return Err(DeviceError::InvalidRequest {
                message: format!("empty V42 computer_id in '{target_key}'"),
            });
        }

        let mut opts = self.global_opts.clone();
        let computer_id = if let Some((ns_part, comp_part)) = without_suffix.rsplit_once('/') {
            let comp = comp_part.trim();
            if comp.is_empty() {
                return Err(DeviceError::InvalidRequest {
                    message: format!("empty V42 computer_id in '{target_key}'"),
                });
            }
            for segment in ns_part.split('|').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(v) = segment.strip_prefix("profile:") {
                    opts.profile = Some(v.to_owned());
                } else if let Some(v) = segment.strip_prefix("team:") {
                    opts.team_id = Some(v.to_owned());
                } else if let Some(v) = segment.strip_prefix("companion:") {
                    opts.companion_root = Some(v.to_owned());
                } else if let Some(v) = segment.strip_prefix("data_dir:") {
                    opts.data_dir = Some(v.to_owned());
                } else {
                    return Err(DeviceError::InvalidRequest {
                        message: format!(
                            "unrecognized V42 namespace qualifier '{segment}' in '{target_key}'"
                        ),
                    });
                }
            }
            comp.to_owned()
        } else {
            without_suffix.to_owned()
        };

        Ok((opts, computer_id))
    }

    fn map_button(button: MouseButton) -> &'static str {
        match button {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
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
}

impl DeviceAdapter for V42DeviceAdapter {
    fn adapter_id(&self) -> &'static str {
        "v42-desktop"
    }

    fn capabilities(&self) -> &'static [&'static str] {
        &["remote.v42.v1"]
    }

    fn owns_target(&self, target_key: &str) -> bool {
        strip_prefix_ascii_ci(target_key, "v42:").is_some()
    }

    fn supported_codecs(&self) -> &'static [MediaKind] {
        &[MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png]
    }

    fn supported_codecs_for_target(&self, target_key: &str) -> Vec<MediaKind> {
        if self.has_active_session(target_key) {
            vec![MediaKind::H264AnnexB, MediaKind::Jpeg, MediaKind::Png]
        } else {
            vec![MediaKind::Jpeg, MediaKind::Png]
        }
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
                    reason: "v42 discover cancelled".to_owned(),
                });
            }
            let info = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DeviceError::Cancelled {
                        reason: "v42 probe cancelled".to_owned(),
                    });
                }
                res = self.probe.probe() => match res {
                    Ok(info) => info,
                    // Clean hosts without `v42` CLI installed legitimately have zero V42 targets.
                    Err(RemoteDriverError::NotFound(_)) => return Ok(Vec::new()),
                    // Real CLI failure (auth/broken binary/exec error) must NOT masquerade as an empty catalog (F06).
                    Err(err) => return Err(Self::map_remote_error(err)),
                },
            };
            let computers = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DeviceError::Cancelled {
                        reason: "v42 list_computers cancelled".to_owned(),
                    });
                }
                res = list_computers(
                    std::path::Path::new(&info.path),
                    &self.global_opts,
                    self.config.list_timeout_ms,
                ) => res.map_err(Self::map_remote_error)?,
            };

            let catalog = V42ComputerCatalog::from_records(computers);
            let mut known_updates = Vec::new();
            let mut out = Vec::new();
            for comp in catalog.records() {
                if !comp.has_desktop {
                    continue;
                }
                let key = comp.target_id();
                known_updates.push((key.clone(), (comp.context.clone(), comp.computer_id.clone())));

                let live_opt = self.sessions.lock().get(&key).cloned();
                let (presence, phase, generation, live_ref, usable, blocked, geom) =
                    if let Some(live) = live_opt {
                        if live.session.is_closed().await {
                            // F06: Prune dead closed session instead of projecting Ready.
                            self.sessions.lock().remove(&key);
                            let mut b = BTreeMap::new();
                            b.insert("observe".to_owned(), "session_closed".to_owned());
                            b.insert("act".to_owned(), "session_closed".to_owned());
                            (
                                TargetPresence::Offline,
                                ConnectionPhase::Lost,
                                0,
                                None,
                                vec!["connect".to_owned()],
                                b,
                                None,
                            )
                        } else {
                            let control_enabled = live.session.is_control_enabled().await;
                            let mut usable = vec!["observe".to_owned(), "stream".to_owned()];
                            let mut blocked = BTreeMap::new();
                            if control_enabled == Some(false) {
                                blocked.insert(
                                    "act".to_owned(),
                                    "remote_control_disabled".to_owned(),
                                );
                            } else {
                                usable.push("act".to_owned());
                            }
                            let geom = live.session.last_status().await.and_then(|v| {
                                let w = v.get("width").and_then(|x| x.as_u64()).map(|x| x as u32)?;
                                let h = v.get("height").and_then(|x| x.as_u64()).map(|x| x as u32)?;
                                (w > 0 && h > 0)
                                    .then(|| build_target_geometry(w, h, (0, 0), None, 1))
                            });
                            (
                                TargetPresence::Online,
                                ConnectionPhase::Ready,
                                1,
                                Some(comp.computer_id.clone()),
                                usable,
                                blocked,
                                geom,
                            )
                        }
                    } else if comp.online {
                        let mut b = BTreeMap::new();
                        b.insert("observe".to_owned(), "not_connected".to_owned());
                        b.insert("act".to_owned(), "not_connected".to_owned());
                        (
                            TargetPresence::Configured,
                            ConnectionPhase::Detached,
                            0,
                            None,
                            vec!["connect".to_owned()],
                            b,
                            None,
                        )
                    } else {
                        let mut b = BTreeMap::new();
                        b.insert("connect".to_owned(), "computer_offline".to_owned());
                        (
                            TargetPresence::Offline,
                            ConnectionPhase::Detached,
                            0,
                            None,
                            Vec::new(),
                            b,
                            None,
                        )
                    };

                out.push(TargetRecord {
                    key: key.clone(),
                    aliases: vec![comp.computer_id.clone()],
                    kind: DeviceKind::V42Desktop,
                    label: if comp.label.trim().is_empty() {
                        key.clone()
                    } else {
                        comp.label.clone()
                    },
                    origin: TargetOrigin::Discovered,
                    saved: false,
                    endpoints: Vec::new(),
                    presence,
                    connection: ConnectionState {
                        phase,
                        generation,
                        live_ref,
                        transport: Some("v42-cli".to_owned()),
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
                    input_domains: canonical_domains_for_target(&key),
                    control: ControlState::default(),
                    revision: 0,
                });
            }

            {
                let mut known = self.known_targets.lock();
                for (k, v) in known_updates {
                    known.insert(k, v);
                }
            }
            Ok(out)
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
                    reason: "v42 connect cancelled".to_owned(),
                });
            }
            let (context, computer_id) = self.resolve_context_and_computer_id(&key)?;
            let info = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DeviceError::Cancelled {
                        reason: "v42 probe cancelled".to_owned(),
                    });
                }
                res = self.probe.probe() => res.map_err(Self::map_remote_error)?,
            };

            let mut cfg = V42ControlConfig::new(&computer_id);
            cfg.context = context.clone();
            let session = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DeviceError::Cancelled {
                        reason: "v42 control connect cancelled".to_owned(),
                    });
                }
                res = V42ControlSession::connect(&info, &cfg) => Arc::new(res.map_err(Self::map_remote_error)?),
            };

            if let Some(secret) = ctx.secret {
                let unlock_res = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = session.disconnect().await;
                        return Err(DeviceError::Cancelled {
                            reason: "v42 unlock cancelled".to_owned(),
                        });
                    }
                    res = session.unlock(secret.as_str()) => res,
                };
                if let Err(err) = unlock_res {
                    let _ = session.disconnect().await;
                    return Err(Self::map_remote_error(err));
                }
            }

            let status = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = session.disconnect().await;
                    return Err(DeviceError::Cancelled {
                        reason: "v42 status check cancelled".to_owned(),
                    });
                }
                res = session.status() => match res {
                    Ok(v) => Some(v),
                    Err(err) => {
                        let _ = session.disconnect().await;
                        return Err(Self::map_remote_error(err));
                    }
                },
            };

            if cancel.is_cancelled() {
                let _ = session.disconnect().await;
                return Err(DeviceError::Cancelled {
                    reason: "v42 connect cancelled".to_owned(),
                });
            }

            // F06: Verify session is genuinely open and project real `control` flag.
            if session.is_closed().await {
                let reason = session
                    .closed_reason()
                    .await
                    .unwrap_or_else(|| "v42 session closed during connect".to_owned());
                return Err(DeviceError::AdapterFailure { message: reason });
            }
            let control_enabled = session.is_control_enabled().await;
            let mut usable_caps = vec!["observe".to_owned(), "stream".to_owned()];
            let mut blocked_by = BTreeMap::new();
            if control_enabled == Some(false) {
                blocked_by.insert("act".to_owned(), "remote_control_disabled".to_owned());
            } else {
                usable_caps.push("act".to_owned());
            }

            let geom = status.as_ref().and_then(|v| {
                let w = v.get("width").and_then(|x| x.as_u64()).map(|x| x as u32)?;
                let h = v.get("height").and_then(|x| x.as_u64()).map(|x| x as u32)?;
                (w > 0 && h > 0).then(|| build_target_geometry(w, h, (0, 0), None, 1))
            });
            self.known_targets
                .lock()
                .insert(key.clone(), (context.clone(), computer_id.clone()));
            self.sessions.lock().insert(
                key,
                LiveV42Session {
                    context,
                    computer_id: computer_id.clone(),
                    session,
                },
            );
            Ok(AdapterConnectOutput {
                live_ref: Some(computer_id),
                transport: "v42-cli".to_owned(),
                geometry: geom,
                supported_caps: vec![
                    "observe".to_owned(),
                    "act".to_owned(),
                    "stream".to_owned(),
                ],
                usable_caps,
                blocked_by,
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
            let live = self.sessions.lock().remove(&key);
            if let Some(live) = live {
                let _ = live.session.disconnect().await;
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
                    reason: "v42 observe cancelled".to_owned(),
                });
            }
            let live = self
                .sessions
                .lock()
                .get(&key)
                .cloned()
                .ok_or_else(|| DeviceError::TargetNotFound {
                    target: key.clone(),
                })?;
            if live.session.is_closed().await {
                self.sessions.lock().remove(&key);
                return Err(DeviceError::AdapterFailure {
                    message: format!("V42 session '{key}' is closed"),
                });
            }
            let val = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(DeviceError::Cancelled {
                        reason: "v42 screenshot cancelled".to_owned(),
                    });
                }
                res = live.session.screenshot() => res.map_err(Self::map_remote_error)?,
            };
            let raw_bytes = if let Some(b64) = val
                .get("data")
                .or_else(|| val.get("image"))
                .or_else(|| val.get("png_base64"))
                .and_then(|v| v.as_str())
            {
                let stripped = b64.split_once(',').map_or(b64, |(_, tail)| tail);
                base64::engine::general_purpose::STANDARD
                    .decode(stripped)
                    .map_err(|e| DeviceError::AdapterFailure {
                        message: format!("invalid base64 in V42 screenshot: {e}"),
                    })?
            } else if let Some(path) = val.get("path").and_then(|v| v.as_str()) {
                tokio::fs::read(path)
                    .await
                    .map_err(|e| DeviceError::AdapterFailure {
                        message: format!("failed to read V42 screenshot path '{path}': {e}"),
                    })?
            } else {
                return Err(DeviceError::AdapterFailure {
                    message: "V42 screenshot response did not contain image data or path"
                        .to_owned(),
                });
            };

            let (encoded, src_w, src_h) = transcode_image_bytes_for_observe(&raw_bytes, &opts)?;
            let geometry = build_target_geometry(src_w, src_h, (0, 0), None, 1);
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
        if codec != MediaKind::H264AnnexB {
            return false;
        }
        // Only start native H.264 stream when a live session exists (F05), and use the
        // exact donor `(context, computer_id)` from `resolve_context_and_computer_id` (S06).
        let Some(live) = self.sessions.lock().get(target_key).cloned() else {
            return false;
        };
        let probe = self.probe.clone();
        let key = target_key.to_owned();
        tokio::spawn(async move {
            let _guard = guard;
            let info = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = probe.probe() => match res {
                    Ok(i) => i,
                    Err(_) => {
                        let _ = screen_hub.emit_lost(&key, "v42_cli_unavailable");
                        return;
                    }
                },
            };
            let mut cfg = V42StreamConfig::new(&live.computer_id);
            cfg.context = live.context.clone();
            let mut stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                res = V42DesktopStream::spawn(&info, &cfg) => match res {
                    Ok(s) => s,
                    Err(_) => {
                        let _ = screen_hub.emit_lost(&key, "v42_stream_spawn_failed");
                        return;
                    }
                },
            };

            let sub_change = screen_hub.subscriber_change_notify(&key);
            let mut frame_seq = 0u32;
            while !cancel.is_cancelled()
                && screen_hub.subscriber_count_for_codec(&key, MediaKind::H264AnnexB) > 0
            {
                // F03: Allocate capture-start watermark BEFORE awaiting upstream access units.
                let capture_seq = screen_hub.begin_capture(&key);
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    // F04: Wake immediately when last H.264 subscriber closes even if idle.
                    _ = sub_change.notified() => {
                        if screen_hub.subscriber_count_for_codec(&key, MediaKind::H264AnnexB) == 0 {
                            break;
                        }
                        continue;
                    }
                    res = stream.next_access_units() => res,
                };
                match next {
                    Ok(units) => {
                        if units.is_empty() && stream.is_closed() {
                            let _ = screen_hub.emit_lost(&key, "v42_stream_eof");
                            break;
                        }
                        for au in units {
                            frame_seq = frame_seq.wrapping_add(1);
                            let mut flags = 0u16;
                            if au.keyframe || au.has_idr {
                                flags |= media_flags::KEYFRAME;
                            }
                            if au.has_sps && au.has_pps {
                                flags |= media_flags::CONFIG;
                            }
                            let hdr = ScreenFrameHeader::new(
                                MediaKind::H264AnnexB,
                                flags,
                                generation_to_wire_epoch(generation),
                                geometry_rev,
                                frame_seq,
                                0,
                                now_unix_ms().saturating_mul(1000),
                            );
                            screen_hub.publish_frame_for_generation_with_capture(
                                &key,
                                generation,
                                capture_seq,
                                None,
                                ScreenFramePacket {
                                    header: hdr,
                                    payload: Arc::from(au.annex_b),
                                },
                            );
                        }
                    }
                    Err(_) => {
                        let _ = screen_hub.emit_lost(&key, "v42_stream_error");
                        break;
                    }
                }
            }
            stream.disconnect().await;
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
        let default_drag_steps = self.config.default_drag_steps.max(1);

        Box::pin(async move {
            let Some(live) = self.sessions.lock().get(&key).cloned() else {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "target_not_found".to_owned(),
                    error_message: format!("no active V42 control session for '{key}'"),
                };
            };
            let session = live.session;
            if session.is_closed().await {
                self.sessions.lock().remove(&key);
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "session_closed".to_owned(),
                    error_message: format!("V42 control session '{key}' is closed"),
                };
            }
            if session.is_control_enabled().await == Some(false) {
                return AdapterStepOutcome::FailedBeforeDispatch {
                    completed_steps: 0,
                    error_code: "remote_control_disabled".to_owned(),
                    error_message: format!("V42 desktop '{key}' has remote control disabled"),
                };
            }

            let mut completed = 0usize;
            for step in &steps_vec {
                if cancel.is_cancelled() {
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "cancelled".to_owned(),
                        error_message: "V42 action batch cancelled".to_owned(),
                    };
                }
                if let Some(ref f) = fence
                    && let Err(err) = f.verify_live()
                {
                    return AdapterStepOutcome::FailedBeforeDispatch {
                        completed_steps: completed,
                        error_code: "lease_revoked".to_owned(),
                        error_message: err.to_string(),
                    };
                }

                let res = match step {
                    ActionStep::Wait { duration_ms } => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                return AdapterStepOutcome::FailedBeforeDispatch {
                                    completed_steps: completed,
                                    error_code: "cancelled".to_owned(),
                                    error_message: "V42 wait cancelled".to_owned(),
                                };
                            }
                            _ = tokio::time::sleep(Duration::from_millis(*duration_ms)) => Ok(serde_json::Value::Null),
                        }
                    }
                    ActionStep::ReleaseAll => {
                        // V42 NDJSON control protocol executes atomic commands without held state.
                        Ok(serde_json::Value::Null)
                    }
                    ActionStep::Move { x, y } => {
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_move".to_owned() }),
                            r = session.move_pointer(f64::from(px), f64::from(py)) => r,
                        }
                    }
                    ActionStep::Click {
                        x,
                        y,
                        button,
                        count,
                        modifiers,
                    } => {
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_click".to_owned() }),
                            r = session.click_with_modifiers(
                                f64::from(px),
                                f64::from(py),
                                Self::map_button(*button),
                                (*count).max(1),
                                modifiers,
                            ) => r,
                        }
                    }
                    ActionStep::Drag {
                        start_x,
                        start_y,
                        end_x,
                        end_y,
                        button,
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
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_drag".to_owned() }),
                            r = session.drag(
                                f64::from(sx),
                                f64::from(sy),
                                f64::from(ex),
                                f64::from(ey),
                                Self::map_button(*button),
                                default_drag_steps,
                            ) => r,
                        }
                    }
                    ActionStep::Scroll {
                        x,
                        y,
                        delta_x,
                        delta_y,
                    } => {
                        let (px, py) = map_point_to_target_px(
                            *x,
                            *y,
                            coordinate_mode,
                            &geom,
                            transform.as_ref(),
                        );
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_scroll".to_owned() }),
                            r = session.scroll(
                                delta_x.round() as i32,
                                delta_y.round() as i32,
                                Some((f64::from(px), f64::from(py))),
                            ) => r,
                        }
                    }
                    ActionStep::KeyDown { key } | ActionStep::KeyUp { key } if key.trim().is_empty() => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "invalid_input".into(),
                            error_message: "empty key".into(),
                        };
                    }
                    ActionStep::Key { keys } => {
                        if keys.is_empty() {
                            return AdapterStepOutcome::FailedBeforeDispatch {
                                completed_steps: completed,
                                error_code: "invalid_request".to_owned(),
                                error_message: "V42 key step requires at least one key".to_owned(),
                            };
                        }
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_key".to_owned() }),
                            r = session.key(serde_json::Value::String(keys.join("+"))) => r,
                        }
                    }
                    ActionStep::Type { text, submit } => {
                        let r = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_type".to_owned() }),
                            r = session.type_text(text) => r,
                        };
                        if r.is_ok() && *submit {
                            if cancel.is_cancelled() {
                                Err(RemoteDriverError::Cancelled {
                                    operation: "v42_type_submit".to_owned(),
                                })
                            } else {
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => Err(RemoteDriverError::Cancelled { operation: "v42_type_submit".to_owned() }),
                                    r2 = session.key(serde_json::Value::String("Return".to_owned())) => r2,
                                }
                            }
                        } else {
                            r
                        }
                    }
                    other => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "unsupported_step".to_owned(),
                            error_message: format!("V42 adapter does not support step {other:?}"),
                        };
                    }
                };

                match res {
                    Ok(_) => completed += 1,
                    // R3-10: Preserve explicit remote `409/human_controlling` as a deterministic
                    // pre-dispatch refusal scoped to this target (never flattened into
                    // `v42_dispatch_failed` / Unknown or conflated with local EmergencyStop).
                    Err(RemoteDriverError::HumanTakeoverActive {
                        target_id,
                        external,
                        reason,
                    }) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "human_takeover_active".to_owned(),
                            error_message: format!(
                                "remote target '{target_id}' is under human control (external={external}): {reason}"
                            ),
                        };
                    }
                    Err(RemoteDriverError::NotDispatched { reason }) => {
                        let error_code = if reason.starts_with("v42_conflict") {
                            "v42_conflict"
                        } else {
                            "v42_not_dispatched"
                        };
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: error_code.to_owned(),
                            error_message: reason,
                        };
                    }
                    Err(RemoteDriverError::AuthRequired { target_id, message }) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "v42_auth_required".to_owned(),
                            error_message: format!("{target_id}: {message}"),
                        };
                    }
                    Err(RemoteDriverError::AuthFailed { target_id, message }) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "v42_auth_failed".to_owned(),
                            error_message: format!("{target_id}: {message}"),
                        };
                    }
                    Err(RemoteDriverError::TargetStopped { target_id, reason }) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "v42_target_stopped".to_owned(),
                            error_message: format!("{target_id}: {reason}"),
                        };
                    }
                    Err(RemoteDriverError::InvalidArguments(msg)) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "invalid_arguments".to_owned(),
                            error_message: msg,
                        };
                    }
                    Err(RemoteDriverError::Unsupported(msg)) => {
                        return AdapterStepOutcome::FailedBeforeDispatch {
                            completed_steps: completed,
                            error_code: "unsupported".to_owned(),
                            error_message: msg,
                        };
                    }
                    Err(err) => {
                        return AdapterStepOutcome::UncertainAfterDispatch {
                            completed_steps: completed,
                            first_unknown_step: completed,
                            error_code: if matches!(err, RemoteDriverError::Cancelled { .. }) {
                                "control_revoked".to_owned()
                            } else {
                                "v42_dispatch_failed".to_owned()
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
        Box::pin(async { Ok(()) })
    }

    fn release_inputs_for_target(
        &self,
        _target_key: &str,
        _owner_id: Option<&str>,
    ) -> BoxFuture<'_, Result<(), DeviceError>> {
        Box::pin(async { Ok(()) })
    }
}

#[cfg(test)]
mod r3_v42_closure_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn test_geometry() -> TargetGeometry {
        build_target_geometry(1280, 720, (0, 0), None, 1)
    }

    async fn attach_mock_v42_session(
        responses: Vec<Option<String>>,
    ) -> (V42DeviceAdapter, tokio::task::JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let (server_read, mut server_write) = tokio::io::split(server_io);

        let peer = tokio::spawn(async move {
            server_write
                .write_all(
                    b"{\"event\":\"status\",\"control\":true,\"display\":{\"width\":1280,\"height\":720}}\n",
                )
                .await
                .unwrap();
            server_write.flush().await.unwrap();

            let mut lines = BufReader::new(server_read).lines();
            for reply_tpl in responses {
                let Some(line) = lines.next_line().await.unwrap() else {
                    break;
                };
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = req.get("id").and_then(|v| v.as_u64()).unwrap_or(1);
                match reply_tpl {
                    Some(tpl) => {
                        let out = tpl.replace("__ID__", &id.to_string());
                        server_write.write_all(out.as_bytes()).await.unwrap();
                        server_write.write_all(b"\n").await.unwrap();
                        server_write.flush().await.unwrap();
                    }
                    None => {
                        // Simulate mid-flight transport drop right after write.
                        drop(server_write);
                        return;
                    }
                }
            }
        });

        let session = V42ControlSession::from_stdio(
            "m1-test",
            "v42:m1-test:desktop",
            client_read,
            client_write,
        )
        .await
        .expect("v42 duplex handshake");

        let adapter = V42DeviceAdapter::new();
        adapter.attach_session_for_test("v42:m1-test:desktop", "m1-test", Arc::new(session));
        (adapter, peer)
    }

    #[tokio::test]
    async fn r3_10_adapter_distinguishes_human_takeover_409_generic_conflict_and_transport_drop() {
        // 1. Explicit 409 human_controlling -> FailedBeforeDispatch("human_takeover_active").
        // 2. Generic 409 resource_conflict -> FailedBeforeDispatch("v42_conflict").
        // 3. Generic 409 conflict whose free-form message mentions "human" -> still FailedBeforeDispatch("v42_conflict").
        // 4. Transport EOF -> UncertainAfterDispatch("v42_dispatch_failed").
        let (adapter, peer) = attach_mock_v42_session(vec![
            Some(
                r#"{"id":__ID__,"ok":false,"error":{"status":409,"code":"human_controlling","message":"human is actively controlling remote desktop"}}"#
                    .to_owned(),
            ),
            Some(
                r#"{"id":__ID__,"ok":false,"error":{"status":409,"code":"resource_conflict","message":"window busy"}}"#
                    .to_owned(),
            ),
            Some(
                r#"{"id":__ID__,"ok":false,"error":{"status":409,"code":"conflict","message":"cannot rename human-resources folder while locked"}}"#
                    .to_owned(),
            ),
            None,
        ])
        .await;

        let click = vec![ActionStep::Click {
            x: 120.0,
            y: 240.0,
            button: MouseButton::Left,
            count: 1,
            modifiers: Vec::new(),
        }];
        let geom = test_geometry();

        // V42 only accepts atomic key chords. Unsupported edges must leave all replies unread.
        for (step, code) in [
            (ActionStep::KeyDown { key: "w".into() }, "unsupported_step"),
            (ActionStep::KeyUp { key: "w".into() }, "unsupported_step"),
            (ActionStep::KeyDown { key: String::new() }, "invalid_input"),
        ] {
            let result = adapter.execute_steps(
                "v42:m1-test:desktop", &geom, 1, None, None, CoordinateMode::TargetPixels,
                &[step], CancellationToken::new(),
            ).await;
            assert!(matches!(result, AdapterStepOutcome::FailedBeforeDispatch {
                completed_steps: 0, ref error_code, ..
            } if error_code == code));
        }

        let out_human = adapter
            .execute_steps(
                "v42:m1-test:desktop",
                &geom,
                1,
                None,
                None,
                CoordinateMode::TargetPixels,
                &click,
                CancellationToken::new(),
            )
            .await;
        match out_human {
            AdapterStepOutcome::FailedBeforeDispatch {
                completed_steps,
                error_code,
                error_message,
            } => {
                assert_eq!(completed_steps, 0);
                assert_eq!(error_code, "human_takeover_active");
                assert!(
                    error_message.contains("external=true"),
                    "msg: {error_message}"
                );
            }
            other => panic!("expected FailedBeforeDispatch(human_takeover_active), got {other:?}"),
        }

        // 2. Generic HTTP 409 (not human_controlling) -> FailedBeforeDispatch("v42_conflict"),
        // NEVER misclassified as human_takeover_active or UncertainAfterDispatch.
        let out_conflict = adapter
            .execute_steps(
                "v42:m1-test:desktop",
                &geom,
                2,
                None,
                None,
                CoordinateMode::TargetPixels,
                &click,
                CancellationToken::new(),
            )
            .await;
        match out_conflict {
            AdapterStepOutcome::FailedBeforeDispatch {
                completed_steps,
                error_code,
                error_message,
            } => {
                assert_eq!(completed_steps, 0);
                assert_eq!(error_code, "v42_conflict");
                assert!(
                    error_message.contains("resource_conflict"),
                    "msg: {error_message}"
                );
            }
            other => panic!("expected FailedBeforeDispatch(v42_conflict), got {other:?}"),
        }

        // 2b. Generic 409 whose free-form message happens to contain "human" MUST NOT be
        // misclassified as human_takeover_active.
        let out_human_word_conflict = adapter
            .execute_steps(
                "v42:m1-test:desktop",
                &geom,
                3,
                None,
                None,
                CoordinateMode::TargetPixels,
                &click,
                CancellationToken::new(),
            )
            .await;
        match out_human_word_conflict {
            AdapterStepOutcome::FailedBeforeDispatch {
                completed_steps,
                error_code,
                error_message,
            } => {
                assert_eq!(completed_steps, 0);
                assert_eq!(error_code, "v42_conflict");
                assert!(
                    error_message.contains("human-resources"),
                    "msg: {error_message}"
                );
            }
            other => {
                panic!("expected FailedBeforeDispatch(v42_conflict) for generic 409 mentioning 'human', got {other:?}")
            }
        }

        // 3. Transport EOF after write -> UncertainAfterDispatch("v42_dispatch_failed").
        let out_eof = adapter
            .execute_steps(
                "v42:m1-test:desktop",
                &geom,
                4,
                None,
                None,
                CoordinateMode::TargetPixels,
                &click,
                CancellationToken::new(),
            )
            .await;
        match out_eof {
            AdapterStepOutcome::UncertainAfterDispatch {
                completed_steps,
                first_unknown_step,
                error_code,
                ..
            } => {
                assert_eq!(completed_steps, 0);
                assert_eq!(first_unknown_step, 0);
                assert_eq!(error_code, "v42_dispatch_failed");
            }
            other => panic!("expected UncertainAfterDispatch(v42_dispatch_failed), got {other:?}"),
        }

        peer.await.unwrap();
    }
}
