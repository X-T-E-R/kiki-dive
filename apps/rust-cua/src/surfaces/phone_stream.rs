//! High-framerate windowless Android H.264 streaming backend powered by
//! `scrcpy-server` + `openh264::decoder::Decoder`.
//!
//! Design invariants:
//! - **Runtime discovery only**: resolves `scrcpy-server` from env overrides, `PATH`
//!   (including Windows `.cmd`/`.bat` and POSIX shell shims), `adb` sibling directories,
//!   and standard install locations, and detects the version dynamically via `scrcpy --version`.
//! - **Zero-race multi-device isolation**: every phone gets a unique 31-bit hex `scid`
//!   (`localabstract:scrcpy_<scid>`) and a kernel-allocated loopback port via
//!   `adb -s <serial> forward tcp:0 localabstract:scrcpy_<scid>`.
//! - **Cancel-safe framing across scrcpy 2.x/3.x and 4.x**: a dedicated reader task owns
//!   the TCP stream and forwards complete packets over a bounded channel so decoding or
//!   timer events never abort an in-progress `read_exact`.
//! - **Unified startup budget & honest liveness**: dummy byte, codec/size handshake, and
//!   first frame share one startup deadline and `CancellationToken`; idle keepalive fires
//!   only at a clean packet boundary, whereas mid-packet stalls terminate promptly.
//! - **Deterministic synchronous + asynchronous cleanup**: `ActiveScrcpyResources` is
//!   shared between `ScrcpyCleanupGuard` and `AndroidPhoneSource`, serializing child-tree
//!   termination and bounded `adb forward --remove` across `shutdown().await` and direct `Drop`.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use image::RgbaImage;
use openh264::formats::YUVSource;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::configure_hidden_command;

/// Default long-edge ceiling passed to `scrcpy-server` (`max_size`). `0` disables scaling.
pub const DEFAULT_STREAM_MAX_SIZE: u32 = 720;
/// Default frame-rate ceiling passed to `scrcpy-server` (`max_fps`). `0` disables cap.
pub const DEFAULT_STREAM_MAX_FPS: u32 = 15;
/// Default H.264 target bitrate in bits/sec (`video_bit_rate`). `0` omits override (uses upstream default).
pub const DEFAULT_STREAM_BITRATE: u32 = 2_500_000;
/// Default MediaCodec `repeat-previous-frame-after` interval in microseconds (250 ms = 4 Hz idle).
/// `0` omits the option (falling back to upstream `SurfaceEncoder`'s default 100 ms cadence).
pub const DEFAULT_STREAM_REPEAT_FRAME_US: u64 = 250_000;
/// Default maximum wait for handshake + first decoded frame before falling back to PNG polling.
/// `0` disables the startup deadline (cancellation still applies).
pub const DEFAULT_STREAM_FIRST_FRAME_TIMEOUT_MS: u64 = 3_500;
/// Default interval for refreshing `received_at` at a clean packet boundary on a still screen.
/// `0` disables idle keepalive refreshes.
pub const DEFAULT_STREAM_KEEPALIVE_MS: u64 = 2_500;
/// Default maximum time a single packet may remain half-read before terminating the stalled stream.
/// `0` disables mid-packet stall timeout.
pub const DEFAULT_STREAM_MID_PACKET_STALL_MS: u64 = 2_000;
/// Default cooldown before retrying `scrcpy-server` after falling back to PNG polling.
/// `0` retries immediately on the next cycle.
pub const DEFAULT_STREAM_RETRY_COOLDOWN_MS: u64 = 3_000;
/// Remote Android path where `scrcpy-server` is staged.
pub const REMOTE_SCRCPY_SERVER_PATH: &str = "/data/local/tmp/kiki-scrcpy-server.jar";

const H264_CODEC_ID: [u8; 4] = *b"h264";
const MAX_PACKET_BYTES: usize = 16 * 1024 * 1024;
const CONNECT_ATTEMPT_WAIT: Duration = Duration::from_millis(500);
const CONNECT_RETRY_STEP: Duration = Duration::from_millis(40);
const ADB_CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const FORWARD_ALLOC_ABORT_GRACE: Duration = Duration::from_millis(500);
const FORWARD_ALLOC_TEARDOWN_WAIT: Duration = Duration::from_millis(1_500);
const FORWARD_REMOVE_TIMEOUT: Duration = Duration::from_secs(2);
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const STALL_POLL_INTERVAL: Duration = Duration::from_millis(150);

const V4_FLAG_SESSION: u8 = 0x80;
const V4_FLAG_CONFIG: u8 = 0x40;
const V4_FLAG_KEY_FRAME: u8 = 0x20;
const V2V3_FLAG_CONFIG: u8 = 0x80;
const V2V3_FLAG_KEY_FRAME: u8 = 0x40;

const READER_STATE_BOUNDARY: u8 = 0;
const READER_STATE_MID_PACKET: u8 = 1;

static SCID_COUNTER: AtomicU32 = AtomicU32::new(1);

/// Runtime-configurable H.264 streaming parameters.
///
/// Zero semantics:
/// - `max_size = 0`: omit `max_size` (native resolution).
/// - `max_fps = 0`: omit `max_fps` (uncapped frame rate).
/// - `video_bit_rate = 0`: omit `video_bit_rate` (upstream default bitrate).
/// - `repeat_frame_us = 0`: omit `repeat-previous-frame-after` (upstream default 100 ms).
/// - `first_frame_timeout = Duration::ZERO`: no startup timeout (cancellation still stops promptly).
/// - `keepalive_interval = Duration::ZERO`: disable clean-boundary keepalive refreshes.
/// - `mid_packet_stall_timeout = Duration::ZERO`: disable mid-packet stall timeout.
/// - `retry_cooldown = Duration::ZERO`: retry stream immediately without cooldown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneStreamConfig {
    pub enabled: bool,
    pub max_size: u32,
    pub max_fps: u32,
    pub video_bit_rate: u32,
    pub repeat_frame_us: u64,
    pub first_frame_timeout: Duration,
    pub keepalive_interval: Duration,
    pub mid_packet_stall_timeout: Duration,
    pub retry_cooldown: Duration,
}

impl Default for PhoneStreamConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_size: DEFAULT_STREAM_MAX_SIZE,
            max_fps: DEFAULT_STREAM_MAX_FPS,
            video_bit_rate: DEFAULT_STREAM_BITRATE,
            repeat_frame_us: DEFAULT_STREAM_REPEAT_FRAME_US,
            first_frame_timeout: Duration::from_millis(DEFAULT_STREAM_FIRST_FRAME_TIMEOUT_MS),
            keepalive_interval: Duration::from_millis(DEFAULT_STREAM_KEEPALIVE_MS),
            mid_packet_stall_timeout: Duration::from_millis(DEFAULT_STREAM_MID_PACKET_STALL_MS),
            retry_cooldown: Duration::from_millis(DEFAULT_STREAM_RETRY_COOLDOWN_MS),
        }
    }
}

impl PhoneStreamConfig {
    /// Loads streaming parameters from environment overrides, honoring explicit `0` values.
    #[must_use]
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(raw) = std::env::var("KIKI_PHONE_STREAM") {
            let norm = raw.trim().to_ascii_lowercase();
            if matches!(norm.as_str(), "0" | "false" | "off" | "no" | "disabled") {
                cfg.enabled = false;
            } else if matches!(norm.as_str(), "1" | "true" | "on" | "yes" | "enabled") {
                cfg.enabled = true;
            }
        }
        if let Some(v) = parse_env_u32("KIKI_PHONE_STREAM_MAX_SIZE") {
            cfg.max_size = v;
        }
        if let Some(v) = parse_env_u32("KIKI_PHONE_STREAM_MAX_FPS") {
            cfg.max_fps = v;
        }
        if let Some(v) = parse_env_u32("KIKI_PHONE_STREAM_BITRATE") {
            cfg.video_bit_rate = v;
        }
        if let Some(v) = parse_env_u64("KIKI_PHONE_STREAM_REPEAT_US") {
            cfg.repeat_frame_us = v;
        }
        if let Some(v) = parse_env_u64("KIKI_PHONE_STREAM_FIRST_FRAME_TIMEOUT_MS") {
            cfg.first_frame_timeout = Duration::from_millis(v);
        }
        if let Some(v) = parse_env_u64("KIKI_PHONE_STREAM_KEEPALIVE_MS") {
            cfg.keepalive_interval = Duration::from_millis(v);
        }
        if let Some(v) = parse_env_u64("KIKI_PHONE_STREAM_STALL_MS") {
            cfg.mid_packet_stall_timeout = Duration::from_millis(v);
        }
        if let Some(v) = parse_env_u64("KIKI_PHONE_STREAM_RETRY_MS") {
            cfg.retry_cooldown = Duration::from_millis(v);
        }
        cfg
    }
}

fn parse_env_u32(key: &str) -> Option<u32> {
    std::env::var(key).ok()?.trim().parse::<u32>().ok()
}

fn parse_env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse::<u64>().ok()
}

/// Parsed `scrcpy` semantic version (e.g. `4.0`, `3.1`, `2.7.1`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrcpyVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: Option<u32>,
    pub raw: String,
}

impl ScrcpyVersion {
    /// Selects the exact wire protocol variant corresponding to this server version.
    #[must_use]
    pub const fn protocol(&self) -> ScrcpyProtocol {
        if self.major >= 4 {
            ScrcpyProtocol::V4
        } else {
            ScrcpyProtocol::V2V3
        }
    }
}

/// Wire framing protocol variant spoken by `scrcpy-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrcpyProtocol {
    /// scrcpy 2.x and 3.x: `dummy(1) + codec_id(4) + width(4) + height(4)` then 12B packet headers.
    V2V3,
    /// scrcpy 4.x+: `dummy(1) + codec_id(4)` then 12B headers with `PACKET_FLAG_SESSION` (bit 63).
    V4,
}

/// Discovered `scrcpy-server` installation on the host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrcpyInstallation {
    pub server_path: PathBuf,
    pub cli_path: Option<PathBuf>,
    pub version: ScrcpyVersion,
}

/// Parses `scrcpy --version` stdout (or a bare version string like `"4.0"` / `"3.1.2"`).
#[must_use]
pub fn parse_scrcpy_version(output: &str) -> Option<ScrcpyVersion> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let candidate = if let Some(rest) = strip_prefix_ci(line, "scrcpy") {
            let trimmed = rest.trim_start();
            trimmed.split_whitespace().next()?
        } else {
            line.split_whitespace().next()?
        };
        let cleaned = candidate
            .trim_start_matches(['v', 'V'])
            .trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-' && c != '+');
        if let Some(parsed) = parse_version_token(cleaned) {
            return Some(parsed);
        }
    }
    None
}

fn parse_version_token(token: &str) -> Option<ScrcpyVersion> {
    if token.is_empty() {
        return None;
    }
    let numeric_part = token.split(['-', '+']).next().unwrap_or(token);
    let mut parts = numeric_part.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(p) => Some(p.parse::<u32>().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(ScrcpyVersion {
        major,
        minor,
        patch,
        raw: token.to_owned(),
    })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// Extracts the target `scrcpy` binary path from a Windows `.cmd`/`.bat` shim or a
/// POSIX shell wrapper script (e.g. `"C:\tools\scrcpy\scrcpy.exe" %*` or
/// `exec "/opt/scrcpy/scrcpy" "$@"`).
#[must_use]
pub fn parse_wrapper_script_target(contents: &str) -> Option<PathBuf> {
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with("::")
            || strip_prefix_ci(line, "@echo").is_some()
            || strip_prefix_ci(line, "echo ").is_some()
            || strip_prefix_ci(line, "rem ").is_some()
            || strip_prefix_ci(line, "setlocal").is_some()
            || strip_prefix_ci(line, "endlocal").is_some()
        {
            continue;
        }
        let body = line.trim_start_matches('@').trim_start();
        let body = strip_prefix_ci(body, "exec ")
            .or_else(|| strip_prefix_ci(body, "call "))
            .unwrap_or(body)
            .trim_start();

        let token = if let Some(after_quote) = body.strip_prefix('"') {
            after_quote.split('"').next().unwrap_or("")
        } else if let Some(after_quote) = body.strip_prefix('\'') {
            after_quote.split('\'').next().unwrap_or("")
        } else {
            body.split_whitespace().next().unwrap_or("")
        };

        let trimmed = token.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        let has_dir = trimmed.contains('\\') || trimmed.contains('/');
        let looks_like_scrcpy = lower.ends_with("scrcpy.exe")
            || lower.ends_with("/scrcpy")
            || lower.ends_with("\\scrcpy");
        if has_dir && looks_like_scrcpy {
            return Some(PathBuf::from(trimmed));
        }
    }
    None
}

fn find_server_in_dir(dir: &Path) -> Option<PathBuf> {
    for name in ["scrcpy-server", "scrcpy-server.jar"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_cli_in_dir(dir: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let names: &[&str] = &["scrcpy.exe", "scrcpy.cmd", "scrcpy.bat"];
    #[cfg(not(windows))]
    let names: &[&str] = &["scrcpy"];

    for name in names {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves a candidate `scrcpy-server` and paired `scrcpy` CLI path using explicit
/// search inputs (pure filesystem logic; testable without mutating process env).
#[must_use]
pub fn resolve_scrcpy_paths_from(
    env_server_paths: &[PathBuf],
    search_dirs: &[PathBuf],
    adb_path: Option<&Path>,
    extra_install_dirs: &[PathBuf],
) -> Option<(PathBuf, Option<PathBuf>)> {
    // 1. Explicit env override (`KIKI_SCRCPY_SERVER` / `SCRCPY_SERVER_PATH`).
    for raw in env_server_paths {
        if raw.is_file() {
            let cli = raw.parent().and_then(find_cli_in_dir);
            return Some((raw.clone(), cli));
        }
        if raw.is_dir()
            && let Some(server) = find_server_in_dir(raw)
        {
            let cli = find_cli_in_dir(raw);
            return Some((server, cli));
        }
    }

    // 2. `PATH` / user bin dirs: inspect `scrcpy` binaries and wrapper scripts.
    #[cfg(windows)]
    let cli_names: &[&str] = &["scrcpy.exe", "scrcpy.cmd", "scrcpy.bat", "scrcpy"];
    #[cfg(not(windows))]
    let cli_names: &[&str] = &["scrcpy"];

    let mut seen_dirs = HashSet::new();
    for dir in search_dirs {
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        for name in cli_names {
            let entry = dir.join(name);
            if !entry.is_file() {
                continue;
            }
            if let Ok(meta) = std::fs::metadata(&entry)
                && meta.len() <= 16 * 1024
                && let Ok(text) = std::fs::read_to_string(&entry)
                && let Some(target) = parse_wrapper_script_target(&text)
                && let Some(target_dir) = target.parent()
                && let Some(server) = find_server_in_dir(target_dir)
            {
                let cli = if target.is_file() {
                    Some(target)
                } else {
                    find_cli_in_dir(target_dir).or(Some(entry))
                };
                return Some((server, cli));
            }
            if let Some(server) = find_server_in_dir(dir) {
                return Some((server, Some(entry)));
            }
            if let Some(parent) = dir.parent() {
                let unix_share = parent.join("share").join("scrcpy");
                if let Some(server) = find_server_in_dir(&unix_share) {
                    return Some((server, Some(entry)));
                }
            }
        }
    }

    // 3. Sibling directory of `adb`.
    if let Some(adb_dir) = adb_path.and_then(Path::parent)
        && let Some(server) = find_server_in_dir(adb_dir)
    {
        return Some((server, find_cli_in_dir(adb_dir)));
    }

    // 4. Common installation directories.
    for dir in extra_install_dirs {
        if let Some(server) = find_server_in_dir(dir) {
            return Some((server, find_cli_in_dir(dir)));
        }
    }

    None
}

/// Dynamically discovers `scrcpy-server`, its paired `scrcpy` CLI, and its version.
pub async fn discover_scrcpy_installation(
    adb_path: Option<&Path>,
    cancel: &CancellationToken,
) -> Option<ScrcpyInstallation> {
    let mut env_server_paths = Vec::new();
    for var in ["KIKI_SCRCPY_SERVER", "SCRCPY_SERVER_PATH"] {
        if let Some(raw) = std::env::var_os(var) {
            let trimmed = raw.to_string_lossy().trim().to_owned();
            if !trimmed.is_empty() {
                env_server_paths.push(PathBuf::from(trimmed));
            }
        }
    }

    let mut search_dirs = Vec::new();
    if let Some(path_var) = std::env::var_os("PATH") {
        search_dirs.extend(std::env::split_paths(&path_var));
    }
    for home_var in ["HOME", "USERPROFILE"] {
        if let Some(home) = std::env::var_os(home_var) {
            search_dirs.push(PathBuf::from(home).join(".local").join("bin"));
        }
    }

    let mut extra_install_dirs = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            extra_install_dirs.push(PathBuf::from(local).join("scrcpy"));
        }
        if let Some(pf) = std::env::var_os("ProgramFiles") {
            extra_install_dirs.push(PathBuf::from(pf).join("scrcpy"));
        }
    }
    #[cfg(not(windows))]
    {
        extra_install_dirs.push(PathBuf::from("/usr/share/scrcpy"));
        extra_install_dirs.push(PathBuf::from("/usr/local/share/scrcpy"));
        extra_install_dirs.push(PathBuf::from("/opt/homebrew/share/scrcpy"));
    }

    let (server_path, cli_path) =
        resolve_scrcpy_paths_from(&env_server_paths, &search_dirs, adb_path, &extra_install_dirs)?;

    let version = probe_scrcpy_version(cli_path.as_deref(), cancel).await?;
    Some(ScrcpyInstallation {
        server_path,
        cli_path,
        version,
    })
}

async fn probe_scrcpy_version(
    cli_path: Option<&Path>,
    cancel: &CancellationToken,
) -> Option<ScrcpyVersion> {
    if let Ok(raw) = std::env::var("KIKI_SCRCPY_VERSION")
        && let Some(v) = parse_scrcpy_version(&raw)
    {
        return Some(v);
    }

    let cli = cli_path?;
    let mut cmd = build_version_command(cli);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden_command(&mut cmd);

    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        res = tokio::time::timeout(VERSION_PROBE_TIMEOUT, cmd.output()) => res.ok()?.ok()?,
    };
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_scrcpy_version(&combined)
}

fn build_version_command(cli: &Path) -> Command {
    #[cfg(windows)]
    {
        let is_batch = cli
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        if is_batch {
            let mut cmd = Command::new("cmd.exe");
            cmd.arg("/C").arg(cli).arg("--version");
            return cmd;
        }
    }
    let mut cmd = Command::new(cli);
    cmd.arg("--version");
    cmd
}

/// Generates a process-unique 31-bit lowercase hex `scid` (`00000001..=7fffffff`)
/// so concurrent phones never collide on `localabstract:scrcpy_<scid>`.
#[must_use]
pub fn generate_unique_scid() -> String {
    let seq = SCID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let rand_bits = (Uuid::new_v4().as_u128() as u32) ^ seq.wrapping_mul(0x9E37_79B9);
    let scid = (rand_bits & 0x7FFF_FFFF).max(1);
    format!("{scid:08x}")
}

/// Maps a scaled decoded video frame `(fw, fh)` back to the device's physical/override
/// touch coordinate space `(tw, th)`, automatically swapping orientation if the device
/// rotated between portrait and landscape.
#[must_use]
pub fn resolve_physical_touch_dims(
    display_size: Option<(u32, u32)>,
    decoded_frame_size: (u32, u32),
) -> (u32, u32) {
    let (fw, fh) = (decoded_frame_size.0.max(1), decoded_frame_size.1.max(1));
    let Some((bw, bh)) = display_size else {
        return (fw, fh);
    };
    if bw == 0 || bh == 0 {
        return (fw, fh);
    }
    let (short, long) = if bw <= bh { (bw, bh) } else { (bh, bw) };
    if fw > fh {
        (long, short)
    } else {
        (short, long)
    }
}

/// Builds the exact `adb -s <serial> shell ...` argument vector for launching
/// `scrcpy-server` without waking the screen or opening audio/control sockets.
#[must_use]
pub fn build_scrcpy_server_args(
    serial: &str,
    version: &ScrcpyVersion,
    scid: &str,
    config: &PhoneStreamConfig,
) -> Vec<String> {
    let mut shell_cmd = format!(
        "CLASSPATH={REMOTE_SCRCPY_SERVER_PATH} app_process / com.genymobile.scrcpy.Server {} \
         scid={scid} log_level=warn video=true audio=false control=false video_codec=h264 \
         tunnel_forward=true power_on=false cleanup=false \
         send_device_meta=false send_dummy_byte=true send_frame_meta=true",
        version.raw
    );
    if config.video_bit_rate > 0 {
        shell_cmd.push_str(&format!(" video_bit_rate={}", config.video_bit_rate));
    }
    if config.max_size > 0 {
        shell_cmd.push_str(&format!(" max_size={}", config.max_size));
    }
    if config.max_fps > 0 {
        shell_cmd.push_str(&format!(" max_fps={}", config.max_fps));
    }
    if config.repeat_frame_us > 0 {
        shell_cmd.push_str(&format!(
            " video_codec_options=repeat-previous-frame-after:long={}",
            config.repeat_frame_us
        ));
    }
    vec![
        "-s".to_owned(),
        serial.to_owned(),
        "shell".to_owned(),
        shell_cmd,
    ]
}

/// Metadata parsed from the initial `scrcpy-server` video stream handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrcpyHandshake {
    pub codec_id: [u8; 4],
    pub initial_size: Option<(u32, u32)>,
}

/// One framed event decoded from a `scrcpy-server` video stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScrcpyPacketEvent {
    /// scrcpy 4.x session header carrying video dimensions and flags (zero payload bytes).
    SessionMeta { width: u32, height: u32, flags: u8 },
    /// Encoded H.264 Annex-B packet (`is_config` marks SPS/PPS parameter sets).
    MediaPacket {
        is_config: bool,
        is_keyframe: bool,
        pts_us: u64,
        payload: Vec<u8>,
    },
}

/// Tracks whether the dedicated TCP reader is cleanly idle between packets (`Boundary`)
/// or stalled inside a partially delivered header/payload (`MidPacket`).
#[derive(Debug)]
struct ReaderBoundaryTracker {
    state: AtomicU8,
    mid_packet_since_ms: AtomicU64,
    started_at: Instant,
}

impl ReaderBoundaryTracker {
    fn new(started_at: Instant) -> Self {
        Self {
            state: AtomicU8::new(READER_STATE_BOUNDARY),
            mid_packet_since_ms: AtomicU64::new(0),
            started_at,
        }
    }

    fn set_boundary(&self) {
        self.state.store(READER_STATE_BOUNDARY, Ordering::Release);
    }

    fn set_mid_packet(&self) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        if self.state.load(Ordering::Acquire) != READER_STATE_MID_PACKET {
            self.mid_packet_since_ms.store(now_ms, Ordering::Release);
            self.state.store(READER_STATE_MID_PACKET, Ordering::Release);
        }
    }

    fn is_at_boundary(&self) -> bool {
        self.state.load(Ordering::Acquire) == READER_STATE_BOUNDARY
    }

    fn mid_packet_elapsed(&self) -> Option<Duration> {
        if self.state.load(Ordering::Acquire) != READER_STATE_MID_PACKET {
            return None;
        }
        let since_ms = self.mid_packet_since_ms.load(Ordering::Acquire);
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        Some(Duration::from_millis(now_ms.saturating_sub(since_ms)))
    }
}

/// Protocol-aware async reader for `scrcpy-server` 2.x/3.x and 4.x framed video streams.
pub struct ScrcpyStreamReader<R> {
    reader: R,
    protocol: ScrcpyProtocol,
}

impl<R: tokio::io::AsyncRead + Unpin> ScrcpyStreamReader<R> {
    pub fn new(reader: R, protocol: ScrcpyProtocol) -> Self {
        Self { reader, protocol }
    }

    /// Reads the complete initial handshake starting from the 1-byte dummy byte.
    pub async fn read_handshake(&mut self) -> Result<ScrcpyHandshake, String> {
        let mut dummy = [0u8; 1];
        self.reader
            .read_exact(&mut dummy)
            .await
            .map_err(|err| format!("failed reading scrcpy dummy byte: {err}"))?;
        self.read_handshake_after_dummy().await
    }

    /// Reads the codec/stream metadata that follows the already-consumed dummy byte.
    pub async fn read_handshake_after_dummy(&mut self) -> Result<ScrcpyHandshake, String> {
        let mut codec_id = [0u8; 4];
        self.reader
            .read_exact(&mut codec_id)
            .await
            .map_err(|err| format!("failed reading scrcpy codec id: {err}"))?;
        if codec_id == [0, 0, 0, 0] {
            return Err("scrcpy-server disabled the video stream on the device".to_owned());
        }
        if codec_id == [0, 0, 0, 1] {
            return Err("scrcpy-server reported a video encoder configuration error".to_owned());
        }
        if codec_id != H264_CODEC_ID {
            return Err(format!(
                "unexpected scrcpy video codec id 0x{:08x} (expected h264)",
                u32::from_be_bytes(codec_id)
            ));
        }

        match self.protocol {
            ScrcpyProtocol::V4 => Ok(ScrcpyHandshake {
                codec_id,
                initial_size: None,
            }),
            ScrcpyProtocol::V2V3 => {
                let mut dims = [0u8; 8];
                self.reader
                    .read_exact(&mut dims)
                    .await
                    .map_err(|err| format!("failed reading scrcpy v2/v3 initial size: {err}"))?;
                let width = u32::from_be_bytes([dims[0], dims[1], dims[2], dims[3]]);
                let height = u32::from_be_bytes([dims[4], dims[5], dims[6], dims[7]]);
                Ok(ScrcpyHandshake {
                    codec_id,
                    initial_size: (width > 0 && height > 0).then_some((width, height)),
                })
            }
        }
    }

    /// Reads the next 12-byte framed event. Returns `Ok(None)` on clean EOF between packets.
    pub async fn read_next_event(&mut self) -> Result<Option<ScrcpyPacketEvent>, String> {
        self.read_next_event_tracked(None).await
    }

    async fn read_next_event_tracked(
        &mut self,
        tracker: Option<&ReaderBoundaryTracker>,
    ) -> Result<Option<ScrcpyPacketEvent>, String> {
        if let Some(t) = tracker {
            t.set_boundary();
        }
        let mut header = [0u8; 12];
        let mut filled = 0usize;
        while filled < header.len() {
            let n = self
                .reader
                .read(&mut header[filled..])
                .await
                .map_err(|err| format!("scrcpy stream header read failed: {err}"))?;
            if n == 0 {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(format!(
                    "scrcpy stream truncated mid-header ({filled}/12 bytes)"
                ));
            }
            filled += n;
            if let Some(t) = tracker {
                t.set_mid_packet();
            }
        }

        let result = match self.protocol {
            ScrcpyProtocol::V4 => {
                if (header[0] & V4_FLAG_SESSION) != 0 {
                    let flags = header[3];
                    let width = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
                    let height = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
                    Ok(Some(ScrcpyPacketEvent::SessionMeta {
                        width,
                        height,
                        flags,
                    }))
                } else {
                    let raw_pts = u64::from_be_bytes([
                        header[0], header[1], header[2], header[3], header[4], header[5],
                        header[6], header[7],
                    ]);
                    let packet_size =
                        u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
                    let payload = read_packet_payload(&mut self.reader, packet_size).await?;
                    Ok(Some(ScrcpyPacketEvent::MediaPacket {
                        is_config: (header[0] & V4_FLAG_CONFIG) != 0,
                        is_keyframe: (header[0] & V4_FLAG_KEY_FRAME) != 0,
                        pts_us: raw_pts & 0x1FFF_FFFF_FFFF_FFFF,
                        payload,
                    }))
                }
            }
            ScrcpyProtocol::V2V3 => {
                let raw_pts = u64::from_be_bytes([
                    header[0], header[1], header[2], header[3], header[4], header[5], header[6],
                    header[7],
                ]);
                let packet_size =
                    u32::from_be_bytes([header[8], header[9], header[10], header[11]]) as usize;
                let payload = read_packet_payload(&mut self.reader, packet_size).await?;
                Ok(Some(ScrcpyPacketEvent::MediaPacket {
                    is_config: (header[0] & V2V3_FLAG_CONFIG) != 0,
                    is_keyframe: (header[0] & V2V3_FLAG_KEY_FRAME) != 0,
                    pts_us: raw_pts & 0x3FFF_FFFF_FFFF_FFFF,
                    payload,
                }))
            }
        };

        if let Some(t) = tracker {
            t.set_boundary();
        }
        result
    }
}

async fn read_packet_payload<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    packet_size: usize,
) -> Result<Vec<u8>, String> {
    if packet_size == 0 {
        return Ok(Vec::new());
    }
    if packet_size > MAX_PACKET_BYTES {
        return Err(format!(
            "scrcpy packet size {packet_size} exceeds safety ceiling {MAX_PACKET_BYTES}"
        ));
    }
    let mut payload = vec![0u8; packet_size];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|err| format!("scrcpy packet payload ({packet_size} B) read failed: {err}"))?;
    Ok(payload)
}

/// Stateful Annex-B H.264 decoder backed by `openh264::decoder::Decoder`.
///
/// Buffers standalone `CONFIG` (SPS/PPS) packets and prepends them atomically to the
/// immediately following video packet so mid-stream resolution/rotation changes reconfigure cleanly.
pub struct H264StreamDecoder {
    decoder: openh264::decoder::Decoder,
    pending_config: Option<Vec<u8>>,
    scratch: Vec<u8>,
}

impl H264StreamDecoder {
    pub fn new() -> Result<Self, String> {
        let decoder = openh264::decoder::Decoder::new()
            .map_err(|err| format!("openh264 decoder init failed: {err}"))?;
        Ok(Self {
            decoder,
            pending_config: None,
            scratch: Vec::new(),
        })
    }

    /// Feeds one framed packet into OpenH264 and converts any decoded YUV420 frame to `RgbaImage`.
    pub fn decode_packet(
        &mut self,
        is_config: bool,
        payload: &[u8],
    ) -> Result<Option<RgbaImage>, String> {
        if payload.is_empty() {
            return Ok(None);
        }
        if is_config {
            self.pending_config = Some(payload.to_vec());
            return Ok(None);
        }

        let input: &[u8] = if let Some(cfg) = self.pending_config.take() {
            self.scratch.clear();
            self.scratch.reserve(cfg.len() + payload.len());
            self.scratch.extend_from_slice(&cfg);
            self.scratch.extend_from_slice(payload);
            &self.scratch
        } else {
            payload
        };

        let decoded = self
            .decoder
            .decode(input)
            .map_err(|err| format!("openh264 decode error: {err}"))?;
        match decoded {
            Some(yuv) => yuv_to_rgba_image(&yuv).map(Some),
            None => Ok(None),
        }
    }
}

/// Converts an OpenH264 `DecodedYUV` frame (respecting padded Y/U/V strides) to `RgbaImage`.
pub fn yuv_to_rgba_image(yuv: &openh264::decoder::DecodedYUV<'_>) -> Result<RgbaImage, String> {
    let (w, h) = yuv.dimensions();
    if w == 0 || h == 0 {
        return Err(format!("decoded YUV frame has zero dimensions ({w}x{h})"));
    }
    let width = u32::try_from(w).map_err(|_| format!("decoded width {w} overflows u32"))?;
    let height = u32::try_from(h).map_err(|_| format!("decoded height {h} overflows u32"))?;

    #[cfg(windows)]
    if w.is_multiple_of(2) && h.is_multiple_of(2) {
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let planar = yuvutils_rs::YuvPlanarImage {
            y_plane: yuv.y(),
            y_stride: y_stride as u32,
            u_plane: yuv.u(),
            u_stride: u_stride as u32,
            v_plane: yuv.v(),
            v_stride: v_stride as u32,
            width,
            height,
        };
        let mut rgba = vec![255u8; w * h * 4];
        if yuvutils_rs::yuv420_to_rgba(
            &planar,
            &mut rgba,
            width * 4,
            yuvutils_rs::YuvRange::Limited,
            yuvutils_rs::YuvStandardMatrix::Bt601,
        )
        .is_ok()
        {
            return RgbaImage::from_raw(width, height, rgba)
                .ok_or_else(|| format!("failed constructing RgbaImage {width}x{height}"));
        }
    }

    let mut rgba = vec![255u8; w * h * 4];
    yuv.write_rgba8(&mut rgba);
    RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| format!("failed constructing RgbaImage {width}x{height}"))
}

/// Result of tearing down active `scrcpy-server` host resources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed_port: Option<u16>,
    pub remove_succeeded: bool,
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
            let (guard, wait_res) = self
                .done_cv
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

#[derive(Default)]
struct ScrcpyResourceSlot {
    adb_path: Option<PathBuf>,
    serial: Option<String>,
    forwarded_port: Option<u16>,
    server_child: Option<Child>,
    pending_alloc: Option<Arc<PendingForwardAlloc>>,
    cleanup_requested: bool,
    #[cfg(windows)]
    job: Option<cua_targets::win_process::WinJobObject>,
}

/// Shared, thread-safe ownership handle for a device's active `adb forward` port
/// (including in-flight port allocation) and `scrcpy-server` child process.
///
/// Held simultaneously by `ScrcpyCleanupGuard` and `AndroidPhoneSource` so BOTH
/// explicit `shutdown().await` and abrupt `Drop` (e.g. CLI handshake HTTP 400 early
/// return before `shutdown_background()`) serialize on the same mutex, finish or
/// collect any in-flight `adb forward tcp:0` allocation, and synchronously complete
/// `adb forward --remove` before returning.
#[derive(Clone, Default)]
pub struct ActiveScrcpyResources {
    inner: Arc<Mutex<ScrcpyResourceSlot>>,
}

impl ActiveScrcpyResources {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears any stale teardown flag from a previously completed session on the same
    /// source before starting a new streaming session.
    pub fn begin_session(&self, cancel: &CancellationToken) -> Result<(), String> {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.cleanup_requested = false;
        Ok(())
    }

    pub fn register_port(&self, adb_path: PathBuf, serial: String, port: u16) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.adb_path = Some(adb_path);
        slot.serial = Some(serial);
        slot.forwarded_port = Some(port);
    }

    pub fn register_child(&self, child: Child) {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(windows)]
        {
            slot.job = cua_targets::win_process::WinJobObject::new()
                .ok()
                .inspect(|j| {
                    if let Some(handle) = child.raw_handle() {
                        let _ = j.assign_raw_handle(handle as _);
                    }
                });
        }
        slot.server_child = Some(child);
    }

    fn child_exited(&self) -> Option<std::process::ExitStatus> {
        let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        slot.server_child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
    }

    /// Atomically allocates and registers `adb -s <serial> forward tcp:0 localabstract:scrcpy_<scid>`
    /// under [`ActiveScrcpyResources`] ownership so no cancellation or direct `Drop` between
    /// port emission and subprocess exit can leave an orphaned forward behind.
    pub async fn allocate_and_register_port(
        &self,
        adb_path: &Path,
        serial: &str,
        scid: &str,
        cancel: &CancellationToken,
    ) -> Result<u16, String> {
        let alloc = {
            let mut slot = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() || slot.cleanup_requested {
                return Err("cancelled".to_owned());
            }
            let alloc = Arc::new(PendingForwardAlloc::new());
            slot.pending_alloc = Some(Arc::clone(&alloc));
            alloc
        };

        let resources = self.clone();
        let adb = adb_path.to_path_buf();
        let serial_owned = serial.to_owned();
        let scid_owned = scid.to_owned();
        let cancel_owned = cancel.clone();
        match tokio::task::spawn_blocking(move || {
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
        {
            Ok(res) => res,
            Err(err) => Err(format!("adb forward allocation task failed: {err}")),
        }
    }

    /// Synchronously terminates the server process tree, waits (bounded) for any in-flight
    /// `adb forward tcp:0` allocation to surface its port, and executes a bounded
    /// `adb -s <serial> forward --remove tcp:<port>`. Idempotent and serialized
    /// across concurrent async teardown and `Drop`.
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
                let kill_deadline = Instant::now() + Duration::from_millis(250);
                while Instant::now() < kill_deadline {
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

        let Some(port) = slot.forwarded_port else {
            return CleanupReport::default();
        };
        let (Some(adb_path), Some(serial)) = (slot.adb_path.as_ref(), slot.serial.as_ref()) else {
            slot.forwarded_port = None;
            return CleanupReport {
                removed_port: Some(port),
                remove_succeeded: false,
            };
        };

        let remove_succeeded = run_adb_forward_remove_bounded(adb_path, serial, port);
        // Clear only AFTER the remove command has actually executed (or timed out).
        slot.forwarded_port = None;
        CleanupReport {
            removed_port: Some(port),
            remove_succeeded,
        }
    }

    /// Executes [`Self::cleanup_sync`] on a blocking worker so async callers never stall
    /// Tokio reactor threads while still sharing the exact same completion mutex as `Drop`.
    pub async fn cleanup_async(&self) -> CleanupReport {
        let handle = self.clone();
        match tokio::task::spawn_blocking(move || handle.cleanup_sync()).await {
            Ok(report) => report,
            Err(_) => self.cleanup_sync(),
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
) -> Result<u16, String> {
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(super::CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            {
                let mut slot = resources.inner.lock().unwrap_or_else(|e| e.into_inner());
                slot.pending_alloc = None;
                alloc.mark_finished();
            }
            return Err(format!("failed spawning adb forward: {err}"));
        }
    };

    #[cfg(windows)]
    let alloc_job = {
        use std::os::windows::io::AsRawHandle as _;
        cua_targets::win_process::WinJobObject::new()
            .ok()
            .inspect(|j| {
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

    let deadline = Instant::now() + ADB_CONTROL_TIMEOUT;
    let mut abort_since: Option<Instant> = None;
    let mut exit_status: Option<std::process::ExitStatus> = None;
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
                    // If the daemon already emitted a complete port line, terminate the lingering
                    // wrapper immediately so teardown can proceed without waiting on its exit.
                    if observed_port.load(Ordering::Acquire) > 0 {
                        #[cfg(windows)]
                        if let Some(ref job) = alloc_job {
                            job.terminate(1);
                        }
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    let since = *abort_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= FORWARD_ALLOC_ABORT_GRACE {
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
        return Err("cancelled".to_owned());
    }
    if timed_out {
        return Err("adb forward timed out".to_owned());
    }
    if let Some(status) = exit_status
        && !status.success()
    {
        if live_port.is_some() {
            let _ = resources.cleanup_sync();
        }
        return Err(format!(
            "adb forward failed (exit {:?}): {stderr_text}",
            status.code()
        ));
    }

    live_port.ok_or_else(|| {
        format!(
            "adb forward tcp:0 returned invalid port {:?} for serial '{serial}'",
            stdout_text.trim()
        )
    })
}

fn run_adb_forward_remove_bounded(adb_path: &Path, serial: &str, port: u16) -> bool {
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        cmd.creation_flags(super::CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                serial = %serial,
                port,
                error = %err,
                "failed spawning adb forward --remove"
            );
            return false;
        }
    };

    let deadline = Instant::now() + FORWARD_REMOVE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    tracing::warn!(
                        serial = %serial,
                        port,
                        exit_code = ?status.code(),
                        "adb forward --remove exited non-zero"
                    );
                }
                return status.success();
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::warn!(
                        serial = %serial,
                        port,
                        timeout_ms = FORWARD_REMOVE_TIMEOUT.as_millis(),
                        "adb forward --remove timed out"
                    );
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                tracing::warn!(
                    serial = %serial,
                    port,
                    error = %err,
                    "failed polling adb forward --remove status"
                );
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Scope guard ensuring `ActiveScrcpyResources` is torn down even if a session task
/// panics or is cancelled mid-flight.
pub struct ScrcpyCleanupGuard {
    resources: ActiveScrcpyResources,
}

impl ScrcpyCleanupGuard {
    fn new(resources: ActiveScrcpyResources) -> Self {
        Self { resources }
    }

    pub async fn teardown(&mut self) -> CleanupReport {
        self.resources.cleanup_async().await
    }
}

impl Drop for ScrcpyCleanupGuard {
    fn drop(&mut self) {
        let _ = self.resources.cleanup_sync();
    }
}

/// Output event streamed from `run_scrcpy_stream_session_events` to `AndroidPhoneSource`.
pub enum StreamSessionEvent {
    /// Decoded RGBA frame tagged with the session's `reconfig_epoch` (incremented on
    /// mid-stream `SessionMeta` or `CONFIG` reconfiguration so the consumer refreshes
    /// `wm size` before publishing frames from the new configuration).
    Frame {
        image: RgbaImage,
        reconfig_epoch: u64,
    },
    /// Clean-boundary idle heartbeat confirming the TCP stream and server are healthy
    /// with zero mid-packet stall.
    Keepalive,
}

/// Summary metrics emitted when a `scrcpy-server` streaming session terminates.
#[derive(Clone, Debug)]
pub struct StreamSessionStats {
    pub frames_decoded: u64,
    pub first_frame_latency: Option<Duration>,
    pub elapsed: Duration,
    pub last_frame_dims: Option<(u32, u32)>,
    pub end_reason: String,
}

async fn run_adb_short(
    adb_path: &Path,
    args: &[String],
    cancel: &CancellationToken,
) -> Result<std::process::Output, String> {
    let mut cmd = Command::new(adb_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_hidden_command(&mut cmd);

    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("cancelled".to_owned()),
        res = tokio::time::timeout(ADB_CONTROL_TIMEOUT, cmd.output()) => {
            res.map_err(|_| format!("adb {:?} timed out", args.first()))?
               .map_err(|err| format!("failed spawning adb: {err}"))?
        }
    };
    if !out.status.success() {
        return Err(format!(
            "adb {} failed (exit {:?}): {}",
            args.join(" "),
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out)
}

async fn ensure_server_pushed(
    adb_path: &Path,
    serial: &str,
    server_path: &Path,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let local_len = std::fs::metadata(server_path)
        .map_err(|err| format!("scrcpy-server unreadable at {}: {err}", server_path.display()))?
        .len();

    let stat_args = vec![
        "-s".to_owned(),
        serial.to_owned(),
        "shell".to_owned(),
        format!("stat -c %s {REMOTE_SCRCPY_SERVER_PATH} 2>/dev/null || true"),
    ];
    if let Ok(out) = run_adb_short(adb_path, &stat_args, cancel).await
        && let Ok(remote_len) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()
        && remote_len == local_len
    {
        return Ok(());
    }

    let push_args = vec![
        "-s".to_owned(),
        serial.to_owned(),
        "push".to_owned(),
        server_path.to_string_lossy().into_owned(),
        REMOTE_SCRCPY_SERVER_PATH.to_owned(),
    ];
    run_adb_short(adb_path, &push_args, cancel).await?;
    Ok(())
}

async fn sleep_until_optional(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d).await,
        None => std::future::pending().await,
    }
}

/// Connects to the forwarded loopback port and waits until `scrcpy-server` actually
/// accepts the abstract socket and sends the 1-byte dummy handshake.
///
/// Honors `startup_deadline` directly (`None` = unlimited startup wait, terminated only
/// by explicit cancellation, premature server exit, or protocol error).
async fn connect_and_wait_dummy_byte(
    port: u16,
    resources: &ActiveScrcpyResources,
    startup_deadline: Option<tokio::time::Instant>,
    cancel: &CancellationToken,
) -> Result<TcpStream, String> {
    let mut last_err = "timed out waiting for scrcpy-server socket".to_owned();

    loop {
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        if let Some(status) = resources.child_exited() {
            return Err(format!("scrcpy-server exited prematurely ({status})"));
        }

        let attempt_budget = match startup_deadline {
            Some(d) => {
                let rem = d.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                rem.min(CONNECT_ATTEMPT_WAIT)
            }
            None => CONNECT_ATTEMPT_WAIT,
        };

        match tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".to_owned()),
            r = tokio::time::timeout(attempt_budget, TcpStream::connect(("127.0.0.1", port))) => r,
        } {
            Ok(Ok(mut stream)) => {
                let _ = stream.set_nodelay(true);
                let mut dummy = [0u8; 1];
                let read_wait = match startup_deadline {
                    Some(d) => {
                        let rem = d.saturating_duration_since(tokio::time::Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        rem.min(CONNECT_ATTEMPT_WAIT)
                    }
                    None => CONNECT_ATTEMPT_WAIT,
                };
                match tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err("cancelled".to_owned()),
                    r = tokio::time::timeout(read_wait, stream.read_exact(&mut dummy)) => r,
                } {
                    Ok(Ok(_)) => return Ok(stream),
                    Ok(Err(err)) => {
                        last_err = format!("dummy byte not ready: {err}");
                    }
                    Err(_) => {
                        last_err = "timed out waiting for scrcpy dummy byte".to_owned();
                    }
                }
            }
            Ok(Err(err)) => {
                last_err = format!("tcp connect 127.0.0.1:{port} failed: {err}");
            }
            Err(_) => {
                last_err = format!("tcp connect 127.0.0.1:{port} timed out");
            }
        }

        if let Some(d) = startup_deadline
            && tokio::time::Instant::now() >= d
        {
            break;
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".to_owned()),
            _ = sleep_until_optional(startup_deadline) => break,
            _ = tokio::time::sleep(CONNECT_RETRY_STEP) => {}
        }
    }

    Err(last_err)
}

/// Runs a complete, self-cleaning `scrcpy-server` H.264 streaming session against
/// one Android device, emitting decoded frames (with `reconfig_epoch`) and clean-boundary
/// keepalive ticks over `events_tx`.
pub async fn run_scrcpy_stream_session_with_resources(
    adb_path: &Path,
    installation: &ScrcpyInstallation,
    serial: &str,
    config: &PhoneStreamConfig,
    resources: ActiveScrcpyResources,
    cancel: &CancellationToken,
    events_tx: mpsc::Sender<StreamSessionEvent>,
) -> Result<StreamSessionStats, String> {
    let started_at = Instant::now();
    let scid = generate_unique_scid();
    resources.begin_session(cancel)?;
    let mut guard = ScrcpyCleanupGuard::new(resources.clone());

    let run_res: Result<StreamSessionStats, String> = async {
        ensure_server_pushed(adb_path, serial, &installation.server_path, cancel).await?;
        let port = resources
            .allocate_and_register_port(adb_path, serial, &scid, cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err("cancelled".to_owned());
        }

        let args = build_scrcpy_server_args(serial, &installation.version, &scid, config);
        let mut cmd = Command::new(adb_path);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        configure_hidden_command(&mut cmd);

        let child = cmd
            .spawn()
            .map_err(|err| format!("failed spawning scrcpy-server via adb: {err}"))?;
        resources.register_child(child);

        // Unified startup deadline covering dummy byte, codec/size handshake, and first frame.
        let startup_deadline = (!config.first_frame_timeout.is_zero())
            .then(|| tokio::time::Instant::now() + config.first_frame_timeout);

        let tcp = connect_and_wait_dummy_byte(port, &resources, startup_deadline, cancel).await?;
        let mut reader = ScrcpyStreamReader::new(tcp, installation.version.protocol());

        // F2: Guard post-dummy codec/dimension handshake with the exact same startup deadline
        // and CancellationToken so a stalled handshake falls back cleanly and cancels immediately.
        let _handshake = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".to_owned()),
            _ = sleep_until_optional(startup_deadline) => {
                return Err(format!(
                    "handshake_timeout({}ms)",
                    config.first_frame_timeout.as_millis()
                ));
            }
            res = reader.read_handshake_after_dummy() => res?,
        };

        // F1: Dedicated cancel-safe reader task owns the TcpStream exclusively so
        // non-terminating select! branches (decoder completion, keepalive, stall check)
        // never drop an in-progress read_exact across TCP segment boundaries.
        let tracker = Arc::new(ReaderBoundaryTracker::new(started_at));
        let reader_cancel = cancel.child_token();
        let (wire_tx, mut wire_rx) = mpsc::channel::<Result<ScrcpyPacketEvent, String>>(8);
        let reader_handle = {
            let reader_tracker = Arc::clone(&tracker);
            let reader_token = reader_cancel.clone();
            tokio::spawn(async move {
                loop {
                    let next_ev = tokio::select! {
                        biased;
                        _ = reader_token.cancelled() => break,
                        res = reader.read_next_event_tracked(Some(&reader_tracker)) => res,
                    };
                    match next_ev {
                        Ok(Some(ev)) => {
                            if wire_tx.send(Ok(ev)).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(err) => {
                            let _ = wire_tx.send(Err(err)).await;
                            break;
                        }
                    }
                }
            })
        };

        // Dedicated blocking worker for OpenH264 CPU decoding.
        let (pkt_tx, mut pkt_rx) = mpsc::channel::<(u64, bool, Vec<u8>)>(8);
        let (frame_tx, mut frame_rx) = mpsc::channel::<Result<(u64, RgbaImage), String>>(8);
        let decode_handle = tokio::task::spawn_blocking(move || {
            let mut decoder = match H264StreamDecoder::new() {
                Ok(d) => d,
                Err(err) => {
                    let _ = frame_tx.blocking_send(Err(err));
                    return;
                }
            };
            while let Some((epoch, is_config, payload)) = pkt_rx.blocking_recv() {
                match decoder.decode_packet(is_config, &payload) {
                    Ok(Some(img)) => {
                        if frame_tx.blocking_send(Ok((epoch, img))).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let _ = frame_tx.blocking_send(Err(err));
                        break;
                    }
                }
            }
        });

        let mut frames_decoded = 0u64;
        let mut first_frame_latency: Option<Duration> = None;
        let mut last_frame_dims: Option<(u32, u32)> = None;

        // F5: Track reconfiguration epochs across mid-stream SessionMeta / CONFIG packets.
        let mut reconfig_epoch = 0u64;
        let mut seen_first_session_meta = false;
        let mut seen_first_config = false;
        let mut reconfig_bumped_since_media = false;

        let keepalive_enabled = !config.keepalive_interval.is_zero();
        let mut keepalive_tick = tokio::time::interval(if keepalive_enabled {
            config.keepalive_interval
        } else {
            Duration::from_secs(3600)
        });
        keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive_tick.tick().await;

        let stall_enabled = !config.mid_packet_stall_timeout.is_zero();
        let mut stall_tick = tokio::time::interval(STALL_POLL_INTERVAL);
        stall_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        stall_tick.tick().await;

        let end_reason = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    break "cancelled".to_owned();
                }
                decoded = frame_rx.recv() => {
                    match decoded {
                        Some(Ok((epoch, img))) => {
                            frames_decoded += 1;
                            if first_frame_latency.is_none() {
                                first_frame_latency = Some(started_at.elapsed());
                            }
                            last_frame_dims = Some(img.dimensions());
                            if events_tx.send(StreamSessionEvent::Frame {
                                image: img,
                                reconfig_epoch: epoch,
                            }).await.is_err() {
                                break "consumer_closed".to_owned();
                            }
                        }
                        Some(Err(err)) => {
                            break format!("decoder_error: {err}");
                        }
                        None => {
                            break "decoder_closed".to_owned();
                        }
                    }
                }
                wire_ev = wire_rx.recv() => {
                    match wire_ev {
                        Some(Ok(ScrcpyPacketEvent::SessionMeta { .. })) => {
                            if !seen_first_session_meta {
                                seen_first_session_meta = true;
                            } else if !reconfig_bumped_since_media {
                                reconfig_epoch += 1;
                                reconfig_bumped_since_media = true;
                            }
                        }
                        Some(Ok(ScrcpyPacketEvent::MediaPacket { is_config, payload, .. })) => {
                            if is_config {
                                if !seen_first_config {
                                    seen_first_config = true;
                                } else if !reconfig_bumped_since_media {
                                    reconfig_epoch += 1;
                                    reconfig_bumped_since_media = true;
                                }
                            } else {
                                reconfig_bumped_since_media = false;
                            }
                            if pkt_tx.send((reconfig_epoch, is_config, payload)).await.is_err() {
                                break "decoder_channel_closed".to_owned();
                            }
                        }
                        Some(Err(err)) => {
                            break format!("stream_read_error: {err}");
                        }
                        None => {
                            break "stream_eof".to_owned();
                        }
                    }
                }
                _ = sleep_until_optional(startup_deadline), if frames_decoded == 0 && startup_deadline.is_some() => {
                    break format!(
                        "first_frame_timeout({}ms)",
                        config.first_frame_timeout.as_millis()
                    );
                }
                _ = stall_tick.tick(), if stall_enabled && frames_decoded > 0 => {
                    if let Some(status) = resources.child_exited() {
                        break format!("server_exited({status})");
                    }
                    if let Some(stalled_for) = tracker.mid_packet_elapsed()
                        && stalled_for >= config.mid_packet_stall_timeout
                    {
                        break format!("mid_packet_stall({}ms)", stalled_for.as_millis());
                    }
                }
                _ = keepalive_tick.tick(), if keepalive_enabled && frames_decoded > 0 => {
                    if let Some(status) = resources.child_exited() {
                        break format!("server_exited({status})");
                    }
                    // F3: Only refresh liveness when reader sits cleanly at a packet boundary;
                    // never mask a mid-packet transport stall as a healthy static screen.
                    if tracker.is_at_boundary()
                        && events_tx.send(StreamSessionEvent::Keepalive).await.is_err()
                    {
                        break "consumer_closed".to_owned();
                    }
                }
            }
        };

        reader_cancel.cancel();
        drop(wire_rx);
        drop(pkt_tx);
        drop(frame_rx);
        let _ = reader_handle.await;
        let _ = decode_handle.await;

        Ok(StreamSessionStats {
            frames_decoded,
            first_frame_latency,
            elapsed: started_at.elapsed(),
            last_frame_dims,
            end_reason,
        })
    }
    .await;

    let _ = guard.teardown().await;
    run_res
}

/// Convenience wrapper preserving the direct callback entrypoint for standalone callers and probes.
pub async fn run_scrcpy_stream_session<F, K>(
    adb_path: &Path,
    installation: &ScrcpyInstallation,
    serial: &str,
    config: &PhoneStreamConfig,
    cancel: &CancellationToken,
    mut on_frame: F,
    mut on_keepalive: K,
) -> Result<StreamSessionStats, String>
where
    F: FnMut(RgbaImage) + Send,
    K: FnMut() + Send,
{
    let (events_tx, mut events_rx) = mpsc::channel::<StreamSessionEvent>(8);
    let resources = ActiveScrcpyResources::new();
    let consume_fut = async move {
        while let Some(ev) = events_rx.recv().await {
            match ev {
                StreamSessionEvent::Frame { image, .. } => on_frame(image),
                StreamSessionEvent::Keepalive => on_keepalive(),
            }
        }
    };
    let stream_fut = run_scrcpy_stream_session_with_resources(
        adb_path,
        installation,
        serial,
        config,
        resources,
        cancel,
        events_tx,
    );
    let (res, ()) = tokio::join!(stream_fut, consume_fut);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
    use openh264::formats::RgbSliceU8;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn encode_test_h264_frame(width: usize, height: usize, rgb: &[u8]) -> Vec<u8> {
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(1_000_000))
            .max_frame_rate(FrameRate::from_hz(15.0))
            .intra_frame_period(IntraFramePeriod::from_num_frames(1))
            .profile(Profile::Baseline);
        let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
            .expect("init openh264 encoder");
        let yuv =
            openh264::formats::YUVBuffer::from_rgb_source(RgbSliceU8::new(rgb, (width, height)));
        encoder.encode(&yuv).expect("encode test frame").to_vec()
    }

    fn make_v4_frame_packet(pts_us: u64, is_keyframe: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload.len());
        let flag = if is_keyframe { 1u64 << 61 } else { 0u64 };
        out.extend_from_slice(&(flag | pts_us).to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn make_v4_session_packet(width: u32, height: u32) -> [u8; 12] {
        let mut out = [0u8; 12];
        out[0] = V4_FLAG_SESSION;
        out[4..8].copy_from_slice(&width.to_be_bytes());
        out[8..12].copy_from_slice(&height.to_be_bytes());
        out
    }

    fn write_fake_adb_for_loopback_port(
        dir: &Path,
        port: u16,
        log_file: &Path,
    ) -> (PathBuf, PathBuf) {
        let fake_server = dir.join("scrcpy-server");
        std::fs::write(&fake_server, b"stub-scrcpy-server").expect("write stub server");

        #[cfg(windows)]
        let fake_adb = {
            let script = dir.join("fake_adb.cmd");
            let content = format!(
                "@echo off\r\n\
                 echo %*>>\"{log}\"\r\n\
                 set \"ALL=%*\"\r\n\
                 echo %ALL% | findstr /C:\"forward tcp:0\" >nul && (\r\n\
                   echo {port}\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 echo %ALL% | findstr /C:\"forward --remove\" >nul && (\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 echo %ALL% | findstr /C:\"stat -c\" >nul && (\r\n\
                   echo 18\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 echo %ALL% | findstr /C:\"app_process\" >nul && (\r\n\
                   ping -n 30 127.0.0.1 >nul\r\n\
                   exit /b 0\r\n\
                 )\r\n\
                 exit /b 0\r\n",
                log = log_file.display(),
                port = port
            );
            std::fs::write(&script, content).expect("write fake adb cmd");
            script
        };
        #[cfg(not(windows))]
        let fake_adb = {
            use std::os::unix::fs::PermissionsExt as _;
            let script = dir.join("fake_adb.sh");
            let content = format!(
                "#!/bin/sh\n\
                 echo \"$@\" >> \"{log}\"\n\
                 case \"$*\" in\n\
                   *\"forward tcp:0\"*) echo \"{port}\"; exit 0 ;;\n\
                   *\"forward --remove\"*) exit 0 ;;\n\
                   *\"stat -c\"*) echo \"18\"; exit 0 ;;\n\
                   *\"app_process\"*) sleep 30; exit 0 ;;\n\
                 esac\n\
                 exit 0\n",
                log = log_file.display(),
                port = port
            );
            std::fs::write(&script, content).expect("write fake adb sh");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake adb");
            script
        };
        (fake_adb, fake_server)
    }

    #[test]
    fn scrcpy_cmd_and_shell_wrapper_path_and_version_parsing() {
        let cmd_script = "@echo off\r\n\"C:\\tools\\scrcpy\\scrcpy.exe\" %*\r\n";
        let target = parse_wrapper_script_target(cmd_script).expect("parse .cmd target");
        assert_eq!(target, PathBuf::from(r"C:\tools\scrcpy\scrcpy.exe"));

        let sh_script = "#!/usr/bin/env bash\nexec \"/opt/scrcpy/scrcpy\" \"$@\"\n";
        let target_sh = parse_wrapper_script_target(sh_script).expect("parse bash shim target");
        assert_eq!(target_sh, PathBuf::from("/opt/scrcpy/scrcpy"));

        let unquoted_call = "@call C:\\tools\\scrcpy\\scrcpy.exe %*";
        let target_call = parse_wrapper_script_target(unquoted_call).expect("parse call target");
        assert_eq!(target_call, PathBuf::from(r"C:\tools\scrcpy\scrcpy.exe"));

        let v4 = parse_scrcpy_version(
            "scrcpy 4.0 <https://github.com/Genymobile/scrcpy>\n\nDependencies:\n - SDL: 3.4.8",
        )
        .expect("parse scrcpy 4.0");
        assert_eq!(v4.major, 4);
        assert_eq!(v4.minor, 0);
        assert_eq!(v4.patch, None);
        assert_eq!(v4.raw, "4.0");
        assert_eq!(v4.protocol(), ScrcpyProtocol::V4);

        let v3 = parse_scrcpy_version("scrcpy 3.1.2 <https://github.com/Genymobile/scrcpy>")
            .expect("parse scrcpy 3.1.2");
        assert_eq!(v3.major, 3);
        assert_eq!(v3.minor, 1);
        assert_eq!(v3.patch, Some(2));
        assert_eq!(v3.raw, "3.1.2");
        assert_eq!(v3.protocol(), ScrcpyProtocol::V2V3);

        assert!(parse_scrcpy_version("not a version").is_none());
    }

    #[test]
    fn resolve_scrcpy_paths_follows_cmd_wrapper_into_real_server_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let shim_dir = tmp.path().join("bin");
        let real_dir = tmp.path().join("assets").join("scrcpy");
        std::fs::create_dir_all(&shim_dir).expect("mkdir bin");
        std::fs::create_dir_all(&real_dir).expect("mkdir scrcpy");

        let real_exe = real_dir.join("scrcpy.exe");
        let real_server = real_dir.join("scrcpy-server");
        std::fs::write(&real_exe, b"MZ-stub").expect("write exe");
        std::fs::write(&real_server, b"PK-stub").expect("write server");

        let cmd_path = shim_dir.join("scrcpy.cmd");
        std::fs::write(
            &cmd_path,
            format!("@echo off\r\n\"{}\" %*\r\n", real_exe.display()),
        )
        .expect("write cmd wrapper");

        let (found_server, found_cli) =
            resolve_scrcpy_paths_from(&[], &[shim_dir], None, &[]).expect("discover via .cmd");
        assert_eq!(found_server, real_server);
        assert_eq!(found_cli, Some(real_exe));
    }

    #[test]
    fn resolve_physical_touch_dims_preserves_physical_coords_and_handles_rotation() {
        assert_eq!(
            resolve_physical_touch_dims(Some((1440, 3200)), (324, 720)),
            (1440, 3200)
        );
        assert_eq!(
            resolve_physical_touch_dims(Some((1440, 3200)), (720, 324)),
            (3200, 1440)
        );
        assert_eq!(
            resolve_physical_touch_dims(Some((1080, 2400)), (324, 720)),
            (1080, 2400)
        );
        assert_eq!(resolve_physical_touch_dims(None, (324, 720)), (324, 720));
    }

    #[test]
    fn unique_scids_and_server_args_honor_zero_options_and_never_wake_screen() {
        let mut set = HashSet::new();
        for _ in 0..64 {
            let scid = generate_unique_scid();
            assert_eq!(scid.len(), 8);
            let parsed = u32::from_str_radix(&scid, 16).expect("valid hex");
            assert!(parsed > 0 && parsed <= 0x7FFF_FFFF);
            assert!(set.insert(scid), "scid must be unique across devices");
        }

        let ver = parse_scrcpy_version("scrcpy 4.0").expect("v4");
        let cfg = PhoneStreamConfig::default();
        let args = build_scrcpy_server_args("device-demo-01", &ver, "0123abcd", &cfg);
        assert_eq!(args[0], "-s");
        assert_eq!(args[1], "device-demo-01");
        assert_eq!(args[2], "shell");
        assert!(args[3].contains("scid=0123abcd"));
        assert!(args[3].contains("power_on=false"));
        assert!(args[3].contains("audio=false"));
        assert!(args[3].contains("control=false"));
        assert!(args[3].contains("tunnel_forward=true"));
        assert!(args[3].contains("max_size=720"));
        assert!(args[3].contains("max_fps=15"));
        assert!(args[3].contains("video_bit_rate=2500000"));

        let uncapped = PhoneStreamConfig {
            max_size: 0,
            max_fps: 0,
            video_bit_rate: 0,
            repeat_frame_us: 0,
            ..PhoneStreamConfig::default()
        };
        let uncapped_args = build_scrcpy_server_args("device-demo-01", &ver, "0123abce", &uncapped);
        assert!(!uncapped_args[3].contains("max_size="));
        assert!(!uncapped_args[3].contains("max_fps="));
        assert!(!uncapped_args[3].contains("video_bit_rate="));
        assert!(!uncapped_args[3].contains("repeat-previous-frame-after"));
    }

    #[tokio::test]
    async fn scrcpy_v4_stream_reader_and_openh264_decode_real_encoded_frame_color() {
        let (w, h) = (128usize, 64usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[240, 20, 20]);
        }
        let bitstream = encode_test_h264_frame(w, h, &rgb);
        assert!(!bitstream.is_empty());

        let (mut writer, reader_io) = tokio::io::duplex(64 * 1024);
        let wire_bytes = {
            let mut buf = Vec::new();
            buf.push(0x00);
            buf.extend_from_slice(b"h264");
            buf.extend_from_slice(&make_v4_session_packet(w as u32, h as u32));
            buf.extend_from_slice(&make_v4_frame_packet(1000, true, &bitstream));
            buf
        };

        tokio::spawn(async move {
            writer.write_all(&wire_bytes).await.expect("write wire");
            writer.shutdown().await.expect("shutdown");
        });

        let mut reader = ScrcpyStreamReader::new(reader_io, ScrcpyProtocol::V4);
        let hs = reader.read_handshake().await.expect("v4 handshake");
        assert_eq!(hs.codec_id, *b"h264");
        assert_eq!(hs.initial_size, None);

        let ev1 = reader
            .read_next_event()
            .await
            .expect("read session")
            .expect("session event");
        assert_eq!(
            ev1,
            ScrcpyPacketEvent::SessionMeta {
                width: 128,
                height: 64,
                flags: 0,
            }
        );

        let ev2 = reader
            .read_next_event()
            .await
            .expect("read media")
            .expect("media event");
        let (is_config, payload) = match ev2 {
            ScrcpyPacketEvent::MediaPacket {
                is_config,
                is_keyframe,
                pts_us,
                payload,
            } => {
                assert!(!is_config);
                assert!(is_keyframe);
                assert_eq!(pts_us, 1000);
                (is_config, payload)
            }
            other => panic!("expected MediaPacket, got {other:?}"),
        };

        let mut decoder = H264StreamDecoder::new().expect("init decoder");
        let rgba = decoder
            .decode_packet(is_config, &payload)
            .expect("decode")
            .expect("produced RGBA frame");
        assert_eq!(rgba.dimensions(), (128, 64));

        let center = rgba.get_pixel(64, 32).0;
        assert!(
            center[0] > 180 && center[1] < 80 && center[2] < 80 && center[3] == 255,
            "expected red RGBA pixel at center, got {center:?}"
        );
        assert_eq!(reader.read_next_event().await.expect("eof"), None);
    }

    #[tokio::test]
    async fn scrcpy_v2v3_stream_reader_splits_config_and_prepends_to_idr() {
        let (w, h) = (96usize, 64usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[20, 40, 235]);
        }
        let bitstream = encode_test_h264_frame(w, h, &rgb);
        let idr_offset = bitstream
            .windows(5)
            .position(|win| {
                win[0] == 0 && win[1] == 0 && win[2] == 0 && win[3] == 1 && (win[4] & 0x1F) == 5
            })
            .expect("encoded stream must contain IDR NAL");
        let (sps_pps, idr) = bitstream.split_at(idr_offset);

        let (mut writer, reader_io) = tokio::io::duplex(64 * 1024);
        let mut wire = Vec::new();
        wire.push(0x00);
        wire.extend_from_slice(b"h264");
        wire.extend_from_slice(&(w as u32).to_be_bytes());
        wire.extend_from_slice(&(h as u32).to_be_bytes());
        wire.extend_from_slice(&(1u64 << 63).to_be_bytes());
        wire.extend_from_slice(&(sps_pps.len() as u32).to_be_bytes());
        wire.extend_from_slice(sps_pps);
        wire.extend_from_slice(&((1u64 << 62) | 42).to_be_bytes());
        wire.extend_from_slice(&(idr.len() as u32).to_be_bytes());
        wire.extend_from_slice(idr);

        tokio::spawn(async move {
            writer.write_all(&wire).await.expect("write v2v3");
            writer.shutdown().await.expect("shutdown");
        });

        let mut reader = ScrcpyStreamReader::new(reader_io, ScrcpyProtocol::V2V3);
        let hs = reader.read_handshake().await.expect("v2v3 handshake");
        assert_eq!(hs.initial_size, Some((96, 64)));

        let mut decoder = H264StreamDecoder::new().expect("init decoder");
        let cfg_ev = reader.read_next_event().await.expect("cfg").expect("some");
        match cfg_ev {
            ScrcpyPacketEvent::MediaPacket {
                is_config, payload, ..
            } => {
                assert!(is_config);
                assert!(decoder.decode_packet(is_config, &payload).expect("cfg").is_none());
            }
            other => panic!("expected config packet, got {other:?}"),
        }

        let idr_ev = reader.read_next_event().await.expect("idr").expect("some");
        let rgba = match idr_ev {
            ScrcpyPacketEvent::MediaPacket {
                is_config,
                is_keyframe,
                payload,
                ..
            } => {
                assert!(!is_config);
                assert!(is_keyframe);
                decoder
                    .decode_packet(is_config, &payload)
                    .expect("decode idr")
                    .expect("decoded blue frame")
            }
            other => panic!("expected idr packet, got {other:?}"),
        };
        assert_eq!(rgba.dimensions(), (96, 64));
        let center = rgba.get_pixel(48, 32).0;
        assert!(
            center[2] > 180 && center[0] < 80 && center[3] == 255,
            "expected blue RGBA pixel at center, got {center:?}"
        );
    }

    /// F1 regression: run the REAL production `run_scrcpy_stream_session` over a real
    /// loopback TCP socket under 3 packet-delivery regimes:
    ///   (a) whole packets
    ///   (b) frame 1 + frame 2 header coalesced, frame 2 payload delayed 67 ms (races frame 1 decode)
    ///   (c) frame 2 header arrives before a keepalive tick and payload arrives after the tick
    /// All three MUST decode all 3 valid H.264 frames with zero framing corruption.
    #[tokio::test]
    async fn f1_segmented_tcp_packets_across_decode_and_keepalive_decode_all_three_frames() {
        let (w, h) = (128usize, 64usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[210, 50, 80]);
        }
        let h264 = encode_test_h264_frame(w, h, &rgb);
        let p1 = make_v4_frame_packet(1_000, true, &h264);
        let p2 = make_v4_frame_packet(2_000, true, &h264);
        let p3 = make_v4_frame_packet(3_000, true, &h264);

        for mode in ["whole", "split_67ms", "split_across_keepalive"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
            let port = listener.local_addr().expect("local_addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);

            let p1c = p1.clone();
            let p2c = p2.clone();
            let p3c = p3.clone();
            let server_task = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let _ = sock.set_nodelay(true);
                let mut init = Vec::new();
                init.push(0x00);
                init.extend_from_slice(b"h264");
                init.extend_from_slice(&make_v4_session_packet(w as u32, h as u32));
                sock.write_all(&init).await.expect("write init");

                match mode {
                    "whole" => {
                        sock.write_all(&p1c).await.expect("p1");
                        sock.write_all(&p2c).await.expect("p2");
                        sock.write_all(&p3c).await.expect("p3");
                    }
                    "split_67ms" => {
                        // Frame 1 + Frame 2's 12-byte header arrive together; payload arrives 67 ms later.
                        let mut first_chunk = p1c.clone();
                        first_chunk.extend_from_slice(&p2c[..12]);
                        sock.write_all(&first_chunk).await.expect("p1+p2hdr");
                        tokio::time::sleep(Duration::from_millis(67)).await;
                        sock.write_all(&p2c[12..]).await.expect("p2body");
                        sock.write_all(&p3c).await.expect("p3");
                    }
                    "split_across_keepalive" => {
                        // Frame 1 arrives, then Frame 2 header arrives before the 120ms keepalive tick,
                        // and Frame 2 payload arrives after the tick (still below 1500ms stall limit).
                        sock.write_all(&p1c).await.expect("p1");
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        sock.write_all(&p2c[..12]).await.expect("p2hdr");
                        tokio::time::sleep(Duration::from_millis(220)).await;
                        sock.write_all(&p2c[12..]).await.expect("p2body");
                        sock.write_all(&p3c).await.expect("p3");
                    }
                    _ => unreachable!(),
                }
                // Hold connection open until client cancels after receiving all 3 frames.
                tokio::time::sleep(Duration::from_secs(5)).await;
            });

            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                keepalive_interval: Duration::from_millis(120),
                mid_packet_stall_timeout: Duration::from_millis(1_500),
                first_frame_timeout: Duration::from_secs(2),
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let cancel_on_3 = cancel.clone();
            let mut decoded = 0u64;
            let stats = run_scrcpy_stream_session(
                &fake_adb,
                &install,
                "device-demo-01",
                &cfg,
                &cancel,
                |img| {
                    assert_eq!(img.dimensions(), (w as u32, h as u32));
                    decoded += 1;
                    if decoded >= 3 {
                        cancel_on_3.cancel();
                    }
                },
                || {},
            )
            .await
            .expect("session ok");

            server_task.abort();
            assert_eq!(
                stats.frames_decoded, 3,
                "mode={mode}: expected all 3 frames decoded, got {} (end_reason={})",
                stats.frames_decoded, stats.end_reason
            );
            assert_eq!(
                stats.end_reason, "cancelled",
                "mode={mode}: connection must stay healthy until client cancels"
            );
            let logged = std::fs::read_to_string(&log_file).expect("adb log");
            assert!(
                logged.contains(&format!("forward --remove tcp:{port}")),
                "mode={mode}: forward --remove must have executed, log={logged:?}"
            );
        }
    }

    /// F2 regression: peer sends dummy byte and then stalls before sending codec_id.
    /// Must respect BOTH startup timeout AND proactive CancellationToken without hanging.
    #[tokio::test]
    async fn f2_post_dummy_handshake_hang_honors_startup_timeout_and_cancellation() {
        for cancel_early in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);

            let (dummy_sent_tx, dummy_sent_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                // Send ONLY dummy byte, then hang forever without sending codec_id.
                sock.write_all(&[0x00]).await.expect("write dummy");
                let _ = dummy_sent_tx.send(());
                tokio::time::sleep(Duration::from_secs(30)).await;
            });

            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                first_frame_timeout: if cancel_early {
                    Duration::from_secs(10)
                } else {
                    Duration::from_millis(600)
                },
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let cancel_trigger = if cancel_early {
                let c = cancel.clone();
                Some(tokio::spawn(async move {
                    dummy_sent_rx
                        .await
                        .expect("server must reach post-dummy stage before cancel");
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    c.cancel();
                }))
            } else {
                Some(tokio::spawn(async move {
                    dummy_sent_rx
                        .await
                        .expect("server must reach post-dummy stage before handshake timeout");
                }))
            };

            let t0 = Instant::now();
            let res = tokio::time::timeout(
                Duration::from_secs(5),
                run_scrcpy_stream_session(
                    &fake_adb,
                    &install,
                    "device-demo-01",
                    &cfg,
                    &cancel,
                    |_| {},
                    || {},
                ),
            )
            .await
            .expect("session must not hang past 5s");
            server_task.abort();
            if let Some(h) = cancel_trigger {
                h.await.expect("post-dummy stage observer must succeed");
            }

            let err = res.expect_err("stalled post-dummy handshake must return Err");
            if cancel_early {
                assert!(
                    err.contains("cancelled"),
                    "expected cancelled error, got {err}"
                );
                assert!(
                    t0.elapsed() < Duration::from_secs(2),
                    "cancel must unwind promptly, took {:?}",
                    t0.elapsed()
                );
            } else {
                assert!(
                    err.contains("handshake_timeout"),
                    "expected handshake_timeout, got {err}"
                );
            }
            let logged = std::fs::read_to_string(&log_file).expect("adb log");
            assert!(
                logged.contains(&format!("forward --remove tcp:{port}")),
                "forward --remove must run on handshake failure/cancel, log={logged:?}"
            );
        }
    }

    /// F3 regression (session layer): paired test proving:
    ///   (a) healthy idle screen at a clean packet boundary emits keepalive ticks
    ///   (b) mid-packet stall (header + 3 payload bytes, then hang) emits ZERO keepalive ticks
    ///       and exits promptly with `mid_packet_stall`.
    #[tokio::test]
    async fn f3_healthy_idle_emits_keepalive_while_mid_packet_stall_terminates_without_refresh() {
        let (w, h) = (128usize, 64usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[40, 180, 90]);
        }
        let h264 = encode_test_h264_frame(w, h, &rgb);
        let p1 = make_v4_frame_packet(1_000, true, &h264);
        let p2 = make_v4_frame_packet(2_000, true, &h264);

        // (a) Healthy idle at packet boundary: receives keepalives and stays connected.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb_idle.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);
            let p1c = p1.clone();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut init = vec![0x00];
                init.extend_from_slice(b"h264");
                init.extend_from_slice(&make_v4_session_packet(w as u32, h as u32));
                init.extend_from_slice(&p1c);
                sock.write_all(&init).await.expect("write p1");
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                keepalive_interval: Duration::from_millis(120),
                mid_packet_stall_timeout: Duration::from_millis(300),
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            let mut keepalives = 0u32;
            let stats = run_scrcpy_stream_session(
                &fake_adb,
                &install,
                "device-demo-01",
                &cfg,
                &cancel,
                |_| {},
                || {
                    keepalives += 1;
                    if keepalives >= 2 {
                        c2.cancel();
                    }
                },
            )
            .await
            .expect("healthy idle session");
            srv.abort();
            assert!(keepalives >= 2, "healthy idle must receive keepalives");
            assert_eq!(stats.end_reason, "cancelled");
        }

        // (b) Mid-packet stall (header + 3 payload bytes then hang): 0 keepalives, exits mid_packet_stall.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb_stall.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);
            let p1c = p1.clone();
            let p2_partial = p2[..15].to_vec(); // 12B header + 3B payload only
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut init = vec![0x00];
                init.extend_from_slice(b"h264");
                init.extend_from_slice(&make_v4_session_packet(w as u32, h as u32));
                init.extend_from_slice(&p1c);
                init.extend_from_slice(&p2_partial);
                sock.write_all(&init).await.expect("write partial p2");
                tokio::time::sleep(Duration::from_secs(10)).await;
            });
            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                keepalive_interval: Duration::from_millis(120),
                mid_packet_stall_timeout: Duration::from_millis(350),
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let mut keepalives = 0u32;
            let stats = tokio::time::timeout(
                Duration::from_secs(3),
                run_scrcpy_stream_session(
                    &fake_adb,
                    &install,
                    "device-demo-01",
                    &cfg,
                    &cancel,
                    |_| {},
                    || {
                        keepalives += 1;
                    },
                ),
            )
            .await
            .expect("stalled session must terminate promptly")
            .expect("stats");
            srv.abort();
            assert_eq!(
                keepalives, 0,
                "mid-packet stall must never emit fake keepalives"
            );
            assert!(
                stats.end_reason.starts_with("mid_packet_stall"),
                "expected mid_packet_stall end_reason, got {}",
                stats.end_reason
            );
        }
    }

    #[tokio::test]
    async fn cleanup_guard_drop_removes_adb_forward_deterministically() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log_file = tmp.path().join("adb_cleanup.log");

        #[cfg(windows)]
        let fake_adb = {
            let p = tmp.path().join("fake_adb.cmd");
            std::fs::write(
                &p,
                format!("@echo off\r\necho %*>>\"{}\"\r\n", log_file.display()),
            )
            .expect("write fake adb cmd");
            p
        };
        #[cfg(not(windows))]
        let fake_adb = {
            use std::os::unix::fs::PermissionsExt as _;
            let p = tmp.path().join("fake_adb.sh");
            std::fs::write(
                &p,
                format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n", log_file.display()),
            )
            .expect("write fake adb sh");
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
                .expect("chmod fake adb");
            p
        };

        let resources = ActiveScrcpyResources::new();
        {
            let _guard = ScrcpyCleanupGuard::new(resources.clone());
            resources.register_port(fake_adb.clone(), "device-demo-01".to_owned(), 54321);
        }

        let logged = std::fs::read_to_string(&log_file).expect("cleanup log written by Drop");
        assert!(
            logged.contains("-s device-demo-01 forward --remove tcp:54321"),
            "expected deterministic forward removal in Drop, got: {logged:?}"
        );
        // Second call is strictly idempotent (no duplicate remove).
        let report = resources.cleanup_sync();
        assert_eq!(report.removed_port, None);
    }

    /// F2-Z regression: `first_frame_timeout = Duration::ZERO` (unlimited startup budget)
    /// MUST NOT be prematurely capped at 2.5s before the dummy byte arrives:
    ///   (a) abstract socket rejecting connections with early EOF for 3.0s and then delivering
    ///       dummy + V4 handshake + real H.264 IDR decodes successfully past 3.0s;
    ///   (b) paired proactive cancellation aborts promptly and completes `forward --remove`.
    #[tokio::test]
    async fn f2z_zero_startup_budget_waits_past_3s_for_delayed_socket_and_honors_cancel() {
        let (w, h) = (128usize, 64usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for _ in 0..(w * h) {
            rgb.extend_from_slice(&[90, 140, 230]);
        }
        let h264 = encode_test_h264_frame(w, h, &rgb);
        let p1 = make_v4_frame_packet(1_000, true, &h264);

        // (a) Delayed readiness past 3.0s succeeds under `first_frame_timeout = 0`.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb_f2z_ok.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);

            let ready_at = tokio::time::Instant::now() + Duration::from_millis(3_000);
            let p1c = p1.clone();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else {
                        break;
                    };
                    if tokio::time::Instant::now() < ready_at {
                        // Simulate abstract socket not yet bound: immediate early EOF.
                        drop(sock);
                        continue;
                    }
                    let mut init = vec![0x00];
                    init.extend_from_slice(b"h264");
                    init.extend_from_slice(&make_v4_session_packet(w as u32, h as u32));
                    init.extend_from_slice(&p1c);
                    let _ = sock.write_all(&init).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    break;
                }
            });

            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                first_frame_timeout: Duration::ZERO,
                keepalive_interval: Duration::ZERO,
                mid_packet_stall_timeout: Duration::ZERO,
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            let started = Instant::now();
            let stats = tokio::time::timeout(
                Duration::from_secs(8),
                run_scrcpy_stream_session(
                    &fake_adb,
                    &install,
                    "device-demo-01",
                    &cfg,
                    &cancel,
                    move |img| {
                        assert_eq!(img.dimensions(), (w as u32, h as u32));
                        c2.cancel();
                    },
                    || {},
                ),
            )
            .await
            .expect("unlimited startup session must decode once ready at 3.0s")
            .expect("session stats");
            srv.abort();

            assert!(
                started.elapsed() >= Duration::from_millis(2_900),
                "must have waited past the old 2.5s cap, elapsed={:?}",
                started.elapsed()
            );
            assert_eq!(stats.frames_decoded, 1);
            assert_eq!(stats.end_reason, "cancelled");
            let logged = std::fs::read_to_string(&log_file).expect("adb log");
            assert!(
                logged.contains(&format!("forward --remove tcp:{port}")),
                "forward --remove must execute, log={logged:?}"
            );
        }

        // (b) Paired proactive cancel during early-EOF wait exits promptly and cleans up.
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb_f2z_cancel.log");
            let (fake_adb, fake_server) =
                write_fake_adb_for_loopback_port(tmp.path(), port, &log_file);

            let (saw_eof_tx, saw_eof_rx) = tokio::sync::oneshot::channel::<()>();
            let srv = tokio::spawn(async move {
                let mut tx = Some(saw_eof_tx);
                loop {
                    let Ok((sock, _)) = listener.accept().await else {
                        break;
                    };
                    drop(sock);
                    if let Some(t) = tx.take() {
                        let _ = t.send(());
                    }
                }
            });

            let install = ScrcpyInstallation {
                server_path: fake_server,
                cli_path: None,
                version: parse_scrcpy_version("4.0").expect("v4"),
            };
            let cfg = PhoneStreamConfig {
                first_frame_timeout: Duration::ZERO,
                ..PhoneStreamConfig::default()
            };
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            let trigger = tokio::spawn(async move {
                saw_eof_rx.await.expect("must reach pre-dummy connect loop");
                tokio::time::sleep(Duration::from_millis(60)).await;
                c2.cancel();
            });

            let t0 = Instant::now();
            let err = tokio::time::timeout(
                Duration::from_secs(4),
                run_scrcpy_stream_session(
                    &fake_adb,
                    &install,
                    "device-demo-01",
                    &cfg,
                    &cancel,
                    |_| {},
                    || {},
                ),
            )
            .await
            .expect("cancel must unwind promptly")
            .expect_err("cancelled startup must return Err");
            srv.abort();
            trigger.await.expect("trigger");

            assert!(err.contains("cancelled"), "expected cancelled, got {err}");
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "cancel took too long: {:?}",
                t0.elapsed()
            );
            let logged = std::fs::read_to_string(&log_file).expect("adb log");
            assert!(
                logged.contains(&format!("forward --remove tcp:{port}")),
                "forward --remove must execute on pre-dummy cancel, log={logged:?}"
            );
        }
    }

    /// F4 allocation-window regression: `adb forward tcp:0` writes and flushes the allocated
    /// port and lingers before exiting. Triggering EITHER `shutdown/cancel` OR direct
    /// synchronous `cleanup_sync()` (Drop) the instant the port is emitted MUST wait for the
    /// in-flight allocation to hand off the port and complete `adb forward --remove tcp:<port>`
    /// before teardown returns.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn f4_inflight_forward_alloc_drop_and_cancel_still_completes_remove() {
        for mode in ["cancel_async", "direct_drop_sync"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let log_file = tmp.path().join("adb_alloc_window.log");
            let emitted_flag = tmp.path().join("port_emitted");
            let removed_flag = tmp.path().join("port_removed");
            let port: u16 = if mode == "cancel_async" { 62791 } else { 64577 };

            #[cfg(windows)]
            let fake_adb = {
                let p = tmp.path().join("fake_adb_slow_exit.cmd");
                let content = format!(
                    "@echo off\r\n\
                     echo %*>>\"{log}\"\r\n\
                     set \"ALL=%*\"\r\n\
                     echo %ALL% | findstr /C:\"forward tcp:0\" >nul && (\r\n\
                       echo {port}\r\n\
                       echo emitted>\"{emitted}\"\r\n\
                       ping -n 2 127.0.0.1 >nul\r\n\
                       exit /b 0\r\n\
                     )\r\n\
                     echo %ALL% | findstr /C:\"forward --remove\" >nul && (\r\n\
                       echo removed>\"{removed}\"\r\n\
                       exit /b 0\r\n\
                     )\r\n\
                     exit /b 0\r\n",
                    log = log_file.display(),
                    emitted = emitted_flag.display(),
                    removed = removed_flag.display(),
                    port = port,
                );
                std::fs::write(&p, content).expect("write slow fake adb cmd");
                p
            };
            #[cfg(not(windows))]
            let fake_adb = {
                use std::os::unix::fs::PermissionsExt as _;
                let p = tmp.path().join("fake_adb_slow_exit.sh");
                let content = format!(
                    "#!/bin/sh\n\
                     echo \"$@\" >> \"{log}\"\n\
                     case \"$*\" in\n\
                       *\"forward tcp:0\"*)\n\
                         echo \"{port}\"\n\
                         echo emitted > \"{emitted}\"\n\
                         sleep 0.2\n\
                         exit 0\n\
                         ;;\n\
                       *\"forward --remove\"*)\n\
                         echo removed > \"{removed}\"\n\
                         exit 0\n\
                         ;;\n\
                     esac\n\
                     exit 0\n",
                    log = log_file.display(),
                    emitted = emitted_flag.display(),
                    removed = removed_flag.display(),
                    port = port,
                );
                std::fs::write(&p, content).expect("write slow fake adb sh");
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod");
                p
            };

            let resources = ActiveScrcpyResources::new();
            let cancel = CancellationToken::new();
            let alloc_task = {
                let res_c = resources.clone();
                let adb_c = fake_adb.clone();
                let cancel_c = cancel.clone();
                tokio::spawn(async move {
                    res_c
                        .allocate_and_register_port(&adb_c, "device-demo-01", "deadbeef", &cancel_c)
                        .await
                })
            };

            // Wait until the subprocess has emitted & flushed the port, while it is still
            // lingering in its pre-exit window.
            tokio::time::timeout(Duration::from_secs(3), async {
                while !emitted_flag.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("fake adb must emit port");

            cancel.cancel();
            let report = if mode == "cancel_async" {
                resources.cleanup_async().await
            } else {
                // Simulate abrupt `AndroidPhoneSource::drop` calling `cleanup_sync()`
                // directly without waiting on the async task.
                let res_sync = resources.clone();
                tokio::task::spawn_blocking(move || res_sync.cleanup_sync())
                    .await
                    .expect("sync cleanup")
            };

            // Zero sleep: removal MUST already be complete on disk when cleanup returns!
            assert!(
                removed_flag.exists(),
                "mode={mode}: forward --remove must finish before cleanup returns"
            );
            assert_eq!(report.removed_port, Some(port), "mode={mode}");
            assert!(report.remove_succeeded, "mode={mode}");

            let _ = alloc_task.await;
            let logged = std::fs::read_to_string(&log_file).expect("adb log");
            assert!(
                logged.contains(&format!("-s device-demo-01 forward --remove tcp:{port}")),
                "mode={mode}: expected forward --remove in log={logged:?}"
            );
        }
    }

    /// 3-second read-only live probe against an attached physical Android phone
    /// (`power_on=false`, zero popups, zero audio, zero screen touch).
    #[tokio::test]
    #[ignore = "live android phone hardware probe"]
    async fn live_phone_scrcpy_3s_readonly_probe() {
        let cancel = CancellationToken::new();
        let adapter =
            cua_targets::AndroidPhoneAdapter::discover().expect("adb must be installed on host");
        let adb_path = adapter.adb_path().expect("system adb path").to_path_buf();
        let install = discover_scrcpy_installation(Some(&adb_path), &cancel)
            .await
            .expect("scrcpy-server must be discoverable on host");
        let devices = adapter
            .discover_devices(cancel.clone())
            .await
            .expect("adb devices -l");
        let serial = std::env::var("KIKI_PROBE_SERIAL").ok().unwrap_or_else(|| {
            devices
                .iter()
                .find(|d| d.is_adb_online())
                .expect("at least one online Android phone attached")
                .serial
                .clone()
        });
        let display_size = adapter.query_display_size(&serial, cancel.clone()).await.ok();

        let probe_cancel = CancellationToken::new();
        let stop_token = probe_cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            stop_token.cancel();
        });

        let cfg = PhoneStreamConfig {
            first_frame_timeout: Duration::from_secs(3),
            ..PhoneStreamConfig::from_env()
        };
        let mut frame_timestamps: Vec<Instant> = Vec::new();
        let mut last_dims: Option<(u32, u32)> = None;
        let stats = run_scrcpy_stream_session(
            &adb_path,
            &install,
            &serial,
            &cfg,
            &probe_cancel,
            |img| {
                last_dims = Some(img.dimensions());
                frame_timestamps.push(Instant::now());
            },
            || {},
        )
        .await
        .expect("run_scrcpy_stream_session");

        let fps = if frame_timestamps.len() >= 2 {
            let span = frame_timestamps
                .last()
                .unwrap()
                .saturating_duration_since(*frame_timestamps.first().unwrap())
                .as_secs_f64();
            if span > 0.0 {
                (frame_timestamps.len() - 1) as f64 / span
            } else {
                0.0
            }
        } else {
            0.0
        };
        println!(
            "LIVE_PHONE_PROBE serial={serial} scrcpy_ver={} server={} display_size={display_size:?} \
             decoded_frames={} first_frame_ms={:?} steady_fps={fps:.2} frame_dims={last_dims:?} \
             elapsed_ms={} end_reason={}",
            install.version.raw,
            install.server_path.display(),
            stats.frames_decoded,
            stats.first_frame_latency.map(|d| d.as_millis()),
            stats.elapsed.as_millis(),
            stats.end_reason
        );

        let mut fwd_cmd = Command::new(&adb_path);
        fwd_cmd.args(["forward", "--list"]);
        configure_hidden_command(&mut fwd_cmd);
        let fwd_out = fwd_cmd.output().await.expect("adb forward --list");
        assert!(
            fwd_out.status.success(),
            "adb forward --list failed: exit={:?}",
            fwd_out.status.code()
        );
        let fwd_list = String::from_utf8_lossy(&fwd_out.stdout);
        assert!(
            !fwd_list.contains(&format!("{serial} ")),
            "leftover adb forward rule for {serial}: {fwd_list}"
        );
    }
}
