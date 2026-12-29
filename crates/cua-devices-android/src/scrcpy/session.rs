//! Bidirectional `scrcpy-server` v4 session hub:
//! - Single `scrcpy-server` process + single `adb forward tcp:0` per device
//! - Dual-socket connection (video H.264 Annex-B stream + bidirectional control socket)
//! - Multi-subscriber fan-out with per-subscriber backpressure drop-to-IDR (slow viewers or
//!   15 fps tile samplers NEVER slow down 60 fps H.264 passthrough)
//! - Active pointer-slot & keycode tracking with deterministic `release_all()`
//! - Separate `ok` vs `acked` `set_clipboard` semantics (never blindly re-pastes on missing ACK)
//! - Scoped cleanup removing ONLY our own SCID forward and child tree (never touching user ADB server
//!   or sibling device connections).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::adb::AndroidAdbClient;
use crate::error::AndroidError;
#[cfg(feature = "openh264-decode")]
use crate::scrcpy::decoder::H264StreamDecoder;
use crate::scrcpy::protocol::{
    CODEC_OPTION_TIERS, ControlMsgType, KeyAction, MAX_SET_CLIPBOARD_BYTES,
    ScrcpyDeviceMessage, ScrcpyDeviceMessageParser, ScrcpyLaunchConfig, ScrcpyProtocolVersion,
    ScrcpyVideoEvent, ScrcpyVideoStreamParser, TouchAction, encode_back_or_screen_on,
    encode_empty_control, encode_get_clipboard, encode_inject_keycode, encode_inject_scroll_event,
    encode_inject_text_packets, encode_inject_touch_event, encode_inject_touch_event_with_pressure,
    encode_set_clipboard, encode_set_display_power, has_sps_nalu,
};
use crate::scrcpy::uhid::{
    UHID_TOUCH_DEVICE_ID, UHID_TOUCH_DEVICE_NAME, UHID_TOUCH_PRODUCT_ID, UHID_TOUCH_VENDOR_ID,
    UhidDescriptorVersion, UhidState, encode_uhid_create, encode_uhid_destroy, encode_uhid_input,
    encode_uhid_touch_report_8b, encode_uhid_touch_report_14b,
};
use crate::win_process::{configure_hidden_std_command, configure_hidden_tokio_command};

const ADB_FORWARD_TIMEOUT: Duration = Duration::from_secs(6);
const FORWARD_ALLOC_ABORT_GRACE: Duration = Duration::from_millis(500);
const FORWARD_ALLOC_TEARDOWN_WAIT: Duration = Duration::from_millis(1_500);
const FORWARD_REMOVE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum contiguous delta frames cached after the latest IDR keyframe for late-joining
/// `FullH264` subscribers (`kiki-phone/lib/scrcpy-stream.mjs:1555-1566`).
const MAX_EPOCH_DELTAS: usize = 12;
/// Maximum synchronous write timeout used by emergency `Drop` UP-packet flushing.
const EMERGENCY_DROP_WRITE_TIMEOUT: Duration = Duration::from_millis(150);

static SCID_COUNTER: AtomicU32 = AtomicU32::new(1);
static SUBSCRIBER_ID_COUNTER: AtomicU64 = AtomicU64::new(1);
static SESSION_EPOCH_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a process-unique 31-bit lowercase hex `scid` (`00000001..=7fffffff`).
#[must_use]
pub fn generate_unique_scid() -> String {
    let seq = SCID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rand_bits = (Uuid::new_v4().as_u128() as u32) ^ seq.wrapping_mul(0x9E37_79B9);
    let scid = (rand_bits & 0x7FFF_FFFF).max(1);
    format!("{scid:08x}")
}

/// Maximum scrcpy v4 `DeviceMessageWriter` clipboard payload (262,139 bytes).
/// Any `GET_CLIPBOARD` reply at or above this ceiling may have been truncated server-side.
pub const MAX_SERVER_GET_CLIPBOARD_BYTES: usize = 262_139;

/// Non-blocking cross-process / cross-config exclusive OS file lock guarding a single
/// physical Android device (`std::fs::File::try_lock`) so two separate Kiki/RustCUA config
/// profiles never concurrently spawn duplicate `scrcpy-server` sessions on the same phone.
#[derive(Debug)]
pub struct DeviceSessionLock {
    _file: File,
    path: PathBuf,
    device_key: String,
}

impl DeviceSessionLock {
    /// Returns the default user-scoped lock directory shared across different config dirs.
    #[must_use]
    pub fn default_lock_dir() -> PathBuf {
        std::env::temp_dir().join("rust-cua-android-locks")
    }

    /// Acquires an exclusive non-blocking OS lock for `device_key` inside the default lock dir.
    pub fn try_acquire(device_key: &str) -> Result<Self, AndroidError> {
        Self::try_acquire_in_dir(&Self::default_lock_dir(), device_key)
    }

    /// Acquires an exclusive non-blocking OS lock for `device_key` inside `lock_dir`.
    ///
    /// Fails immediately with [`AndroidError::DeviceBusy`] when another process or config
    /// profile already holds the lock (never blocks, never steals the other owner's session).
    pub fn try_acquire_in_dir(lock_dir: &Path, device_key: &str) -> Result<Self, AndroidError> {
        std::fs::create_dir_all(lock_dir)?;
        let sanitized: String = device_key
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let file_name = if sanitized.is_empty() {
            "android_device.lock".to_owned()
        } else {
            format!("{sanitized}.lock")
        };
        let path = lock_dir.join(file_name);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                path,
                device_key: device_key.to_owned(),
            }),
            Err(TryLockError::WouldBlock) => Err(AndroidError::DeviceBusy {
                target_id: device_key.to_owned(),
                reason: format!(
                    "device lock '{}' is already held by another active session/configuration",
                    path.display()
                ),
            }),
            Err(TryLockError::Error(err)) => Err(AndroidError::Io(err)),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn device_key(&self) -> &str {
        &self.device_key
    }
}

/// Summary of tearing down a scrcpy session's owned host resources.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    pub removed_port: Option<u16>,
    pub remove_succeeded: bool,
    pub scid: Option<String>,
}

struct PendingForwardAlloc {
    abort: AtomicBool,
    finished: Mutex<bool>,
    done_cv: Condvar,
}

impl PendingForwardAlloc {
    fn new() -> Self {
        Self {
            abort: AtomicBool::new(false),
            finished: Mutex::new(false),
            done_cv: Condvar::new(),
        }
    }

    fn request_abort(&self) {
        self.abort.store(true, Ordering::Release);
    }

    fn mark_finished(&self) {
        let mut done = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        self.done_cv.notify_all();
    }

    fn wait_finished(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut done = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, res) = self
                .done_cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if res.timed_out() {
                break;
            }
        }
    }
}

#[derive(Default)]
struct ScrcpyResourceSlot {
    adb_path: Option<PathBuf>,
    serial: Option<String>,
    scid: Option<String>,
    forwarded_port: Option<u16>,
    server_child: Option<Child>,
    pending_alloc: Option<Arc<PendingForwardAlloc>>,
    device_lock: Option<DeviceSessionLock>,
    cleanup_requested: bool,
    #[cfg(windows)]
    job: Option<crate::win_process::WinJobObject>,
}

/// Shared ownership guard for one device's `adb forward tcp:0` port and `scrcpy-server` child.
///
/// Serializes teardown across explicit `shutdown().await` and `Drop`, removing ONLY
/// this session's `tcp:<port>` forward and terminating ONLY this session's child tree.
#[derive(Clone, Default)]
pub struct ActiveScrcpyResources {
    inner: Arc<Mutex<ScrcpyResourceSlot>>,
}

impl ActiveScrcpyResources {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_child(&self, child: Child) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        {
            slot.job = crate::win_process::WinJobObject::new().ok().inspect(|j| {
                if let Some(handle) = child.raw_handle() {
                    let _ = j.assign_raw_handle(handle as _);
                }
            });
        }
        slot.server_child = Some(child);
    }

    /// Attaches an already-acquired cross-config [`DeviceSessionLock`] so it stays held
    /// until `cleanup_sync()` / `Drop` finishes releasing the server and port forward.
    pub fn attach_device_lock(&self, lock: DeviceSessionLock) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.device_lock = Some(lock);
    }

    pub async fn allocate_and_register_port(
        &self,
        adb_path: &Path,
        serial: &str,
        scid: &str,
        cancel: &CancellationToken,
    ) -> Result<u16, AndroidError> {
        let alloc = {
            let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() || slot.cleanup_requested {
                return Err(AndroidError::Cancelled {
                    operation: "adb forward".to_owned(),
                });
            }
            slot.scid = Some(scid.to_owned());
            let alloc = Arc::new(PendingForwardAlloc::new());
            slot.pending_alloc = Some(Arc::clone(&alloc));
            alloc
        };

        let resources = self.clone();
        let adb = adb_path.to_path_buf();
        let serial_owned = serial.to_owned();
        let scid_owned = scid.to_owned();
        let cancel_owned = cancel.clone();
        tokio::task::spawn_blocking(move || {
            run_forward_alloc_blocking(
                resources,
                alloc,
                adb,
                serial_owned,
                scid_owned,
                cancel_owned,
            )
        })
        .await
        .map_err(|err| AndroidError::Transport(format!("adb forward task panicked: {err}")))?
    }

    pub fn cleanup_sync(&self) -> CleanupReport {
        let pending = {
            let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            slot.cleanup_requested = true;

            #[cfg(windows)]
            if let Some(job) = slot.job.take() {
                job.terminate(1);
            }

            if let Some(mut child) = slot.server_child.take() {
                let _ = child.start_kill();
                let deadline = Instant::now() + Duration::from_millis(250);
                while Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            }
            slot.pending_alloc.clone()
        };

        if let Some(alloc) = pending {
            alloc.request_abort();
            alloc.wait_finished(FORWARD_ALLOC_TEARDOWN_WAIT);
        }

        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let scid = slot.scid.clone();
        let Some(port) = slot.forwarded_port else {
            slot.device_lock.take();
            return CleanupReport {
                removed_port: None,
                remove_succeeded: true,
                scid,
            };
        };
        let (Some(adb_path), Some(serial)) = (slot.adb_path.as_ref(), slot.serial.as_ref()) else {
            slot.forwarded_port = None;
            slot.device_lock.take();
            return CleanupReport {
                removed_port: Some(port),
                remove_succeeded: false,
                scid,
            };
        };

        let remove_succeeded =
            run_adb_forward_remove_bounded(adb_path, serial, port, scid.as_deref());
        slot.forwarded_port = None;
        slot.device_lock.take();
        CleanupReport {
            removed_port: Some(port),
            remove_succeeded,
            scid,
        }
    }

    pub async fn cleanup_async(&self) -> CleanupReport {
        let handle = self.clone();
        match tokio::task::spawn_blocking(move || handle.cleanup_sync()).await {
            Ok(report) => report,
            Err(_) => self.cleanup_sync(),
        }
    }
}

/// RAII cleanup guard created BEFORE `allocate_and_register_port` so an outer timeout,
/// cancellation, or future drop at any `.await` during startup still kills the child
/// and removes our own `adb forward` (`apps/rust-cua/src/surfaces/phone_stream.rs:1430-1448`).
struct ScrcpyCleanupGuard {
    resources: ActiveScrcpyResources,
    armed: bool,
}

impl ScrcpyCleanupGuard {
    fn new(resources: ActiveScrcpyResources) -> Self {
        Self {
            resources,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ScrcpyCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.resources.cleanup_sync();
        }
    }
}

fn parse_forwarded_port_str(raw: &str) -> Option<u16> {
    raw.trim().parse::<u16>().ok().filter(|&p| p > 0)
}

fn run_forward_alloc_blocking(
    resources: ActiveScrcpyResources,
    alloc: Arc<PendingForwardAlloc>,
    adb_path: PathBuf,
    serial: String,
    scid: String,
    cancel: CancellationToken,
) -> Result<u16, AndroidError> {
    let mut cmd = std::process::Command::new(&adb_path);
    cmd.args([
        "-s",
        &serial,
        "forward",
        "tcp:0",
        &format!("localabstract:scrcpy_{scid}"),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    configure_hidden_std_command(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let mut slot = resources.inner.lock().unwrap_or_else(|e| e.into_inner());
            slot.pending_alloc = None;
            alloc.mark_finished();
            return Err(AndroidError::not_started(
                adb_path.display().to_string(),
                &err,
            ));
        }
    };

    #[cfg(windows)]
    let alloc_job = {
        use std::os::windows::io::AsRawHandle as _;
        crate::win_process::WinJobObject::new().ok().inspect(|j| {
            let _ = j.assign_raw_handle(child.as_raw_handle() as _);
        })
    };

    let observed_port = Arc::new(AtomicU16::new(0));
    let stdout_handle = child.stdout.take().map(|stdout| {
        let observed = Arc::clone(&observed_port);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut all = String::new();
            let mut line = String::new();
            while let Ok(n) = reader.read_line(&mut line) {
                if n == 0 {
                    break;
                }
                if observed.load(Ordering::Acquire) == 0
                    && let Some(p) = parse_forwarded_port_str(&line)
                {
                    observed.store(p, Ordering::Release);
                }
                all.push_str(&line);
                line.clear();
            }
            all
        })
    });
    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr, &mut buf);
            String::from_utf8_lossy(&buf).trim().to_owned()
        })
    });

    let deadline = Instant::now() + ADB_FORWARD_TIMEOUT;
    let mut abort_since: Option<Instant> = None;
    let mut exit_status = None;
    let mut timed_out = false;
    let mut cancelled = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {
                let aborted = cancel.is_cancelled() || alloc.abort.load(Ordering::Acquire);
                if aborted {
                    cancelled = true;
                    let grace_elapsed = abort_since
                        .get_or_insert_with(Instant::now)
                        .elapsed()
                        >= FORWARD_ALLOC_ABORT_GRACE;
                    if observed_port.load(Ordering::Acquire) > 0 || grace_elapsed {
                        #[cfg(windows)]
                        if let Some(ref job) = alloc_job {
                            job.terminate(1);
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                } else if Instant::now() >= deadline {
                    timed_out = true;
                    #[cfg(windows)]
                    if let Some(ref job) = alloc_job {
                        job.terminate(1);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                #[cfg(windows)]
                if let Some(ref job) = alloc_job {
                    job.terminate(1);
                }
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }

    let stdout_text = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_text = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let live_port = match observed_port.load(Ordering::Acquire) {
        p if p > 0 => Some(p),
        _ => parse_forwarded_port_str(&stdout_text),
    };

    let final_cancelled = cancelled || cancel.is_cancelled() || alloc.abort.load(Ordering::Acquire);
    let need_self_cleanup = {
        let mut slot = resources.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(port) = live_port {
            slot.adb_path = Some(adb_path);
            slot.serial = Some(serial.clone());
            slot.forwarded_port = Some(port);
        }
        slot.pending_alloc = None;
        let cleanup_requested = slot.cleanup_requested;
        alloc.mark_finished();
        live_port.is_some() && !cleanup_requested && (final_cancelled || timed_out)
    };

    if need_self_cleanup {
        let _ = resources.cleanup_sync();
    }

    if final_cancelled {
        return Err(AndroidError::Cancelled {
            operation: "adb forward".to_owned(),
        });
    }
    if timed_out {
        return Err(AndroidError::Timeout {
            operation: "adb forward".to_owned(),
            timeout_ms: ADB_FORWARD_TIMEOUT.as_millis() as u64,
        });
    }
    if let Some(status) = exit_status
        && !status.success()
    {
        if live_port.is_some() {
            let _ = resources.cleanup_sync();
        }
        return Err(AndroidError::ExecutionFailed(format!(
            "adb forward failed (exit {:?}): {stderr_text}",
            status.code()
        )));
    }

    live_port.ok_or_else(|| {
        AndroidError::ExecutionFailed(format!(
            "adb forward tcp:0 returned invalid port {:?} for serial '{serial}'",
            stdout_text.trim()
        ))
    })
}

fn verify_forward_owned_by_scid(
    adb_path: &Path,
    serial: &str,
    port: u16,
    scid: &str,
) -> Option<bool> {
    let mut cmd = std::process::Command::new(adb_path);
    cmd.args(["-s", serial, "forward", "--list"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_hidden_std_command(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let stdout_handle = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    });
    let deadline = Instant::now() + FORWARD_REMOVE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let text = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if !status.success() {
        return None;
    }
    let expected_local = format!("tcp:{port}");
    let expected_remote = format!("localabstract:scrcpy_{scid}");
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(s), Some(local), Some(remote)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if s == serial && local == expected_local {
            return Some(remote == expected_remote);
        }
    }
    // Port is no longer listed in `adb forward --list` -> nothing left to remove.
    Some(false)
}

fn run_adb_forward_remove_bounded(
    adb_path: &Path,
    serial: &str,
    port: u16,
    expected_scid: Option<&str>,
) -> bool {
    if let Some(scid) = expected_scid {
        match verify_forward_owned_by_scid(adb_path, serial, port, scid) {
            Some(true) => {}
            Some(false) => {
                // Either already gone or reassigned to a different remote target: never delete foreign forward.
                return true;
            }
            None => {
                // Unable to list forwards cleanly; fall through to bounded remove on our port.
            }
        }
    }

    let mut cmd = std::process::Command::new(adb_path);
    cmd.args([
        "-s",
        serial,
        "forward",
        "--remove",
        &format!("tcp:{port}"),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    configure_hidden_std_command(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => return false,
    };

    let deadline = Instant::now() + FORWARD_REMOVE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Delivery policy for a video subscriber attached to [`ScrcpyV4Session`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriberMode {
    /// Full contiguous H.264 stream (replays keyframe + contiguous deltas on late join,
    /// or drops to next IDR + requests `RESET_VIDEO` on backpressure/broken epoch).
    FullH264,
    /// Independent IDR keyframes only (safe compressed-stream low-rate mode; never delivers
    /// orphaned P-frames). For decoded RGBA frames, use [`ScrcpyV4Session::ensure_pixel_decoder`].
    KeyframesOnly,
}

/// Latest decoded RGBA frame shared across in-process pixel observers and tile consumers.
#[cfg(feature = "openh264-decode")]
#[derive(Clone, Debug)]
pub struct LatestDecodedFrame {
    pub session_epoch: u64,
    pub seq: u64,
    pub pts_us: u64,
    pub received_at: Instant,
    pub geometry_rev: u64,
    pub video_width: u32,
    pub video_height: u32,
    pub rgba: Arc<image::RgbaImage>,
}

/// Live encoded video stream dimensions and monotonic geometry revision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoGeometrySnapshot {
    pub width: u32,
    pub height: u32,
    pub geometry_rev: u64,
}

/// One H.264 Annex-B video frame fanned out zero-copy (`Arc<[u8]>`) to subscribers.
#[derive(Clone, Debug)]
pub struct EncodedVideoFrame {
    pub seq: u64,
    pub pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub codec_profile: String,
    pub annex_b: Arc<[u8]>,
    pub received_at: Instant,
}

/// Per-subscriber queue and backpressure configuration.
#[derive(Clone, Debug)]
pub struct SubscriberConfig {
    pub name: String,
    /// Bounded channel slot count (default `32`).
    pub queue_capacity: usize,
    /// Per-subscriber queued byte threshold before dropping P-frames to next IDR (`0` = disabled).
    pub max_buffered_bytes: usize,
    /// Delivery mode (`FullH264` or `KeyframesOnly`).
    pub mode: SubscriberMode,
}

impl Default for SubscriberConfig {
    fn default() -> Self {
        Self::full_rate_h264("preview")
    }
}

impl SubscriberConfig {
    /// Full-rate H.264 passthrough subscriber (60 fps target, 512 KiB backpressure IDR drop).
    #[must_use]
    pub fn full_rate_h264(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            queue_capacity: 32,
            max_buffered_bytes: 512 * 1024,
            mode: SubscriberMode::FullH264,
        }
    }

    /// Keyframe-only compressed subscriber for low-rate thumbnail/tile observers that
    /// never corrupt H.264 P-frame reference chains or slow down full-rate subscribers.
    #[must_use]
    pub fn keyframes_only(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            queue_capacity: 8,
            max_buffered_bytes: 256 * 1024,
            mode: SubscriberMode::KeyframesOnly,
        }
    }
}

#[derive(Default)]
struct VideoEpochState {
    last_keyframe: Option<Arc<EncodedVideoFrame>>,
    deltas: Vec<Arc<EncodedVideoFrame>>,
    epoch_broken: bool,
}

impl VideoEpochState {
    fn reset_epoch(&mut self) {
        self.last_keyframe = None;
        self.deltas.clear();
        self.epoch_broken = true;
    }

    fn record_frame(&mut self, frame: &Arc<EncodedVideoFrame>) {
        if frame.is_keyframe {
            self.last_keyframe = Some(Arc::clone(frame));
            self.deltas.clear();
            self.epoch_broken = false;
        } else if self.last_keyframe.is_some() && !self.epoch_broken {
            if self.deltas.len() < MAX_EPOCH_DELTAS {
                self.deltas.push(Arc::clone(frame));
            } else {
                self.deltas.clear();
                self.epoch_broken = true;
            }
        }
    }
}

struct SubscriberSlot {
    id: u64,
    config: SubscriberConfig,
    tx: mpsc::Sender<Arc<EncodedVideoFrame>>,
    queued_bytes: Arc<AtomicUsize>,
    dropped_frames: Arc<AtomicU64>,
    delivered_frames: Arc<AtomicU64>,
    dropping_until_keyframe: bool,
}

impl SubscriberSlot {
    fn try_deliver(&mut self, frame: &Arc<EncodedVideoFrame>) -> bool {
        if self.tx.is_closed() {
            return false;
        }
        if self.config.mode == SubscriberMode::KeyframesOnly && !frame.is_keyframe {
            return true;
        }
        let payload_len = frame.annex_b.len();

        let current_queued = self.queued_bytes.load(Ordering::Acquire);
        let over_byte_cap = self.config.max_buffered_bytes > 0
            && current_queued >= self.config.max_buffered_bytes;

        if (self.dropping_until_keyframe || over_byte_cap) && !frame.is_keyframe {
            self.dropping_until_keyframe = true;
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            return true;
        }

        match self.tx.try_send(Arc::clone(frame)) {
            Ok(()) => {
                self.dropping_until_keyframe = false;
                self.queued_bytes.fetch_add(payload_len, Ordering::AcqRel);
                self.delivered_frames.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropping_until_keyframe = true;
                self.dropped_frames.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }
}

/// Active video subscriber handle yielding zero-copy [`EncodedVideoFrame`]s.
pub struct ScrcpyVideoSubscriber {
    id: u64,
    rx: mpsc::Receiver<Arc<EncodedVideoFrame>>,
    queued_bytes: Arc<AtomicUsize>,
    dropped_frames: Arc<AtomicU64>,
    delivered_frames: Arc<AtomicU64>,
    subscribers: Arc<Mutex<Vec<SubscriberSlot>>>,
}

impl ScrcpyVideoSubscriber {
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Receives the next frame for this subscriber. Returns `None` when the session closes.
    pub async fn recv(&mut self) -> Option<Arc<EncodedVideoFrame>> {
        let frame = self.rx.recv().await?;
        self.queued_bytes
            .fetch_sub(frame.annex_b.len(), Ordering::AcqRel);
        Some(frame)
    }

    /// Non-blocking receive.
    pub fn try_recv(&mut self) -> Option<Arc<EncodedVideoFrame>> {
        let frame = self.rx.try_recv().ok()?;
        self.queued_bytes
            .fetch_sub(frame.annex_b.len(), Ordering::AcqRel);
        Some(frame)
    }

    #[must_use]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn delivered_frames(&self) -> u64 {
        self.delivered_frames.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::Acquire)
    }
}

impl Drop for ScrcpyVideoSubscriber {
    fn drop(&mut self) {
        let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.id != self.id);
    }
}

/// Receipt of `set_clipboard(text, paste)` keeping write success (`ok`) and
/// `DeviceMessage::AckClipboard` (`acked`) strictly separate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardSetReceipt {
    pub ok: bool,
    pub acked: bool,
    pub sequence: u64,
}

/// Receipt of [`ScrcpyControlHandle::release_all`] / [`ScrcpyControlHandle::release_all_and_flush`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAllReceipt {
    pub released_pointer_slots: Vec<u8>,
    pub released_keycodes: Vec<i32>,
    /// Whether the release UP packets were delivered (or flushed) to the active control channel.
    pub delivered: bool,
    /// `true` when held pointers/keys existed but the control socket was already closed or failed
    /// to write/flush, so device-side release state cannot be guaranteed.
    pub unknown_delivery: bool,
}

#[derive(Clone, Copy, Debug)]
struct ActivePointer {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    owner_epoch: u64,
}

#[derive(Clone, Copy, Debug)]
enum PendingUpItem {
    Touch {
        action: TouchAction,
        slot: u8,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        buttons: i32,
    },
    Key {
        keycode: i32,
        repeat: i32,
        meta_state: i32,
    },
}

#[derive(Clone, Copy, Debug)]
struct ActiveUhidContact {
    device_id: u16,
    descriptor: UhidDescriptorVersion,
    contact_id: u8,
    x_abs: u16,
    y_abs: u16,
    owner_epoch: u64,
}

#[derive(Default)]
struct ActiveInputTracker {
    pointers: HashMap<u8, ActivePointer>,
    keycodes: BTreeMap<i32, u64>,
    uhid_contact: Option<ActiveUhidContact>,
    /// Manual UP/Cancel packets queued to the control writer that have not yet been confirmed
    /// written & flushed to TCP. Removed ONLY after actual wire write+flush succeeds.
    pending_wire_ups: BTreeMap<u64, PendingUpItem>,
    next_up_id: u64,
}

fn encode_pending_up(item: PendingUpItem, live_geom: VideoGeometrySnapshot) -> Vec<u8> {
    match item {
        PendingUpItem::Touch {
            action,
            slot,
            x,
            y,
            width,
            height,
            buttons,
        } => {
            // Always encode release using the server's CURRENT live video dimensions when known,
            // so scrcpy v4 `PositionMapper.map` never drops the release after a rotation, while
            // preserving the caller's explicit action (`Up` vs `Cancel`) and button fields.
            let (ew, eh) = if live_geom.width > 0 && live_geom.height > 0 {
                (live_geom.width, live_geom.height)
            } else {
                (width.max(1), height.max(1))
            };
            let ex = x.clamp(0, (ew as i32).saturating_sub(1));
            let ey = y.clamp(0, (eh as i32).saturating_sub(1));
            encode_inject_touch_event(action, slot, ex, ey, ew, eh, buttons).to_vec()
        }
        PendingUpItem::Key {
            keycode,
            repeat,
            meta_state,
        } => encode_inject_keycode(KeyAction::Up, keycode, repeat, meta_state).to_vec(),
    }
}

async fn flush_all_pending_and_held(
    ctrl_write: &mut tokio::net::tcp::OwnedWriteHalf,
    tracker: &Arc<Mutex<ActiveInputTracker>>,
    video_geometry: &Arc<Mutex<VideoGeometrySnapshot>>,
    only_epoch: Option<u64>,
) -> bool {
    let live_geom = *video_geometry.lock().unwrap_or_else(|e| e.into_inner());
    let (up_ids, ptr_slots, key_codes, had_uhid, packets) = {
        let guard = tracker.lock().unwrap_or_else(|e| e.into_inner());
        let mut up_ids = Vec::with_capacity(guard.pending_wire_ups.len());
        let mut packets = Vec::with_capacity(
            guard.pending_wire_ups.len()
                + guard.pointers.len()
                + guard.keycodes.len()
                + usize::from(guard.uhid_contact.is_some()),
        );
        for (&id, &item) in &guard.pending_wire_ups {
            up_ids.push(id);
            packets.push(encode_pending_up(item, live_geom));
        }
        let mut ptr_slots = Vec::with_capacity(guard.pointers.len());
        for (&slot, &p) in &guard.pointers {
            if only_epoch.is_some_and(|ep| p.owner_epoch != ep) {
                continue;
            }
            ptr_slots.push((slot, p.owner_epoch));
            packets.push(encode_pending_up(
                PendingUpItem::Touch {
                    action: TouchAction::Up,
                    slot,
                    x: p.x,
                    y: p.y,
                    width: p.width,
                    height: p.height,
                    buttons: 0,
                },
                live_geom,
            ));
        }
        let mut key_codes = Vec::with_capacity(guard.keycodes.len());
        for (&kc, &ep) in &guard.keycodes {
            if only_epoch.is_some_and(|target| ep != target) {
                continue;
            }
            key_codes.push((kc, ep));
            packets.push(encode_pending_up(
                PendingUpItem::Key {
                    keycode: kc,
                    repeat: 0,
                    meta_state: 0,
                },
                live_geom,
            ));
        }
        let had_uhid = if let Some(u) = guard.uhid_contact
            && only_epoch.is_none_or(|ep| u.owner_epoch == ep)
        {
            let report: Vec<u8> = match u.descriptor {
                UhidDescriptorVersion::Baseline8B => {
                    encode_uhid_touch_report_8b(false, u.contact_id, u.x_abs, u.y_abs).to_vec()
                }
                UhidDescriptorVersion::Extended14B => {
                    encode_uhid_touch_report_14b(false, u.contact_id, u.x_abs, u.y_abs, 0, 0, 0)
                        .to_vec()
                }
            };
            if let Ok(pkt) = encode_uhid_input(u.device_id, &report) {
                packets.push(pkt);
            }
            Some(u.owner_epoch)
        } else {
            None
        };
        (up_ids, ptr_slots, key_codes, had_uhid, packets)
    };

    if packets.is_empty() {
        return true;
    }

    for pkt in &packets {
        if ctrl_write.write_all(pkt).await.is_err() {
            return false;
        }
    }
    if ctrl_write.flush().await.is_err() {
        return false;
    }

    let mut guard = tracker.lock().unwrap_or_else(|e| e.into_inner());
    for id in up_ids {
        guard.pending_wire_ups.remove(&id);
    }
    for (slot, ep) in ptr_slots {
        if guard.pointers.get(&slot).is_some_and(|p| p.owner_epoch == ep) {
            guard.pointers.remove(&slot);
        }
    }
    for (kc, ep) in key_codes {
        if guard.keycodes.get(&kc).copied() == Some(ep) {
            guard.keycodes.remove(&kc);
        }
    }
    if let Some(ep) = had_uhid
        && guard.uhid_contact.is_some_and(|u| u.owner_epoch == ep)
    {
        guard.uhid_contact = None;
    }
    true
}

enum ControlWriterCmd {
    /// Normal input (DOWN/MOVE/TEXT/SCROLL/CLIPBOARD) — discarded if cancelled or if
    /// `epoch` was revoked before hitting the TCP socket.
    Normal {
        epoch: u64,
        pkt: Vec<u8>,
    },
    /// Normal packet that reports TCP write+flush completion (`Ok(())`), pre-write abort
    /// (`Err(false)` — zero bytes written), or mid-write I/O failure (`Err(true)` — uncertain).
    NormalFlushed {
        epoch: u64,
        pkt: Vec<u8>,
        done: oneshot::Sender<Result<(), bool>>,
    },
    /// Unconditional control/teardown packet (e.g. `UHID_DESTROY(14)` + final all-up) that
    /// MUST be written & flushed over TCP even across write-epoch changes, signalling `done(ok)`.
    RawFlushed {
        pkt: Vec<u8>,
        done: oneshot::Sender<bool>,
    },
    /// Manual UP/Cancel release tracked in `tracker.pending_wire_ups` until TCP flush succeeds.
    Release { up_id: u64 },
    /// Flush pending UPs + held pointers/keys (optionally filtered to `only_epoch`) over TCP
    /// and signal `done(delivered)`.
    ReleaseAndFlush {
        only_epoch: Option<u64>,
        done: oneshot::Sender<bool>,
    },
}

/// Detailed failure returned by [`ScrcpyControlHandle::inject_text_flushed`], distinguishing
/// zero-dispatch pre-send failures (`any_dispatched == false`) from mid-stream or uncertain
/// failures after at least one `INJECT_TEXT` chunk was already transmitted (`any_dispatched == true`).
#[derive(Debug)]
pub struct TextInjectError {
    pub packets_sent: usize,
    pub packets_total: usize,
    pub any_dispatched: bool,
    pub error: AndroidError,
}

/// RAII drop guard ensuring `pending_acks` removes `seq` on every exit path (normal timeout,
/// send failure, future cancellation/drop, or panic unwinding).
struct PendingAckGuard<'a> {
    pending_acks: &'a Mutex<HashMap<u64, oneshot::Sender<()>>>,
    seq: u64,
    armed: bool,
}

impl Drop for PendingAckGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.pending_acks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.seq);
        }
    }
}

/// Result of an explicit `GET_CLIPBOARD` read over the scrcpy v4 control channel.
///
/// Empty/timed-out/truncated reads NEVER pretend to be an empty string `""` so callers
/// never overwrite existing user clipboard data with `""`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ClipboardSnapshot {
    TextOnly(String),
    Unavailable(String),
}

/// RAII drop guard ensuring an abandoned/timed-out `GET_CLIPBOARD` future frees its waiter
/// slot AND marks the channel's GET correlation corrupted so a late server reply can never
/// be paired with a subsequent `GET_CLIPBOARD` call.
struct PendingClipboardGetGuard<'a> {
    pending_get: &'a Mutex<Option<oneshot::Sender<String>>>,
    corrupted: &'a AtomicBool,
    armed: bool,
}

impl Drop for PendingClipboardGetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self
                .pending_get
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            self.corrupted.store(true, Ordering::Release);
        }
    }
}

/// Thread-safe handle for sending scrcpy v4 control packets, tracking active pointer
/// slots/keys for deterministic `release_all()`, and awaiting `AckClipboard` / `GET_CLIPBOARD`.
#[derive(Clone)]
pub struct ScrcpyControlHandle {
    tx: mpsc::UnboundedSender<ControlWriterCmd>,
    emergency_sync_tx: Arc<Mutex<Option<std::net::TcpStream>>>,
    next_clip_seq: Arc<AtomicU64>,
    pending_acks: Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>,
    pending_clipboard_get: Arc<Mutex<Option<oneshot::Sender<String>>>>,
    clipboard_read_corrupted: Arc<AtomicBool>,
    clipboard_op_lock: Arc<tokio::sync::Mutex<()>>,
    uhid_state: Arc<Mutex<UhidState>>,
    tracker: Arc<Mutex<ActiveInputTracker>>,
    video_geometry: Arc<Mutex<VideoGeometrySnapshot>>,
    write_epoch: Arc<AtomicU64>,
    inject_events_blocked: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    protocol: ScrcpyProtocolVersion,
}

impl ScrcpyControlHandle {
    /// Returns the current monotonic write-authority epoch for this control channel.
    #[must_use]
    pub fn current_write_epoch(&self) -> u64 {
        self.write_epoch.load(Ordering::Acquire)
    }

    /// Atomically revokes the current write epoch so any queued normal packets from an
    /// older owner are discarded by the async control writer BEFORE hitting TCP.
    pub fn revoke_write_epoch(&self) -> u64 {
        self.write_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Move a returning owner's still-held inputs to its new cleanup epoch. Queued
    /// writes keep their original epoch, so this cannot revive revoked packets.
    pub fn carry_held_inputs(&self, previous: u64, current: u64) {
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        for epoch in tracker.keycodes.values_mut() {
            if *epoch == previous {
                *epoch = current;
            }
        }
        for pointer in tracker.pointers.values_mut() {
            if pointer.owner_epoch == previous {
                pointer.owner_epoch = current;
            }
        }
        if let Some(contact) = &mut tracker.uhid_contact
            && contact.owner_epoch == previous
        {
            contact.owner_epoch = current;
        }
    }

    fn ensure_v4_writable(&self) -> Result<(), AndroidError> {
        if self.protocol != ScrcpyProtocolVersion::V4 {
            return Err(AndroidError::Protocol(
                "scrcpy v4 control frames cannot be sent over a v2/v3 video-only session"
                    .to_owned(),
            ));
        }
        if self.closed.load(Ordering::Acquire) || self.tx.is_closed() {
            return Err(AndroidError::Transport(
                "scrcpy control channel is closed".to_owned(),
            ));
        }
        Ok(())
    }

    /// Returns `true` when the control socket has closed or been shut down.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.tx.is_closed()
    }

    /// Returns the latest live encoded video stream dimensions and geometry revision.
    #[must_use]
    pub fn video_geometry(&self) -> VideoGeometrySnapshot {
        *self
            .video_geometry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Sends raw pre-encoded scrcpy v4 control bytes over the control socket tagged with the
    /// current write epoch (so a mid-queue takeover discards stale writes before TCP).
    pub fn send_raw(&self, bytes: Vec<u8>) -> Result<(), AndroidError> {
        self.ensure_v4_writable()?;
        let epoch = self.current_write_epoch();
        self.tx
            .send(ControlWriterCmd::Normal { epoch, pkt: bytes })
            .map_err(|_| AndroidError::Transport("scrcpy control writer disconnected".to_owned()))
    }

    /// Sends one unconditional control/teardown packet and awaits actual TCP write+flush.
    pub async fn send_raw_flushed(
        &self,
        bytes: Vec<u8>,
        timeout: Duration,
    ) -> Result<bool, AndroidError> {
        self.ensure_v4_writable()?;
        let (done_tx, done_rx) = oneshot::channel();
        self.tx
            .send(ControlWriterCmd::RawFlushed {
                pkt: bytes,
                done: done_tx,
            })
            .map_err(|_| AndroidError::Transport("scrcpy control writer disconnected".to_owned()))?;
        match tokio::time::timeout(timeout, done_rx).await {
            Ok(Ok(ok)) => Ok(ok),
            Ok(Err(_)) => Ok(false),
            Err(_) => Ok(false),
        }
    }

    /// Returns `true` if `scrcpy-server` reported `INJECT_EVENTS` / `SecurityException`.
    #[must_use]
    pub fn is_inject_events_blocked(&self) -> bool {
        self.inject_events_blocked.load(Ordering::Acquire)
    }

    /// Marks `INJECT_EVENTS` blocked (called from server log monitor or tests).
    pub fn mark_inject_events_blocked(&self) {
        self.inject_events_blocked.store(true, Ordering::Release);
    }

    /// Returns currently held pointer slots.
    #[must_use]
    pub fn active_pointer_slots(&self) -> Vec<u8> {
        let mut slots: Vec<u8> = self
            .tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pointers
            .keys()
            .copied()
            .collect();
        slots.sort_unstable();
        slots
    }

    /// Returns currently held keycodes.
    #[must_use]
    pub fn active_keycodes(&self) -> Vec<i32> {
        self.tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keycodes
            .keys()
            .copied()
            .collect()
    }

    /// Sends an `INJECT_TOUCH_EVENT` with explicit Q16 pressure and updates active pointer tracking.
    #[allow(clippy::too_many_arguments)]
    pub fn send_touch_with_pressure(
        &self,
        action: TouchAction,
        pointer_slot: u8,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        pressure_q16: u16,
        buttons: i32,
    ) -> Result<(), AndroidError> {
        self.ensure_v4_writable()?;
        match action {
            TouchAction::Down | TouchAction::Move => {
                let epoch = self.current_write_epoch();
                let pkt = encode_inject_touch_event_with_pressure(
                    action,
                    pointer_slot,
                    x,
                    y,
                    screen_width,
                    screen_height,
                    pressure_q16,
                    buttons,
                );
                self.tx
                    .send(ControlWriterCmd::Normal {
                        epoch,
                        pkt: pkt.to_vec(),
                    })
                    .map_err(|_| {
                        AndroidError::Transport("scrcpy control writer disconnected".to_owned())
                    })?;
                let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
                tracker.pointers.insert(
                    pointer_slot,
                    ActivePointer {
                        x,
                        y,
                        width: screen_width,
                        height: screen_height,
                        owner_epoch: epoch,
                    },
                );
                Ok(())
            }
            TouchAction::Up | TouchAction::Cancel => {
                let up_id = {
                    let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
                    tracker.pointers.remove(&pointer_slot);
                    tracker.next_up_id = tracker.next_up_id.wrapping_add(1);
                    let id = tracker.next_up_id;
                    tracker.pending_wire_ups.insert(
                        id,
                        PendingUpItem::Touch {
                            action,
                            slot: pointer_slot,
                            x,
                            y,
                            width: screen_width,
                            height: screen_height,
                            buttons,
                        },
                    );
                    id
                };
                self.tx
                    .send(ControlWriterCmd::Release { up_id })
                    .map_err(|_| {
                        AndroidError::Transport("scrcpy control writer disconnected".to_owned())
                    })
            }
        }
    }

    /// Sends an `INJECT_TOUCH_EVENT` with protocol baseline pressure (`0xFFFF` on contact, `0` on release)
    /// and updates active pointer tracking.
    #[allow(clippy::too_many_arguments)]
    pub fn send_touch(
        &self,
        action: TouchAction,
        pointer_slot: u8,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        buttons: i32,
    ) -> Result<(), AndroidError> {
        self.send_touch_with_pressure(
            action,
            pointer_slot,
            x,
            y,
            screen_width,
            screen_height,
            u16::MAX,
            buttons,
        )
    }

    /// Returns the current UHID virtual touchscreen state for this session.
    #[must_use]
    pub fn uhid_state(&self) -> UhidState {
        self.uhid_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Enqueues `UHID_CREATE(id = 4)` once per session on the shared single control writer
    /// using the chosen descriptor (`Baseline8B` or `Extended14B`), leaving state in
    /// [`UhidState::Creating`] until real kernel node and display association are confirmed
    /// via [`Self::confirm_uhid_touch_mapped`].
    ///
    /// Mutually exclusive per session: refuses hot-swapping between 8 B and 14 B while
    /// already `Creating` or `Mapped` unless destroyed first.
    pub fn ensure_uhid_touch_registered(
        &self,
        descriptor: UhidDescriptorVersion,
    ) -> Result<UhidState, AndroidError> {
        self.ensure_v4_writable()?;
        let mut state_guard = self.uhid_state.lock().unwrap_or_else(|e| e.into_inner());
        match &*state_guard {
            UhidState::Mapped {
                descriptor: active,
                ..
            } if *active == descriptor => return Ok(state_guard.clone()),
            UhidState::Creating {
                descriptor: active,
            } if *active == descriptor => return Ok(state_guard.clone()),
            UhidState::Mapped {
                descriptor: active, ..
            }
            | UhidState::Creating { descriptor: active } => {
                return Err(AndroidError::InvalidArguments(format!(
                    "UHID touch device already active with {active:?}; destroy before switching to {descriptor:?}"
                )));
            }
            _ => {}
        }
        let creating = UhidState::Creating { descriptor };
        *state_guard = creating.clone();
        let pkt = encode_uhid_create(
            UHID_TOUCH_DEVICE_ID,
            UHID_TOUCH_VENDOR_ID,
            UHID_TOUCH_PRODUCT_ID,
            UHID_TOUCH_DEVICE_NAME,
            descriptor.report_descriptor(),
        )?;
        if let Err(err) = self.send_raw(pkt) {
            *state_guard = UhidState::Failed {
                reason: err.to_string(),
            };
            return Err(err);
        }
        Ok(creating)
    }

    /// Confirms that the kernel input node and Android display association for the previously
    /// created UHID touchscreen actually materialized, transitioning `Creating` -> `Mapped`.
    ///
    /// Requires a verified, non-empty `kernel_node` (e.g. `Some("/dev/input/eventN")`); passing
    /// `None` or a blank path is rejected without mutating `uhid_state`.
    pub fn confirm_uhid_touch_mapped(
        &self,
        descriptor: UhidDescriptorVersion,
        kernel_node: Option<String>,
        display_id: u32,
    ) -> Result<UhidState, AndroidError> {
        let verified_node = kernel_node
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                AndroidError::InvalidArguments(
                    "confirm_uhid_touch_mapped requires a verified non-empty kernel_node (e.g. /dev/input/eventN)"
                        .to_owned(),
                )
            })?;
        let mut state_guard = self.uhid_state.lock().unwrap_or_else(|e| e.into_inner());
        match &*state_guard {
            UhidState::Creating {
                descriptor: active,
            }
            | UhidState::Mapped {
                descriptor: active, ..
            } if *active == descriptor => {
                let mapped = UhidState::Mapped {
                    descriptor,
                    device_id: UHID_TOUCH_DEVICE_ID,
                    kernel_node: Some(verified_node),
                    display_id,
                };
                *state_guard = mapped.clone();
                Ok(mapped)
            }
            other => Err(AndroidError::Protocol(format!(
                "cannot confirm UHID {descriptor:?} mapped from state {other:?}"
            ))),
        }
    }

    /// Sends one 8-byte baseline UHID touchscreen report over the shared control writer.
    /// Requires the virtual device to have been confirmed [`UhidState::Mapped`].
    pub fn send_uhid_touch_8b(
        &self,
        tip_down: bool,
        contact_id: u8,
        x_abs: u16,
        y_abs: u16,
    ) -> Result<(), AndroidError> {
        self.ensure_v4_writable()?;
        {
            let st = self.uhid_state.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(
                *st,
                UhidState::Mapped {
                    descriptor: UhidDescriptorVersion::Baseline8B,
                    ..
                }
            ) {
                return Err(AndroidError::Protocol(format!(
                    "UHID 8B touch requires confirmed Mapped(Baseline8B) state, found {st:?}"
                )));
            }
        }
        let epoch = self.current_write_epoch();
        let report = encode_uhid_touch_report_8b(tip_down, contact_id, x_abs, y_abs);
        let pkt = encode_uhid_input(UHID_TOUCH_DEVICE_ID, &report)?;
        self.tx
            .send(ControlWriterCmd::Normal { epoch, pkt })
            .map_err(|_| AndroidError::Transport("scrcpy control writer disconnected".to_owned()))?;
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.uhid_contact = tip_down.then_some(ActiveUhidContact {
            device_id: UHID_TOUCH_DEVICE_ID,
            descriptor: UhidDescriptorVersion::Baseline8B,
            contact_id,
            x_abs,
            y_abs,
            owner_epoch: epoch,
        });
        Ok(())
    }

    /// Sends one 14-byte extended UHID touchscreen report over the shared control writer.
    /// Requires the virtual device to have been confirmed [`UhidState::Mapped`].
    #[allow(clippy::too_many_arguments)]
    pub fn send_uhid_touch_14b(
        &self,
        tip_down: bool,
        contact_id: u8,
        x_abs: u16,
        y_abs: u16,
        pressure: u16,
        width: u16,
        height: u16,
    ) -> Result<(), AndroidError> {
        self.ensure_v4_writable()?;
        {
            let st = self.uhid_state.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(
                *st,
                UhidState::Mapped {
                    descriptor: UhidDescriptorVersion::Extended14B,
                    ..
                }
            ) {
                return Err(AndroidError::Protocol(format!(
                    "UHID 14B touch requires confirmed Mapped(Extended14B) state, found {st:?}"
                )));
            }
        }
        let epoch = self.current_write_epoch();
        let report =
            encode_uhid_touch_report_14b(tip_down, contact_id, x_abs, y_abs, pressure, width, height);
        let pkt = encode_uhid_input(UHID_TOUCH_DEVICE_ID, &report)?;
        self.tx
            .send(ControlWriterCmd::Normal { epoch, pkt })
            .map_err(|_| AndroidError::Transport("scrcpy control writer disconnected".to_owned()))?;
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.uhid_contact = tip_down.then_some(ActiveUhidContact {
            device_id: UHID_TOUCH_DEVICE_ID,
            descriptor: UhidDescriptorVersion::Extended14B,
            contact_id,
            x_abs,
            y_abs,
            owner_epoch: epoch,
        });
        Ok(())
    }

    fn take_uhid_teardown_packets(&self) -> Result<Vec<Vec<u8>>, AndroidError> {
        let was_active = {
            let mut state_guard = self.uhid_state.lock().unwrap_or_else(|e| e.into_inner());
            let active = matches!(
                *state_guard,
                UhidState::Mapped { .. } | UhidState::Creating { .. }
            );
            *state_guard = UhidState::Absent;
            active
        };
        if !was_active {
            return Ok(Vec::new());
        }
        let mut packets = Vec::with_capacity(2);
        let held = self
            .tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .uhid_contact
            .take();
        if let Some(u) = held {
            let report: Vec<u8> = match u.descriptor {
                UhidDescriptorVersion::Baseline8B => {
                    encode_uhid_touch_report_8b(false, u.contact_id, u.x_abs, u.y_abs).to_vec()
                }
                UhidDescriptorVersion::Extended14B => {
                    encode_uhid_touch_report_14b(false, u.contact_id, u.x_abs, u.y_abs, 0, 0, 0)
                        .to_vec()
                }
            };
            packets.push(encode_uhid_input(u.device_id, &report)?);
        }
        packets.push(encode_uhid_destroy(UHID_TOUCH_DEVICE_ID).to_vec());
        Ok(packets)
    }

    /// Releases any held UHID contact and queues `UHID_DESTROY(id=4)` over the shared writer.
    pub fn destroy_uhid_touch(&self) -> Result<(), AndroidError> {
        for pkt in self.take_uhid_teardown_packets()? {
            self.send_raw(pkt)?;
        }
        Ok(())
    }

    /// Releases any held UHID contact and writes + flushes `UHID_DESTROY(id=4)` over TCP,
    /// returning `true` only when the peer-bound TCP write+flush completed within `timeout`.
    pub async fn destroy_uhid_touch_and_flush(
        &self,
        timeout: Duration,
    ) -> Result<bool, AndroidError> {
        let packets = self.take_uhid_teardown_packets()?;
        if packets.is_empty() {
            return Ok(true);
        }
        let mut all_ok = true;
        for pkt in packets {
            if !self.send_raw_flushed(pkt, timeout).await? {
                all_ok = false;
            }
        }
        Ok(all_ok)
    }

    /// Sends an `INJECT_SCROLL_EVENT`.
    pub fn send_scroll(
        &self,
        x: i32,
        y: i32,
        screen_width: u32,
        screen_height: u32,
        h_scroll: f64,
        v_scroll: f64,
        buttons: i32,
    ) -> Result<(), AndroidError> {
        let pkt = encode_inject_scroll_event(
            x,
            y,
            screen_width,
            screen_height,
            h_scroll,
            v_scroll,
            buttons,
        );
        self.send_raw(pkt.to_vec())
    }

    /// Sends an `INJECT_KEYCODE` and tracks held keycodes for `release_all()`.
    pub fn send_keycode(
        &self,
        action: KeyAction,
        keycode: i32,
        repeat: i32,
        meta_state: i32,
    ) -> Result<(), AndroidError> {
        self.ensure_v4_writable()?;
        match action {
            KeyAction::Down => {
                let epoch = self.current_write_epoch();
                let pkt = encode_inject_keycode(action, keycode, repeat, meta_state);
                self.tx
                    .send(ControlWriterCmd::Normal {
                        epoch,
                        pkt: pkt.to_vec(),
                    })
                    .map_err(|_| {
                        AndroidError::Transport("scrcpy control writer disconnected".to_owned())
                    })?;
                self.tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .keycodes
                    .insert(keycode, epoch);
                Ok(())
            }
            KeyAction::Up => {
                let up_id = {
                    let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
                    tracker.keycodes.remove(&keycode);
                    tracker.next_up_id = tracker.next_up_id.wrapping_add(1);
                    let id = tracker.next_up_id;
                    tracker.pending_wire_ups.insert(
                        id,
                        PendingUpItem::Key {
                            keycode,
                            repeat,
                            meta_state,
                        },
                    );
                    id
                };
                self.tx
                    .send(ControlWriterCmd::Release { up_id })
                    .map_err(|_| {
                        AndroidError::Transport("scrcpy control writer disconnected".to_owned())
                    })
            }
        }
    }

    /// Presses and releases a single Android keycode.
    pub fn press_keycode(&self, keycode: i32) -> Result<(), AndroidError> {
        self.send_keycode(KeyAction::Down, keycode, 0, 0)?;
        self.send_keycode(KeyAction::Up, keycode, 0, 0)
    }

    /// Sends `BACK_OR_SCREEN_ON` down + up.
    pub fn press_back_or_screen_on(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_back_or_screen_on(KeyAction::Down).to_vec())?;
        self.send_raw(encode_back_or_screen_on(KeyAction::Up).to_vec())
    }

    /// Sends ASCII text via chunked `INJECT_TEXT` packets.
    pub fn inject_text(&self, text: &str) -> Result<(), AndroidError> {
        let packets = encode_inject_text_packets(text);
        let total = packets.len();
        for (idx, pkt) in packets.into_iter().enumerate() {
            if let Err(err) = self.send_raw(pkt) {
                if idx > 0 {
                    return Err(AndroidError::Transport(format!(
                        "scrcpy control channel disconnected after dispatching {idx}/{total} inject_text packets: {err}"
                    )));
                }
                return Err(err);
            }
        }
        Ok(())
    }

    /// Sends ASCII text chunk-by-chunk over the control socket, awaiting TCP write+flush
    /// confirmation per chunk so callers know deterministically whether zero chunks were
    /// dispatched (`any_dispatched == false`, safe for fallback) or a prefix was already
    /// written before disconnect (`any_dispatched == true`, MUST NOT replay full text over ADB).
    pub async fn inject_text_flushed(
        &self,
        text: &str,
        chunk_timeout: Duration,
    ) -> Result<usize, TextInjectError> {
        self.inject_text_flushed_cancellable(text, chunk_timeout, CancellationToken::new())
            .await
    }

    /// Cancellable & write-epoch-fenced variant of [`Self::inject_text_flushed`].
    /// Stops immediately between chunks if `cancel` fires or `write_epoch` is revoked.
    pub async fn inject_text_flushed_cancellable(
        &self,
        text: &str,
        chunk_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<usize, TextInjectError> {
        let packets = encode_inject_text_packets(text);
        let packets_total = packets.len();
        if packets_total == 0 {
            return Ok(0);
        }
        if cancel.is_cancelled() {
            return Err(TextInjectError {
                packets_sent: 0,
                packets_total,
                any_dispatched: false,
                error: AndroidError::Cancelled {
                    operation: "scrcpy_inject_text".to_owned(),
                },
            });
        }
        if let Err(error) = self.ensure_v4_writable() {
            return Err(TextInjectError {
                packets_sent: 0,
                packets_total,
                any_dispatched: false,
                error,
            });
        }

        let start_epoch = self.current_write_epoch();
        let mut packets_sent = 0usize;
        for (idx, pkt) in packets.into_iter().enumerate() {
            if cancel.is_cancelled() || self.current_write_epoch() != start_epoch {
                return Err(TextInjectError {
                    packets_sent,
                    packets_total,
                    any_dispatched: idx > 0,
                    error: AndroidError::Cancelled {
                        operation: "scrcpy_inject_text".to_owned(),
                    },
                });
            }
            if let Err(error) = self.ensure_v4_writable() {
                return Err(TextInjectError {
                    packets_sent,
                    packets_total,
                    any_dispatched: idx > 0,
                    error,
                });
            }
            let (done_tx, done_rx) = oneshot::channel();
            if self
                .tx
                .send(ControlWriterCmd::NormalFlushed {
                    epoch: start_epoch,
                    pkt,
                    done: done_tx,
                })
                .is_err()
            {
                return Err(TextInjectError {
                    packets_sent,
                    packets_total,
                    any_dispatched: idx > 0,
                    error: AndroidError::Transport("scrcpy control writer disconnected".to_owned()),
                });
            }
            let step = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(TextInjectError {
                        packets_sent,
                        packets_total,
                        any_dispatched: true,
                        error: AndroidError::Cancelled {
                            operation: "scrcpy_inject_text".to_owned(),
                        },
                    });
                }
                res = tokio::time::timeout(chunk_timeout, done_rx) => res,
            };
            match step {
                Ok(Ok(Ok(()))) => {
                    packets_sent = idx + 1;
                }
                Ok(Ok(Err(write_attempted))) => {
                    return Err(TextInjectError {
                        packets_sent,
                        packets_total,
                        any_dispatched: idx > 0 || write_attempted,
                        error: if !write_attempted && self.current_write_epoch() != start_epoch {
                            AndroidError::Cancelled {
                                operation: "scrcpy_inject_text".to_owned(),
                            }
                        } else {
                            AndroidError::Transport(format!(
                                "scrcpy inject_text failed on chunk {}/{} (write_attempted={write_attempted})",
                                idx + 1,
                                packets_total
                            ))
                        },
                    });
                }
                Ok(Err(_)) => {
                    return Err(TextInjectError {
                        packets_sent,
                        packets_total,
                        any_dispatched: true,
                        error: AndroidError::Transport(format!(
                            "scrcpy control writer terminated while flushing inject_text chunk {}/{}",
                            idx + 1,
                            packets_total
                        )),
                    });
                }
                Err(_) => {
                    return Err(TextInjectError {
                        packets_sent,
                        packets_total,
                        any_dispatched: true,
                        error: AndroidError::Timeout {
                            operation: "scrcpy_inject_text".to_owned(),
                            timeout_ms: chunk_timeout.as_millis() as u64,
                        },
                    });
                }
            }
        }
        Ok(packets_sent)
    }

    /// Returns the number of currently registered `AckClipboard` waiters (for leak verification).
    #[must_use]
    pub fn pending_ack_count(&self) -> usize {
        self.pending_acks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Returns the per-session clipboard serialization mutex so concurrent clipboard
    /// paste/restore sequences on the SAME device serialize cleanly without blocking touch
    /// or other devices.
    #[must_use]
    pub fn clipboard_op_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.clipboard_op_lock)
    }

    /// Returns `true` if a previous `GET_CLIPBOARD` timed out or was cancelled, making
    /// future unsequenced `GET_CLIPBOARD` correlation unsafe until the session reconnects.
    #[must_use]
    pub fn is_clipboard_read_corrupted(&self) -> bool {
        self.clipboard_read_corrupted.load(Ordering::Acquire)
    }

    /// Sends `GET_CLIPBOARD(copyKey=0)` (no Ctrl+C simulation) and awaits the single
    /// matching device reply even when `clipboard_autosync = false`.
    ///
    /// Returns [`ClipboardSnapshot::Unavailable`] (never fake `""`) on timeout, truncation
    /// ceiling (`>= 262_139` bytes), or lost correlation after a prior timed-out/cancelled GET.
    pub async fn get_clipboard(&self, timeout: Duration) -> Result<ClipboardSnapshot, AndroidError> {
        self.ensure_v4_writable()?;
        if self.clipboard_read_corrupted.load(Ordering::Acquire) {
            return Ok(ClipboardSnapshot::Unavailable(
                "clipboard_read_correlation_lost".to_owned(),
            ));
        }

        let (tx, rx) = oneshot::channel();
        {
            let mut slot = self
                .pending_clipboard_get
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if slot.is_some() {
                return Ok(ClipboardSnapshot::Unavailable(
                    "clipboard_get_already_in_flight".to_owned(),
                ));
            }
            *slot = Some(tx);
        }

        let mut guard = PendingClipboardGetGuard {
            pending_get: &self.pending_clipboard_get,
            corrupted: &self.clipboard_read_corrupted,
            armed: true,
        };

        if let Err(err) = self.send_raw(encode_get_clipboard(0).to_vec()) {
            // Send failed before hitting the wire: clear waiter without marking correlation lost.
            guard.armed = false;
            let _ = self
                .pending_clipboard_get
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(text)) => {
                guard.armed = false;
                if text.len() > MAX_SET_CLIPBOARD_BYTES
                    || text.len() >= MAX_SERVER_GET_CLIPBOARD_BYTES
                {
                    return Ok(ClipboardSnapshot::Unavailable(format!(
                        "clipboard_snapshot_exceeds_set_limit({}_bytes)",
                        text.len()
                    )));
                }
                Ok(ClipboardSnapshot::TextOnly(text))
            }
            Ok(Err(_)) => {
                guard.armed = false;
                Ok(ClipboardSnapshot::Unavailable(
                    "clipboard_reader_closed".to_owned(),
                ))
            }
            Err(_) => {
                // Dropping `guard` removes the waiter AND marks `clipboard_read_corrupted = true`
                // so any late server reply is never paired with a future GET_CLIPBOARD.
                drop(guard);
                Ok(ClipboardSnapshot::Unavailable(format!(
                    "clipboard_get_timeout({}ms)",
                    timeout.as_millis()
                )))
            }
        }
    }

    /// Sends `SET_CLIPBOARD` with a monotonic sequence number and optionally waits
    /// for `DeviceMessage::AckClipboard(seq)`.
    ///
    /// Encodes and validates payload length BEFORE reserving a `pending_acks` slot,
    /// cleans up that slot deterministically via an RAII drop guard (even on timeout,
    /// future cancellation/drop, or panic), keeps `ok` (packet enqueued to control socket)
    /// and `acked` (device ACK observed) strictly separate, and NEVER blindly retries paste
    /// when `acked == false`.
    pub async fn set_clipboard(
        &self,
        text: &str,
        paste: bool,
        wait_ack_timeout: Duration,
    ) -> Result<ClipboardSetReceipt, AndroidError> {
        self.ensure_v4_writable()?;
        let seq = self.next_clip_seq.fetch_add(1, Ordering::AcqRel);
        let pkt = encode_set_clipboard(seq, paste, text)?;

        let (ack_rx, mut ack_guard) = if !wait_ack_timeout.is_zero() {
            let (tx, rx) = oneshot::channel();
            self.pending_acks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(seq, tx);
            (
                Some(rx),
                Some(PendingAckGuard {
                    pending_acks: &self.pending_acks,
                    seq,
                    armed: true,
                }),
            )
        } else {
            (None, None)
        };

        self.send_raw(pkt)?;

        let acked = if let Some(rx) = ack_rx {
            match tokio::time::timeout(wait_ack_timeout, rx).await {
                Ok(Ok(())) => {
                    if let Some(g) = ack_guard.as_mut() {
                        g.armed = false;
                    }
                    true
                }
                _ => false,
            }
        } else {
            false
        };
        drop(ack_guard);

        Ok(ClipboardSetReceipt {
            ok: true,
            acked,
            sequence: seq,
        })
    }

    /// Sends `SET_DISPLAY_POWER`.
    pub fn set_display_power(&self, on: bool) -> Result<(), AndroidError> {
        self.send_raw(encode_set_display_power(on).to_vec())
    }

    /// Requests the server to emit a fresh IDR keyframe (`RESET_VIDEO`).
    pub fn reset_video(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_empty_control(ControlMsgType::ResetVideo).to_vec())
    }

    /// Rotates the device display (`ROTATE_DEVICE`).
    pub fn rotate_device(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_empty_control(ControlMsgType::RotateDevice).to_vec())
    }

    /// Expands the notification shade.
    pub fn expand_notifications(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_empty_control(ControlMsgType::ExpandNotificationPanel).to_vec())
    }

    /// Expands the quick-settings shade.
    pub fn expand_settings(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_empty_control(ControlMsgType::ExpandSettingsPanel).to_vec())
    }

    /// Collapses notification/settings panels.
    pub fn collapse_panels(&self) -> Result<(), AndroidError> {
        self.send_raw(encode_empty_control(ControlMsgType::CollapsePanels).to_vec())
    }

    fn snapshot_pending_release_targets(
        &self,
        only_epoch: Option<u64>,
    ) -> (Vec<u8>, Vec<i32>, bool) {
        let tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        let mut slots: BTreeSet<u8> = tracker
            .pointers
            .iter()
            .filter(|(_, p)| only_epoch.is_none_or(|ep| p.owner_epoch == ep))
            .map(|(&slot, _)| slot)
            .collect();
        let mut keys: BTreeSet<i32> = tracker
            .keycodes
            .iter()
            .filter(|(_, ep)| only_epoch.is_none_or(|target| **ep == target))
            .map(|(&kc, _)| kc)
            .collect();
        for item in tracker.pending_wire_ups.values() {
            match *item {
                PendingUpItem::Touch { slot, .. } => {
                    slots.insert(slot);
                }
                PendingUpItem::Key { keycode: kc, .. } => {
                    keys.insert(kc);
                }
            }
        }
        let has_uhid = tracker
            .uhid_contact
            .is_some_and(|u| only_epoch.is_none_or(|ep| u.owner_epoch == ep));
        let has_work = !slots.is_empty()
            || !keys.is_empty()
            || !tracker.pending_wire_ups.is_empty()
            || has_uhid;
        (
            slots.into_iter().collect(),
            keys.into_iter().collect(),
            has_work,
        )
    }

    /// Releases every held pointer slot & keycode (and flushes any queued manual UPs)
    /// over TCP with real write+flush confirmation (default 300 ms flush budget).
    ///
    /// Never clears held state before TCP write+flush succeeds; reports
    /// `delivered: false, unknown_delivery: true` when the control socket is dead or fails flush.
    pub async fn release_all(&self) -> ReleaseAllReceipt {
        self.release_all_and_flush(Duration::from_millis(300)).await
    }

    /// Releases every currently held pointer slot & keycode (plus any unflushed manual UPs)
    /// and awaits actual TCP write+flush confirmation from the async control writer (up to `timeout`).
    pub async fn release_all_and_flush(&self, timeout: Duration) -> ReleaseAllReceipt {
        self.release_all_for_epoch(None, timeout).await
    }

    /// Releases ONLY held pointers/keys/UHID contacts owned by `only_epoch` (or all when `None`),
    /// preventing a late cleanup from an evicted owner from releasing a newer owner's contacts.
    pub async fn release_all_for_epoch(
        &self,
        only_epoch: Option<u64>,
        timeout: Duration,
    ) -> ReleaseAllReceipt {
        let (released_pointer_slots, released_keycodes, has_work) =
            self.snapshot_pending_release_targets(only_epoch);
        if !has_work {
            return ReleaseAllReceipt {
                released_pointer_slots,
                released_keycodes,
                delivered: true,
                unknown_delivery: false,
            };
        }
        if self.closed.load(Ordering::Acquire) {
            return ReleaseAllReceipt {
                released_pointer_slots,
                released_keycodes,
                delivered: false,
                unknown_delivery: true,
            };
        }
        let (done_tx, done_rx) = oneshot::channel();
        if self
            .tx
            .send(ControlWriterCmd::ReleaseAndFlush {
                only_epoch,
                done: done_tx,
            })
            .is_err()
        {
            return ReleaseAllReceipt {
                released_pointer_slots,
                released_keycodes,
                delivered: false,
                unknown_delivery: true,
            };
        }
        let delivered = match tokio::time::timeout(timeout, done_rx).await {
            Ok(Ok(ok)) => ok,
            _ => false,
        };
        ReleaseAllReceipt {
            released_pointer_slots,
            released_keycodes,
            delivered,
            unknown_delivery: !delivered,
        }
    }

    /// Synchronous emergency UP-packet flush used by [`ScrcpyV4Session::drop`] and fallback
    /// shutdown AFTER the async control writer task has been aborted, so `Drop` / panic unwinding
    /// even on `current_thread` Tokio runtimes reliably flushes all held and pending UP packets
    /// over TCP using current live `video_geometry`.
    fn release_all_sync_emergency(&self) -> ReleaseAllReceipt {
        let (released_pointer_slots, released_keycodes, has_work) =
            self.snapshot_pending_release_targets(None);
        let uhid_teardown = self.take_uhid_teardown_packets().unwrap_or_default();
        if !has_work && uhid_teardown.is_empty() {
            return ReleaseAllReceipt {
                released_pointer_slots,
                released_keycodes,
                delivered: true,
                unknown_delivery: false,
            };
        }
        let live_geom = self.video_geometry();
        let (up_ids, ptr_slots, key_codes, mut packets) = {
            let guard = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            let mut up_ids = Vec::with_capacity(guard.pending_wire_ups.len());
            let mut packets = Vec::with_capacity(
                guard.pending_wire_ups.len()
                    + guard.pointers.len()
                    + guard.keycodes.len()
                    + uhid_teardown.len(),
            );
            for (&id, &item) in &guard.pending_wire_ups {
                up_ids.push(id);
                packets.push(encode_pending_up(item, live_geom));
            }
            let mut ptr_slots = Vec::with_capacity(guard.pointers.len());
            for (&slot, &p) in &guard.pointers {
                ptr_slots.push(slot);
                packets.push(encode_pending_up(
                    PendingUpItem::Touch {
                        action: TouchAction::Up,
                        slot,
                        x: p.x,
                        y: p.y,
                        width: p.width,
                        height: p.height,
                        buttons: 0,
                    },
                    live_geom,
                ));
            }
            let mut key_codes = Vec::with_capacity(guard.keycodes.len());
            for &kc in guard.keycodes.keys() {
                key_codes.push(kc);
                packets.push(encode_pending_up(
                    PendingUpItem::Key {
                        keycode: kc,
                        repeat: 0,
                        meta_state: 0,
                    },
                    live_geom,
                ));
            }
            (up_ids, ptr_slots, key_codes, packets)
        };
        packets.extend(uhid_teardown);

        let mut guard = self
            .emergency_sync_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(stream) = guard.as_mut() else {
            return ReleaseAllReceipt {
                released_pointer_slots,
                released_keycodes,
                delivered: false,
                unknown_delivery: true,
            };
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_write_timeout(Some(EMERGENCY_DROP_WRITE_TIMEOUT));
        let mut delivered = true;
        for pkt in &packets {
            if stream.write_all(pkt).is_err() {
                delivered = false;
                break;
            }
        }
        if delivered && stream.flush().is_err() {
            delivered = false;
        }
        if delivered {
            let mut t = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
            for id in up_ids {
                t.pending_wire_ups.remove(&id);
            }
            for slot in ptr_slots {
                t.pointers.remove(&slot);
            }
            for kc in key_codes {
                t.keycodes.remove(&kc);
            }
        }
        ReleaseAllReceipt {
            released_pointer_slots,
            released_keycodes,
            delivered,
            unknown_delivery: !delivered,
        }
    }

    fn close_emergency_socket(&self) {
        if let Ok(mut guard) = self.emergency_sync_tx.lock() {
            guard.take();
        }
    }
}

/// Attached scrcpy control channel owning the async writer/reader tasks for a connected
/// control [`TcpStream`].
///
/// Shared by [`ScrcpyV4Session`] and lightweight dual-socket streaming sessions so there is
/// a single control protocol implementation across the workspace. Dropping the channel
/// immediately marks it closed, cancels its tasks, flushes any held emergency UP packets,
/// and releases the underlying socket.
pub struct ScrcpyControlChannel {
    handle: ScrcpyControlHandle,
    remote_clipboard_rx: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
    shutdown_done: AtomicBool,
    /// Set to `true` when ownership is transferred into [`ScrcpyV4Session`], which runs its
    /// own coordinated video+control shutdown in `shutdown()`/`Drop`.
    detached_to_session: bool,
}

impl ScrcpyControlChannel {
    /// Attaches control writer and device-message reader tasks to an already-connected
    /// `scrcpy-server` control TCP stream.
    #[allow(clippy::too_many_arguments)]
    pub fn attach_tcp(
        ctrl_stream: TcpStream,
        protocol: ScrcpyProtocolVersion,
        clipboard_autosync: bool,
        video_geometry: Arc<Mutex<VideoGeometrySnapshot>>,
        inject_events_blocked: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        // Keep a nonblocking std clone strictly for synchronous emergency `Drop` UP flushing
        // (never flipped to blocking until after the async writer task is aborted in `Drop`).
        let std_ctrl = ctrl_stream.into_std().map_err(|err| {
            AndroidError::Transport(format!("failed detaching control socket: {err}"))
        })?;
        let emergency_clone = std_ctrl.try_clone().ok();
        let _ = std_ctrl.set_nonblocking(true);
        let tokio_ctrl = TcpStream::from_std(std_ctrl).map_err(|err| {
            AndroidError::Transport(format!("failed re-attaching control socket: {err}"))
        })?;
        let emergency_sync_tx = Arc::new(Mutex::new(emergency_clone));

        let (mut ctrl_read, mut ctrl_write) = tokio_ctrl.into_split();
        let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ControlWriterCmd>();
        let (clip_tx, clip_rx) = mpsc::unbounded_channel::<String>();
        let pending_acks: Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_clipboard_get: Arc<Mutex<Option<oneshot::Sender<String>>>> =
            Arc::new(Mutex::new(None));
        let clipboard_read_corrupted = Arc::new(AtomicBool::new(false));
        let clipboard_op_lock = Arc::new(tokio::sync::Mutex::new(()));
        let uhid_state = Arc::new(Mutex::new(UhidState::Absent));
        let tracker = Arc::new(Mutex::new(ActiveInputTracker::default()));
        let write_epoch = Arc::new(AtomicU64::new(0));

        let mut tasks = Vec::with_capacity(2);

        let writer_cancel = cancel.clone();
        let writer_closed = Arc::clone(&closed);
        let writer_tracker = Arc::clone(&tracker);
        let writer_geom = Arc::clone(&video_geometry);
        let writer_epoch = Arc::clone(&write_epoch);
        tasks.push(tokio::spawn(async move {
            loop {
                let cmd = tokio::select! {
                    biased;
                    _ = writer_cancel.cancelled() => {
                        // Never emit queued normal commands (text/clicks/downs) after cancellation;
                        // discard normal queue entries and flush ONLY UP releases for held inputs!
                        writer_closed.store(true, Ordering::Release);
                        let mut pending_flush_waiters = Vec::new();
                        while let Ok(rem) = ctrl_rx.try_recv() {
                            match rem {
                                ControlWriterCmd::ReleaseAndFlush { done, .. } => {
                                    pending_flush_waiters.push(done);
                                }
                                ControlWriterCmd::NormalFlushed { done, .. } => {
                                    let _ = done.send(Err(false));
                                }
                                ControlWriterCmd::RawFlushed { done, .. } => {
                                    let _ = done.send(false);
                                }
                                _ => {}
                            }
                        }
                        let ok = flush_all_pending_and_held(
                            &mut ctrl_write,
                            &writer_tracker,
                            &writer_geom,
                            None,
                        )
                        .await;
                        for done in pending_flush_waiters {
                            let _ = done.send(ok);
                        }
                        break;
                    }
                    maybe_cmd = ctrl_rx.recv() => match maybe_cmd {
                        Some(c) => c,
                        None => break,
                    }
                };
                match cmd {
                    ControlWriterCmd::Normal { epoch, pkt } => {
                        if writer_cancel.is_cancelled()
                            || writer_epoch.load(Ordering::Acquire) != epoch
                        {
                            continue;
                        }
                        if ctrl_write.write_all(&pkt).await.is_err() {
                            break;
                        }
                    }
                    ControlWriterCmd::NormalFlushed { epoch, pkt, done } => {
                        if writer_cancel.is_cancelled()
                            || writer_closed.load(Ordering::Acquire)
                            || writer_epoch.load(Ordering::Acquire) != epoch
                        {
                            let _ = done.send(Err(false));
                            continue;
                        }
                        if ctrl_write.write_all(&pkt).await.is_err()
                            || ctrl_write.flush().await.is_err()
                        {
                            let _ = done.send(Err(true));
                            break;
                        }
                        let _ = done.send(Ok(()));
                    }
                    ControlWriterCmd::RawFlushed { pkt, done } => {
                        if writer_closed.load(Ordering::Acquire) {
                            let _ = done.send(false);
                            continue;
                        }
                        let ok = ctrl_write.write_all(&pkt).await.is_ok()
                            && ctrl_write.flush().await.is_ok();
                        let _ = done.send(ok);
                        if !ok {
                            break;
                        }
                    }
                    ControlWriterCmd::Release { up_id } => {
                        let item = writer_tracker
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pending_wire_ups
                            .get(&up_id)
                            .copied();
                        if let Some(item) = item {
                            let live_geom =
                                *writer_geom.lock().unwrap_or_else(|e| e.into_inner());
                            let pkt = encode_pending_up(item, live_geom);
                            if ctrl_write.write_all(&pkt).await.is_err()
                                || ctrl_write.flush().await.is_err()
                            {
                                break;
                            }
                            writer_tracker
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .pending_wire_ups
                                .remove(&up_id);
                        }
                    }
                    ControlWriterCmd::ReleaseAndFlush { only_epoch, done } => {
                        let ok = flush_all_pending_and_held(
                            &mut ctrl_write,
                            &writer_tracker,
                            &writer_geom,
                            only_epoch,
                        )
                        .await;
                        let _ = done.send(ok);
                        if !ok {
                            break;
                        }
                    }
                }
            }
            writer_closed.store(true, Ordering::Release);
        }));

        let reader_cancel = cancel.clone();
        let reader_closed = Arc::clone(&closed);
        let acks_ref = Arc::clone(&pending_acks);
        let get_clip_ref = Arc::clone(&pending_clipboard_get);
        let clipboard_enabled = clipboard_autosync;
        tasks.push(tokio::spawn(async move {
            let mut dev_parser = ScrcpyDeviceMessageParser::new(false);
            let mut buf = [0u8; 8192];
            loop {
                let n = tokio::select! {
                    biased;
                    _ = reader_cancel.cancelled() => break,
                    res = ctrl_read.read(&mut buf) => match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    }
                };
                let Ok(msgs) = dev_parser.push(&buf[..n]) else {
                    break;
                };
                for msg in msgs {
                    match msg {
                        ScrcpyDeviceMessage::AckClipboard(seq) => {
                            if let Some(tx) = acks_ref
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&seq)
                            {
                                let _ = tx.send(());
                            }
                        }
                        ScrcpyDeviceMessage::Clipboard(text) => {
                            // Always deliver replies to an active explicit `GET_CLIPBOARD`
                            // request even when `clipboard_autosync == false` (fixes 63a L3 bug).
                            // Unsolicited packets when autosync=false are intentionally dropped.
                            let waiter = get_clip_ref
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .take();
                            if let Some(tx) = waiter {
                                let _ = tx.send(text);
                            } else if clipboard_enabled {
                                let _ = clip_tx.send(text);
                            }
                        }
                        ScrcpyDeviceMessage::UhidOutput { .. } => {}
                    }
                }
            }
            reader_closed.store(true, Ordering::Release);
            let _ = get_clip_ref.lock().unwrap_or_else(|e| e.into_inner()).take();
        }));

        let handle = ScrcpyControlHandle {
            tx: ctrl_tx,
            emergency_sync_tx,
            next_clip_seq: Arc::new(AtomicU64::new(1)),
            pending_acks,
            pending_clipboard_get,
            clipboard_read_corrupted,
            clipboard_op_lock,
            uhid_state,
            tracker,
            video_geometry,
            write_epoch,
            inject_events_blocked,
            closed: Arc::clone(&closed),
            protocol,
        };

        Ok(Self {
            handle,
            remote_clipboard_rx: Mutex::new(Some(clip_rx)),
            tasks: Mutex::new(tasks),
            closed,
            cancel,
            shutdown_done: AtomicBool::new(false),
            detached_to_session: false,
        })
    }

    /// Convenience constructor for dual-socket streaming sessions that open a real
    /// `control=true` TCP socket outside [`ScrcpyV4Session`].
    ///
    /// Uses `ScrcpyProtocolVersion::V4` control framing (`INJECT_TEXT`, `SET_CLIPBOARD`,
    /// and `AckClipboard` share identical wire layouts across scrcpy 2.1+, 3.x, and 4.x).
    pub fn attach_standalone_tcp(
        ctrl_stream: TcpStream,
        clipboard_autosync: bool,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        Self::attach_tcp(
            ctrl_stream,
            ScrcpyProtocolVersion::V4,
            clipboard_autosync,
            Arc::new(Mutex::new(VideoGeometrySnapshot::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            cancel,
        )
    }

    /// Returns a cloneable thread-safe handle for sending control packets and awaiting ACKs.
    #[must_use]
    pub fn handle(&self) -> ScrcpyControlHandle {
        self.handle.clone()
    }

    /// Takes the optional remote-clipboard receiver (populated only when `clipboard_autosync=true`).
    pub fn take_remote_clipboard_rx(&self) -> Option<mpsc::UnboundedReceiver<String>> {
        self.remote_clipboard_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Immediately marks the control channel closed, cancels and aborts its background tasks,
    /// flushes any held emergency UP packets, and closes the underlying emergency socket.
    ///
    /// Returns the emergency [`ReleaseAllReceipt`] so callers can detect unconfirmed release
    /// of held pointers/keys when the socket was already dead. Idempotent across repeat calls.
    pub fn shutdown(&self) -> ReleaseAllReceipt {
        self.closed.store(true, Ordering::Release);
        self.cancel.cancel();
        if let Ok(mut tasks) = self.tasks.lock() {
            for h in tasks.drain(..) {
                h.abort();
            }
        }
        if self.shutdown_done.swap(true, Ordering::AcqRel) {
            return ReleaseAllReceipt {
                released_pointer_slots: Vec::new(),
                released_keycodes: Vec::new(),
                delivered: true,
                unknown_delivery: false,
            };
        }
        let receipt = self.handle.release_all_sync_emergency();
        self.handle.close_emergency_socket();
        receipt
    }

    fn into_session_parts(
        mut self,
    ) -> (
        ScrcpyControlHandle,
        Option<mpsc::UnboundedReceiver<String>>,
        Vec<tokio::task::JoinHandle<()>>,
    ) {
        self.detached_to_session = true;
        let handle = self.handle.clone();
        let clip_rx = self
            .remote_clipboard_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(|e| e.into_inner()));
        (handle, clip_rx, tasks)
    }
}

impl Drop for ScrcpyControlChannel {
    fn drop(&mut self) {
        if !self.detached_to_session {
            let _ = self.shutdown();
        }
    }
}

/// Handshake metadata reported once a scrcpy v4 session completes startup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrcpySessionInfo {
    pub serial: String,
    pub scid: Option<String>,
    pub forwarded_port: Option<u16>,
    pub device_name: String,
    pub codec_id: String,
    pub codec_profile: String,
    pub width: u32,
    pub height: u32,
    pub control_ready: bool,
    /// `true` if at least one video frame was received during startup handshake; `false` when
    /// handshake completed on metadata + dimensions alone (e.g. completely static screen).
    pub has_valid_frame: bool,
    pub first_frame_latency_ms: Option<u64>,
    /// Verified SHA-256 hex digest of the deployed `scrcpy-server` jar (`""` in socket-only tests).
    #[serde(default)]
    pub server_sha256: String,
}

#[cfg(feature = "openh264-decode")]
struct PixelDecoderInner {
    rx_template: watch::Receiver<Option<Arc<LatestDecodedFrame>>>,
    latest: Arc<Mutex<Option<Arc<LatestDecodedFrame>>>>,
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
    active_consumers: usize,
}

/// Refcounted subscription to [`ScrcpyV4Session`]'s shared on-demand OpenH264 RGBA decoder.
///
/// Dropping the last active [`PixelDecoderSubscription`] immediately cancels and tears down
/// the background software H.264 decoder task so pure H.264 passthrough subscribers return to
/// zero software-decoding overhead.
#[cfg(feature = "openh264-decode")]
pub struct PixelDecoderSubscription {
    hub: Arc<Mutex<Option<PixelDecoderInner>>>,
    rx: watch::Receiver<Option<Arc<LatestDecodedFrame>>>,
}

#[cfg(feature = "openh264-decode")]
impl PixelDecoderSubscription {
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.rx.changed().await
    }

    #[must_use]
    pub fn borrow(&self) -> watch::Ref<'_, Option<Arc<LatestDecodedFrame>>> {
        self.rx.borrow()
    }

    #[must_use]
    pub fn latest(&self) -> Option<Arc<LatestDecodedFrame>> {
        self.rx.borrow().clone()
    }
}

#[cfg(feature = "openh264-decode")]
impl Clone for PixelDecoderSubscription {
    fn clone(&self) -> Self {
        if let Ok(mut guard) = self.hub.lock()
            && let Some(inner) = guard.as_mut()
        {
            inner.active_consumers = inner.active_consumers.saturating_add(1);
        }
        Self {
            hub: Arc::clone(&self.hub),
            rx: self.rx.clone(),
        }
    }
}

#[cfg(feature = "openh264-decode")]
impl Drop for PixelDecoderSubscription {
    fn drop(&mut self) {
        let mut to_stop: Option<(CancellationToken, Option<tokio::task::JoinHandle<()>>)> = None;
        if let Ok(mut guard) = self.hub.lock()
            && let Some(inner) = guard.as_mut()
        {
            inner.active_consumers = inner.active_consumers.saturating_sub(1);
            if inner.active_consumers == 0 {
                let removed = guard.take();
                if let Some(mut stopped) = removed {
                    to_stop = Some((stopped.cancel.clone(), stopped.task.take()));
                }
            }
        }
        if let Some((cancel, task)) = to_stop {
            cancel.cancel();
            if let Some(h) = task {
                h.abort();
            }
        }
    }
}

/// Live bidirectional scrcpy v4 session owning one video socket, one control socket,
/// multi-subscriber fan-out, optional single on-demand RGBA decoder, and scoped
/// `adb forward` / child-process / cross-config file-lock cleanup.
pub struct ScrcpyV4Session {
    session_epoch: u64,
    info: ScrcpySessionInfo,
    subscribers: Arc<Mutex<Vec<SubscriberSlot>>>,
    video_epoch: Arc<Mutex<VideoEpochState>>,
    video_geometry: Arc<Mutex<VideoGeometrySnapshot>>,
    control: Option<ScrcpyControlHandle>,
    remote_clipboard_rx: Mutex<Option<mpsc::UnboundedReceiver<String>>>,
    frames_received: Arc<AtomicU64>,
    keyframes_received: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
    #[cfg(feature = "openh264-decode")]
    pixel_decoder: Arc<Mutex<Option<PixelDecoderInner>>>,
    closed: Arc<AtomicBool>,
    cancel: CancellationToken,
    resources: ActiveScrcpyResources,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl ScrcpyV4Session {
    /// Returns the monotonic epoch assigned to this session instance.
    #[must_use]
    pub fn session_epoch(&self) -> u64 {
        self.session_epoch
    }

    /// Returns handshake metadata.
    #[must_use]
    pub fn info(&self) -> &ScrcpySessionInfo {
        &self.info
    }

    /// Increments `video_geometry.geometry_rev` (e.g. on 0° <-> 180° same-dimensions rotation)
    /// so cached decoded frames and prior geometry bindings invalidate cleanly.
    pub fn invalidate_geometry_rev(&self) -> u64 {
        let mut g = self
            .video_geometry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        g.geometry_rev = g.geometry_rev.saturating_add(1);
        g.geometry_rev
    }

    /// Returns `true` while the shared on-demand H.264->RGBA pixel decoder is actively running
    /// (at least one [`PixelDecoderSubscription`] is alive).
    #[cfg(feature = "openh264-decode")]
    #[must_use]
    pub fn pixel_decoder_spawned(&self) -> bool {
        self.pixel_decoder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns the most recently decoded RGBA frame if the shared pixel decoder is running
    /// and its frame still matches the current live `geometry_rev` and open session.
    #[cfg(feature = "openh264-decode")]
    #[must_use]
    pub fn latest_decoded_frame(&self) -> Option<Arc<LatestDecodedFrame>> {
        if self.is_closed() {
            return None;
        }
        let live_rev = self.video_geometry().geometry_rev;
        let latest_arc = {
            let guard = self
                .pixel_decoder
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.as_ref().map(|inner| Arc::clone(&inner.latest))
        }?;
        let frame = latest_arc.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        if live_rev > 0 && frame.geometry_rev != live_rev {
            return None;
        }
        Some(frame)
    }

    /// Lazily spawns AT MOST ONE shared `H264StreamDecoder` task for this session and
    /// returns a refcounted [`PixelDecoderSubscription`] yielding [`LatestDecodedFrame`]s.
    ///
    /// Pure H.264 passthrough consumers pay zero software decoding cost when no pixel
    /// subscription is held, and dropping the last subscription stops decoding immediately.
    #[cfg(feature = "openh264-decode")]
    pub fn ensure_pixel_decoder(&self) -> PixelDecoderSubscription {
        let mut guard = self
            .pixel_decoder
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(inner) = guard.as_mut() {
            inner.active_consumers = inner.active_consumers.saturating_add(1);
            return PixelDecoderSubscription {
                hub: Arc::clone(&self.pixel_decoder),
                rx: inner.rx_template.clone(),
            };
        }

        let (tx, rx) = watch::channel(None);
        let latest: Arc<Mutex<Option<Arc<LatestDecodedFrame>>>> = Arc::new(Mutex::new(None));
        let dec_cancel = self.cancel.child_token();

        let task = if !self.is_closed() {
            let mut sub = self.subscribe_video(SubscriberConfig::default());
            let geom_ref = Arc::clone(&self.video_geometry);
            let ctrl_opt = self.control.clone();
            let cancel = dec_cancel.clone();
            let latest_ref = Arc::clone(&latest);
            let session_epoch = self.session_epoch;
            Some(tokio::spawn(async move {
                let Ok(mut decoder) = H264StreamDecoder::new() else {
                    return;
                };
                let mut waiting_idr = false;
                let mut last_geom_rev =
                    geom_ref.lock().unwrap_or_else(|e| e.into_inner()).geometry_rev;
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        f = sub.recv() => match f {
                            Some(f) => f,
                            None => break,
                        }
                    };
                    let cur_geom_rev =
                        geom_ref.lock().unwrap_or_else(|e| e.into_inner()).geometry_rev;
                    if cur_geom_rev != last_geom_rev {
                        *latest_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        let _ = tx.send(None);
                        last_geom_rev = cur_geom_rev;
                        let _ = decoder.reset();
                        waiting_idr = true;
                    }
                    if waiting_idr && !frame.is_keyframe {
                        continue;
                    }
                    let is_cfg = has_sps_nalu(&frame.annex_b);
                    match decoder.decode_packet_with_flags(is_cfg, frame.is_keyframe, &frame.annex_b)
                    {
                        Ok(Some(rgba)) => {
                            waiting_idr = false;
                            let (vw, vh) = rgba.dimensions();
                            let decoded = Arc::new(LatestDecodedFrame {
                                session_epoch,
                                seq: frame.seq,
                                pts_us: frame.pts_us,
                                received_at: frame.received_at,
                                geometry_rev: cur_geom_rev,
                                video_width: vw,
                                video_height: vh,
                                rgba: Arc::new(rgba),
                            });
                            *latest_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(Arc::clone(&decoded));
                            let _ = tx.send(Some(decoded));
                        }
                        Ok(None) => {}
                        Err(_) => {
                            let _ = decoder.reset();
                            waiting_idr = true;
                            if let Some(ref ctrl) = ctrl_opt {
                                let _ = ctrl.reset_video();
                            }
                        }
                    }
                }
                *latest_ref.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = tx.send(None);
            }))
        } else {
            None
        };

        *guard = Some(PixelDecoderInner {
            rx_template: rx.clone(),
            latest,
            cancel: dec_cancel,
            task,
            active_consumers: 1,
        });
        PixelDecoderSubscription {
            hub: Arc::clone(&self.pixel_decoder),
            rx,
        }
    }

    /// Returns the live encoded video dimensions and monotonic `geometry_rev`.
    #[must_use]
    pub fn video_geometry(&self) -> VideoGeometrySnapshot {
        *self
            .video_geometry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the bidirectional control handle when `control = true`.
    #[must_use]
    pub fn control(&self) -> Option<&ScrcpyControlHandle> {
        self.control.as_ref()
    }

    /// Returns `true` after `shutdown()` or when the underlying stream has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Returns total encoded video frames received from the device.
    #[must_use]
    pub fn frames_received(&self) -> u64 {
        self.frames_received.load(Ordering::Relaxed)
    }

    /// Returns total IDR keyframes received from the device.
    #[must_use]
    pub fn keyframes_received(&self) -> u64 {
        self.keyframes_received.load(Ordering::Relaxed)
    }

    /// Returns total H.264 payload bytes received from the device.
    #[must_use]
    pub fn bytes_received(&self) -> u64 {
        self.bytes_received.load(Ordering::Relaxed)
    }

    /// Takes the optional remote-clipboard receiver (populated only when `clipboard_autosync=true`).
    pub fn take_remote_clipboard_rx(&self) -> Option<mpsc::UnboundedReceiver<String>> {
        self.remote_clipboard_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Attaches a new video subscriber (`full_rate_h264` or `keyframes_only`) sharing this
    /// single upstream scrcpy session.
    ///
    /// For `FullH264`: if the current keyframe + delta epoch is unbroken (`<= 12` deltas since
    /// the last IDR and no config/resize invalidated it), replays the contiguous `key + deltas`
    /// chain so late joiners decode immediately with zero orphaned P-frames. Otherwise sets
    /// `dropping_until_keyframe = true` and sends `RESET_VIDEO` to request a fresh IDR.
    /// If the session is already closed, returns an immediately-closed subscriber (EOF, zero replay).
    #[must_use]
    pub fn subscribe_video(&self, config: SubscriberConfig) -> ScrcpyVideoSubscriber {
        let id = SUBSCRIBER_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(config.queue_capacity.max(1));
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let dropped_frames = Arc::new(AtomicU64::new(0));
        let delivered_frames = Arc::new(AtomicU64::new(0));

        let mut need_reset_video = false;
        {
            // Lock order is strictly `subscribers` -> `video_epoch` across the entire module.
            let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            if !self.closed.load(Ordering::Acquire) {
                let epoch = self.video_epoch.lock().unwrap_or_else(|e| e.into_inner());
                let mut slot = SubscriberSlot {
                    id,
                    config,
                    tx,
                    queued_bytes: Arc::clone(&queued_bytes),
                    dropped_frames: Arc::clone(&dropped_frames),
                    delivered_frames: Arc::clone(&delivered_frames),
                    dropping_until_keyframe: false,
                };

                match slot.config.mode {
                    SubscriberMode::KeyframesOnly => {
                        if let Some(ref key) = epoch.last_keyframe {
                            let _ = slot.try_deliver(key);
                        } else {
                            slot.dropping_until_keyframe = true;
                            need_reset_video = true;
                        }
                    }
                    SubscriberMode::FullH264 => {
                        if !epoch.epoch_broken
                            && let Some(ref key) = epoch.last_keyframe
                        {
                            let mut replay_ok = slot.try_deliver(key) && !slot.dropping_until_keyframe;
                            if replay_ok {
                                for delta in &epoch.deltas {
                                    if !slot.try_deliver(delta) || slot.dropping_until_keyframe {
                                        replay_ok = false;
                                        break;
                                    }
                                }
                            }
                            if !replay_ok {
                                slot.dropping_until_keyframe = true;
                                need_reset_video = true;
                            }
                        } else {
                            slot.dropping_until_keyframe = true;
                            need_reset_video = true;
                        }
                    }
                }

                subs.push(slot);
            }
            // When closed == true, `tx` drops right here so `rx` immediately sees EOF.
        }

        if need_reset_video && let Some(ctrl) = self.control.as_ref() {
            let _ = ctrl.reset_video();
        }

        ScrcpyVideoSubscriber {
            id,
            rx,
            queued_bytes,
            dropped_frames,
            delivered_frames,
            subscribers: Arc::clone(&self.subscribers),
        }
    }

    /// Connects directly to a scrcpy v4 dual-socket TCP endpoint (used both after
    /// `adb forward` and in offline loopback mock tests).
    pub async fn connect_dual_socket_tcp(
        serial: impl Into<String>,
        addr: SocketAddr,
        config: ScrcpyLaunchConfig,
        handshake_timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        Self::connect_dual_socket_internal(
            serial.into(),
            None,
            None,
            addr,
            config,
            handshake_timeout,
            ActiveScrcpyResources::new(),
            Arc::new(AtomicBool::new(false)),
            cancel,
        )
        .await
    }

    /// Launches `scrcpy-server` v4 on an Android device via official `adb`, acquiring a
    /// non-blocking cross-config [`DeviceSessionLock`] before starting the server.
    pub async fn start_device_session(
        adb: &AndroidAdbClient,
        serial: &str,
        jar_path: &Path,
        config: ScrcpyLaunchConfig,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        Self::start_device_session_with_lock_dir(
            adb,
            serial,
            jar_path,
            config,
            None,
            cancel,
        )
        .await
    }

    /// Launches `scrcpy-server` v4 with an optional custom lock directory (for isolated
    /// multi-config contention tests) holding [`DeviceSessionLock`] for the session lifetime.
    pub async fn start_device_session_with_lock_dir(
        adb: &AndroidAdbClient,
        serial: &str,
        jar_path: &Path,
        config: ScrcpyLaunchConfig,
        lock_dir_override: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        Self::start_device_session_with_lock_key(
            adb,
            serial,
            serial,
            jar_path,
            config,
            lock_dir_override,
            cancel,
        )
        .await
    }

    /// Launches `scrcpy-server` v4 using an explicit canonical `lock_key` (so USB and
    /// verified-same-hardware wireless endpoints share ONE cross-config exclusive lock)
    /// and verifies deployed `scrcpy-server` jar integrity via SHA-256.
    pub async fn start_device_session_with_lock_key(
        adb: &AndroidAdbClient,
        serial: &str,
        lock_key: &str,
        jar_path: &Path,
        config: ScrcpyLaunchConfig,
        lock_dir_override: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        let adb_path = adb.adb_path().ok_or_else(|| {
            AndroidError::InvalidArguments(
                "start_device_session requires an AndroidAdbClient backed by a real adb binary path"
                    .to_owned(),
            )
        })?;

        let lock = match lock_dir_override {
            Some(dir) => DeviceSessionLock::try_acquire_in_dir(dir, lock_key)?,
            None => DeviceSessionLock::try_acquire(lock_key)?,
        };

        let server_sha256 =
            ensure_remote_jar_pushed(adb, serial, jar_path, &config.remote_jar_path, cancel.clone())
                .await?;

        let tiers: Vec<Option<&str>> = if config.codec_options.is_some() {
            vec![None]
        } else {
            CODEC_OPTION_TIERS.iter().copied().map(Some).collect()
        };

        let mut last_err = None;
        for (idx, tier) in tiers.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(AndroidError::Cancelled {
                    operation: "scrcpy_start".to_owned(),
                });
            }
            match start_single_attempt(adb_path, serial, &config, *tier, cancel.clone()).await {
                Ok(mut session) => {
                    session.info.server_sha256 = server_sha256;
                    session.resources.attach_device_lock(lock);
                    return Ok(session);
                }
                Err(err) => {
                    let retryable = should_retry_codec_tier(&err);
                    let is_last = idx + 1 >= tiers.len();
                    last_err = Some(err);
                    if !retryable || is_last || cancel.is_cancelled() {
                        break;
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            AndroidError::Transport("scrcpy v4 session startup failed".to_owned())
        }))
    }

    /// Gracefully releases and flushes all held pointers/keys/UHID contacts, writes & flushes
    /// `UHID_DESTROY(14)` over TCP before tearing down the writer, closes subscribers immediately,
    /// shuts down reader/writer tasks, kills owned child process, and removes ONLY this session's
    /// `adb forward` and lock.
    pub async fn shutdown(&self) -> CleanupReport {
        if let Some(ctrl) = self.control.as_ref() {
            let _ = ctrl.release_all_and_flush(Duration::from_millis(300)).await;
            let _ = ctrl
                .destroy_uhid_touch_and_flush(Duration::from_millis(300))
                .await;
        }
        self.closed.store(true, Ordering::Release);
        self.cancel.cancel();

        #[cfg(feature = "openh264-decode")]
        if let Ok(mut guard) = self.pixel_decoder.lock()
            && let Some(mut inner) = guard.take()
        {
            inner.cancel.cancel();
            if let Some(h) = inner.task.take() {
                h.abort();
            }
        }

        let handles: Vec<_> = {
            let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            h.abort();
        }
        if let Some(ctrl) = self.control.as_ref() {
            // If parent token cancelled just before shutdown() and writer hadn't finished
            // flushing yet, flush any remaining unwritten UP / UHID teardown packets synchronously now.
            let _ = ctrl.release_all_sync_emergency();
            ctrl.close_emergency_socket();
        }
        {
            let mut subs = self.subscribers.lock().unwrap_or_else(|e| e.into_inner());
            subs.clear();
            self.video_epoch
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_epoch();
        }

        self.resources.cleanup_async().await
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_dual_socket_internal(
        serial: String,
        scid: Option<String>,
        forwarded_port: Option<u16>,
        addr: SocketAddr,
        config: ScrcpyLaunchConfig,
        handshake_timeout: Duration,
        resources: ActiveScrcpyResources,
        inject_events_blocked: Arc<AtomicBool>,
        cancel: CancellationToken,
    ) -> Result<Self, AndroidError> {
        let started_at = Instant::now();
        let deadline = started_at + handshake_timeout;

        // 1. Connect video socket and verify initial dummy byte (when configured).
        let (mut video_stream, initial_video_bytes) =
            connect_first_socket(addr, config.send_dummy_byte, deadline, handshake_timeout, &cancel)
                .await?;

        // 2. Immediately connect secondary control socket within the SAME shared handshake budget.
        let control_stream = if config.control && config.protocol == ScrcpyProtocolVersion::V4 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(AndroidError::Timeout {
                    operation: "scrcpy_control_connect".to_owned(),
                    timeout_ms: handshake_timeout.as_millis() as u64,
                });
            }
            let stream = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AndroidError::Cancelled { operation: "scrcpy_control_connect".to_owned() }),
                res = tokio::time::timeout(remaining, TcpStream::connect(addr)) => {
                    res.map_err(|_| AndroidError::Timeout { operation: "scrcpy_control_connect".to_owned(), timeout_ms: handshake_timeout.as_millis() as u64 })?
                       .map_err(|err| AndroidError::Transport(format!("scrcpy control socket connect failed: {err}")))?
                }
            };
            let _ = stream.set_nodelay(true);
            Some(stream)
        } else {
            None
        };

        // 3. Parse initial video metadata & wait for header + first dimensions/config/frame.
        struct HandshakeAcc {
            started_at: Instant,
            header_seen: bool,
            device_name: String,
            codec_id: String,
            codec_profile: String,
            width: u32,
            height: u32,
            first_frame_latency: Option<Duration>,
            epoch: VideoEpochState,
            seq_counter: u64,
            initial_frames: u64,
            initial_keyframes: u64,
            initial_bytes: u64,
        }
        impl HandshakeAcc {
            fn apply(&mut self, events: Vec<ScrcpyVideoEvent>) {
                for ev in events {
                    match ev {
                        ScrcpyVideoEvent::Header {
                            device_name: dn,
                            codec_id: cid,
                            initial_size,
                        } => {
                            self.header_seen = true;
                            self.device_name = dn;
                            self.codec_id = cid;
                            if let Some((w, h)) = initial_size {
                                self.width = w;
                                self.height = h;
                            }
                        }
                        ScrcpyVideoEvent::SessionMeta {
                            width: w,
                            height: h,
                            ..
                        } => {
                            if w != self.width || h != self.height {
                                self.epoch.reset_epoch();
                            }
                            self.width = w;
                            self.height = h;
                        }
                        ScrcpyVideoEvent::Config {
                            codec_profile: prof,
                            ..
                        } => {
                            self.codec_profile = prof;
                            self.epoch.reset_epoch();
                        }
                        ScrcpyVideoEvent::Frame {
                            is_keyframe,
                            pts_us,
                            width: fw,
                            height: fh,
                            codec_profile: prof,
                            data,
                        } => {
                            if fw > 0 && fh > 0 {
                                self.width = fw;
                                self.height = fh;
                            }
                            self.codec_profile = prof.clone();
                            let now = Instant::now();
                            if self.first_frame_latency.is_none() {
                                self.first_frame_latency =
                                    Some(now.saturating_duration_since(self.started_at));
                            }
                            self.initial_frames += 1;
                            if is_keyframe {
                                self.initial_keyframes += 1;
                            }
                            self.initial_bytes += data.len() as u64;
                            let frame = Arc::new(EncodedVideoFrame {
                                seq: self.seq_counter,
                                pts_us,
                                width: self.width,
                                height: self.height,
                                is_keyframe,
                                codec_profile: prof,
                                annex_b: Arc::from(data),
                                received_at: now,
                            });
                            self.seq_counter += 1;
                            self.epoch.record_frame(&frame);
                        }
                    }
                }
            }
        }

        let mut parser = ScrcpyVideoStreamParser::from_config(&config);
        let mut acc = HandshakeAcc {
            started_at,
            header_seen: false,
            device_name: String::new(),
            codec_id: "h264".to_owned(),
            codec_profile: "avc1.42e01f".to_owned(),
            width: 0,
            height: 0,
            first_frame_latency: None,
            epoch: VideoEpochState::default(),
            seq_counter: 0,
            initial_frames: 0,
            initial_keyframes: 0,
            initial_bytes: 0,
        };

        if !initial_video_bytes.is_empty() {
            let evs = parser.push(&initial_video_bytes)?;
            acc.apply(evs);
        }

        let mut tmp_buf = vec![0u8; 64 * 1024];
        while !(acc.header_seen
            && acc.width > 0
            && acc.height > 0
            && acc.epoch.last_keyframe.is_some())
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if acc.header_seen && acc.width > 0 && acc.height > 0 {
                    // Metadata and dimensions arrived; allow stream to finish startup even if screen is static.
                    break;
                }
                return Err(AndroidError::Timeout {
                    operation: "scrcpy_video_handshake".to_owned(),
                    timeout_ms: handshake_timeout.as_millis() as u64,
                });
            }
            let n = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(AndroidError::Cancelled { operation: "scrcpy_video_handshake".to_owned() }),
                res = tokio::time::timeout(remaining, video_stream.read(&mut tmp_buf)) => {
                    match res {
                        Ok(Ok(n)) => n,
                        Ok(Err(err)) => return Err(AndroidError::Transport(format!("scrcpy video handshake read error: {err}"))),
                        Err(_) => {
                            if acc.header_seen && acc.width > 0 && acc.height > 0 {
                                break;
                            }
                            return Err(AndroidError::Timeout {
                                operation: "scrcpy_video_handshake".to_owned(),
                                timeout_ms: handshake_timeout.as_millis() as u64,
                            });
                        }
                    }
                }
            };
            if n == 0 {
                return Err(AndroidError::Transport(
                    "scrcpy video socket closed during initial handshake".to_owned(),
                ));
            }
            let evs = parser.push(&tmp_buf[..n])?;
            acc.apply(evs);
        }

        let HandshakeAcc {
            device_name,
            codec_id,
            codec_profile,
            width,
            height,
            first_frame_latency,
            epoch,
            seq_counter,
            initial_frames,
            initial_keyframes,
            initial_bytes,
            ..
        } = acc;

        let session_cancel = cancel.child_token();
        let closed = Arc::new(AtomicBool::new(false));
        let subscribers: Arc<Mutex<Vec<SubscriberSlot>>> = Arc::new(Mutex::new(Vec::new()));
        let video_epoch: Arc<Mutex<VideoEpochState>> = Arc::new(Mutex::new(epoch));
        let video_geometry: Arc<Mutex<VideoGeometrySnapshot>> =
            Arc::new(Mutex::new(VideoGeometrySnapshot {
                width,
                height,
                geometry_rev: u64::from(width > 0 && height > 0),
            }));
        let frames_received = Arc::new(AtomicU64::new(initial_frames));
        let keyframes_received = Arc::new(AtomicU64::new(initial_keyframes));
        let bytes_received = Arc::new(AtomicU64::new(initial_bytes));

        let mut tasks = Vec::new();

        // 4. Spawn dedicated video reader + zero-head-of-line-blocking fan-out loop.
        {
            let subs = Arc::clone(&subscribers);
            let epoch_ref = Arc::clone(&video_epoch);
            let geom_ref = Arc::clone(&video_geometry);
            let frames_cnt = Arc::clone(&frames_received);
            let keys_cnt = Arc::clone(&keyframes_received);
            let bytes_cnt = Arc::clone(&bytes_received);
            let closed_flag = Arc::clone(&closed);
            let loop_cancel = session_cancel.clone();
            tasks.push(tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut seq = seq_counter;
                let mut cur_w = width;
                let mut cur_h = height;
                loop {
                    let n = tokio::select! {
                        biased;
                        _ = loop_cancel.cancelled() => break,
                        res = video_stream.read(&mut buf) => match res {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        }
                    };
                    let Ok(events) = parser.push(&buf[..n]) else {
                        break;
                    };
                    for ev in events {
                        match ev {
                            ScrcpyVideoEvent::SessionMeta {
                                width: w,
                                height: h,
                                ..
                            } => {
                                if w > 0 && h > 0 && (w != cur_w || h != cur_h) {
                                    cur_w = w;
                                    cur_h = h;
                                    let mut g = geom_ref.lock().unwrap_or_else(|e| e.into_inner());
                                    g.width = w;
                                    g.height = h;
                                    g.geometry_rev = g.geometry_rev.saturating_add(1);
                                }
                                let _sub_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                                epoch_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .reset_epoch();
                            }
                            ScrcpyVideoEvent::Config { .. } => {
                                let _sub_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                                epoch_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .reset_epoch();
                            }
                            ScrcpyVideoEvent::Frame {
                                is_keyframe,
                                pts_us,
                                width: fw,
                                height: fh,
                                codec_profile: prof,
                                data,
                            } => {
                                if fw > 0 && fh > 0 && (fw != cur_w || fh != cur_h) {
                                    cur_w = fw;
                                    cur_h = fh;
                                    let mut g = geom_ref.lock().unwrap_or_else(|e| e.into_inner());
                                    g.width = fw;
                                    g.height = fh;
                                    g.geometry_rev = g.geometry_rev.saturating_add(1);
                                }
                                let frame = Arc::new(EncodedVideoFrame {
                                    seq,
                                    pts_us,
                                    width: cur_w,
                                    height: cur_h,
                                    is_keyframe,
                                    codec_profile: prof,
                                    annex_b: Arc::from(data),
                                    received_at: Instant::now(),
                                });
                                seq += 1;
                                frames_cnt.fetch_add(1, Ordering::Relaxed);
                                bytes_cnt
                                    .fetch_add(frame.annex_b.len() as u64, Ordering::Relaxed);
                                if is_keyframe {
                                    keys_cnt.fetch_add(1, Ordering::Relaxed);
                                }

                                // Lock order strictly matches `subscribe_video`: subscribers -> video_epoch.
                                let mut sub_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                                epoch_ref
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .record_frame(&frame);
                                sub_guard.retain_mut(|sub| sub.try_deliver(&frame));
                            }
                            ScrcpyVideoEvent::Header { .. } => {}
                        }
                    }
                }
                closed_flag.store(true, Ordering::Release);
                let mut sub_guard = subs.lock().unwrap_or_else(|e| e.into_inner());
                sub_guard.clear();
                epoch_ref
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset_epoch();
            }));
        }

        // 5. Spawn control writer + device-message reader tasks when control socket is active.
        let (control_handle, remote_clip_rx) = if let Some(ctrl_stream) = control_stream {
            let channel = ScrcpyControlChannel::attach_tcp(
                ctrl_stream,
                config.protocol,
                config.clipboard_autosync,
                Arc::clone(&video_geometry),
                inject_events_blocked,
                Arc::clone(&closed),
                session_cancel.clone(),
            )?;
            let (handle, clip_rx, ctrl_tasks) = channel.into_session_parts();
            tasks.extend(ctrl_tasks);
            (Some(handle), clip_rx)
        } else {
            (None, None)
        };

        let info = ScrcpySessionInfo {
            serial,
            scid,
            forwarded_port,
            device_name,
            codec_id,
            codec_profile,
            width,
            height,
            control_ready: control_handle.is_some(),
            has_valid_frame: initial_frames > 0,
            first_frame_latency_ms: first_frame_latency.map(|d| d.as_millis() as u64),
            server_sha256: String::new(),
        };

        let session_epoch = SESSION_EPOCH_COUNTER.fetch_add(1, Ordering::Relaxed);

        Ok(Self {
            session_epoch,
            info,
            subscribers,
            video_epoch,
            video_geometry,
            control: control_handle,
            remote_clipboard_rx: Mutex::new(remote_clip_rx),
            frames_received,
            keyframes_received,
            bytes_received,
            #[cfg(feature = "openh264-decode")]
            pixel_decoder: Arc::new(Mutex::new(None)),
            closed,
            cancel: session_cancel,
            resources,
            tasks: Mutex::new(tasks),
        })
    }
}

impl Drop for ScrcpyV4Session {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.cancel.cancel();
        #[cfg(feature = "openh264-decode")]
        if let Ok(mut guard) = self.pixel_decoder.lock()
            && let Some(mut inner) = guard.take()
        {
            inner.cancel.cancel();
            if let Some(h) = inner.task.take() {
                h.abort();
            }
        }
        if let Ok(mut tasks) = self.tasks.lock() {
            for h in tasks.drain(..) {
                h.abort();
            }
        }
        // Synchronously flush any still-held pointer/key UP packets over the cloned TCP socket
        // (works reliably even on `current_thread` Tokio runtimes and during panic unwinding).
        if let Some(ctrl) = self.control.as_ref() {
            let _ = ctrl.release_all_sync_emergency();
            ctrl.close_emergency_socket();
        }
        // Immediately close all video subscribers and clear cached epoch so receivers get EOF now.
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.clear();
            if let Ok(mut epoch) = self.video_epoch.lock() {
                epoch.reset_epoch();
            }
        }
        let _ = self.resources.cleanup_sync();
    }
}

fn should_retry_codec_tier(err: &AndroidError) -> bool {
    match err {
        AndroidError::Protocol(msg) => {
            msg.contains("video stream disabled") || msg.contains("encoder failed")
        }
        AndroidError::Transport(msg) => {
            msg.contains("closed during initial handshake")
                || msg.contains("closed before dummy byte")
        }
        _ => false,
    }
}

async fn ensure_remote_jar_pushed(
    adb: &AndroidAdbClient,
    serial: &str,
    local_jar: &Path,
    remote_jar: &str,
    cancel: CancellationToken,
) -> Result<String, AndroidError> {
    let jar_bytes = std::fs::read(local_jar)?;
    let mut hasher = Sha256::new();
    hasher.update(&jar_bytes);
    let digest = hasher.finalize();
    let local_sha256: String = digest.iter().map(|b| format!("{b:02x}")).collect();

    let check = adb
        .shell(
            serial,
            &["sha256sum".to_owned(), remote_jar.to_owned()],
            false,
            cancel.clone(),
        )
        .await;
    if let Ok(receipt) = check
        && receipt.exit_code == Some(0)
        && receipt
            .stdout
            .split_whitespace()
            .next()
            .is_some_and(|hex| hex.eq_ignore_ascii_case(&local_sha256))
    {
        return Ok(local_sha256);
    }
    adb.push_file(serial, local_jar, remote_jar, cancel).await?;
    Ok(local_sha256)
}

async fn start_single_attempt(
    adb_path: &Path,
    serial: &str,
    config: &ScrcpyLaunchConfig,
    codec_tier: Option<&str>,
    cancel: CancellationToken,
) -> Result<ScrcpyV4Session, AndroidError> {
    let scid = generate_unique_scid();
    let resources = ActiveScrcpyResources::new();
    // Arm RAII cleanup guard BEFORE allocating any forward port or spawning scrcpy-server,
    // so an outer `tokio::time::timeout`, select drop, or cancel at any await leaves zero leaks.
    let mut cleanup_guard = ScrcpyCleanupGuard::new(resources.clone());

    let port = resources
        .allocate_and_register_port(adb_path, serial, &scid, &cancel)
        .await?;

    let args = config.build_adb_shell_args(serial, &scid, codec_tier);
    let mut cmd = Command::new(adb_path);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden_tokio_command(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|err| AndroidError::not_started(adb_path.display().to_string(), &err))?;

    let inject_blocked = Arc::new(AtomicBool::new(false));
    if let Some(stdout) = child.stdout.take() {
        let flag = Arc::clone(&inject_blocked);
        tokio::spawn(monitor_server_logs(stdout, flag));
    }
    if let Some(stderr) = child.stderr.take() {
        let flag = Arc::clone(&inject_blocked);
        tokio::spawn(monitor_server_logs(stderr, flag));
    }

    resources.register_child(child);

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let session = ScrcpyV4Session::connect_dual_socket_internal(
        serial.to_owned(),
        Some(scid),
        Some(port),
        addr,
        config.clone(),
        DEFAULT_HANDSHAKE_TIMEOUT,
        resources,
        inject_blocked,
        cancel,
    )
    .await?;

    // Ownership of `resources` transferred to `ScrcpyV4Session`; disarm startup guard.
    cleanup_guard.disarm();
    Ok(session)
}

async fn monitor_server_logs(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    _inject_blocked: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 4096];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                if text.contains("INJECT_EVENTS")
                    || text.contains("SecurityException: Injecting")
                {
                    tracing::warn!(
                        snippet = %text.trim(),
                        "scrcpy server reported transient INJECT_EVENTS SecurityException; not permanently latching inject_events_blocked"
                    );
                }
            }
        }
    }
}

async fn connect_first_socket(
    addr: SocketAddr,
    expect_dummy_byte: bool,
    deadline: Instant,
    handshake_timeout: Duration,
    cancel: &CancellationToken,
) -> Result<(TcpStream, Vec<u8>), AndroidError> {
    let mut last_err: Option<String> = None;
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return Err(AndroidError::Cancelled {
                operation: "scrcpy_video_connect".to_owned(),
            });
        }
        let attempt_wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(500));
        match tokio::time::timeout(attempt_wait, TcpStream::connect(addr)).await {
            Ok(Ok(mut stream)) => {
                let _ = stream.set_nodelay(true);
                if !expect_dummy_byte {
                    return Ok((stream, Vec::new()));
                }
                let mut buf = vec![0u8; 4096];
                let read_wait = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(450));
                match tokio::time::timeout(read_wait, stream.read(&mut buf)).await {
                    Ok(Ok(n)) if n > 0 => {
                        buf.truncate(n);
                        return Ok((stream, buf));
                    }
                    Ok(Ok(_)) => {
                        last_err = Some("scrcpy socket closed before dummy byte".to_owned());
                    }
                    Ok(Err(err)) => {
                        last_err = Some(err.to_string());
                    }
                    Err(_) => {
                        last_err = Some("scrcpy first socket dummy byte timed out".to_owned());
                    }
                }
            }
            Ok(Err(err)) => {
                last_err = Some(err.to_string());
            }
            Err(_) => {
                last_err = Some("scrcpy video TCP connect attempt timed out".to_owned());
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AndroidError::Cancelled { operation: "scrcpy_video_connect".to_owned() }),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
    Err(AndroidError::Timeout {
        operation: format!(
            "scrcpy_video_connect ({})",
            last_err.unwrap_or_else(|| "no response".to_owned())
        ),
        timeout_ms: handshake_timeout.as_millis() as u64,
    })
}

#[cfg(test)]
mod log_monitor_tests {
    use super::*;

    #[tokio::test]
    async fn monitor_server_logs_does_not_permanently_latch_inject_events_blocked() {
        let (mut writer, reader) = tokio::io::duplex(4096);
        let inject_blocked = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(monitor_server_logs(reader, Arc::clone(&inject_blocked)));

        writer
            .write_all(
                b"ERROR: java.lang.SecurityException: Injecting to another application requires INJECT_EVENTS permission\n",
            )
            .await
            .expect("write log line");
        writer.shutdown().await.expect("close pipe");
        task.await.expect("monitor task finishes cleanly");

        assert!(
            !inject_blocked.load(Ordering::Acquire),
            "transient INJECT_EVENTS / SecurityException log line must NOT permanently latch inject_events_blocked"
        );
    }
}
