//! Asynchronous local session recorder (`--trace` / session bundle).
//!
//! Ported from `OpenDive/src/core/recorder.rs` (MIT): a dedicated writer thread
//! (`mpsc::channel` + `BufWriter`) keeps JSONL trace I/O off the live WebRTC,
//! frame-pump, and command-execution threads. Local session metadata, events,
//! inbound/outbound DataChannel payloads (including full `tool.call.arguments`
//! and `tool.result.submit.output`/`result`), command execution records, and
//! final summaries are written verbatim for direct local troubleshooting.
//!
//! Trace lines are written in a unified JSONL shape accepted by both
//! `freefall`'s `Trace` consumers and `OpenDive`'s recorder consumers:
//!
//! - Event lines: `{"seq", "t_ms", "ntp_ms", "video_frame_idx", "kind", "data"}`
//! - DataChannel lines: `{"seq", "t_ms", "ntp_ms", "ts", "video_frame_idx",
//!   "dir": "in"|"out", "kind": "dc.recv"|"dc.send", "event", "data"}`
//!
//! `manifest.json` records session metadata, trace file name, timestamps,
//! `event_count`, `video_frames`, and the final summary.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::protocol::wall_ntp_ms;

/// Legacy constant retained for API compatibility.
pub const REDACTED: &str = "[REDACTED]";

/// Session metadata persisted in `manifest.json`.
///
/// Ported from `OpenDive/src/core/recorder.rs` `SessionMeta` (MIT) and adapted
/// for Skydive sessions (`endpoint`, `media_mode`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionMeta {
    pub endpoint: String,
    pub media_mode: String,
    pub prompt: String,
    pub model: String,
    pub reasoning: String,
    pub fps: u32,
    pub frame_width: i32,
    pub frame_height: i32,
    pub screen_origin_x: i32,
    pub screen_origin_y: i32,
    pub screen_width: i32,
    pub screen_height: i32,
    pub session_id: Option<String>,
}

/// Lossless passthrough retained for API compatibility.
///
/// Per `AGENTS.md`, local diagnostics, traces, URLs, and error messages must
/// not undergo mechanical regex/pattern redaction or truncation.
#[must_use]
pub fn redact_string(input: &str, _secrets: &[String]) -> String {
    input.to_owned()
}

/// Lossless passthrough retained for API compatibility.
///
/// Per `AGENTS.md`, local trace/manifest JSON payloads are written verbatim
/// without mechanical key-fragment wiping.
#[must_use]
pub fn redact_value(value: &Value, _secrets: &[String]) -> Value {
    value.clone()
}

enum RecMsg {
    Event {
        t_ms: u64,
        ntp_ms: i64,
        video_frame_idx: u64,
        kind: &'static str,
        data: Value,
    },
    DataChannel {
        t_ms: u64,
        ntp_ms: i64,
        ts: f64,
        video_frame_idx: u64,
        dir: &'static str,
        kind: &'static str,
        data: Value,
    },
    SetMeta {
        session_id: Option<String>,
    },
    Finalize(Value),
}

/// Full-lifecycle asynchronous session recorder.
///
/// All disk writes happen on a dedicated writer thread so live WebRTC,
/// frame-pump, and command-execution callers never block on file I/O.
pub struct SessionRecorder {
    trace_path: PathBuf,
    manifest_path: PathBuf,
    events_file_name: String,
    started_instant: Instant,
    video_frame_counter: AtomicU64,
    tx: Mutex<Option<mpsc::Sender<RecMsg>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    write_error: Arc<Mutex<Option<String>>>,
    /// Shared OS file lock on `<trace_path>.lock` held for the lifetime of the
    /// open recorder (identical semantics to `SessionStore::is_active_writer`)
    /// so cross-process readers and cleanup can detect live SkyDive writers.
    writer_lock: Mutex<Option<File>>,
}

fn skydive_writer_lock_path(trace_path: &Path) -> PathBuf {
    let mut path = trace_path.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

fn acquire_skydive_writer_lock(trace_path: &Path) -> Result<File, String> {
    let lock_path = skydive_writer_lock_path(trace_path);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&lock_path).map_err(|err| {
        format!(
            "Failed creating trace writer lock {}: {err}",
            lock_path.display()
        )
    })?;
    file.lock_shared().map_err(|err| {
        format!(
            "Failed locking trace writer sidecar {}: {err}",
            lock_path.display()
        )
    })?;
    restrict_permissions(&lock_path);
    Ok(file)
}

fn isolated_manifest_path(trace_path: &Path) -> PathBuf {
    let manifest_name = match trace_path.file_stem().and_then(|s| s.to_str()) {
        Some(stem) if !stem.is_empty() => format!("{stem}.manifest.json"),
        _ => {
            let base = trace_path
                .file_name()
                .map_or_else(|| "trace".to_owned(), |n| n.to_string_lossy().into_owned());
            format!("{base}.manifest.json")
        }
    };
    match trace_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => parent.join(manifest_name),
        None => PathBuf::from(manifest_name),
    }
}

fn ensure_isolated_manifest_writable(
    manifest_path: &Path,
    events_file_name: &str,
) -> Result<(), String> {
    let meta = match fs::symlink_metadata(manifest_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!(
                "Failed inspecting derived manifest {}: {err}",
                manifest_path.display()
            ));
        }
    };
    if !meta.is_file() {
        return Err(format!(
            "Refusing to overwrite derived manifest {} because it is not a regular file",
            manifest_path.display()
        ));
    }
    let raw = fs::read_to_string(manifest_path).map_err(|err| {
        format!(
            "Refusing to overwrite existing manifest {} because it could not be read: {err}",
            manifest_path.display()
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|err| {
        format!(
            "Refusing to overwrite existing non-Skydive manifest {} (invalid JSON: {err})",
            manifest_path.display()
        )
    })?;
    let format_ok = parsed.get("format").and_then(Value::as_str) == Some("rustcua-skydive-session");
    let events_owner = parsed
        .get("files")
        .and_then(|files| files.get("events"))
        .and_then(Value::as_str);
    if format_ok && events_owner == Some(events_file_name) {
        return Ok(());
    }
    Err(format!(
        "Refusing to overwrite existing manifest {} (belongs to {:?}, not Skydive trace {:?})",
        manifest_path.display(),
        events_owner,
        events_file_name
    ))
}

impl SessionRecorder {
    /// Records a JSONL trace directly to `trace_path` (truncating any existing
    /// file) and writes an isolated per-trace companion manifest
    /// (`<stem>.manifest.json`) in the same directory without touching any
    /// unrelated `manifest.json` or other trace manifests.
    ///
    /// Fails closed before touching either file when the derived
    /// `<stem>.manifest.json` already exists and does not belong to this exact
    /// trace filename.
    ///
    /// Creates missing parent directories and restricts file permissions to
    /// `0o600` on Unix.
    pub fn start_trace_file(
        trace_path: &Path,
        meta: SessionMeta,
        secrets: Vec<String>,
    ) -> Result<Arc<Self>, String> {
        let parent = trace_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "Failed creating trace directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        let manifest_path = isolated_manifest_path(trace_path);
        let events_file_name = trace_path.file_name().map_or_else(
            || "events.jsonl".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        ensure_isolated_manifest_writable(&manifest_path, &events_file_name)?;
        let started_unix_ms = now_unix_ms();
        Self::start_at(
            trace_path.to_path_buf(),
            manifest_path,
            events_file_name,
            meta,
            secrets,
            started_unix_ms,
        )
    }

    /// Creates `session_<YYYYMMDD_HHMMSS>_<8hex>/` under `base_dir` containing
    /// `events.jsonl` and `manifest.json`.
    pub fn start_bundle(
        base_dir: &Path,
        meta: SessionMeta,
        secrets: Vec<String>,
    ) -> Result<Arc<Self>, String> {
        let started_unix_ms = now_unix_ms();
        let stamp = format_utc_stamp(started_unix_ms / 1000);
        let simple = Uuid::new_v4().simple().to_string();
        let short_id = simple.get(..8).unwrap_or(simple.as_str()).to_owned();
        let dir = base_dir.join(format!("session_{stamp}_{short_id}"));
        fs::create_dir_all(&dir).map_err(|err| {
            format!(
                "Failed creating session recorder dir {}: {err}",
                dir.display()
            )
        })?;
        let trace_path = dir.join("events.jsonl");
        let manifest_path = dir.join("manifest.json");
        Self::start_at(
            trace_path,
            manifest_path,
            "events.jsonl".to_owned(),
            meta,
            secrets,
            started_unix_ms,
        )
    }

    fn start_at(
        trace_path: PathBuf,
        manifest_path: PathBuf,
        events_file_name: String,
        meta: SessionMeta,
        _secrets: Vec<String>,
        started_unix_ms: u64,
    ) -> Result<Arc<Self>, String> {
        let started_ntp_ms = wall_ntp_ms();

        let mut open = OpenOptions::new();
        open.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let trace_file = open.open(&trace_path).map_err(|err| {
            format!(
                "Failed creating trace file {}: {err}",
                trace_path.display()
            )
        })?;
        restrict_permissions(&trace_path);
        let writer_lock = acquire_skydive_writer_lock(&trace_path)?;

        write_manifest(
            &manifest_path,
            &meta,
            started_unix_ms,
            started_ntp_ms,
            None,
            &events_file_name,
            0,
            0,
            None,
        )
        .map_err(|err| {
            format!(
                "Failed writing manifest {}: {err}",
                manifest_path.display()
            )
        })?;

        let (tx, rx) = mpsc::channel::<RecMsg>();
        let manifest_path_w = manifest_path.clone();
        let events_file_name_w = events_file_name.clone();
        let write_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let write_error_w = Arc::clone(&write_error);
        let worker = thread::Builder::new()
            .name("skydive-recorder".to_owned())
            .spawn(move || {
                run_writer(
                    manifest_path_w,
                    events_file_name_w,
                    meta,
                    started_unix_ms,
                    started_ntp_ms,
                    trace_file,
                    rx,
                    write_error_w,
                );
            })
            .map_err(|err| format!("Failed spawning recorder writer thread: {err}"))?;

        Ok(Arc::new(Self {
            trace_path,
            manifest_path,
            events_file_name,
            started_instant: Instant::now(),
            video_frame_counter: AtomicU64::new(0),
            tx: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(worker)),
            write_error,
            writer_lock: Mutex::new(Some(writer_lock)),
        }))
    }

    /// Sidecar lock path (`<trace_path>.lock`) used for OS-enforced cross-process
    /// writer liveness without locking the `.jsonl` trace file itself.
    #[must_use]
    pub fn writer_lock_path(trace_path: &Path) -> PathBuf {
        skydive_writer_lock_path(trace_path)
    }

    /// Returns `true` if a live `SessionRecorder` (in this process or any other
    /// OS process) currently holds the shared OS lock on `<trace_path>.lock`.
    /// Never creates, modifies, or deletes files on disk.
    #[must_use]
    pub fn is_active_skydive_writer(trace_path: &Path) -> bool {
        let lock_path = skydive_writer_lock_path(trace_path);
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return false,
            // Windows ERROR_SHARING_VIOLATION (32) indicates an active conflicting handle.
            Err(err) => return err.raw_os_error() == Some(32),
        };
        match file.try_lock() {
            Ok(()) => false,
            Err(std::fs::TryLockError::WouldBlock) => true,
            Err(std::fs::TryLockError::Error(_)) => false,
        }
    }

    fn release_writer_lock(&self) {
        if let Ok(mut guard) = self.writer_lock.lock() {
            let _ = guard.take();
        }
    }

    /// Path of the JSONL trace being written.
    #[must_use]
    pub fn trace_path(&self) -> &Path {
        &self.trace_path
    }

    /// Path of the sibling `manifest.json` being written.
    #[must_use]
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Basename recorded under `manifest.files.events`.
    #[must_use]
    pub fn events_file_name(&self) -> &str {
        &self.events_file_name
    }

    /// Number of video frames pushed so far.
    #[must_use]
    pub fn current_video_frame_idx(&self) -> u64 {
        self.video_frame_counter.load(Ordering::Relaxed)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started_instant.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn send(&self, msg: RecMsg) {
        if let Ok(guard) = self.tx.lock()
            && let Some(sender) = guard.as_ref()
        {
            let _ = sender.send(msg);
        }
    }

    fn send_event(&self, kind: &'static str, data: Value, video_frame_idx: u64) {
        self.send(RecMsg::Event {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            video_frame_idx,
            kind,
            data,
        });
    }

    /// Updates the recorded `session_id` in `manifest.json`.
    pub fn update_meta(&self, session_id: Option<String>) {
        self.send(RecMsg::SetMeta { session_id });
    }

    /// Records a generic lifecycle/metadata event verbatim.
    pub fn record_event(&self, kind: &'static str, data: Value) {
        let frame_idx = self.current_video_frame_idx();
        self.send_event(kind, data, frame_idx);
    }

    /// Records a unified inbound DataChannel line carrying both `freefall`
    /// (`dir: "in"`, `event`, `ts`) and `OpenDive` (`kind: "dc.recv"`,
    /// `data`) fields verbatim.
    pub fn record_inbound(&self, event: &Value) {
        self.send(RecMsg::DataChannel {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            ts: now_unix_secs_f64(),
            video_frame_idx: self.current_video_frame_idx(),
            dir: "in",
            kind: "dc.recv",
            data: event.clone(),
        });
    }

    /// Records a unified outbound DataChannel line verbatim.
    pub fn record_outbound(&self, event: &Value) {
        self.send(RecMsg::DataChannel {
            t_ms: self.elapsed_ms(),
            ntp_ms: wall_ntp_ms(),
            ts: now_unix_secs_f64(),
            video_frame_idx: self.current_video_frame_idx(),
            dir: "out",
            kind: "dc.send",
            data: event.clone(),
        });
    }

    /// Increments the video frame counter and records lightweight frame
    /// metadata. Raw pixel blobs are never written to the trace.
    pub fn record_frame_pushed(
        &self,
        observation_id: u64,
        width: u32,
        height: u32,
        bounds: [i32; 4],
        is_baseline: bool,
    ) {
        self.record_frame_pushed_with_timings(
            observation_id,
            width,
            height,
            bounds,
            is_baseline,
            None,
        );
    }

    /// Records lightweight video frame metadata plus optional local capture/encode
    /// timing telemetry (never sent over the Skydive protocol wire).
    pub fn record_frame_pushed_with_timings(
        &self,
        observation_id: u64,
        width: u32,
        height: u32,
        bounds: [i32; 4],
        is_baseline: bool,
        timings: Option<Value>,
    ) {
        let frame_idx = self.video_frame_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let mut data = json!({
            "frame_idx": frame_idx,
            "observation_id": observation_id,
            "width": width,
            "height": height,
            "bounds": bounds,
            "is_baseline": is_baseline,
        });
        if let Some(timings) = timings
            && let Some(obj) = data.as_object_mut()
        {
            obj.insert("timings".to_owned(), timings);
        }
        self.send_event("video.frame", data, frame_idx);
    }

    /// Records one executed command as `cmd.exec` verbatim.
    pub fn record_command_exec(&self, data: Value) {
        self.record_event("cmd.exec", data);
    }

    /// Returns the first I/O, flush, or manifest error observed on the writer thread.
    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.write_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Flushes the JSONL trace, writes the final companion manifest (including
    /// `ended_unix_ms`, `event_count`, `video_frames`, and the final
    /// summary), joins the writer thread, and returns any write/flush/manifest
    /// failure instead of silently discarding it.
    pub fn finalize(&self, summary: Value) -> Result<(), String> {
        self.send(RecMsg::Finalize(summary));
        let join_err = close_and_join(&self.tx, &self.worker);
        // Release the OS writer lock only after the writer thread has flushed
        // and closed both the JSONL trace and its manifest.
        self.release_writer_lock();
        if let Some(err) = self.last_error() {
            return Err(err);
        }
        if let Some(err) = join_err {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for SessionRecorder {
    fn drop(&mut self) {
        let _ = close_and_join(&self.tx, &self.worker);
        self.release_writer_lock();
    }
}

fn close_and_join(
    tx: &Mutex<Option<mpsc::Sender<RecMsg>>>,
    worker: &Mutex<Option<JoinHandle<()>>>,
) -> Option<String> {
    if let Ok(mut guard) = tx.lock() {
        guard.take();
    }
    let handle = worker
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    if let Some(handle) = handle
        && handle.join().is_err()
    {
        return Some("Skydive recorder writer thread panicked".to_owned());
    }
    None
}

fn record_writer_error(slot: &Mutex<Option<String>>, message: String) {
    let mut guard = slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(message);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer(
    manifest_path: PathBuf,
    events_file_name: String,
    mut meta: SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    events_file: File,
    rx: mpsc::Receiver<RecMsg>,
    write_error: Arc<Mutex<Option<String>>>,
) {
    let mut events_w = BufWriter::with_capacity(64 * 1024, events_file);
    let mut seq: u64 = 0;
    let mut video_frames: u64 = 0;
    let mut final_summary: Option<Value> = None;

    while let Ok(msg) = rx.recv() {
        match msg {
            RecMsg::Event {
                t_ms,
                ntp_ms,
                video_frame_idx,
                kind,
                data,
            } => {
                seq += 1;
                if kind == "video.frame" {
                    video_frames = video_frames.max(video_frame_idx);
                }
                let line = json!({
                    "seq": seq,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "video_frame_idx": video_frame_idx,
                    "kind": kind,
                    "data": data,
                });
                write_jsonl_line(&mut events_w, &line, &write_error);
            }
            RecMsg::DataChannel {
                t_ms,
                ntp_ms,
                ts,
                video_frame_idx,
                dir,
                kind,
                data,
            } => {
                seq += 1;
                let line = json!({
                    "seq": seq,
                    "t_ms": t_ms,
                    "ntp_ms": ntp_ms,
                    "ts": ts,
                    "video_frame_idx": video_frame_idx,
                    "dir": dir,
                    "kind": kind,
                    "event": &data,
                    "data": &data,
                });
                write_jsonl_line(&mut events_w, &line, &write_error);
            }
            RecMsg::SetMeta { session_id } => {
                if let Some(session_id) = session_id {
                    meta.session_id = Some(session_id);
                }
                if let Err(err) = write_manifest(
                    &manifest_path,
                    &meta,
                    started_unix_ms,
                    started_ntp_ms,
                    None,
                    &events_file_name,
                    video_frames,
                    seq,
                    None,
                ) {
                    tracing::warn!(%err, "Skydive recorder failed to update manifest");
                    record_writer_error(
                        &write_error,
                        format!("Failed updating manifest {}: {err}", manifest_path.display()),
                    );
                }
            }
            RecMsg::Finalize(summary) => {
                final_summary = Some(summary);
                break;
            }
        }
    }

    if let Err(err) = events_w.flush() {
        tracing::warn!(%err, "Skydive recorder failed to flush trace JSONL");
        record_writer_error(&write_error, format!("Failed flushing trace JSONL: {err}"));
    }
    let ended_unix_ms = now_unix_ms();
    if let Err(err) = write_manifest(
        &manifest_path,
        &meta,
        started_unix_ms,
        started_ntp_ms,
        Some(ended_unix_ms),
        &events_file_name,
        video_frames,
        seq,
        final_summary.as_ref(),
    ) {
        tracing::warn!(%err, "Skydive recorder failed to write manifest");
        record_writer_error(
            &write_error,
            format!("Failed writing manifest {}: {err}", manifest_path.display()),
        );
    }
}

fn write_jsonl_line<W: Write>(
    writer: &mut W,
    value: &Value,
    write_error: &Mutex<Option<String>>,
) {
    if let Err(err) = serde_json::to_writer(&mut *writer, value) {
        tracing::warn!(%err, "Skydive recorder failed to serialize trace event");
        record_writer_error(write_error, format!("Failed serializing trace event: {err}"));
        return;
    }
    if let Err(err) = writer.write_all(b"\n") {
        tracing::warn!(%err, "Skydive recorder failed to write trace line");
        record_writer_error(write_error, format!("Failed writing trace line: {err}"));
    }
}

#[allow(clippy::too_many_arguments)]
fn write_manifest(
    path: &Path,
    meta: &SessionMeta,
    started_unix_ms: u64,
    started_ntp_ms: i64,
    ended_unix_ms: Option<u64>,
    events_file_name: &str,
    video_frames: u64,
    event_count: u64,
    summary: Option<&Value>,
) -> std::io::Result<()> {
    let manifest_file_name = path.file_name().map_or_else(
        || "manifest.json".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    let doc = json!({
        "schema_version": 1,
        "format": "rustcua-skydive-session",
        "started_unix_ms": started_unix_ms,
        "started_ntp_ms": started_ntp_ms,
        "ended_unix_ms": ended_unix_ms,
        "meta": meta,
        "files": {
            "events": events_file_name,
            "manifest": manifest_file_name,
        },
        "video_frames": video_frames,
        "media": {
            "video_frames": video_frames,
        },
        "event_count": event_count,
        "summary": summary,
    });
    let body = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_owned());
    write_private_file(path, body.as_bytes())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut open = OpenOptions::new();
        open.create(true).write(true).truncate(true).mode(0o600);
        let mut file = open.open(path)?;
        file.write_all(bytes)?;
        file.flush()?;
        restrict_permissions(path);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::write(path, bytes)
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        tracing::warn!(%err, path = %path.display(), "Skydive recorder failed to set 0o600 permissions");
    }
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn now_unix_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Convert Unix epoch seconds to `YYYYMMDD_HHMMSS` UTC.
///
/// Zero-dependency Howard Hinnant civil-from-days algorithm ported verbatim
/// from `OpenDive/src/core/recorder.rs` (MIT).
#[must_use]
pub fn format_utc_stamp(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let sod = unix_secs % 86_400;
    let h = sod / 3600;
    let m = (sod % 3600) / 60;
    let s = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}{mo:02}{d:02}_{h:02}{m:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_meta() -> SessionMeta {
        SessionMeta {
            endpoint: "https://cpr.example.test".to_owned(),
            media_mode: "direct".to_owned(),
            prompt: "test task".to_owned(),
            model: "sd-fast".to_owned(),
            reasoning: "low".to_owned(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            session_id: None,
        }
    }

    #[test]
    fn utc_stamp_matches_opendive_vectors() {
        assert_eq!(format_utc_stamp(0), "19700101_000000");
        assert_eq!(format_utc_stamp(1_700_000_000), "20231114_221320");
    }

    #[test]
    fn redact_string_and_value_preserve_diagnostics_verbatim() {
        let long_error = format!(
            "错误路径 C:\\用户\\测试\\诊断.log URL=https://api.example.test/v1/query?account_id=acct_9f2c8b1e4a7d6c5b3a2f1e0d&code=123456 {}",
            "x".repeat(540)
        );
        assert_eq!(redact_string(&long_error, &["ignored-secret".to_owned()]), long_error);
        let upstream_json = r#"{"error":{"code":"upstream_failed","message":"完整中文报错与长ID acct_9f2c8b1e4a7d6c5b3a2f1e0d","token_usage":{"input_tokens":120}}}"#;
        assert_eq!(redact_string(upstream_json, &[]), upstream_json);

        let value = json!({
            "endpoint": "https://cpr.example.test/v1?region=cn&trace_id=tr_1234567890abcdef12345678",
            "path": "C:\\项目\\截图\\桌面.png",
            "detail": long_error,
            "nested": {
                "account_id": "acct_9f2c8b1e4a7d6c5b3a2f1e0d",
                "otp_like_order_no": "123456",
                "usage": { "input_tokens": 120, "output_tokens": 30 },
                "flag": true,
                "empty": null
            }
        });
        assert_eq!(redact_value(&value, &[]), value);
    }

    #[test]
    fn recorder_full_lifecycle_bundle_and_trace_file() {
        // 1. Session bundle (`session_<UTC>_<8hex>/events.jsonl` + manifest.json).
        let base = tempdir().expect("tempdir");
        let rec = SessionRecorder::start_bundle(base.path(), sample_meta(), vec![])
            .expect("start bundle");
        let bundle_dir = rec.trace_path().parent().expect("bundle dir").to_path_buf();
        assert_eq!(rec.trace_path().file_name(), Some(std::ffi::OsStr::new("events.jsonl")));
        assert_eq!(rec.manifest_path().file_name(), Some(std::ffi::OsStr::new("manifest.json")));
        let dir_name = bundle_dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("utf8 bundle dir name");
        assert!(dir_name.starts_with("session_"), "unexpected dir name {dir_name}");
        assert_eq!(dir_name.len(), "session_".len() + 15 + 1 + 8);

        rec.update_meta(Some("rtc_test_123".to_owned()));
        rec.record_event("session.start", json!({ "model": "sd-fast" }));
        rec.record_inbound(&json!({
            "type": "session.created",
            "event_id": "evt_1",
            "session": { "id": "rtc_test_123" }
        }));
        rec.record_outbound(&json!({
            "type": "computer.command.results",
            "results": []
        }));
        rec.record_frame_pushed(42, 1280, 720, [0, 0, 1920, 1080], true);
        rec.record_command_exec(json!({ "command_id": "cmd_1", "status": "succeeded" }));
        rec.finalize(json!({ "finished": true, "commands_executed": 1 }))
            .expect("finalize bundle");

        let trace_text = fs::read_to_string(rec.trace_path()).expect("read events.jsonl");
        let lines: Vec<&str> = trace_text.lines().filter(|line| !line.trim().is_empty()).collect();
        assert_eq!(lines.len(), 5);
        let parsed: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).expect("parse trace line"))
            .collect();
        assert_eq!(parsed[0]["kind"], "session.start");
        assert_eq!(parsed[1]["kind"], "dc.recv");
        assert_eq!(parsed[1]["dir"], "in");
        assert!(parsed[1]["ts"].is_f64() || parsed[1]["ts"].is_number());
        assert_eq!(parsed[1]["event"], parsed[1]["data"]);
        assert_eq!(parsed[1]["data"]["type"], "session.created");
        assert_eq!(parsed[2]["kind"], "dc.send");
        assert_eq!(parsed[2]["dir"], "out");
        assert_eq!(parsed[3]["kind"], "video.frame");
        assert_eq!(parsed[3]["video_frame_idx"], 1);
        assert_eq!(parsed[3]["data"]["observation_id"], 42);
        assert_eq!(parsed[3]["data"]["is_baseline"], true);
        assert_eq!(parsed[4]["kind"], "cmd.exec");
        assert_eq!(parsed[4]["data"]["command_id"], "cmd_1");
        for (index, line) in parsed.iter().enumerate() {
            assert_eq!(line["seq"], (index + 1) as u64);
            assert!(line["t_ms"].is_u64());
            assert!(line["ntp_ms"].is_i64());
        }

        let manifest_text = fs::read_to_string(rec.manifest_path()).expect("read manifest");
        let manifest: Value = serde_json::from_str(&manifest_text).expect("parse manifest");
        assert_eq!(manifest["schema_version"], 1);
        assert_eq!(manifest["meta"]["session_id"], "rtc_test_123");
        assert_eq!(manifest["meta"]["endpoint"], "https://cpr.example.test");
        assert_eq!(manifest["meta"]["media_mode"], "direct");
        assert_eq!(manifest["files"]["events"], "events.jsonl");
        assert_eq!(manifest["event_count"], 5);
        assert_eq!(manifest["video_frames"], 1);
        assert_eq!(manifest["media"]["video_frames"], 1);
        assert!(manifest["ended_unix_ms"].is_u64());
        assert_eq!(manifest["summary"]["finished"], true);
        assert_eq!(manifest["summary"]["commands_executed"], 1);

        // 2. Direct trace file (`trace.jsonl` + isolated `trace.manifest.json`), truncating
        //    and NEVER overwriting an unrelated user `manifest.json` in the same directory.
        let nested = base.path().join("nested/acme/trace.jsonl");
        let nested_dir = nested.parent().expect("nested parent");
        fs::create_dir_all(nested_dir).expect("mkdir");
        let unrelated_manifest = nested_dir.join("manifest.json");
        fs::write(&unrelated_manifest, "{\"user_data\":\"keep-me\"}").expect("seed user manifest");
        fs::write(&nested, "stale garbage line\nsecond stale line\n").expect("seed trace");
        let rec2 = SessionRecorder::start_trace_file(&nested, sample_meta(), vec![])
            .expect("start trace file");
        assert_eq!(rec2.trace_path(), nested.as_path());
        assert_eq!(
            rec2.manifest_path(),
            base.path().join("nested/acme/trace.manifest.json").as_path()
        );
        rec2.record_event("session.start", json!({ "ok": true }));
        rec2.finalize(json!({ "done": true }))
            .expect("finalize trace2");

        assert_eq!(
            fs::read_to_string(&unrelated_manifest).expect("read user manifest"),
            "{\"user_data\":\"keep-me\"}",
            "start_trace_file must never overwrite unrelated manifest.json"
        );
        let trace2 = fs::read_to_string(&nested).expect("read trace.jsonl");
        let lines2: Vec<&str> = trace2.lines().filter(|line| !line.trim().is_empty()).collect();
        assert_eq!(lines2.len(), 1, "start_trace_file must truncate existing content");
        assert!(!trace2.contains("stale garbage"));
        let manifest2: Value = serde_json::from_str(
            &fs::read_to_string(rec2.manifest_path()).expect("read sibling manifest"),
        )
        .expect("parse sibling manifest");
        assert_eq!(manifest2["files"]["events"], "trace.jsonl");
        assert_eq!(manifest2["files"]["manifest"], "trace.manifest.json");
        assert_eq!(manifest2["event_count"], 1);
        assert!(manifest2["ended_unix_ms"].is_u64());

        // 3. Drop without explicit finalize still flushes and seals the manifest.
        let drop_trace = base.path().join("drop/trace.jsonl");
        {
            let rec3 = SessionRecorder::start_trace_file(&drop_trace, sample_meta(), vec![])
                .expect("start drop trace");
            rec3.record_event("session.start", json!({ "ok": true }));
        }
        let drop_manifest: Value = serde_json::from_str(
            &fs::read_to_string(base.path().join("drop/trace.manifest.json"))
                .expect("read drop manifest"),
        )
        .expect("parse drop manifest");
        assert_eq!(drop_manifest["event_count"], 1);
        assert!(drop_manifest["ended_unix_ms"].is_u64());
        assert_eq!(
            fs::read_to_string(&drop_trace)
                .expect("read drop trace")
                .lines()
                .count(),
            1
        );
    }

    #[test]
    fn recorder_preserves_full_tool_payloads_urls_and_long_diagnostics() {
        let dir = tempdir().expect("tempdir");
        let full_endpoint = "https://cpr.example.test/v1/skydive?region=cn&trace_id=tr_9f2c8b1e4a7d6c5b3a2f1e0d";
        let long_error = format!("C:\\用户\\排障\\完整报错.log {}", "e".repeat(550));
        let meta = SessionMeta {
            endpoint: full_endpoint.to_owned(),
            media_mode: "direct".to_owned(),
            prompt: format!("打开中文目录并核对 {long_error}"),
            model: "sd-fast".to_owned(),
            reasoning: "low".to_owned(),
            fps: 8,
            frame_width: 1280,
            frame_height: 720,
            screen_origin_x: 0,
            screen_origin_y: 0,
            screen_width: 1920,
            screen_height: 1080,
            session_id: None,
        };
        let trace_path = dir.path().join("trace.jsonl");
        let rec = SessionRecorder::start_trace_file(&trace_path, meta, vec![])
            .expect("start recorder");
        rec.update_meta(Some("rtc_session_9f2c8b1e4a7d6c5b3a2f1e0d".to_owned()));
        rec.record_inbound(&json!({
            "type": "tool.call",
            "event_id": "evt_1",
            "call_id": "call_1",
            "name": "send_user_message",
            "arguments": {
                "text": long_error,
                "url": full_endpoint,
                "order_no": "123456"
            }
        }));
        rec.record_outbound(&json!({
            "type": "tool.result.submit",
            "event_id": "evt_2",
            "call_id": "call_1",
            "status": "succeeded",
            "output": "中文输出完整保留",
            "result": {
                "upstream_error": { "status": 500, "body": long_error }
            }
        }));
        rec.finalize(json!({
            "finished": true,
            "note": long_error,
            "url": full_endpoint
        }))
        .expect("finalize verbatim trace");

        let trace_text = fs::read_to_string(&trace_path).expect("read trace");
        let manifest_text = fs::read_to_string(rec.manifest_path()).expect("read manifest");
        assert!(!trace_text.contains(REDACTED), "trace must not redact: {trace_text}");
        assert!(!manifest_text.contains(REDACTED), "manifest must not redact: {manifest_text}");
        let manifest: Value = serde_json::from_str(&manifest_text).expect("valid manifest JSON");
        assert_eq!(manifest["meta"]["endpoint"], full_endpoint);
        assert_eq!(manifest["meta"]["prompt"], format!("打开中文目录并核对 {long_error}"));
        assert_eq!(manifest["summary"]["note"], long_error);
        assert_eq!(manifest["summary"]["url"], full_endpoint);

        let rows: Vec<Value> = trace_text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("valid JSONL line"))
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["event"], rows[0]["data"]);
        assert_eq!(rows[0]["data"]["type"], "tool.call");
        assert_eq!(rows[0]["data"]["arguments"]["text"], long_error);
        assert_eq!(rows[0]["data"]["arguments"]["url"], full_endpoint);
        assert_eq!(rows[0]["data"]["arguments"]["order_no"], "123456");
        assert_eq!(rows[1]["data"]["type"], "tool.result.submit");
        assert_eq!(rows[1]["data"]["output"], "中文输出完整保留");
        assert_eq!(rows[1]["data"]["result"]["upstream_error"]["body"], long_error);
    }

    #[cfg(unix)]
    #[test]
    fn recorder_sets_private_unix_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().expect("tempdir");
        let trace_path = dir.path().join("trace.jsonl");
        let rec = SessionRecorder::start_trace_file(&trace_path, sample_meta(), vec![])
            .expect("start trace");
        rec.finalize(json!({ "done": true }))
            .expect("finalize unix perms");
        let trace_mode = fs::metadata(&trace_path)
            .expect("trace metadata")
            .permissions()
            .mode()
            & 0o777;
        let manifest_mode = fs::metadata(rec.manifest_path())
            .expect("manifest metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(trace_mode, 0o600);
        assert_eq!(manifest_mode, 0o600);
    }

    #[test]
    fn recorder_isolates_sibling_manifests_and_surfaces_finalize_errors() {
        let dir = tempdir().expect("tempdir");
        let existing_manifest = dir.path().join("manifest.json");
        fs::write(&existing_manifest, "{\"preserve\":true}").expect("seed manifest.json");

        let trace_a = dir.path().join("run-a.jsonl");
        let trace_b = dir.path().join("run-b.jsonl");
        let rec_a = SessionRecorder::start_trace_file(&trace_a, sample_meta(), vec![])
            .expect("start trace a");
        let rec_b = SessionRecorder::start_trace_file(&trace_b, sample_meta(), vec![])
            .expect("start trace b");

        assert_eq!(rec_a.manifest_path(), dir.path().join("run-a.manifest.json"));
        assert_eq!(rec_b.manifest_path(), dir.path().join("run-b.manifest.json"));
        rec_a.record_event("session.start", json!({ "which": "a" }));
        rec_b.record_event("session.start", json!({ "which": "b" }));
        rec_a.finalize(json!({ "which": "a" })).expect("finalize a");
        rec_b.finalize(json!({ "which": "b" })).expect("finalize b");

        // Unrelated `manifest.json` must remain untouched, and both sibling manifests stay intact.
        assert_eq!(
            fs::read_to_string(&existing_manifest).expect("read existing manifest"),
            "{\"preserve\":true}"
        );
        let man_a: Value =
            serde_json::from_str(&fs::read_to_string(rec_a.manifest_path()).unwrap()).unwrap();
        let man_b: Value =
            serde_json::from_str(&fs::read_to_string(rec_b.manifest_path()).unwrap()).unwrap();
        assert_eq!(man_a["files"]["events"], "run-a.jsonl");
        assert_eq!(man_a["summary"]["which"], "a");
        assert_eq!(man_b["files"]["events"], "run-b.jsonl");
        assert_eq!(man_b["summary"]["which"], "b");

        // Simulate manifest write failure during finalize (replace companion manifest with a directory).
        let trace_fail = dir.path().join("broken.jsonl");
        let rec_fail = SessionRecorder::start_trace_file(&trace_fail, sample_meta(), vec![])
            .expect("start broken trace");
        let broken_manifest = rec_fail.manifest_path().to_path_buf();
        fs::remove_file(&broken_manifest).expect("remove initial manifest");
        fs::create_dir(&broken_manifest).expect("replace manifest path with directory");
        let err = rec_fail
            .finalize(json!({ "done": true }))
            .expect_err("manifest write failure must surface from finalize()");
        assert!(
            err.contains("Failed writing manifest"),
            "unexpected finalize error: {err}"
        );
    }

    #[test]
    fn recorder_refuses_to_overwrite_unrelated_or_colliding_derived_manifest() {
        let dir = tempdir().expect("tempdir");

        // 1. Pre-existing unrelated `experiment.manifest.json` must NOT be overwritten
        //    when the user asks to record `experiment.jsonl`.
        let foreign_manifest = dir.path().join("experiment.manifest.json");
        let foreign_bytes = "{\"existing_project\":true,\"owner\":\"user\"}\n";
        fs::write(&foreign_manifest, foreign_bytes).expect("seed unrelated manifest");

        let trace_exp = dir.path().join("experiment.jsonl");
        let err = SessionRecorder::start_trace_file(&trace_exp, sample_meta(), vec![])
            .err()
            .expect("must refuse overwriting unrelated <stem>.manifest.json");
        assert!(
            err.contains("Refusing to overwrite existing manifest"),
            "unexpected collision error: {err}"
        );
        assert_eq!(
            fs::read_to_string(&foreign_manifest).expect("read foreign manifest"),
            foreign_bytes,
            "unrelated manifest must remain byte-for-byte untouched"
        );
        assert!(
            !trace_exp.exists(),
            "trace file must not be created/truncated when derived manifest conflicts"
        );

        // 2. Recording `a.jsonl` then `a.ndjson` shares stem `a.manifest.json`:
        //    the second recording must fail closed and keep `a.manifest.json` bound to `a.jsonl`.
        let trace_a_jsonl = dir.path().join("a.jsonl");
        let rec_a = SessionRecorder::start_trace_file(&trace_a_jsonl, sample_meta(), vec![])
            .expect("start a.jsonl");
        rec_a.finalize(json!({ "run": 1 })).expect("finalize a.jsonl");
        let manifest_a_path = dir.path().join("a.manifest.json");
        let manifest_a_before = fs::read_to_string(&manifest_a_path).expect("read a.manifest.json");

        let trace_a_ndjson = dir.path().join("a.ndjson");
        let err_ndjson = SessionRecorder::start_trace_file(&trace_a_ndjson, sample_meta(), vec![])
            .err()
            .expect("must refuse overwriting another trace's derived <stem>.manifest.json");
        assert!(
            err_ndjson.contains("Refusing to overwrite existing manifest"),
            "unexpected same-stem error: {err_ndjson}"
        );
        assert_eq!(
            fs::read_to_string(&manifest_a_path).expect("re-read a.manifest.json"),
            manifest_a_before,
            "first trace manifest must stay bound to a.jsonl"
        );
        assert!(
            !trace_a_ndjson.exists(),
            "colliding second trace file must not be created"
        );

        // 3. Re-recording the exact same `a.jsonl` file is allowed because the derived manifest
        //    already belongs to `rustcua-skydive-session` and `files.events == "a.jsonl"`.
        let rec_a_again = SessionRecorder::start_trace_file(&trace_a_jsonl, sample_meta(), vec![])
            .expect("re-recording identical trace filename must succeed");
        rec_a_again
            .finalize(json!({ "run": 2 }))
            .expect("finalize re-recorded a.jsonl");
        let manifest_a_after: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_a_path).unwrap()).unwrap();
        assert_eq!(manifest_a_after["files"]["events"], "a.jsonl");
        assert_eq!(manifest_a_after["summary"]["run"], 2);
    }
}
