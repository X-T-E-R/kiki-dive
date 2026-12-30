//! Resumable HTTP transfer, SHA-256 verification, and safe archive extraction.
//!
//! Ported from Handy's `managers/model/download.rs` resumable transport
//! (snapshot `da0efb5`, MIT) and the `enclosed_name` path-safety approach from
//! this crate's plugin installer, without its 32 MiB cap.
//! Marvis' `sherpa_models/download.rs` contributed the cancellation/commit gate
//! pattern: final publication happens under a short mutex in `manager.rs`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiki_dive_contract::voice_hub::{ArchiveKind, VerificationLevel, VoiceError};
use futures::StreamExt;
use hf_hub::api::tokio::{ApiBuilder, ApiError, CancellationToken, Progress};
use hf_hub::{Cache, Repo, RepoType};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

/// Configurable transport timeouts. Any field set to `0` completely disables
/// that bound (no timeout future, no connect timeout, no stall watchdog).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadTimeouts {
    /// Bound on response headers / metadata requests (HEAD, HF resolve API). `0` disables.
    pub metadata_secs: u64,
    /// Bound on TCP/TLS connection setup. `0` disables.
    pub connect_secs: u64,
    /// Max idle time without bytes/progress before a transfer is treated as
    /// stalled (partial bytes are kept for resume). `0` disables.
    pub stall_secs: u64,
}

impl Default for DownloadTimeouts {
    fn default() -> Self {
        Self {
            metadata_secs: 60,
            connect_secs: 30,
            stall_secs: 120,
        }
    }
}

impl DownloadTimeouts {
    pub fn metadata(&self) -> Option<Duration> {
        (self.metadata_secs > 0).then(|| Duration::from_secs(self.metadata_secs))
    }
    pub fn connect(&self) -> Option<Duration> {
        (self.connect_secs > 0).then(|| Duration::from_secs(self.connect_secs))
    }
    pub fn stall(&self) -> Option<Duration> {
        (self.stall_secs > 0).then(|| Duration::from_secs(self.stall_secs))
    }
}

/// Tunables for the Hugging Face donor transport (`hf-hub`). The defaults keep
/// the donor's 4→1 stream retry schedule; all fields are overridable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HfTransferConfig {
    /// Optional hf-hub chunk size override; `None` keeps hf-hub's default.
    pub chunk_size: Option<usize>,
    /// Concurrent stream counts per attempt. Empty uses `[4, 1, 1, 1]`.
    pub attempt_streams: Vec<usize>,
    /// Base retry backoff in ms (`base * 2^attempt`); `0` skips retry sleeps.
    pub backoff_base_ms: u64,
}

impl Default for HfTransferConfig {
    fn default() -> Self {
        Self {
            chunk_size: None,
            attempt_streams: HF_ATTEMPT_STREAMS.to_vec(),
            backoff_base_ms: 1000,
        }
    }
}

const HF_ATTEMPT_STREAMS: [usize; 4] = [4, 1, 1, 1];
const HF_WATCHDOG_TICK: Duration = Duration::from_millis(200);
const HF_CANCEL_UNWIND_GRACE: Duration = Duration::from_secs(5);

// ───────────────────────── Stop / cancel signal ─────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    None,
    Cancel,
    Pause,
}

/// Cooperative stop flag shared between the manager (cancel / pause) and a
/// running transfer/commit task. First request wins; later ones are ignored.
#[derive(Clone)]
pub struct StopFlag {
    tx: Arc<watch::Sender<StopReason>>,
}

impl Default for StopFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl StopFlag {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(StopReason::None);
        Self { tx: Arc::new(tx) }
    }

    pub fn reason(&self) -> StopReason {
        *self.tx.borrow()
    }

    pub fn request_cancel(&self) {
        self.request(StopReason::Cancel);
    }

    pub fn request_pause(&self) {
        self.request(StopReason::Pause);
    }

    pub fn request(&self, reason: StopReason) {
        if reason == StopReason::None {
            return;
        }
        // Publish the first stop request. `send_replace` (unlike `send`) works
        // even when no task is currently subscribed to the flag.
        let should_set = *self.tx.borrow() == StopReason::None;
        if should_set {
            self.tx.send_replace(reason);
        }
    }

    pub fn reset(&self) {
        self.tx.send_replace(StopReason::None);
    }

    pub fn subscribe(&self) -> watch::Receiver<StopReason> {
        self.tx.subscribe()
    }
}

// ───────────────────────── Transfer events ─────────────────────────

#[derive(Clone, Debug)]
pub enum TransferEvent {
    Started { received: u64, total: Option<u64> },
    Progress { received: u64, total: Option<u64>, bytes_per_second: f64 },
    /// The previous prefix was discarded and the transfer restarted at byte 0.
    ResetPrefix { reason: String, received: u64 },
    Verifying,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferOutcome {
    Completed {
        bytes: u64,
        sha256: String,
        verification: VerificationLevel,
    },
    Stopped {
        reason: StopReason,
        received: u64,
    },
}

pub struct ResumableDownload<'a> {
    /// Ordered candidate URLs (primary first, mirrors after).
    pub urls: &'a [String],
    pub headers: &'a [(String, String)],
    pub proxy: Option<&'a str>,
    pub partial_path: &'a Path,
    pub expected_size: Option<u64>,
    pub expected_sha256: Option<&'a str>,
    pub stop: StopFlag,
    pub timeouts: DownloadTimeouts,
}

/// Hugging Face transfer request handled by the locked `hf-hub` donor crate.
pub struct HfTransferRequest<'a> {
    pub repo: &'a str,
    pub revision: &'a str,
    pub filename: &'a str,
    pub cache_dir: &'a Path,
    pub partial_path: &'a Path,
    pub endpoint: &'a str,
    pub token: Option<&'a str>,
    pub expected_size: Option<u64>,
    pub expected_sha256: Option<&'a str>,
    pub config: &'a HfTransferConfig,
    pub timeouts: DownloadTimeouts,
    pub stop: StopFlag,
    /// Optional sink receiving the exact `.sync.part` tempfile owned by this
    /// `(repo, revision, filename)` transfer whenever an attempt stops or fails
    /// before the cached blob is finalized. Sibling files in the same repo are
    /// never reported here.
    pub partial_recorder: Option<&'a Mutex<Vec<PathBuf>>>,
}

// ───────────────────────── errors ─────────────────────────

fn err(code: &str, stage: &str, msg: impl Into<String>, retryable: bool) -> VoiceError {
    VoiceError::new(code, stage, msg, retryable)
}

/// Strip query/fragment/user-info before putting a URL into an error message.
pub fn sanitize_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or("").to_owned(),
    }
}

// ───────────────────────── SHA-256 helpers ─────────────────────────

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub async fn sha256_file_blocking(path: PathBuf) -> Result<String, VoiceError> {
    tokio::task::spawn_blocking(move || sha256_file(&path))
        .await
        .map_err(|e| err("io_error", "verify", format!("hash task failed: {e}"), true))?
        .map_err(|e| err("io_error", "verify", format!("read failed while hashing: {e}"), true))
}

// ───────────────────────── partial meta (resume identity) ─────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PartialMeta {
    url: String,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    expected_sha256: Option<String>,
}

pub fn partial_meta_path(partial: &Path) -> PathBuf {
    let mut os = partial.as_os_str().to_owned();
    os.push(".meta.json");
    PathBuf::from(os)
}

fn read_partial_meta(partial: &Path) -> Option<PartialMeta> {
    let raw = fs::read_to_string(partial_meta_path(partial)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_partial_meta(partial: &Path, meta: &PartialMeta) {
    let path = partial_meta_path(partial);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(meta) {
        let _ = fs::write(path, bytes);
    }
}

pub fn remove_partial_artifacts(partial: &Path) {
    let _ = fs::remove_file(partial);
    let _ = fs::remove_file(partial_meta_path(partial));
}

fn strong_etag(resp: &reqwest::Response) -> Option<String> {
    let raw = resp.headers().get(reqwest::header::ETAG)?.to_str().ok()?.trim();
    if raw.is_empty() || raw.starts_with("W/") || raw.starts_with("w/") {
        None
    } else {
        Some(raw.to_owned())
    }
}

/// Start offset of `Content-Range: bytes <start>-<end>/<total>`.
fn content_range_parts(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let start = range.split('-').next()?.trim().parse::<u64>().ok()?;
    let total = if total.trim() == "*" {
        None
    } else {
        total.trim().parse::<u64>().ok()
    };
    Some((start, total))
}

struct RateMeter {
    origin: Instant,
    start_bytes: u64,
}

impl RateMeter {
    fn new(start_bytes: u64) -> Self {
        Self {
            origin: Instant::now(),
            start_bytes,
        }
    }
    fn rate(&self, bytes: u64) -> f64 {
        let span = self.origin.elapsed().as_secs_f64();
        if span < 0.25 || bytes <= self.start_bytes {
            0.0
        } else {
            (bytes - self.start_bytes) as f64 / span
        }
    }
}

/// Download `urls` into `partial_path` with HTTP Range resume and full SHA-256
/// verification. On success the verified bytes remain in `partial_path`.
pub async fn download_resumable<F>(
    req: ResumableDownload<'_>,
    on_event: F,
) -> Result<TransferOutcome, VoiceError>
where
    F: Fn(TransferEvent) + Send + Sync,
{
    if req.urls.is_empty() {
        return Err(err("invalid_source", "download", "no download URL available", false));
    }
    if let Some(parent) = req.partial_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            err("io_error", "download", format!("create staging dir failed: {e}"), true)
        })?;
    }
    let mut last_error: Option<VoiceError> = None;
    for url in req.urls {
        match download_one_url(
            url,
            req.headers,
            req.proxy,
            req.partial_path,
            req.expected_size,
            req.expected_sha256,
            &req.stop,
            req.timeouts,
            &on_event,
        )
        .await
        {
            Ok(outcome) => return Ok(outcome),
            Err(e) => {
                if req.stop.reason() != StopReason::None {
                    let received = fs::metadata(req.partial_path).map(|m| m.len()).unwrap_or(0);
                    return Ok(TransferOutcome::Stopped {
                        reason: req.stop.reason(),
                        received,
                    });
                }
                last_error = Some(e);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| err("download_failed", "download", "all sources failed", true)))
}

#[allow(clippy::too_many_arguments)]
async fn download_one_url<F>(
    url: &str,
    headers: &[(String, String)],
    proxy: Option<&str>,
    partial_path: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    stop: &StopFlag,
    timeouts: DownloadTimeouts,
    on_event: &F,
) -> Result<TransferOutcome, VoiceError>
where
    F: Fn(TransferEvent) + Send + Sync,
{
    let mut client_builder = reqwest::Client::builder();
    if let Some(limit) = timeouts.connect() {
        client_builder = client_builder.connect_timeout(limit);
    }
    if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
        let proxy = reqwest::Proxy::all(p)
            .map_err(|e| err("invalid_proxy", "download", format!("invalid proxy: {e}"), false))?;
        client_builder = client_builder.proxy(proxy);
    }
    let client = client_builder
        .build()
        .map_err(|e| err("network_error", "download", format!("HTTP client init failed: {e}"), true))?;

    let mut fresh_restarts = 0u32;
    loop {
        if let Some(reason) = stop_reason_of(stop) {
            let received = fs::metadata(partial_path).map(|m| m.len()).unwrap_or(0);
            return Ok(TransferOutcome::Stopped { reason, received });
        }
        let mut resume_from = fs::metadata(partial_path).map(|m| m.len()).unwrap_or(0);
        let mut meta = read_partial_meta(partial_path);

        // Full-size partial already on disk: verify rather than asking for EOF.
        if let Some(expected) = expected_size {
            if resume_from > expected {
                remove_partial_artifacts(partial_path);
                resume_from = 0;
                meta = None;
            } else if resume_from == expected && expected > 0 {
                if let Some(sha) = expected_sha256 {
                    let p = partial_path.to_path_buf();
                    let actual = sha256_file_blocking(p).await?;
                    if actual == sha {
                        on_event(TransferEvent::Verifying);
                        // Keep the verified bytes in place; only the meta sidecar is obsolete.
                        let _ = fs::remove_file(partial_meta_path(partial_path));
                        return Ok(TransferOutcome::Completed {
                            bytes: expected,
                            sha256: actual,
                            verification: VerificationLevel::UpstreamDigest,
                        });
                    }
                    remove_partial_artifacts(partial_path);
                    resume_from = 0;
                    meta = None;
                }
            }
        }

        // Resume identity: a pinned SHA anchors the bytes; otherwise require a
        // matching URL + strong ETag recorded on the earlier response.
        let mut use_range = resume_from > 0;
        let mut if_range: Option<String> = None;
        if use_range {
            if expected_sha256.is_some() {
                if let Some(m) = &meta {
                    if m.url == url && m.expected_sha256.as_deref() == expected_sha256 {
                        if let Some(etag) = m.etag.as_deref().filter(|e| !e.is_empty()) {
                            if_range = Some(etag.to_owned());
                        }
                    }
                }
            } else {
                match &meta {
                    Some(m)
                        if m.url == url
                            && m.expected_sha256.is_none()
                            && m.etag.as_deref().is_some_and(|e| !e.is_empty()) =>
                    {
                        if_range = m.etag.clone();
                    }
                    _ => {
                        remove_partial_artifacts(partial_path);
                        resume_from = 0;
                        use_range = false;
                    }
                }
            }
        }

        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if use_range {
            request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
            if let Some(etag) = &if_range {
                request = request.header(reqwest::header::IF_RANGE, etag.as_str());
            }
        }

        let mut stop_rx = stop.subscribe();
        let response = {
            let sent = tokio::select! {
                biased;
                _ = wait_stop(&mut stop_rx) => {
                    let received = fs::metadata(partial_path).map(|m| m.len()).unwrap_or(0);
                    return Ok(TransferOutcome::Stopped { reason: stop_reason_of(stop).unwrap_or(StopReason::Cancel), received });
                }
                r = async {
                    match timeouts.metadata() {
                        Some(limit) => match tokio::time::timeout(limit, request.send()).await {
                            Ok(sent) => Ok(sent),
                            Err(_) => Err(()),
                        },
                        None => Ok(request.send().await),
                    }
                } => r,
            };
            match sent {
                Err(()) => return Err(err("network_error", "download", format!("no response within {}s from {}", timeouts.metadata_secs, sanitize_url(url)), true)),
                Ok(Err(e)) => return Err(err("network_error", "download", format!("request failed for {}: {}", sanitize_url(url), e.without_url()), true)),
                Ok(Ok(resp)) => resp,
            }
        };

        let status = response.status();
        if use_range && status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
            // 416: the server's object ends at or before our prefix. Only a full
            // trusted hash match can finish the partial; otherwise clear & refetch.
            let verified = if let Some(expected) = expected_sha256 {
                if expected_size.is_none_or(|sz| sz == resume_from) {
                    let actual = sha256_file_blocking(partial_path.to_path_buf()).await?;
                    (actual == expected).then_some(actual)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(actual) = verified {
                on_event(TransferEvent::Verifying);
                let bytes = fs::metadata(partial_path).map(|m| m.len()).unwrap_or(resume_from);
                let _ = fs::remove_file(partial_meta_path(partial_path));
                return Ok(TransferOutcome::Completed {
                    bytes,
                    sha256: actual,
                    verification: VerificationLevel::UpstreamDigest,
                });
            }
            remove_partial_artifacts(partial_path);
            fresh_restarts += 1;
            if fresh_restarts > 1 {
                return Err(err("http_error", "download", format!("server rejected range request with HTTP 416 for {}", sanitize_url(url)), true));
            }
            continue;
        }

        if use_range && status == reqwest::StatusCode::OK {
            // Server ignored Range: restart from byte 0 instead of appending.
            remove_partial_artifacts(partial_path);
            resume_from = 0;
            on_event(TransferEvent::ResetPrefix {
                reason: "server_ignored_range".to_owned(),
                received: 0,
            });
        }
        if !(status.is_success() || status == reqwest::StatusCode::PARTIAL_CONTENT) {
            let retryable = status.is_server_error()
                || status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
            return Err(err(
                "http_error",
                "download",
                format!("server returned HTTP {} for {}", status.as_u16(), sanitize_url(url)),
                retryable,
            ));
        }

        if resume_from > 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
            let parsed = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(content_range_parts);
            match parsed {
                Some((start, _total)) if start == resume_from => {}
                other => {
                    remove_partial_artifacts(partial_path);
                    return Err(err(
                        "range_mismatch",
                        "download",
                        format!(
                            "server returned Content-Range starting at {:?}, expected {}",
                            other.map(|o| o.0),
                            resume_from
                        ),
                        true,
                    ));
                }
            }
        }
        if resume_from == 0 && status == reqwest::StatusCode::PARTIAL_CONTENT {
            // A 206 without a Range request is malformed unless it starts at 0.
            let start = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(content_range_parts)
                .map(|p| p.0);
            if start != Some(0) {
                return Err(err("range_mismatch", "download", "unexpected 206 without range request", true));
            }
        }

        if let (Some(expected), Some(len)) = (expected_size, response.content_length()) {
            if resume_from + len != expected {
                remove_partial_artifacts(partial_path);
                return Err(err(
                    "size_mismatch",
                    "verify",
                    format!("server advertises {} bytes, expected {}", resume_from + len, expected),
                    true,
                ));
            }
        }

        let etag = strong_etag(&response);
        if let Some(etag) = etag.clone() {
            write_partial_meta(
                partial_path,
                &PartialMeta {
                    url: url.to_owned(),
                    etag: Some(etag),
                    expected_sha256: expected_sha256.map(str::to_owned),
                },
            );
        } else {
            let _ = fs::remove_file(partial_meta_path(partial_path));
        }

        let known_total = expected_size.or_else(|| response.content_length().map(|l| resume_from + l));
        let mut downloaded = resume_from;
        let mut file = if resume_from > 0 {
            OpenOptions::new()
                .append(true)
                .open(partial_path)
                .map_err(|e| err("io_error", "download", format!("open partial failed: {e}"), true))?
        } else {
            File::create(partial_path)
                .map_err(|e| err("io_error", "download", format!("create partial failed: {e}"), true))?
        };
        let rate = RateMeter::new(downloaded);
        on_event(TransferEvent::Started {
            received: downloaded,
            total: known_total,
        });

        let mut stream = response.bytes_stream();
        let stall_limit = timeouts.stall();
        let mut stall_deadline = stall_limit.map(|limit| tokio::time::Instant::now() + limit);
        loop {
            let next = {
                let read = tokio::select! {
                    biased;
                    _ = wait_stop(&mut stop_rx) => {
                        let _ = file.flush();
                        drop(file);
                        let reason = stop_reason_of(stop).unwrap_or(StopReason::Cancel);
                        return Ok(TransferOutcome::Stopped { reason, received: downloaded });
                    }
                    r = async {
                        match stall_deadline {
                            Some(deadline) => match tokio::time::timeout_at(deadline, stream.next()).await {
                                Ok(item) => Ok(item),
                                Err(_) => Err(()),
                            },
                            None => Ok(stream.next().await),
                        }
                    } => r,
                };
                match read {
                    Err(()) => {
                        let _ = file.flush();
                        return Err(err("network_error", "download", format!("transfer stalled: no data for {}s", timeouts.stall_secs), true));
                    }
                    Ok(None) => break,
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(e))) => {
                        let _ = file.flush();
                        return Err(err("network_error", "download", format!("body read failed for {}: {}", sanitize_url(url), e.without_url()), true));
                    }
                }
            };
            if let Some(limit) = stall_limit {
                stall_deadline = Some(tokio::time::Instant::now() + limit);
            }
            if let Some(cap) = known_total {
                if downloaded + next.len() as u64 > cap {
                    drop(file);
                    remove_partial_artifacts(partial_path);
                    return Err(err(
                        "size_mismatch",
                        "verify",
                        format!("server sent more than the expected {} bytes", cap),
                        true,
                    ));
                }
            }
            file.write_all(&next)
                .map_err(|e| err("io_error", "download", format!("write partial failed: {e}"), true))?;
            downloaded += next.len() as u64;
            on_event(TransferEvent::Progress {
                received: downloaded,
                total: known_total,
                bytes_per_second: rate.rate(downloaded),
            });
        }
        file.flush()
            .map_err(|e| err("io_error", "download", format!("flush partial failed: {e}"), true))?;
        drop(file);
        on_event(TransferEvent::Progress {
            received: downloaded,
            total: known_total,
            bytes_per_second: rate.rate(downloaded),
        });

        if let Some(expected) = known_total {
            let actual = fs::metadata(partial_path).map(|m| m.len()).unwrap_or(0);
            if actual != expected {
                remove_partial_artifacts(partial_path);
                return Err(err(
                    "size_mismatch",
                    "verify",
                    format!("download incomplete: expected {} bytes, got {}", expected, actual),
                    true,
                ));
            }
        }

        on_event(TransferEvent::Verifying);
        let actual = sha256_file_blocking(partial_path.to_path_buf()).await?;
        if let Some(expected) = expected_sha256 {
            if !actual.eq_ignore_ascii_case(expected) {
                remove_partial_artifacts(partial_path);
                return Err(VoiceError::new(
                    "checksum_mismatch",
                    "verify",
                    format!("SHA-256 mismatch for {}: expected {}, got {}", sanitize_url(url), expected, actual),
                    true,
                )
                .with_field("sha256"));
            }
            let _ = fs::remove_file(partial_meta_path(partial_path));
            return Ok(TransferOutcome::Completed {
                bytes: downloaded,
                sha256: actual,
                verification: VerificationLevel::UpstreamDigest,
            });
        }
        let _ = fs::remove_file(partial_meta_path(partial_path));
        return Ok(TransferOutcome::Completed {
            bytes: downloaded,
            sha256: actual,
            verification: VerificationLevel::LocalFingerprint,
        });
    }
}

fn stop_reason_of(stop: &StopFlag) -> Option<StopReason> {
    match stop.reason() {
        StopReason::None => None,
        other => Some(other),
    }
}

async fn wait_stop(rx: &mut watch::Receiver<StopReason>) {
    loop {
        if *rx.borrow() != StopReason::None {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

// ───────────────────────── Hugging Face donor transport (hf-hub) ─────────────────────────

struct HfProgressState {
    total: u64,
    downloaded: u64,
    started: bool,
    rate: Option<RateMeter>,
    last_activity: Instant,
    last_tick: Instant,
}

/// Bridges `hf-hub`'s async [`Progress`] callbacks into the shared
/// [`TransferEvent`] stream used by the download job and UI.
#[derive(Clone)]
struct HfProgressAdapter {
    on_event: Arc<dyn Fn(TransferEvent) + Send + Sync>,
    state: Arc<Mutex<HfProgressState>>,
}

impl HfProgressAdapter {
    fn new(on_event: Arc<dyn Fn(TransferEvent) + Send + Sync>) -> Self {
        let now = Instant::now();
        Self {
            on_event,
            state: Arc::new(Mutex::new(HfProgressState {
                total: 0,
                downloaded: 0,
                started: false,
                rate: None,
                last_activity: now,
                last_tick: now,
            })),
        }
    }

    fn emit(&self, event: TransferEvent) {
        self.on_event.as_ref()(event);
    }

    fn last_activity(&self) -> Instant {
        self.state.lock().unwrap().last_activity
    }

    fn downloaded(&self) -> u64 {
        self.state.lock().unwrap().downloaded
    }

    /// Called by the stall watchdog: re-emit progress during a lull so the
    /// rate decays instead of freezing, without marking the transfer alive.
    fn tick(&self) {
        let event = {
            let mut st = self.state.lock().unwrap();
            if !st.started {
                return;
            }
            let now = Instant::now();
            if now.duration_since(st.last_tick) < Duration::from_millis(250) {
                return;
            }
            st.last_tick = now;
            let bps = st.rate.as_ref().map(|r| r.rate(st.downloaded)).unwrap_or(0.0);
            TransferEvent::Progress {
                received: st.downloaded,
                total: Some(st.total),
                bytes_per_second: bps,
            }
        };
        self.emit(event);
    }

    fn report_cached(&self, bytes: u64) {
        {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            st.total = bytes;
            st.downloaded = bytes;
            st.started = true;
            st.rate = Some(RateMeter::new(bytes));
            st.last_activity = now;
            st.last_tick = now;
        }
        self.emit(TransferEvent::Started {
            received: bytes,
            total: Some(bytes),
        });
        self.emit(TransferEvent::Progress {
            received: bytes,
            total: Some(bytes),
            bytes_per_second: 0.0,
        });
    }
}

impl Progress for HfProgressAdapter {
    async fn init(&mut self, size: usize, _filename: &str) {
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        st.total = size as u64;
        st.downloaded = 0;
        st.started = false;
        st.rate = None;
        st.last_activity = now;
        st.last_tick = now;
    }

    async fn update(&mut self, size: usize) {
        let event = {
            let mut st = self.state.lock().unwrap();
            let now = Instant::now();
            st.last_activity = now;
            if !st.started {
                // `hf-hub` reports the resume offset already committed in
                // `.sync.part` as its first update after `init`; later updates
                // are byte deltas.
                st.started = true;
                st.downloaded = size as u64;
                st.rate = Some(RateMeter::new(size as u64));
                st.last_tick = now;
                TransferEvent::Started {
                    received: st.downloaded,
                    total: Some(st.total),
                }
            } else {
                st.downloaded = st.downloaded.saturating_add(size as u64);
                let bps = st.rate.as_ref().map(|r| r.rate(st.downloaded)).unwrap_or(0.0);
                TransferEvent::Progress {
                    received: st.downloaded,
                    total: Some(st.total),
                    bytes_per_second: bps,
                }
            }
        };
        self.emit(event);
    }

    async fn finish(&mut self) {
        let event = {
            let mut st = self.state.lock().unwrap();
            if !st.started {
                return;
            }
            st.downloaded = st.total.max(st.downloaded);
            TransferEvent::Progress {
                received: st.downloaded,
                total: Some(st.total),
                bytes_per_second: 0.0,
            }
        };
        self.emit(event);
    }
}

fn map_hf_error(error: ApiError, repo: &str, revision: &str, filename: &str) -> VoiceError {
    let target = format!("{repo}@{revision}/{filename}");
    match error {
        ApiError::RequestError(req_err) => {
            if let Some(status) = req_err.status() {
                let retryable = status.is_server_error()
                    || status == reqwest::StatusCode::REQUEST_TIMEOUT
                    || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
                err(
                    "http_error",
                    "download",
                    format!("Hugging Face endpoint returned HTTP {} for {}", status.as_u16(), target),
                    retryable,
                )
            } else {
                err(
                    "network_error",
                    "download",
                    format!("request failed for {}: {}", target, req_err.without_url()),
                    true,
                )
            }
        }
        ApiError::SizeMismatch { expected, received } => err(
            "size_mismatch",
            "verify",
            format!("expected {} bytes, received {}", expected, received),
            true,
        ),
        ApiError::MissingHeader(name) => err(
            "invalid_response",
            "download",
            format!("Hugging Face endpoint response missing header {} for {}", name.as_str(), target),
            false,
        ),
        ApiError::InvalidHeader(name) => err(
            "invalid_response",
            "download",
            format!("Hugging Face endpoint response has invalid header {} for {}", name.as_str(), target),
            false,
        ),
        ApiError::TooManyRetries(inner) => map_hf_error(*inner, repo, revision, filename),
        other => err(
            "network_error",
            "download",
            format!("Hugging Face transfer failed for {}: {}", target, other),
            true,
        ),
    }
}

/// Exact `hf-hub` resumable tempfile path for one `(repo, revision, filename)`.
/// `hf-hub` writes `blobs/<etag>.sync.part` next to the final blob
/// (`CacheRepo::blob_path(etag)` with the extension replaced by `sync.part`).
fn hf_sync_part_path(cache: &Cache, repo: &str, revision: &str, etag: &str) -> PathBuf {
    let cache_repo = cache.repo(Repo::with_revision(
        repo.to_owned(),
        RepoType::Model,
        revision.to_owned(),
    ));
    let mut blob_path = cache_repo.blob_path(etag);
    blob_path.set_extension("sync.part");
    blob_path
}

fn record_hf_partial(sink: Option<&Mutex<Vec<PathBuf>>>, path: Option<&Path>) {
    let (Some(sink), Some(path)) = (sink, path) else {
        return;
    };
    if !path.is_file() {
        return;
    }
    let mut list = sink.lock().unwrap();
    if !list.iter().any(|recorded| recorded == path) {
        list.push(path.to_path_buf());
    }
}

fn forget_hf_partial(sink: Option<&Mutex<Vec<PathBuf>>>, path: Option<&Path>) {
    if let (Some(sink), Some(path)) = (sink, path) {
        sink.lock().unwrap().retain(|recorded| recorded != path);
    }
}

/// Copy a completed cache file into the staging partial path, verify its size
/// and SHA-256, and report the same [`TransferOutcome`] as HTTP transfers.
async fn stage_hf_file(
    cache_path: &Path,
    partial_path: &Path,
    expected_size: Option<u64>,
    expected_sha256: Option<&str>,
    announce_verifying: bool,
    on_event: &Arc<dyn Fn(TransferEvent) + Send + Sync>,
) -> Result<TransferOutcome, VoiceError> {
    let src = cache_path.to_path_buf();
    let dst = partial_path.to_path_buf();
    let copied = tokio::task::spawn_blocking(move || -> io::Result<u64> {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        if dst.exists() {
            let _ = fs::remove_file(&dst);
        }
        let bytes = fs::copy(&src, &dst)?;
        let file = OpenOptions::new().write(true).open(&dst)?;
        let _ = file.sync_all();
        Ok(bytes)
    })
    .await
    .map_err(|e| err("io_error", "download", format!("staging task failed: {e}"), true))?
    .map_err(|e| err("io_error", "download", format!("copy cached Hugging Face file failed: {e}"), true))?;

    if let Some(expected) = expected_size {
        if copied != expected {
            let _ = fs::remove_file(partial_path);
            return Err(err(
                "size_mismatch",
                "verify",
                format!("downloaded {} bytes, expected {}", copied, expected),
                true,
            ));
        }
    }
    if announce_verifying {
        on_event.as_ref()(TransferEvent::Verifying);
    }
    let actual = sha256_file_blocking(partial_path.to_path_buf()).await?;
    if let Some(expected) = expected_sha256 {
        if !actual.eq_ignore_ascii_case(expected) {
            let _ = fs::remove_file(partial_path);
            return Err(VoiceError::new(
                "checksum_mismatch",
                "verify",
                format!(
                    "SHA-256 mismatch for Hugging Face file {}: expected {}, got {}",
                    partial_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("download"),
                    expected,
                    actual
                ),
                true,
            )
            .with_field("sha256"));
        }
        return Ok(TransferOutcome::Completed {
            bytes: copied,
            sha256: actual,
            verification: VerificationLevel::UpstreamDigest,
        });
    }
    Ok(TransferOutcome::Completed {
        bytes: copied,
        sha256: actual,
        verification: VerificationLevel::LocalFingerprint,
    })
}

/// Download one file from Hugging Face through the locked `hf-hub` donor crate
/// (`ApiBuilder` + `Repo::with_revision` + `download_with_progress_cancellable`).
///
/// - Cache lives under `req.cache_dir` (the app-private `<configDir>/voice/hf_cache`);
///   no host/global HF token, `HF_ENDPOINT`, or `HF_HOME` is consulted.
/// - `HfTransferRequest` fields carry already-resolved endpoint and explicit
///   token from the application source definition/mirror settings.
/// - Retries follow the donor's parallel-to-single stream schedule and resume
///   from `hf-hub`'s `.sync.part` committed offset; explicit HTTP 4xx does not retry.
/// - On success the cached bytes are copied into `req.partial_path` (staging)
///   and verified with the caller's expected size/SHA-256 before returning.
pub async fn download_hf_resumable(
    req: HfTransferRequest<'_>,
    on_event: Arc<dyn Fn(TransferEvent) + Send + Sync>,
) -> Result<TransferOutcome, VoiceError> {
    if req.stop.reason() != StopReason::None {
        return Ok(TransferOutcome::Stopped {
            reason: req.stop.reason(),
            received: 0,
        });
    }
    let safe = safe_relative_path(req.filename).map_err(|_| {
        err(
            "invalid_source",
            "download",
            format!("unsafe Hugging Face file path '{}'", req.filename),
            false,
        )
    })?;
    let filename = safe.to_string_lossy().replace('\\', "/");
    if req.repo.trim().is_empty()
        || req.repo.matches('/').count() != 1
        || req.repo.starts_with('/')
        || req.repo.ends_with('/')
        || req.repo.contains("..")
    {
        return Err(err(
            "invalid_source",
            "download",
            format!("invalid Hugging Face repo '{}'", req.repo),
            false,
        ));
    }
    if req.revision.trim().is_empty() {
        return Err(err(
            "invalid_source",
            "download",
            "Hugging Face revision must not be empty",
            false,
        ));
    }
    let endpoint = req.endpoint.trim().trim_end_matches('/').to_owned();
    if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
        return Err(err(
            "invalid_source",
            "download",
            format!("invalid Hugging Face endpoint '{}'", sanitize_url(&endpoint)),
            false,
        ));
    }
    fs::create_dir_all(req.cache_dir).map_err(|e| {
        err(
            "io_error",
            "download",
            format!("create Hugging Face cache dir failed: {e}"),
            true,
        )
    })?;

    let emit = on_event;
    let progress = HfProgressAdapter::new(emit.clone());
    let cache = Cache::new(req.cache_dir.to_path_buf());
    let build_api = |max_files: usize| -> Result<hf_hub::api::tokio::Api, VoiceError> {
        // `from_cache` only reads the cache struct we constructed; we always
        // set `.with_token` explicitly from the application definition so a
        // stale host/cache token can never leak into the request.
        let mut builder = ApiBuilder::from_cache(cache.clone())
            .with_progress(false)
            .with_endpoint(endpoint.clone())
            .with_token(req.token.map(str::to_owned));
        if let Some(chunk_size) = req.config.chunk_size {
            builder = builder.with_chunk_size(Some(chunk_size));
        }
        builder.with_max_files(max_files.max(1)).build().map_err(|e| {
            err(
                "network_error",
                "download",
                format!("failed to initialize Hugging Face API: {e}"),
                true,
            )
        })
    };

    // Reuse an already-cached file when it still verifies (no network). Use
    // the cache handle directly; `ApiRepo::get` would trigger a download.
    let cache_repo = cache.repo(Repo::with_revision(
        req.repo.to_owned(),
        RepoType::Model,
        req.revision.to_owned(),
    ));
    if let Some(cached) = cache_repo.get(&filename) {
        if cached.is_file() {
            match stage_hf_file(
                &cached,
                req.partial_path,
                req.expected_size,
                req.expected_sha256,
                false,
                &emit,
            )
            .await
            {
                Ok(outcome) => {
                    let bytes = match &outcome {
                        TransferOutcome::Completed { bytes, .. } => *bytes,
                        TransferOutcome::Stopped { .. } => 0,
                    };
                    progress.report_cached(bytes);
                    emit.as_ref()(TransferEvent::Verifying);
                    return Ok(outcome);
                }
                Err(e) if e.code == "checksum_mismatch" || e.code == "size_mismatch" => {
                    let _ = fs::remove_file(req.partial_path);
                }
                Err(e) => return Err(e),
            }
        }
    }

    let attempt_streams: Vec<usize> = if req.config.attempt_streams.is_empty() {
        HF_ATTEMPT_STREAMS.to_vec()
    } else {
        req.config.attempt_streams.clone()
    };
    let mut last_error: Option<VoiceError> = None;

    for (attempt_idx, &stream_count) in attempt_streams.iter().enumerate() {
        if req.stop.reason() != StopReason::None {
            return Ok(TransferOutcome::Stopped {
                reason: req.stop.reason(),
                received: progress.downloaded(),
            });
        }
        let api = build_api(stream_count)?;
        let repo = api.repo(Repo::with_revision(
            req.repo.to_owned(),
            RepoType::Model,
            req.revision.to_owned(),
        ));
        // Keep BOTH the single-file metadata probe (`Range: bytes=0-0` for exact
        // `<etag>.sync.part` ownership) and the `hf-hub` download under the same
        // `StopFlag` + stall watchdog cancellation boundary (matching donor
        // `Handy/src-tauri/src/managers/model.rs:2073-2094`), so a hung mirror on
        // the first 0-0 request never blocks pause/cancel or `cancel_gate`.
        let attempt_token = CancellationToken::new();
        let stop_task = {
            let token = attempt_token.clone();
            let stop = req.stop.clone();
            tokio::spawn(async move {
                let mut rx = stop.subscribe();
                wait_stop(&mut rx).await;
                token.cancel();
            })
        };
        let watchdog = req.timeouts.stall().map(|stall| {
            let token = attempt_token.clone();
            let probe = progress.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(HF_WATCHDOG_TICK).await;
                    if token.is_cancelled() {
                        break;
                    }
                    probe.tick();
                    if probe.last_activity().elapsed() >= stall {
                        token.cancel();
                        break;
                    }
                }
            })
        });

        let metadata_url = repo.url(&filename);
        let (sync_part_path, metadata_ready) = tokio::select! {
            biased;
            () = attempt_token.cancelled() => (None, Err(ApiError::Cancelled)),
            meta = api.metadata(&metadata_url) => match meta {
                Ok(metadata) => (
                    Some(hf_sync_part_path(
                        &cache,
                        req.repo,
                        req.revision,
                        metadata.etag(),
                    )),
                    Ok(()),
                ),
                Err(error) => (None, Err(error)),
            }
        };

        let result = match metadata_ready {
            Ok(()) => {
                let mut download = std::pin::pin!(repo.download_with_progress_cancellable(
                    &filename,
                    progress.clone(),
                    attempt_token.clone(),
                ));
                tokio::select! {
                    r = &mut download => r,
                    _ = attempt_token.cancelled() => {
                        match tokio::time::timeout(HF_CANCEL_UNWIND_GRACE, &mut download).await {
                            Ok(r) => r,
                            Err(_) => Err(ApiError::Cancelled),
                        }
                    }
                }
            }
            // hf-hub's download begins with this same metadata request; report
            // its mapped failure (or cancellation) through the normal path.
            Err(error) => Err(error),
        };
        stop_task.abort();
        if let Some(watchdog) = watchdog {
            watchdog.abort();
        }

        match result {
            Ok(cache_path) => {
                // hf-hub renamed this file's tempfile into the final blob.
                forget_hf_partial(req.partial_recorder, sync_part_path.as_deref());
                let outcome = stage_hf_file(
                    &cache_path,
                    req.partial_path,
                    req.expected_size,
                    req.expected_sha256,
                    true,
                    &emit,
                )
                .await?;
                return Ok(outcome);
            }
            Err(ApiError::Cancelled) if req.stop.reason() != StopReason::None => {
                record_hf_partial(req.partial_recorder, sync_part_path.as_deref());
                return Ok(TransferOutcome::Stopped {
                    reason: req.stop.reason(),
                    received: progress.downloaded(),
                });
            }
            Err(ApiError::Cancelled) => {
                record_hf_partial(req.partial_recorder, sync_part_path.as_deref());
                last_error = Some(err(
                    "network_error",
                    "download",
                    format!(
                        "Hugging Face transfer stalled: no progress for {}s",
                        req.timeouts.stall_secs
                    ),
                    true,
                ));
                if stream_count == 1 || attempt_idx + 1 >= attempt_streams.len() {
                    break;
                }
            }
            Err(error) => {
                record_hf_partial(req.partial_recorder, sync_part_path.as_deref());
                let mapped = map_hf_error(error, req.repo, req.revision, &filename);
                let retryable = mapped.retryable && mapped.code != "invalid_response";
                last_error = Some(mapped);
                if !retryable || attempt_idx + 1 >= attempt_streams.len() {
                    break;
                }
            }
        }

        let delay_ms = req
            .config
            .backoff_base_ms
            .saturating_mul(1u64 << ((attempt_idx + 1) as u32).min(10));
        if delay_ms > 0 {
            let mut backoff_rx = req.stop.subscribe();
            tokio::select! {
                biased;
                _ = wait_stop(&mut backoff_rx) => {
                    return Ok(TransferOutcome::Stopped {
                        reason: req.stop.reason(),
                        received: progress.downloaded(),
                    });
                }
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        err(
            "download_failed",
            "download",
            "Hugging Face download failed",
            true,
        )
    }))
}

// ───────────────────────── safe archive extraction ─────────────────────────

#[derive(Clone, Debug, Default)]
pub struct ExtractStats {
    pub file_count: u64,
    pub total_bytes: u64,
    pub top_level_stripped: bool,
}

fn archive_err(msg: impl Into<String>) -> VoiceError {
    err("archive_invalid", "extract", msg, false)
}

fn unsafe_path_err(msg: impl Into<String>) -> VoiceError {
    err("unsafe_archive_path", "extract", msg, false)
}

/// Validate an archive member path: relative only, no `..`, no root/drive prefix.
fn safe_relative_path(raw: &str) -> Result<PathBuf, VoiceError> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(unsafe_path_err("archive entry has empty path"));
    }
    if trimmed.starts_with('/') {
        return Err(unsafe_path_err(format!("archive entry has absolute path: {raw}")));
    }
    let mut out = PathBuf::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(unsafe_path_err(format!("archive entry contains invalid path component: {raw}")));
        }
        if seg.contains(':') || seg.contains('\0') {
            return Err(unsafe_path_err(format!("archive entry contains unsafe component: {raw}")));
        }
        out.push(seg);
    }
    if out
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return Err(unsafe_path_err(format!("archive entry escapes destination: {raw}")));
    }
    Ok(out)
}

fn dup_key(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/").to_ascii_lowercase()
}

/// Extract an archive into `dest` with traversal / link / overwrite rejection.
/// A single shared top-level directory (as produced by sherpa-onnx tarballs)
/// is stripped so layout paths are relative to the model root.
pub fn extract_archive_safe(
    archive_path: &Path,
    kind: ArchiveKind,
    dest: &Path,
) -> Result<ExtractStats, VoiceError> {
    fs::create_dir_all(dest)
        .map_err(|e| err("io_error", "extract", format!("create extract dir failed: {e}"), true))?;
    let mut stats = ExtractStats::default();
    match kind {
        ArchiveKind::None => {
            return Err(archive_err("archive kind is none"));
        }
        ArchiveKind::Zip => extract_zip(archive_path, dest, &mut stats)?,
        ArchiveKind::Tar => {
            let file = File::open(archive_path).map_err(|e| archive_err(format!("open tar failed: {e}")))?;
            extract_tar(tar::Archive::new(file), dest, &mut stats)?;
        }
        ArchiveKind::TarBz2 => {
            let file = File::open(archive_path).map_err(|e| archive_err(format!("open tar.bz2 failed: {e}")))?;
            let decoder = bzip2::read::BzDecoder::new(file);
            extract_tar(tar::Archive::new(decoder), dest, &mut stats)?;
        }
        ArchiveKind::TarGz => {
            let file = File::open(archive_path).map_err(|e| archive_err(format!("open tar.gz failed: {e}")))?;
            let decoder = flate2::read::GzDecoder::new(file);
            extract_tar(tar::Archive::new(decoder), dest, &mut stats)?;
        }
        ArchiveKind::Gz => {
            return Err(archive_err("gz archive requires an explicit output file name"));
        }
    }
    stats.top_level_stripped = flatten_single_root(dest).map_err(|e| {
        err("io_error", "extract", format!("flatten extracted root failed: {e}"), true)
    })?;
    Ok(stats)
}

/// Decompress a single gzip stream to a new file (`create_new` prevents overwrite).
pub fn extract_gz_file(archive_path: &Path, dest_file: &Path) -> Result<u64, VoiceError> {
    if let Some(parent) = dest_file.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| err("io_error", "extract", format!("create dir failed: {e}"), true))?;
    }
    let file = File::open(archive_path).map_err(|e| archive_err(format!("open gz failed: {e}")))?;
    let mut decoder = flate2::read::GzDecoder::new(file);
    let mut out = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dest_file)
        .map_err(|e| err("io_error", "extract", format!("create output file failed: {e}"), true))?;
    let written = io::copy(&mut decoder, &mut out).map_err(|e| archive_err(format!("gzip stream corrupt: {e}")))?;
    out.flush()
        .map_err(|e| err("io_error", "extract", format!("flush output failed: {e}"), true))?;
    Ok(written)
}

fn extract_zip(archive_path: &Path, dest: &Path, stats: &mut ExtractStats) -> Result<(), VoiceError> {
    let file = File::open(archive_path).map_err(|e| archive_err(format!("open zip failed: {e}")))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| archive_err(format!("invalid zip archive: {e}")))?;
    let mut seen: HashSet<String> = HashSet::new();
    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| archive_err(format!("zip entry error: {e}")))?;
        let raw_name = entry.name().to_owned();
        if let Some(mode) = entry.unix_mode() {
            if mode & 0o170000 == 0o120000 {
                return Err(err("unsafe_archive_link", "extract", format!("zip archive contains symlink: {raw_name}"), false));
            }
        }
        if entry.enclosed_name().is_none() {
            return Err(unsafe_path_err(format!("zip archive contains unsafe path: {raw_name}")));
        }
        let rel = safe_relative_path(&raw_name)?;
        let key = dup_key(&rel);
        if !seen.insert(key) {
            return Err(err("duplicate_archive_entry", "extract", format!("duplicate archive entry: {raw_name}"), false));
        }
        let out_path = dest.join(&rel);
        if entry.is_dir() || raw_name.ends_with('/') {
            fs::create_dir_all(&out_path)
                .map_err(|e| err("io_error", "extract", format!("mkdir failed: {e}"), true))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| err("io_error", "extract", format!("mkdir parent failed: {e}"), true))?;
        }
        let mut out_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&out_path)
            .map_err(|e| err("duplicate_archive_entry", "extract", format!("refuse to overwrite {raw_name}: {e}"), false))?;
        let written = io::copy(&mut entry, &mut out_file)
            .map_err(|e| archive_err(format!("zip extract failed for {raw_name}: {e}")))?;
        stats.file_count += 1;
        stats.total_bytes = stats.total_bytes.saturating_add(written);
    }
    Ok(())
}

fn extract_tar<R: Read>(
    mut archive: tar::Archive<R>,
    dest: &Path,
    stats: &mut ExtractStats,
) -> Result<(), VoiceError> {
    let mut seen: HashSet<String> = HashSet::new();
    let entries = archive
        .entries()
        .map_err(|e| archive_err(format!("invalid tar stream: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| archive_err(format!("tar entry error: {e}")))?;
        let entry_type = entry.header().entry_type();
        let raw_bytes = entry.path_bytes().to_vec();
        let raw_name = String::from_utf8_lossy(&raw_bytes).into_owned();
        if entry_type.is_symlink() || entry_type.is_hard_link() {
            return Err(err("unsafe_archive_link", "extract", format!("tar archive contains link entry: {raw_name}"), false));
        }
        if !entry_type.is_file() && !entry_type.is_dir() {
            return Err(err("unsafe_archive_link", "extract", format!("tar archive contains non-file entry: {raw_name}"), false));
        }
        let rel = safe_relative_path(&raw_name)?;
        let key = dup_key(&rel);
        if !seen.insert(key) {
            return Err(err("duplicate_archive_entry", "extract", format!("duplicate archive entry: {raw_name}"), false));
        }
        let out_path = dest.join(&rel);
        if entry_type.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|e| err("io_error", "extract", format!("mkdir failed: {e}"), true))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| err("io_error", "extract", format!("mkdir parent failed: {e}"), true))?;
        }
        let mut out_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&out_path)
            .map_err(|e| err("duplicate_archive_entry", "extract", format!("refuse to overwrite {raw_name}: {e}"), false))?;
        let written = io::copy(&mut entry, &mut out_file)
            .map_err(|e| archive_err(format!("tar extract failed for {raw_name}: {e}")))?;
        stats.file_count += 1;
        stats.total_bytes = stats.total_bytes.saturating_add(written);
    }
    Ok(())
}

/// If the extraction produced exactly one top-level directory, move its
/// children up into `dest` (sherpa tarballs wrap everything in one dir).
fn flatten_single_root(dest: &Path) -> io::Result<bool> {
    let mut entries = fs::read_dir(dest)?.flatten();
    let Some(first) = entries.next() else {
        return Ok(false);
    };
    if entries.next().is_some() {
        return Ok(false);
    }
    let root = first.path();
    if !root.is_dir() {
        return Ok(false);
    }
    let Some(parent) = dest.parent() else {
        return Ok(false);
    };
    let tmp = tempfile::Builder::new().prefix(".flatten").tempdir_in(parent)?;
    for child in fs::read_dir(&root)? {
        let child = child?;
        fs::rename(child.path(), tmp.path().join(child.file_name()))?;
    }
    fs::remove_dir(&root)?;
    for child in fs::read_dir(tmp.path())? {
        let child = child?;
        fs::rename(child.path(), dest.join(child.file_name()))?;
    }
    Ok(true)
}
