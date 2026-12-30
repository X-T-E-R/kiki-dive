#![cfg(feature = "voice-hub")]
//! Wave 3-A1 contract tests: offline catalog reconciliation, resumable
//! transfers, archive safety, end-to-end manager flows, local import, package
//! locking, deletion and cleanup.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kiki_dive_contract::voice_hub::*;
use kiki_dive_runtime::config::{CredentialsStore, EnvFileStore, SecretValue};
use kiki_dive_runtime::models::voice::definitions::VoiceDefinitionStore;
use kiki_dive_runtime::models::voice::receipts::{
    list_installed_receipts, write_receipt_atomic, PackageLeaseLock, VoiceStoragePaths,
};
use kiki_desktop_core::voice_models::catalog::{
    catalog_entries, catalog_for, find_catalog_entry, find_package, AC_RUNTIME_CHOICES,
    AC_RUNTIME_ID, AC_RUNTIME_REVISION, CATALOG_REVISION, HANDY_CATALOG_REVISION, HANDY_MIRROR,
    HOST_TARGET, SILERO_PACKAGE, VOCOS_PACKAGE,
};
use kiki_desktop_core::voice_models::downloader::{
    download_hf_resumable, download_resumable, extract_archive_safe, extract_gz_file,
    DownloadTimeouts, HfTransferConfig, HfTransferRequest, ResumableDownload, StopFlag,
    TransferEvent, TransferOutcome,
};
use kiki_desktop_core::voice_models::importer::{
    import_local_model, parse_header, probe_gguf_file, Compatibility, GgufError,
};
use kiki_desktop_core::voice_models::manager::{
    DownloadObserver, VoiceModelManager,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

// ═════════════════════════ helpers ═════════════════════════

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn pattern_body(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 7) % 251) as u8).collect()
}

fn pkg(id: &str, revision: &str, package_key: &str) -> PackageRef {
    PackageRef {
        id: id.to_owned(),
        revision: revision.to_owned(),
        package_key: package_key.to_owned(),
        target: HOST_TARGET.to_owned(),
    }
}

/// audio.cpp only has a runtime for this one.
const WINDOWS: &str = "win-x64";

fn windows_pkg(id: &str, revision: &str, package_key: &str) -> PackageRef {
    PackageRef {
        target: WINDOWS.to_owned(),
        ..pkg(id, revision, package_key)
    }
}

fn manager_on(target: &'static str, config_dir: &Path) -> VoiceModelManager {
    VoiceModelManager::for_target(
        config_dir.to_path_buf(),
        target,
        DownloadTimeouts::default(),
        HfTransferConfig::default(),
    )
}

fn runtime_choice_keys() -> Vec<String> {
    AC_RUNTIME_CHOICES
        .iter()
        .map(|c| format!("{AC_RUNTIME_ID}@{AC_RUNTIME_REVISION}/{c}#{WINDOWS}"))
        .collect()
}

fn sample_state() -> VoiceState {
    VoiceState {
        host_id: "host-test".to_owned(),
        revision: 2,
        session_epoch: 1,
        selection_revision: 3,
        capabilities: VoiceHostCapabilities::default(),
        bindings: vec![],
        operations: vec![],
    }
}

// ═════════════════════════ local HTTP test server ═════════════════════════

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    range: Option<String>,
    if_range: Option<String>,
    /// Which download source asked.
    source: Option<String>,
}

#[derive(Clone)]
struct ServerConfig {
    etag: String,
    honor_range: bool,
    ignore_range: bool,
    always_416: bool,
    fail_get: Option<u16>,
    chunk_size: usize,
    chunk_delay_ms: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            etag: "\"v1\"".to_owned(),
            honor_range: true,
            ignore_range: false,
            always_416: false,
            fail_get: None,
            chunk_size: 16 * 1024,
            chunk_delay_ms: 0,
        }
    }
}

struct ServerState {
    body: Vec<u8>,
    etag: String,
    honor_range: bool,
    ignore_range: bool,
    always_416: bool,
    fail_get: Option<u16>,
    chunk_size: usize,
    chunk_delay_ms: u64,
    requests: Vec<RecordedRequest>,
}

struct TestServer {
    addr: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestServer {
    fn start(body: Vec<u8>, config: ServerConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test listener");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(ServerState {
            body,
            etag: config.etag,
            honor_range: config.honor_range,
            ignore_range: config.ignore_range,
            always_416: config.always_416,
            fail_get: config.fail_get,
            chunk_size: config.chunk_size,
            chunk_delay_ms: config.chunk_delay_ms,
            requests: Vec::new(),
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let st = state.clone();
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => handle_conn(stream, &st),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            state,
            shutdown,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_conn(stream: TcpStream, state: &Arc<Mutex<ServerState>>) {
    let mut stream = stream;
    // Windows may hand back a non-blocking socket from a non-blocking listener;
    // force blocking so a request whose bytes arrive late is never dropped.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_owned();
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let range = headers.get("range").cloned();
    let if_range = headers.get("if-range").cloned();

    let (body, etag, honor_range, always_416, fail_get, chunk_size, delay) = {
        let mut st = state.lock().unwrap();
        st.requests.push(RecordedRequest {
            method: method.clone(),
            range: range.clone(),
            if_range: if_range.clone(),
            source: headers.get("x-source").cloned(),
        });
        (
            st.body.clone(),
            st.etag.clone(),
            st.honor_range && !st.ignore_range,
            st.always_416,
            st.fail_get,
            st.chunk_size.max(1),
            st.chunk_delay_ms,
        )
    };
    let total = body.len();

    if method == "GET" {
        if let Some(code) = fail_get {
            let _ = write!(
                stream,
                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.flush();
            return;
        }
    }

    let mut status: u16 = 200;
    let mut start = 0usize;
    let mut content_range: Option<String> = None;
    if method != "HEAD" && range.is_some() {
        if always_416 {
            let _ = write!(
                stream,
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.flush();
            return;
        }
        if honor_range {
            let spec = range.as_deref().unwrap_or("");
            let start_opt = spec
                .trim()
                .strip_prefix("bytes=")
                .and_then(|s| s.split('-').next())
                .and_then(|s| s.parse::<usize>().ok());
            if let Some(s) = start_opt {
                if s >= total {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.flush();
                    return;
                }
                start = s;
                status = 206;
                content_range = Some(format!("bytes {s}-{}/{}", total - 1, total));
            }
        }
    }
    let slice = &body[start..total];
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nETag: {etag}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n",
        if status == 206 { "Partial Content" } else { "OK" },
        slice.len()
    );
    if let Some(cr) = &content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    if method == "HEAD" {
        let _ = stream.flush();
        return;
    }
    for chunk in slice.chunks(chunk_size) {
        if stream.write_all(chunk).is_err() {
            break;
        }
        let _ = stream.flush();
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
    }
    let _ = stream.flush();
}

// ═════════════════════════ Hugging Face mock server (hf-hub protocol) ═════════════════════════

#[derive(Clone, Debug)]
struct HfRecordedRequest {
    method: String,
    path: String,
    range: Option<String>,
    authorization: Option<String>,
    status: u16,
}

#[derive(Clone)]
struct HfMockConfig {
    repo: String,
    path: String,
    revision: String,
    body: Vec<u8>,
    /// Additional files served from the same repo/revision (sibling quantizations).
    extra_files: Vec<(String, Vec<u8>)>,
    chunk_size: usize,
    chunk_delay_ms: u64,
    fail_status: Option<u16>,
    /// Optional filename whose first `Range: bytes=0-0` metadata probe hangs without sending
    /// response headers (until server shutdown or 15s), plus a flag flipped once received.
    hang_metadata_for: Option<(String, Arc<AtomicBool>)>,
}

impl HfMockConfig {
    fn new(repo: &str, path: &str, revision: &str, body: Vec<u8>) -> Self {
        Self {
            repo: repo.to_owned(),
            path: path.to_owned(),
            revision: revision.to_owned(),
            body,
            extra_files: Vec::new(),
            chunk_size: 8 * 1024,
            chunk_delay_ms: 0,
            fail_status: None,
            hang_metadata_for: None,
        }
    }
}

#[derive(Clone)]
struct HfMockFile {
    path: String,
    body: Vec<u8>,
    sha256: String,
}

struct HfMockState {
    repo: String,
    revision: String,
    files: Vec<HfMockFile>,
    chunk_size: usize,
    chunk_delay_ms: u64,
    fail_status: Option<u16>,
    hang_metadata_for: Option<(String, Arc<AtomicBool>)>,
    shutdown: Arc<AtomicBool>,
    requests: Vec<HfRecordedRequest>,
}

struct HfMockServer {
    addr: SocketAddr,
    state: Arc<Mutex<HfMockState>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HfMockServer {
    fn start(config: HfMockConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind hf mock listener");
        listener
            .set_nonblocking(true)
            .expect("nonblocking hf mock listener");
        let addr = listener.local_addr().expect("hf mock local addr");
        let mut files = vec![HfMockFile {
            path: config.path,
            sha256: sha256_hex(&config.body),
            body: config.body,
        }];
        for (path, body) in config.extra_files {
            files.push(HfMockFile {
                path,
                sha256: sha256_hex(&body),
                body,
            });
        }
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(HfMockState {
            repo: config.repo,
            revision: config.revision,
            files,
            chunk_size: config.chunk_size.max(1),
            chunk_delay_ms: config.chunk_delay_ms,
            fail_status: config.fail_status,
            hang_metadata_for: config.hang_metadata_for,
            shutdown: Arc::clone(&shutdown),
            requests: Vec::new(),
        }));
        let st = state.clone();
        let sd = shutdown.clone();
        let handle = std::thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let st = st.clone();
                        std::thread::spawn(move || handle_hf_conn(stream, &st));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            state,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<HfRecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl Drop for HfMockServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_hf_error(stream: &mut TcpStream, status: u16) {
    let reason = if status == 404 { "Not Found" } else { "Error" };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = stream.flush();
}

fn handle_hf_conn(mut stream: TcpStream, state: &Arc<Mutex<HfMockState>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_owned();
    let request_path = parts[1].to_owned();
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let range = headers.get("range").cloned();
    let authorization = headers.get("authorization").cloned();

    let (repo, revision, files, chunk_size, delay, fail_status) = {
        let st = state.lock().unwrap();
        (
            st.repo.clone(),
            st.revision.clone(),
            st.files.clone(),
            st.chunk_size.max(1),
            st.chunk_delay_ms,
            st.fail_status,
        )
    };

    let record = |status: u16| {
        state.lock().unwrap().requests.push(HfRecordedRequest {
            method: method.clone(),
            path: request_path.clone(),
            range: range.clone(),
            authorization: authorization.clone(),
            status,
        });
    };

    if method != "GET" {
        record(405);
        write_hf_error(&mut stream, 405);
        return;
    }
    if let Some(code) = fail_status {
        record(code);
        write_hf_error(&mut stream, code);
        return;
    }

    let (path_only, query) = request_path
        .split_once('?')
        .unwrap_or((request_path.as_str(), ""));
    if path_only.starts_with("/api/models/") {
        let valid = query.contains("blobs=true")
            && path_only.contains("/revision/")
            && path_only.contains(&format!("/api/models/{}/revision/", repo));
        if !valid {
            record(404);
            write_hf_error(&mut stream, 404);
            return;
        }
        let siblings: Vec<serde_json::Value> = files
            .iter()
            .map(|file| {
                let total = file.body.len();
                serde_json::json!({
                    "rfilename": file.path,
                    "size": total,
                    "lfs": { "sha256": file.sha256, "size": total }
                })
            })
            .collect();
        let json = serde_json::json!({
            "sha": revision,
            "siblings": siblings
        })
        .to_string();
        record(200);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            json.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.flush();
        return;
    }

    let parsed = path_only.find("/resolve/").and_then(|idx| {
        let repo_part = path_only.get(1..idx)?;
        let rest = path_only.get(idx + "/resolve/".len()..)?;
        let (rev, file) = rest.split_once('/')?;
        Some((repo_part, rev, file))
    });
    let Some((repo_part, rev, file)) = parsed else {
        record(404);
        write_hf_error(&mut stream, 404);
        return;
    };
    if repo_part != repo || rev != revision {
        record(404);
        write_hf_error(&mut stream, 404);
        return;
    }
    let Some(file_entry) = files.iter().find(|entry| entry.path == file) else {
        record(404);
        write_hf_error(&mut stream, 404);
        return;
    };
    let hang_match = {
        let st = state.lock().unwrap();
        st.hang_metadata_for
            .as_ref()
            .filter(|(target, _)| target == file)
            .map(|(_, flag)| (Arc::clone(flag), Arc::clone(&st.shutdown)))
    };
    if let Some((seen_flag, shutdown_flag)) = hang_match
        && range.as_deref().map(str::trim) == Some("bytes=0-0")
    {
        record(0);
        seen_flag.store(true, Ordering::SeqCst);
        let started = Instant::now();
        while !shutdown_flag.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    let body = &file_entry.body;
    let sha256 = &file_entry.sha256;
    let total = body.len();

    let (start, end, status) = match range
        .as_deref()
        .and_then(|r| r.trim().strip_prefix("bytes="))
    {
        Some(spec) => {
            let (start_s, end_s) = spec.split_once('-').unwrap_or((spec, ""));
            let start = start_s.trim().parse::<usize>().unwrap_or(0);
            if total == 0 || start >= total {
                record(416);
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.flush();
                return;
            }
            let mut end = end_s
                .trim()
                .parse::<usize>()
                .map(|e| e.min(total - 1))
                .unwrap_or(total - 1);
            if end < start {
                end = start;
            }
            (start, end, 206u16)
        }
        None => (0, total.saturating_sub(1), 200u16),
    };
    let len = end - start + 1;
    record(status);
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{end}/{total}\r\nx-repo-commit: {revision}\r\netag: \"{sha256}\"\r\nx-linked-size: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
        if status == 206 { "Partial Content" } else { "OK" }
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let slice = &body[start..=end];
    for chunk in slice.chunks(chunk_size) {
        if stream.write_all(chunk).is_err() {
            return;
        }
        let _ = stream.flush();
        if delay > 0 && end > start {
            std::thread::sleep(Duration::from_millis(delay));
        }
    }
    let _ = stream.flush();
}

fn range_start(range: &str) -> Option<u64> {
    let spec = range.trim().strip_prefix("bytes=")?;
    spec.split('-').next()?.trim().parse().ok()
}

fn sync_part_committed(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    if bytes.len() < 8 {
        return None;
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[bytes.len() - 8..]);
    Some(u64::from_le_bytes(raw))
}

fn data_range_requests<'a>(
    requests: &'a [HfRecordedRequest],
    path_suffix: &str,
) -> Vec<&'a HfRecordedRequest> {
    requests
        .iter()
        .filter(|r| {
            r.path.ends_with(path_suffix)
                && r.range
                    .as_deref()
                    .is_some_and(|range| range != "bytes=0-0")
        })
        .collect()
}

fn collect_all_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

fn collect_sync_parts(root: &Path) -> Vec<PathBuf> {
    collect_all_files(root)
        .into_iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".sync.part"))
        })
        .collect()
}

// ═════════════════════════ catalog tests ═════════════════════════

#[test]
fn catalog_reconciles_handy_transcribe_cpp_asr_models() {
    let raw: Value = serde_json::from_str(include_str!("../src/voice_models/handy_catalog.json"))
        .expect("handy_catalog.json parses");
    let models = raw["models"].as_array().expect("models array");
    let asr: Vec<&Value> = models.iter().filter(|m| m["role"] == "asr").collect();
    assert_eq!(asr.len(), 78, "Handy ASR model count");
    let families: std::collections::BTreeSet<&str> = asr
        .iter()
        .map(|m| m["family"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(families.len(), 19, "Handy ASR family count");
    let total_files: usize = asr
        .iter()
        .map(|m| m["files"].as_object().map(|f| f.len()).unwrap_or(0))
        .sum();
    assert_eq!(total_files, 415, "Handy ASR file count");
    let mut expected_ids: Vec<String> = asr
        .iter()
        .map(|m| format!("tc:{}", m["id"].as_str().unwrap()))
        .collect();
    expected_ids.sort();

    let entries = catalog_entries();
    let tc_entries: Vec<&ModelCatalogEntry> = entries
        .iter()
        .filter(|e| e.engine == "transcribe_cpp")
        .collect();
    assert_eq!(tc_entries.len(), 78);
    let mut actual_ids: Vec<String> = tc_entries.iter().map(|e| e.id.clone()).collect();
    actual_ids.sort();
    assert_eq!(actual_ids, expected_ids);
    assert_eq!(HANDY_CATALOG_REVISION, "da0efb5");

    for model in &asr {
        let id = format!("tc:{}", model["id"].as_str().unwrap());
        let entry = find_catalog_entry(&id).unwrap_or_else(|| panic!("missing entry {id}"));
        assert_eq!(entry.revision, "da0efb5");
        assert_eq!(entry.kind, CatalogEntryKind::Asr);
        assert_eq!(entry.engine, "transcribe_cpp");
        assert_eq!(entry.targets, vec![HOST_TARGET.to_owned()]);
        assert_eq!(entry.hardware, vec!["cpu".to_owned(), "vulkan".to_owned()]);
        let quant = model["quant"].as_str().unwrap();
        assert_eq!(entry.default_package, quant);
        let files = model["files"].as_object().unwrap();
        assert_eq!(entry.packages.len(), files.len());
        let default_pkg = entry
            .packages
            .iter()
            .find(|p| p.key == quant)
            .unwrap_or_else(|| panic!("default quant {quant} missing for {id}"));
        let default_file = &files[quant];
        let artifact = &default_pkg.sources[0];
        assert_eq!(default_pkg.quant.as_deref(), Some(quant));
        assert_eq!(default_pkg.format, "gguf");
        assert_eq!(artifact.install_as, default_file["filename"].as_str().unwrap());
        assert_eq!(
            artifact.bytes,
            Some(default_file["size"].as_u64().unwrap())
        );
        assert_eq!(
            artifact.sha256.as_deref(),
            Some(default_file["sha256"].as_str().unwrap().to_ascii_lowercase().as_str())
        );
        match &artifact.source {
            Origin::Hf {
                repo,
                revision,
                path,
                ..
            } => {
                assert_eq!(repo, model["repository"].as_str().unwrap());
                assert_eq!(revision, model["revision"].as_str().unwrap());
                assert_eq!(path, default_file["filename"].as_str().unwrap());
            }
            other => panic!("unexpected default source: {other:?}"),
        }
        assert_eq!(artifact.mirrors.len(), 1);
        match &artifact.mirrors[0] {
            Origin::Url { source_ref, path } => {
                assert_eq!(source_ref, HANDY_MIRROR);
                let expected_path = format!(
                    "{}/{}/{}",
                    model["repository"].as_str().unwrap(),
                    model["revision"].as_str().unwrap(),
                    default_file["filename"].as_str().unwrap()
                );
                assert_eq!(path.as_deref(), Some(expected_path.as_str()));
            }
            other => panic!("unexpected mirror: {other:?}"),
        }
        // Every package carries a non-empty generated/editorial description.
        assert!(
            entry.description.as_deref().is_some_and(|d| !d.trim().is_empty()),
            "description missing for {id}"
        );
        // Files are ordered largest first.
        let sizes: Vec<u64> = entry
            .packages
            .iter()
            .map(|p| p.sources[0].bytes.unwrap_or(0))
            .collect();
        let mut sorted = sizes.clone();
        sorted.sort_by(|a, b| b.cmp(a));
        assert_eq!(sizes, sorted, "packages not sorted descending for {id}");
        assert_eq!(default_pkg.layout.get("model"), Some(&LayoutEntry::Single(default_file["filename"].as_str().unwrap().to_owned())));
        assert_eq!(default_pkg.load.get("architecture").and_then(Value::as_str), model["family"].as_str());
    }

    // Byte-exact anchors called out by the catalog audit.
    let qwen_06 = find_catalog_entry("tc:Qwen3-ASR-0.6B").expect("Qwen3-ASR-0.6B");
    let pkg_06 = qwen_06.packages.iter().find(|p| p.key == "Q8_0").unwrap();
    let art_06 = &pkg_06.sources[0];
    assert_eq!(art_06.bytes, Some(850_423_456));
    assert_eq!(
        art_06.sha256.as_deref(),
        Some("f081b2d5e23bd669d92cc331d722a8a0681943b8e6f34b48996fd5c319b5acd8")
    );
    let qwen_17 = find_catalog_entry("tc:Qwen3-ASR-1.7B").expect("Qwen3-ASR-1.7B");
    let pkg_17 = qwen_17.packages.iter().find(|p| p.key == "Q8_0").unwrap();
    let art_17 = &pkg_17.sources[0];
    assert_eq!(art_17.bytes, Some(2_185_030_624));
    assert_eq!(
        art_17.sha256.as_deref(),
        Some("9a0d81792dfea2d5f278b8a63deb3ea6e02139ce42c2301f32ea19c4f77526b7")
    );
    // Qwen3-ASR-0.6B is ranked 9, not recommended; the top-ranked model is recommended.
    assert_eq!(qwen_06.recommended_rank, Some(9));
    assert!(!qwen_06.recommended);
    assert_eq!(qwen_17.recommended_rank, None);
    assert!(!qwen_17.recommended);
    let top = find_catalog_entry("tc:parakeet-unified-en-0.6b").expect("rank-1 model");
    assert_eq!(top.recommended_rank, Some(1));
    assert!(top.recommended);
}

#[test]
fn catalog_sherpa_anchors() {
    let xasr = find_catalog_entry("sherpa:x-asr-zh-en-480-punct").expect("x-asr entry");
    assert_eq!(xasr.revision, "2026-06-05");
    assert_eq!(xasr.kind, CatalogEntryKind::Asr);
    assert_eq!(xasr.engine, "sherpa");
    assert_eq!(xasr.default_package, "int8");
    assert_eq!(xasr.recommended_rank, Some(1));
    assert!(xasr.recommended);
    assert_eq!(xasr.capabilities.input, InputCapability::Online);
    assert!(xasr.capabilities.requires.iter().any(|r| r == "silero_vad"));
    let xpkg = xasr.packages.iter().find(|p| p.key == "int8").unwrap();
    assert_eq!(xpkg.requires, vec![format!("{SILERO_PACKAGE}#{HOST_TARGET}")]);
    let xart = &xpkg.sources[0];
    assert_eq!(xart.archive, ArchiveKind::TarBz2);
    assert_eq!(xart.install_as, ".");
    assert_eq!(xart.bytes, Some(133_895_136));
    assert_eq!(xart.expanded_bytes, Some(170_272_292));
    assert_eq!(
        xart.sha256.as_deref(),
        Some("fa5f63d618e5a01526e275a358bb7772e403f84808a4769fba52cffd8160bf74")
    );
    match &xart.source {
        Origin::Release {
            repo,
            tag,
            asset_id,
            asset,
        } => {
            assert_eq!(repo, "k2-fsa/sherpa-onnx");
            assert_eq!(tag, "asr-models");
            assert_eq!(asset_id, "460926925");
            assert_eq!(
                asset,
                "sherpa-onnx-x-asr-480ms-streaming-zipformer-transducer-zh-en-punct-int8-2026-06-05.tar.bz2"
            );
        }
        other => panic!("unexpected x-asr source: {other:?}"),
    }
    assert_eq!(xpkg.layout.get("encoder"), Some(&LayoutEntry::Single("encoder.int8.onnx".into())));
    assert_eq!(xpkg.layout.get("decoder"), Some(&LayoutEntry::Single("decoder.onnx".into())));
    assert_eq!(xpkg.layout.get("joiner"), Some(&LayoutEntry::Single("joiner.int8.onnx".into())));
    assert_eq!(xpkg.layout.get("tokens"), Some(&LayoutEntry::Single("tokens.txt".into())));
    assert_eq!(xpkg.layout.get("bpe"), Some(&LayoutEntry::Single("bpe.model".into())));
    let found = find_package(xasr, &pkg("sherpa:x-asr-zh-en-480-punct", "2026-06-05", "int8"));
    assert!(found.is_some());
    assert!(find_package(xasr, &pkg("sherpa:x-asr-zh-en-480-punct", "bad-rev", "int8")).is_none());

    let silero = find_catalog_entry("sherpa:silero-vad").expect("silero entry");
    assert_eq!(silero.revision, "2024-02-23");
    assert_eq!(silero.kind, CatalogEntryKind::Asset);
    let spkg = silero.packages.iter().find(|p| p.key == "default").unwrap();
    let sart = &spkg.sources[0];
    assert_eq!(sart.bytes, Some(643_854));
    assert_eq!(
        sart.sha256.as_deref(),
        Some("9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6")
    );
    assert_eq!(spkg.layout.get("vad"), Some(&LayoutEntry::Single("silero_vad.onnx".into())));
    assert_eq!(
        pkg("sherpa:silero-vad", "2024-02-23", "default").canonical_key(),
        format!("{SILERO_PACKAGE}#{HOST_TARGET}")
    );

    // MeloTTS HF int8 package (7 pinned files) + archive package.
    let melo = find_catalog_entry("sherpa:melo-tts-zh-en").expect("melo entry");
    assert_eq!(melo.kind, CatalogEntryKind::Tts);
    assert_eq!(melo.revision, "a0d5c6a264c0ef92d70d8661d8cc502d79627cd6");
    assert_eq!(melo.default_package, "int8");
    let int8 = melo.packages.iter().find(|p| p.key == "int8").unwrap();
    assert_eq!(int8.sources.len(), 7);
    let model_art = int8.sources.iter().find(|a| a.role == "model").unwrap();
    assert_eq!(model_art.bytes, Some(53_517_430));
    assert_eq!(
        model_art.sha256.as_deref(),
        Some("f085f5079e05f039b800aeb542f5253c26a303211b0c6465d0d9387977855a63")
    );
    match &model_art.source {
        Origin::Hf {
            repo,
            revision,
            path,
            ..
        } => {
            assert_eq!(repo, "csukuangfj/vits-melo-tts-zh_en");
            assert_eq!(revision, "a0d5c6a264c0ef92d70d8661d8cc502d79627cd6");
            assert_eq!(path, "model.int8.onnx");
        }
        other => panic!("unexpected melo source: {other:?}"),
    }
    let archive = melo.packages.iter().find(|p| p.key == "archive").unwrap();
    let aart = &archive.sources[0];
    assert_eq!(aart.archive, ArchiveKind::TarBz2);
    assert_eq!(aart.bytes, Some(167_218_472));
    assert_eq!(aart.expanded_bytes, Some(192_075_813));
    assert_eq!(
        aart.sha256.as_deref(),
        Some("826530766943389dad1512371db97997f51676922039268178105d79b5db8217")
    );

    // Kokoro multi-lang (FP32 default, zero espeak) + lexicon-backed Piper zh anchors.
    let kokoro = find_catalog_entry("sherpa:kokoro-multi-lang-v1_1").expect("kokoro entry");
    assert_eq!(kokoro.default_package, "fp32");
    assert!(kokoro.recommended);
    assert_eq!(kokoro.recommended_rank, Some(1));
    assert!(!kokoro.capabilities.features.iter().any(|f| f == "espeak"));
    let kfp32 = kokoro.packages.iter().find(|p| p.key == "fp32").unwrap();
    let kfp32_art = &kfp32.sources[0];
    assert_eq!(kfp32_art.bytes, Some(364_828_737));
    assert_eq!(kfp32_art.expanded_bytes, Some(426_586_748));
    assert_eq!(
        kfp32_art.sha256.as_deref(),
        Some("6875844c082121da6e448dcb1e7f22f579042589e48611907a7d4913e88bed62")
    );
    assert_eq!(kfp32.layout.get("model"), Some(&LayoutEntry::Single("model.onnx".into())));
    assert_eq!(kfp32.layout.get("voices"), Some(&LayoutEntry::Single("voices.bin".into())));
    assert!(!kfp32.layout.contains_key("espeak"));

    let kpkg = kokoro.packages.iter().find(|p| p.key == "int8").unwrap();
    let kart = &kpkg.sources[0];
    assert_eq!(kart.bytes, Some(147_082_503));
    assert_eq!(
        kart.sha256.as_deref(),
        Some("6ea79a9e7384721688b715d0fd4075a057559ca98e82b17760ead993918c777c")
    );
    assert_eq!(kpkg.layout.get("model"), Some(&LayoutEntry::Single("model.int8.onnx".into())));
    assert_eq!(kpkg.layout.get("voices"), Some(&LayoutEntry::Single("voices.bin".into())));
    assert!(!kpkg.layout.contains_key("espeak"));

    assert!(find_catalog_entry("sherpa:piper-zh_CN-huayan-medium").is_none());
    assert!(find_catalog_entry("sherpa:piper-en_US-amy-low").is_none());
    let piper_zh = find_catalog_entry("sherpa:piper-zh_CN-chaowen-medium").expect("piper chaowen");
    assert_ne!(piper_zh.license.as_deref(), Some("MIT"));
    let ppkg = piper_zh.packages.iter().find(|p| p.key == "default").unwrap();
    let part = &ppkg.sources[0];
    assert_eq!(part.bytes, Some(60_443_846));
    assert_eq!(part.expanded_bytes, Some(65_502_597));
    assert_eq!(
        part.sha256.as_deref(),
        Some("1b69bdcf10bb6331c7f8a7591940febeb175c6bb86caa3802d96531f8e4ad211")
    );
    assert_eq!(
        ppkg.layout.get("model"),
        Some(&LayoutEntry::Single("zh_CN-chaowen-medium.onnx".into()))
    );
    assert_eq!(ppkg.layout.get("lexicon"), Some(&LayoutEntry::Single("lexicon.txt".into())));
    assert!(!ppkg.layout.contains_key("espeak"));

    let piper_xy = find_catalog_entry("sherpa:piper-zh_CN-xiao_ya-medium").expect("piper xiao_ya");
    assert_ne!(piper_xy.license.as_deref(), Some("MIT"));
    assert_eq!(
        piper_xy.packages[0].sources[0].expanded_bytes,
        Some(65_502_758)
    );

    // Matcha models require the shared Vocos vocoder package.
    let matcha = find_catalog_entry("sherpa:matcha-icefall-zh-en").expect("matcha zh-en");
    let mpkg = matcha.packages.iter().find(|p| p.key == "icefall").unwrap();
    assert_eq!(
        mpkg.requires,
        vec![format!("{VOCOS_PACKAGE}#{HOST_TARGET}")]
    );
    let vocos = find_catalog_entry("sherpa:vocos-22khz-univ").expect("vocos entry");
    assert_eq!(vocos.kind, CatalogEntryKind::Asset);
    assert_eq!(vocos.packages[0].sources[0].bytes, Some(53_884_024));
}

#[test]
fn catalog_ac_runtime_and_qwen3_tts_anchors() {
    let find_catalog_entry = |id: &str| catalog_for(WINDOWS).iter().find(|entry| entry.id == id);
    let runtime = find_catalog_entry(AC_RUNTIME_ID).expect("ac runtime entry");
    assert_eq!(runtime.revision, AC_RUNTIME_REVISION);
    assert_eq!(runtime.kind, CatalogEntryKind::Runtime);
    assert_eq!(runtime.engine, "audio_cpp");
    assert_eq!(runtime.default_package, "cpu");
    let keys: Vec<&str> = runtime.packages.iter().map(|p| p.key.as_str()).collect();
    assert_eq!(keys, AC_RUNTIME_CHOICES.to_vec());
    let expected_choices = runtime_choice_keys();
    assert_eq!(runtime.targets, vec![WINDOWS.to_owned()]);

    let cpu = runtime.packages.iter().find(|p| p.key == "cpu").unwrap();
    let cpu_art = &cpu.sources[0];
    assert_eq!(cpu_art.archive, ArchiveKind::Zip);
    assert_eq!(cpu_art.install_as, ".");
    assert_eq!(cpu_art.bytes, Some(40_423_811));
    assert_eq!(cpu_art.expanded_bytes, Some(97_532_147));
    assert_eq!(
        cpu_art.sha256.as_deref(),
        Some("a1c073ad7432b6be30cea5c0067faeb474f53464fcc0bbc9a615c4bb1debfd52")
    );
    match &cpu_art.source {
        Origin::Release {
            repo,
            tag,
            asset_id,
            asset,
        } => {
            assert_eq!(repo, "0xShug0/audio.cpp");
            assert_eq!(tag, "v0.9.9");
            assert_eq!(asset_id, "918398671");
            assert_eq!(asset, "audio-v0.9.9-bin-windows-x64-cpu.zip");
        }
        other => panic!("unexpected runtime source: {other:?}"),
    }
    assert_eq!(cpu.layout.get("server"), Some(&LayoutEntry::Single("audiocpp_server.exe".into())));
    assert_eq!(cpu.layout.get("cli"), Some(&LayoutEntry::Single("audiocpp_cli.exe".into())));
    assert_eq!(cpu.layout.get("gguf"), Some(&LayoutEntry::Single("audiocpp_gguf.exe".into())));

    let vulkan = runtime.packages.iter().find(|p| p.key == "vulkan").unwrap();
    assert_eq!(vulkan.sources[0].bytes, Some(92_304_926));
    assert_eq!(vulkan.sources[0].expanded_bytes, Some(270_549_235));
    assert_eq!(
        vulkan.sources[0].sha256.as_deref(),
        Some("5e85e515f4d0e61bc4ed531633ace5c424e9ff502e826f8a1d202cba3dd91d2b")
    );
    let cuda124 = runtime.packages.iter().find(|p| p.key == "cuda12.4").unwrap();
    assert_eq!(cuda124.sources.len(), 2);
    assert_eq!(cuda124.sources[0].bytes, Some(479_185_945));
    assert_eq!(cuda124.sources[0].expanded_bytes, Some(1_252_399_219));
    assert_eq!(cuda124.sources[1].bytes, Some(607_273_675));
    assert_eq!(cuda124.sources[1].expanded_bytes, Some(865_923_072));
    let cuda133 = runtime.packages.iter().find(|p| p.key == "cuda13.3").unwrap();
    assert_eq!(cuda133.sources.len(), 2);
    assert_eq!(cuda133.sources[0].bytes, Some(289_479_192));
    assert_eq!(cuda133.sources[1].bytes, Some(575_457_454));

    // Qwen3-TTS 1.7B CustomVoice matches the contract sample identity.
    let qwen = find_catalog_entry("ac:qwen3_tts/1.7b-customvoice").expect("qwen tts entry");
    assert_eq!(qwen.revision, "3992b70f14da9eea86d85097c0105619177096c2");
    assert_eq!(qwen.kind, CatalogEntryKind::Tts);
    assert_eq!(qwen.engine, "audio_cpp");
    assert_eq!(qwen.default_package, "Q8_0");
    assert_eq!(qwen.targets, vec!["win-x64".to_owned()]);
    assert_eq!(qwen.capabilities.output, OutputCapability::PcmStream);
    assert!(qwen.capabilities.voices.as_ref().is_some_and(|v| v.iter().any(|x| x == "vivian")));
    let q8 = qwen.packages.iter().find(|p| p.key == "Q8_0").unwrap();
    assert_eq!(q8.runtime_choices.len(), 6);
    assert_eq!(q8.runtime_choices, expected_choices);
    assert_eq!(q8.sources.len(), 1);
    let qart = &q8.sources[0];
    assert_eq!(qart.bytes, Some(2_817_055_200));
    assert_eq!(
        qart.sha256.as_deref(),
        Some("c8ac3f94b6e73f137c0e7ecc9270bc8faec7a476ff799b87e48844d1d0987ac3")
    );
    match &qart.source {
        Origin::Hf {
            repo,
            revision,
            path,
            ..
        } => {
            assert_eq!(repo, "audio-cpp/audio.cpp-gguf");
            assert_eq!(revision, "3992b70f14da9eea86d85097c0105619177096c2");
            assert_eq!(path, "Qwen3-TTS-12Hz-1.7B-CustomVoice-GGUF/qwen3-tts-12hz-1.7b-customvoice-q8_0.gguf");
        }
        other => panic!("unexpected AC TTS source: {other:?}"),
    }
    assert_eq!(q8.layout.get("model"), Some(&LayoutEntry::Single("qwen3-tts-12hz-1.7b-customvoice-q8_0.gguf".into())));
    assert_eq!(q8.load.get("architecture").and_then(Value::as_str), Some("qwen3_tts"));

    // 0.6B CustomVoice is pinned to the official spec's separate repo/revision.
    let q06 = find_catalog_entry("ac:qwen3_tts/0.6b-customvoice").expect("qwen 0.6b customvoice");
    assert_eq!(q06.revision, "ebba44113306dc996012876fda7ea0f0bd21b8f0");
    assert_eq!(q06.default_package, "Q8_0");
    let p06 = q06.packages.iter().find(|p| p.key == "Q8_0").unwrap();
    assert_eq!(p06.sources[0].bytes, Some(1_710_439_392));
    assert_eq!(
        p06.sources[0].sha256.as_deref(),
        Some("7ab6102b0192cc140473334ff69eaabb862b78e3472ee824419092f21859416d")
    );
    match &p06.sources[0].source {
        Origin::Hf { repo, revision, .. } => {
            assert_eq!(repo, "estebanstifli/audio.cpp-gguf");
            assert_eq!(revision, "ebba44113306dc996012876fda7ea0f0bd21b8f0");
        }
        other => panic!("unexpected 0.6b customvoice source: {other:?}"),
    }
    let bf16 = q06.packages.iter().find(|p| p.key == "BF16").unwrap();
    assert_eq!(bf16.sources[0].bytes, Some(2_157_329_440));
    assert_eq!(
        bf16.sources[0].sha256.as_deref(),
        Some("c041b152d35ea5f6c107fae4319d04e04bada3b3d1b23ea8c3fc7cf90089196e")
    );

    // Entry census: 78 transcribe.cpp ASR + 1 runtime + 49 audio.cpp TTS + 20 sherpa (zero espeak-only entries).
    let ac_tts = catalog_entries()
        .iter()
        .filter(|e| e.engine == "audio_cpp" && e.kind == CatalogEntryKind::Tts)
        .count();
    assert_eq!(ac_tts, 49);
    let sherpa = catalog_entries().iter().filter(|e| e.engine == "sherpa").count();
    assert_eq!(sherpa, 20);
    let ids: std::collections::HashSet<&str> = catalog_entries().iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids.len(), catalog_entries().len(), "catalog ids must be unique");
}

#[test]
fn the_catalogue_is_for_the_machine_it_runs_on() {
    let tmp = tempfile::tempdir().unwrap();
    let mac = manager_on("macos-arm64", tmp.path());
    let entries = mac.entries();
    let find = |id: &str| entries.iter().find(|entry| entry.id == id).unwrap();

    let asr = find("sherpa:x-asr-zh-en-480-punct");
    assert_eq!(mac.unavailable_reason(asr), None, "a model runs everywhere");
    assert_eq!(asr.packages[0].requires, vec![format!("{SILERO_PACKAGE}#macos-arm64")]);

    let runtime = find(AC_RUNTIME_ID);
    let reason = mac.unavailable_reason(runtime).expect("there is no such runtime");
    assert!(reason.contains("Apple 芯片的 Mac"), "{reason}");
    let needs_runtime = find("ac:qwen3_tts/1.7b-customvoice");
    assert!(needs_runtime.packages.iter().all(|package| package.runtime_choices.is_empty()));

    for target in ["macos-arm64", WINDOWS] {
        let refused = mac
            .plan_download(&PlanVoiceDownloadRequest {
                package: PackageRef {
                    target: target.to_owned(),
                    ..pkg(AC_RUNTIME_ID, AC_RUNTIME_REVISION, "cpu")
                },
                runtime: None,
                source_ref: None,
            })
            .expect_err("a Windows program is never fetched to a Mac");
        assert!(["unsupported_platform", "invalid_input"].contains(&refused.code.as_str()), "{refused:?}");
    }

    let windows = manager_on(WINDOWS, tmp.path());
    assert_eq!(windows.unavailable_reason(runtime), None);
}

// ═════════════════════════ planning tests ═════════════════════════

fn fake_receipt(dir: &Path, package: &PackageRef) -> InstalledPackageReceipt {
    InstalledPackageReceipt {
        package: package.clone(),
        engine: "sherpa".to_owned(),
        kind: CatalogEntryKind::Asset,
        name: package.id.clone(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 1,
        root_path: dir.to_string_lossy().into_owned(),
        total_bytes: 643_854,
        expanded_bytes: 643_854,
        files: vec![],
        layout: BTreeMap::new(),
        dependencies: vec![],
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: None,
    }
}

#[test]
fn plan_resolves_sherpa_dependencies_and_reuses_installed_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());
    let xasr = pkg("sherpa:x-asr-zh-en-480-punct", "2026-06-05", "int8");
    let silero = pkg("sherpa:silero-vad", "2024-02-23", "default");

    let plan = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: xasr.clone(),
            runtime: None,
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan.missing.len(), 2);
    let missing_ids: Vec<&str> = plan.missing.iter().map(|m| m.package.id.as_str()).collect();
    assert!(missing_ids.contains(&"sherpa:silero-vad"));
    assert!(missing_ids.contains(&"sherpa:x-asr-zh-en-480-punct"));
    assert_eq!(plan.missing[0].package, silero, "dependency must precede dependent");
    assert_eq!(plan.missing[1].package, xasr);
    assert!(plan.reused.is_empty());
    assert_eq!(plan.new_download_bytes, Some(133_895_136 + 643_854));
    assert_eq!(plan.new_download_bytes, Some(134_538_990));
    assert_eq!(plan.expanded_bytes, Some(170_272_292 + 643_854));
    assert_eq!(plan.expanded_bytes, Some(170_916_146));
    assert_eq!(plan.peak_temp_bytes, Some(305_455_136));
    assert!(plan.missing_runtime_choices.is_empty());
    assert_eq!(
        Path::new(&plan.target_dir).file_name().and_then(|s| s.to_str()),
        Some(VoiceStoragePaths::safe_package_key(&xasr).as_str())
    );
    assert!(plan.available_disk_bytes.is_none_or(|b| b > 0));

    // Once Silero's receipt exists, the plan reuses it and only fetches X-ASR.
    let silero_root = tmp.path().join("fake-silero");
    fs::create_dir_all(&silero_root).unwrap();
    write_receipt_atomic(tmp.path(), &fake_receipt(&silero_root, &silero)).unwrap();
    let plan2 = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: xasr.clone(),
            runtime: None,
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan2.missing.len(), 1);
    assert_eq!(plan2.missing[0].package, xasr);
    assert_eq!(plan2.missing[0].download_bytes, Some(133_895_136));
    assert_eq!(plan2.missing[0].expanded_bytes, Some(170_272_292));
    assert_eq!(plan2.reused.len(), 1);
    assert_eq!(plan2.reused[0].package, silero);
    assert!(plan2.reused[0].already_installed);
    assert_eq!(plan2.new_download_bytes, Some(133_895_136));
    assert_eq!(plan2.expanded_bytes, Some(170_272_292));
    assert_eq!(plan2.peak_temp_bytes, Some(304_167_428));

    // Validation errors.
    let bad_target = PackageRef {
        id: xasr.id.clone(),
        revision: xasr.revision.clone(),
        package_key: xasr.package_key.clone(),
        target: "another-machine".to_owned(),
    };
    let err = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: bad_target,
            runtime: None,
            source_ref: None,
        })
        .unwrap_err();
    assert_eq!(err.code, "invalid_input");
    assert_eq!(err.field.as_deref(), Some("target"));
    let err = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: pkg("sherpa:does-not-exist", "1", "default"),
            runtime: None,
            source_ref: None,
        })
        .unwrap_err();
    assert_eq!(err.code, "not_found");
}

#[test]
fn plan_reports_missing_runtime_choices_for_audio_cpp_tts() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = manager_on(WINDOWS, tmp.path());
    let qwen = windows_pkg("ac:qwen3_tts/1.7b-customvoice", "3992b70f14da9eea86d85097c0105619177096c2", "Q8_0");

    let plan = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: qwen.clone(),
            runtime: None,
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan.missing.len(), 1);
    assert_eq!(plan.new_download_bytes, Some(2_817_055_200));
    assert_eq!(plan.missing_runtime_choices.len(), 6);
    assert_eq!(
        plan.missing_runtime_choices,
        runtime_choice_keys()
            .iter()
            .map(|k| PackageRef::parse_canonical_key(k).unwrap())
            .collect::<Vec<_>>()
    );

    let vulkan = windows_pkg(AC_RUNTIME_ID, AC_RUNTIME_REVISION, "vulkan");
    let plan = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: qwen.clone(),
            runtime: Some(vulkan.clone()),
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan.missing.len(), 2);
    assert_eq!(plan.missing[0].package, vulkan);
    assert_eq!(plan.missing[0].download_bytes, Some(92_304_926));
    assert_eq!(plan.missing[1].package, qwen);
    assert_eq!(plan.new_download_bytes, Some(2_817_055_200 + 92_304_926));
    assert_eq!(plan.missing_runtime_choices.len(), 5);
    assert!(!plan.missing_runtime_choices.contains(&vulkan));

    // A non-runtime package in the runtime slot is rejected.
    let err = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: qwen.clone(),
            runtime: Some(windows_pkg("sherpa:silero-vad", "2024-02-23", "default")),
            source_ref: None,
        })
        .unwrap_err();
    assert_eq!(err.code, "invalid_input");
    assert_eq!(err.field.as_deref(), Some("runtime"));
}

// ═════════════════════════ downloader tests ═════════════════════════

async fn run_download(
    url: String,
    partial: &Path,
    expected_size: Option<u64>,
    expected_sha: Option<&str>,
    events: Arc<Mutex<Vec<String>>>,
) -> Result<TransferOutcome, VoiceError> {
    let no_headers: Vec<(String, String)> = Vec::new();
    let urls = [url];
    let ev = events.clone();
    let req = ResumableDownload {
        urls: &urls,
        headers: &no_headers,
        proxy: None,
        partial_path: partial,
        expected_size,
        expected_sha256: expected_sha,
        stop: StopFlag::new(),
        timeouts: DownloadTimeouts::default(),
    };
    download_resumable(req, move |event| {
        let tag = match event {
            TransferEvent::Started { .. } => "started".to_owned(),
            TransferEvent::Progress { .. } => "progress".to_owned(),
            TransferEvent::ResetPrefix { reason, .. } => format!("reset:{reason}"),
            TransferEvent::Verifying => "verifying".to_owned(),
        };
        ev.lock().unwrap().push(tag);
    })
    .await
}

#[tokio::test]
async fn downloader_resumes_with_range_and_verifies_sha() {
    let body = pattern_body(200_000);
    let server = TestServer::start(body.clone(), ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    fs::write(&partial, &body[..50_000]).unwrap();
    let sha = sha256_hex(&body);
    let events = Arc::new(Mutex::new(Vec::new()));

    let outcome = run_download(
        server.url("/model.bin"),
        &partial,
        Some(body.len() as u64),
        Some(&sha),
        events.clone(),
    )
    .await
    .expect("resume download succeeds");
    match outcome {
        TransferOutcome::Completed {
            bytes,
            sha256,
            verification,
        } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha, "independent SHA-256 of the resumed file");
            assert_eq!(verification, VerificationLevel::UpstreamDigest);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(fs::read(&partial).unwrap(), body, "partial holds the full verified body");
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    let expected_range = "bytes=50000-".to_owned();
    assert_eq!(reqs[0].range.as_deref(), Some(expected_range.as_str()));
    let evs = events.lock().unwrap();
    assert!(evs.iter().any(|e| e == "verifying"));
    assert!(!evs.iter().any(|e| e.starts_with("reset")));
    assert!(!PathBuf::from(format!("{}.meta.json", partial.display())).exists());
}

#[tokio::test]
async fn downloader_restarts_when_server_ignores_range_with_200() {
    let body = pattern_body(150_000);
    let mut cfg = ServerConfig::default();
    cfg.ignore_range = true;
    let server = TestServer::start(body.clone(), cfg);
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    // Seed a prefix that would corrupt the file if appended to the full 200 response.
    fs::write(&partial, &body[..40_000]).unwrap();
    let sha = sha256_hex(&body);
    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = run_download(
        server.url("/model.bin"),
        &partial,
        Some(body.len() as u64),
        Some(&sha),
        events.clone(),
    )
    .await
    .expect("download restarts cleanly");
    match outcome {
        TransferOutcome::Completed { bytes, sha256, .. } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(fs::read(&partial).unwrap(), body, "no duplicated prefix after 200 fallback");
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1);
    let expected_range = "bytes=40000-".to_owned();
    assert_eq!(reqs[0].range.as_deref(), Some(expected_range.as_str()));
    let evs = events.lock().unwrap();
    assert!(
        evs.iter().any(|e| e == "reset:server_ignored_range"),
        "expected a reset event, got {evs:?}"
    );
}

#[tokio::test]
async fn downloader_416_with_matching_hash_completes_in_one_request() {
    let body = pattern_body(40_000);
    let server = TestServer::start(body.clone(), ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    fs::write(&partial, &body).unwrap();
    let sha = sha256_hex(&body);
    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = run_download(
        server.url("/model.bin"),
        &partial,
        None, // size unknown: forces the Range request that yields 416
        Some(&sha),
        events,
    )
    .await
    .expect("416 with verified partial completes");
    match outcome {
        TransferOutcome::Completed { bytes, sha256, .. } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    let reqs = server.requests();
    assert_eq!(reqs.len(), 1, "416 verification hit must not refetch");
    let expected_range = format!("bytes={}-", body.len());
    assert_eq!(reqs[0].range.as_deref(), Some(expected_range.as_str()));
    assert_eq!(fs::read(&partial).unwrap(), body, "verified partial is kept");
}

#[tokio::test]
async fn downloader_416_with_mismatched_hash_clears_partial_and_refetches() {
    let body = pattern_body(40_000);
    let server = TestServer::start(body.clone(), ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    fs::write(&partial, vec![0xAAu8; body.len()]).unwrap();
    let sha = sha256_hex(&body);
    let events = Arc::new(Mutex::new(Vec::new()));
    let outcome = run_download(
        server.url("/model.bin"),
        &partial,
        None,
        Some(&sha),
        events,
    )
    .await
    .expect("416 mismatch triggers a fresh download");
    match outcome {
        TransferOutcome::Completed { bytes, sha256, .. } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    let reqs = server.requests();
    assert_eq!(reqs.len(), 2);
    let expected_range = format!("bytes={}-", body.len());
    assert_eq!(reqs[0].range.as_deref(), Some(expected_range.as_str()));
    assert!(reqs[1].range.is_none(), "second attempt must be an unrestricted GET");
    assert_eq!(fs::read(&partial).unwrap(), body);
}

#[tokio::test]
async fn downloader_rejects_bad_sha_and_removes_partial() {
    let body = pattern_body(30_000);
    let server = TestServer::start(body.clone(), ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    let bad_sha = "0".repeat(64);
    let events = Arc::new(Mutex::new(Vec::new()));
    let err = run_download(
        server.url("/model.bin"),
        &partial,
        Some(body.len() as u64),
        Some(&bad_sha),
        events,
    )
    .await
    .expect_err("checksum mismatch must fail");
    assert_eq!(err.code, "checksum_mismatch");
    assert_eq!(err.stage, "verify");
    assert_eq!(err.field.as_deref(), Some("sha256"));
    assert!(err.retryable);
    assert!(!partial.exists(), "corrupt partial must be removed");
    let meta = PathBuf::from(format!("{}.meta.json", partial.display()));
    assert!(!meta.exists());
}

#[tokio::test]
async fn downloader_reports_http_404_without_leaving_partial() {
    let body = pattern_body(10_000);
    let mut cfg = ServerConfig::default();
    cfg.fail_get = Some(404);
    let server = TestServer::start(body, cfg);
    let tmp = tempfile::tempdir().unwrap();
    let partial = tmp.path().join("model.partial");
    let events = Arc::new(Mutex::new(Vec::new()));
    let err = run_download(server.url("/missing.bin"), &partial, None, None, events)
        .await
        .expect_err("404 must fail");
    assert_eq!(err.code, "http_error");
    assert!(!err.retryable);
    assert!(!partial.exists());
}

// ═════════════════════════ archive safety tests ═════════════════════════

fn write_octal(field: &mut [u8], value: u64) {
    let s = format!("{:0width$o}\0", value, width = field.len() - 1);
    field.copy_from_slice(s.as_bytes());
}

fn build_tar(entries: &[(&str, &[u8], u8, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data, typeflag, link) in entries {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        header[..name_bytes.len()].copy_from_slice(name_bytes);
        write_octal(&mut header[100..108], 0o644);
        write_octal(&mut header[108..116], 0);
        write_octal(&mut header[116..124], 0);
        write_octal(&mut header[124..136], data.len() as u64);
        write_octal(&mut header[136..148], 0);
        header[148..156].fill(b' ');
        header[156] = *typeflag;
        if !link.is_empty() {
            let lb = link.as_bytes();
            header[157..157 + lb.len()].copy_from_slice(lb);
        }
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        let chk = format!("{:06o}\0 ", sum);
        header[148..156].copy_from_slice(chk.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        out.extend(std::iter::repeat(0u8).take(pad));
    }
    out.extend(std::iter::repeat(0u8).take(1024));
    out
}

fn build_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut zw = zip::ZipWriter::new(&mut cursor);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }
    cursor.into_inner()
}

fn bz2_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[test]
fn archive_extraction_rejects_traversal_links_duplicates_and_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");

    // zip traversal
    let zip_path = tmp.path().join("evil.zip");
    fs::write(&zip_path, build_zip(&[("../escape.txt", b"pwned")])).unwrap();
    let err = extract_archive_safe(&zip_path, ArchiveKind::Zip, &dest).unwrap_err();
    assert_eq!(err.code, "unsafe_archive_path");
    assert!(!tmp.path().join("escape.txt").exists(), "zip entry escaped destination");

    // tar traversal
    let tar_path = tmp.path().join("evil.tar");
    fs::write(&tar_path, build_tar(&[("../escape.txt", b"pwned", b'0', "")])).unwrap();
    let dest2 = tmp.path().join("out2");
    let err = extract_archive_safe(&tar_path, ArchiveKind::Tar, &dest2).unwrap_err();
    assert_eq!(err.code, "unsafe_archive_path");
    assert!(!tmp.path().join("escape.txt").exists(), "tar entry escaped destination");

    // tar symlink
    let sym_path = tmp.path().join("sym.tar");
    fs::write(&sym_path, build_tar(&[("link.onnx", b"", b'2', "/etc/passwd")])).unwrap();
    let err = extract_archive_safe(&sym_path, ArchiveKind::Tar, &tmp.path().join("out3")).unwrap_err();
    assert_eq!(err.code, "unsafe_archive_link");

    // duplicate tar entries
    let dup_path = tmp.path().join("dup.tar");
    fs::write(
        &dup_path,
        build_tar(&[("a.txt", b"one", b'0', ""), ("a.txt", b"two", b'0', "")]),
    )
    .unwrap();
    let err = extract_archive_safe(&dup_path, ArchiveKind::Tar, &tmp.path().join("out4")).unwrap_err();
    assert_eq!(err.code, "duplicate_archive_entry");

    // corrupt zip
    let corrupt_zip = tmp.path().join("corrupt.zip");
    fs::write(&corrupt_zip, b"PK\x03\x04 this is not really a zip archive").unwrap();
    let err = extract_archive_safe(&corrupt_zip, ArchiveKind::Zip, &tmp.path().join("out5")).unwrap_err();
    assert_eq!(err.code, "archive_invalid");

    // corrupt bz2
    let corrupt_bz2 = tmp.path().join("corrupt.tar.bz2");
    fs::write(&corrupt_bz2, b"definitely not a bzip2 stream").unwrap();
    let err = extract_archive_safe(&corrupt_bz2, ArchiveKind::TarBz2, &tmp.path().join("out6")).unwrap_err();
    assert_eq!(err.code, "archive_invalid");

    // dest dirs from rejected archives contain no escaped files
    for name in ["out", "out2"] {
        let d = tmp.path().join(name);
        assert!(!d.join("escape.txt").exists());
        assert!(!d.join("../escape.txt").exists());
    }
}

#[test]
fn archive_extraction_strips_single_top_level_dir_and_gunzips() {
    let tmp = tempfile::tempdir().unwrap();

    // tar with one shared top-level directory (sherpa release layout)
    let tar_path = tmp.path().join("model.tar");
    fs::write(
        &tar_path,
        build_tar(&[
            ("sherpa-root/", b"", b'5', ""),
            ("sherpa-root/model.int8.onnx", b"weights-data", b'0', ""),
            ("sherpa-root/tokens.txt", b"token-data", b'0', ""),
        ]),
    )
    .unwrap();
    let dest = tmp.path().join("tar-out");
    let stats = extract_archive_safe(&tar_path, ArchiveKind::Tar, &dest).unwrap();
    assert!(stats.top_level_stripped);
    assert_eq!(stats.file_count, 2);
    assert_eq!(stats.total_bytes, 12 + 10);
    assert_eq!(fs::read(dest.join("model.int8.onnx")).unwrap(), b"weights-data");
    assert_eq!(fs::read(dest.join("tokens.txt")).unwrap(), b"token-data");
    assert!(!dest.join("sherpa-root").exists(), "top-level wrapper must be stripped");

    // zip with a nested tree under one top-level directory
    let zip_path = tmp.path().join("model.zip");
    fs::write(
        &zip_path,
        build_zip(&[
            ("wrap/a.txt", b"alpha"),
            ("wrap/sub/b.txt", b"beta"),
        ]),
    )
    .unwrap();
    let dest_z = tmp.path().join("zip-out");
    let stats = extract_archive_safe(&zip_path, ArchiveKind::Zip, &dest_z).unwrap();
    assert!(stats.top_level_stripped);
    assert_eq!(fs::read(dest_z.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(dest_z.join("sub/b.txt")).unwrap(), b"beta");
    assert!(!dest_z.join("wrap").exists());

    // bz2-compressed tar (as used by sherpa release archives)
    let bz_path = tmp.path().join("model.tar.bz2");
    fs::write(
        &bz_path,
        bz2_compress(&build_tar(&[("inner/only.bin", b"bz2-payload", b'0', "")])),
    )
    .unwrap();
    let dest_b = tmp.path().join("bz-out");
    let stats = extract_archive_safe(&bz_path, ArchiveKind::TarBz2, &dest_b).unwrap();
    assert!(stats.top_level_stripped);
    assert_eq!(fs::read(dest_b.join("only.bin")).unwrap(), b"bz2-payload");

    // plain gz stream
    let gz_path = tmp.path().join("weights.bin.gz");
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(b"gunzipped-bytes").unwrap();
    fs::write(&gz_path, enc.finish().unwrap()).unwrap();
    let gz_out = tmp.path().join("weights.bin");
    let written = extract_gz_file(&gz_path, &gz_out).unwrap();
    assert_eq!(written, 15);
    assert_eq!(fs::read(&gz_out).unwrap(), b"gunzipped-bytes");
}

// ═════════════════════════ manager end-to-end tests ═════════════════════════

async fn wait_job_until(
    manager: &VoiceModelManager,
    job_id: &str,
    what: &str,
    timeout: Duration,
    mut pred: impl FnMut(&DownloadJob) -> bool,
) -> DownloadJob {
    let start = Instant::now();
    loop {
        if let Some(job) = manager.get_job(job_id) {
            if pred(&job) {
                return job;
            }
        }
        if start.elapsed() > timeout {
            panic!(
                "timed out waiting for {what} on job {job_id}; last={:?}",
                manager.get_job(job_id)
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_terminal(manager: &VoiceModelManager, job_id: &str, timeout: Duration) -> DownloadJob {
    wait_job_until(manager, job_id, "terminal phase", timeout, |j| j.phase.is_terminal()).await
}

fn direct_package(candidate: &ModelCatalogEntry) -> PackageRef {
    PackageRef {
        id: candidate.id.clone(),
        revision: candidate.revision.clone(),
        package_key: candidate.default_package.clone(),
        target: HOST_TARGET.to_owned(),
    }
}

fn find_partials(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".partial"))
            {
                out.push(path);
            }
        }
    }
    out
}

#[tokio::test]
async fn manager_downloads_direct_url_end_to_end_and_cancel_is_idempotent() {
    let body = pattern_body(300_000);
    let server = TestServer::start(body.clone(), ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/models/tiny-asr.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: Some("transcribe_cpp".to_owned()),
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .expect("direct URL resolves");
    assert_eq!(resolved.resolved_revision, "v1");
    assert_eq!(resolved.files.len(), 1);
    assert_eq!(resolved.files[0].bytes, Some(body.len() as u64));
    assert_eq!(resolved.files[0].path, "tiny-asr.gguf");
    assert_eq!(resolved.candidates.len(), 1);
    let candidate = resolved.candidates[0].clone();
    assert!(candidate.id.starts_with("url:"));
    let package = direct_package(&candidate);
    assert_eq!(package.revision, "v1");

    let plan = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: package.clone(),
            runtime: None,
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan.missing.len(), 1);
    assert_eq!(plan.new_download_bytes, Some(body.len() as u64));
    assert!(plan.reused.is_empty());

    let progress_events = Arc::new(Mutex::new(Vec::<DownloadJob>::new()));
    let inventory_events = Arc::new(Mutex::new(Vec::<VoiceInventoryChangedEvent>::new()));
    let pe = progress_events.clone();
    let ie = inventory_events.clone();
    let observer = DownloadObserver::default()
        .with_progress(move |job| pe.lock().unwrap().push(job.clone()))
        .with_inventory_changed(move |ev| ie.lock().unwrap().push(ev.clone()));
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-e2e-1".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            observer,
        )
        .expect("start_download");
    assert_eq!(started.package, package);
    let job_id = started.job_id.clone();

    // Poll the inventory until the job reaches Installed.
    let deadline = Instant::now() + Duration::from_secs(10);
    let job = loop {
        let inventory = manager.list_inventory(sample_state());
        assert_eq!(inventory.catalog_revision, CATALOG_REVISION);
        if let Some(job) = inventory.jobs.iter().find(|j| j.job_id == job_id).cloned() {
            if job.phase.is_terminal() {
                break job;
            }
        }
        assert!(Instant::now() < deadline, "download did not finish in time");
        tokio::time::sleep(Duration::from_millis(15)).await;
    };
    assert_eq!(job.phase, DownloadJobPhase::Installed, "job error: {:?}", job.error);
    let receipt = job.receipt.clone().expect("installed job carries receipt");
    assert_eq!(receipt.package, package);
    assert_eq!(receipt.ownership, PackageOwnership::Managed);
    assert_eq!(receipt.verification_level, VerificationLevel::LocalFingerprint);
    assert_eq!(receipt.engine, "transcribe_cpp");
    assert_eq!(receipt.kind, CatalogEntryKind::Asr);
    assert_eq!(receipt.total_bytes, body.len() as u64);
    assert_eq!(receipt.expanded_bytes, body.len() as u64);
    assert_eq!(receipt.files.len(), 1);
    assert_eq!(receipt.files[0].relative_path, "tiny-asr.gguf");
    assert_eq!(receipt.files[0].sha256, sha256_hex(&body));
    assert_eq!(
        receipt.layout.get("model"),
        Some(&LayoutEntry::Single("tiny-asr.gguf".to_owned()))
    );
    let root = PathBuf::from(&receipt.root_path);
    assert!(root.starts_with(VoiceStoragePaths::for_config_dir(tmp.path()).packages_dir));
    assert_eq!(fs::read(root.join("tiny-asr.gguf")).unwrap(), body);
    assert!(!job.can_resume);

    // Inventory reflects the receipt; events fired.
    let inventory = manager.list_inventory(sample_state());
    assert!(inventory.installed.iter().any(|r| r.package == package));
    assert!(!progress_events.lock().unwrap().is_empty());
    let inv_events = inventory_events.lock().unwrap();
    assert!(inv_events
        .iter()
        .any(|ev| ev.changed_keys.contains(&package.canonical_key())));
    assert!(inv_events.iter().all(|ev| ev.catalog_revision == CATALOG_REVISION));

    // Cancel after install returns the real Installed receipt, untouched.
    let cancelled = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id.clone(),
            keep_partial: true,
        })
        .await
        .expect("cancel after install");
    assert_eq!(cancelled.phase, DownloadJobPhase::Installed);
    assert_eq!(cancelled.receipt.as_ref().map(|r| &r.package), Some(&package));
    // Starting again for the same already-installed package yields an Installed job immediately.
    let again = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-e2e-1b".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .expect("already installed");
    assert_eq!(again.phase, DownloadJobPhase::Installed);
    assert!(again.receipt.is_some());
    let requests = server.requests();
    assert_eq!(requests.iter().filter(|r| r.method == "HEAD").count(), 1);
    assert_eq!(requests.iter().filter(|r| r.method == "GET").count(), 1);
}

#[tokio::test]
async fn manager_cancel_keeps_partial_and_resumes_with_range_request() {
    let body = pattern_body(400_000);
    let mut cfg = ServerConfig::default();
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 10;
    let server = TestServer::start(body.clone(), cfg);
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());
    let paths = VoiceStoragePaths::for_config_dir(tmp.path());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/slow/model.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let candidate = resolved.candidates[0].clone();
    let package = direct_package(&candidate);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-cancel-1".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let job_id = started.job_id.clone();
    wait_job_until(&manager, &job_id, "partial bytes", Duration::from_secs(5), |j| {
        j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 32 * 1024
    })
    .await;

    let cancelled = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id.clone(),
            keep_partial: true,
        })
        .await
        .expect("cancel in flight");
    assert_eq!(cancelled.phase, DownloadJobPhase::Paused, "error: {:?}", cancelled.error);
    assert!(cancelled.error.is_none());
    assert!(cancelled.can_resume, "kept partial should allow resume");
    assert!(cancelled.receipt.is_none());
    assert!(list_installed_receipts(tmp.path()).is_empty(), "no receipt after cancel");
    let partials = find_partials(&paths.staging_dir);
    assert_eq!(partials.len(), 1, "one partial retained under staging");
    let partial_snapshot = fs::read(&partials[0]).unwrap();
    assert!(!partial_snapshot.is_empty() && partial_snapshot.len() < body.len());
    assert_eq!(partial_snapshot[..], body[..partial_snapshot.len()]);

    // Resume the same job id with a fresh request id.
    let resumed = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-cancel-1-resume".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: Some(job_id.clone()),
            },
            DownloadObserver::default(),
        )
        .unwrap();
    assert_eq!(resumed.job_id, job_id, "resume reuses the same job id");
    let done = wait_terminal(&manager, &job_id, Duration::from_secs(10)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "resumed={resumed:?} done={done:?}");
    let receipt = done.receipt.expect("receipt after resume");
    assert_eq!(receipt.total_bytes, body.len() as u64);
    let root = PathBuf::from(&receipt.root_path);
    assert_eq!(fs::read(root.join("model.gguf")).unwrap(), body);
    assert!(find_partials(&paths.staging_dir).is_empty(), "staging cleaned after install");
    let get_reqs: Vec<RecordedRequest> = server
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET")
        .collect();
    assert_eq!(get_reqs.len(), 2, "one aborted GET + one resumed GET");
    let resumed_len = partial_snapshot.len();
    let expected_range = format!("bytes={resumed_len}-");
    assert_eq!(
        get_reqs[1].range.as_deref(),
        Some(expected_range.as_str()),
        "resume must ask for the remaining bytes"
    );
    assert!(get_reqs[1].if_range.is_some(), "resume sends If-Range for a strong ETag");
}

#[tokio::test]
async fn manager_cancel_without_keep_partial_discards_staging() {
    let body = pattern_body(400_000);
    let mut cfg = ServerConfig::default();
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 10;
    let server = TestServer::start(body, cfg);
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());
    let paths = VoiceStoragePaths::for_config_dir(tmp.path());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/discard/model.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let package = direct_package(&resolved.candidates[0]);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-cancel-2".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let job_id = started.job_id.clone();
    wait_job_until(&manager, &job_id, "partial bytes", Duration::from_secs(5), |j| {
        j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 24 * 1024
    })
    .await;
    let cancelled = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id.clone(),
            keep_partial: false,
        })
        .await
        .unwrap();
    assert_eq!(cancelled.phase, DownloadJobPhase::Cancelled);
    assert!(!cancelled.can_resume);
    assert!(find_partials(&paths.staging_dir).is_empty());
    let safe = VoiceStoragePaths::safe_package_key(&package);
    assert!(!paths.staging_dir.join(safe).exists(), "staging dir removed for keep_partial=false");
    assert!(list_installed_receipts(tmp.path()).is_empty());
}

#[tokio::test]
async fn manager_pause_marks_paused_and_resume_finishes() {
    let body = pattern_body(400_000);
    let mut cfg = ServerConfig::default();
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 10;
    let server = TestServer::start(body.clone(), cfg);
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());
    let paths = VoiceStoragePaths::for_config_dir(tmp.path());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/pause/model.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let package = direct_package(&resolved.candidates[0]);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-pause-1".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let job_id = started.job_id.clone();
    wait_job_until(&manager, &job_id, "partial bytes", Duration::from_secs(5), |j| {
        j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 24 * 1024
    })
    .await;
    manager.pause_all_active_downloads();
    let paused = wait_terminal(&manager, &job_id, Duration::from_secs(5)).await;
    assert_eq!(paused.phase, DownloadJobPhase::Paused);
    assert!(paused.can_resume);
    assert!(paused.error.is_none());
    assert_eq!(find_partials(&paths.staging_dir).len(), 1);

    let resumed = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-pause-1-resume".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: Some(job_id.clone()),
            },
            DownloadObserver::default(),
        )
        .unwrap();
    assert_eq!(resumed.job_id, job_id);
    let done = wait_terminal(&manager, &job_id, Duration::from_secs(10)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "resumed={resumed:?} done={done:?}");
    let receipt = done.receipt.unwrap();
    assert_eq!(fs::read(Path::new(&receipt.root_path).join("model.gguf")).unwrap(), body);
    let get_reqs: Vec<RecordedRequest> = server
        .requests()
        .into_iter()
        .filter(|r| r.method == "GET")
        .collect();
    assert!(get_reqs.iter().any(|r| r.range.as_deref().is_some_and(|v| v.starts_with("bytes=") && v != "bytes=0-")));
}

/// A slow download of a model at `url`, with what its server has sent so far.
async fn start_slow_download(manager: &VoiceModelManager, url: String, request_id: &str) -> (PackageRef, String) {
    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(url),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let package = direct_package(&resolved.candidates[0]);
    let job = manager
        .start_download(plain_request(request_id, &package), DownloadObserver::default())
        .unwrap();
    wait_job_until(manager, &job.job_id, "partial bytes", Duration::from_secs(5), |j| {
        j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 24 * 1024
    })
    .await;
    (package, job.job_id)
}

fn plain_request(request_id: &str, package: &PackageRef) -> DownloadVoiceModelRequest {
    DownloadVoiceModelRequest {
        request_id: request_id.to_owned(),
        package: package.clone(),
        runtime: None,
        source_ref: None,
        resume_job_id: None,
    }
}

fn slow_server(body: Vec<u8>) -> TestServer {
    let mut cfg = ServerConfig::default();
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 10;
    TestServer::start(body, cfg)
}

#[tokio::test]
async fn a_paused_download_goes_on_and_a_cancelled_one_is_gone() {
    let body = pattern_body(400_000);
    let server = slow_server(body.clone());
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());
    let paths = VoiceStoragePaths::for_config_dir(tmp.path());

    let (package, job_id) = start_slow_download(&manager, server.url("/pause/one.gguf"), "one").await;
    let paused = manager.pause_download(&job_id).await.unwrap();
    assert_eq!((paused.phase, paused.can_resume), (DownloadJobPhase::Paused, true));
    assert_eq!(find_partials(&paths.staging_dir).len(), 1);

    // Asking for the package again goes on with it; no second row appears.
    let goes_on = manager
        .start_download(plain_request("one-again", &package), DownloadObserver::default())
        .unwrap();
    assert_eq!(goes_on.job_id, job_id);
    let done = wait_terminal(&manager, &job_id, Duration::from_secs(10)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "{:?}", done.error);
    assert_eq!(manager.list_inventory(sample_state()).jobs.len(), 1);
    let root = done.receipt.unwrap().root_path;
    assert_eq!(fs::read(Path::new(&root).join("one.gguf")).unwrap(), body);

    let (package, job_id) = start_slow_download(&manager, server.url("/pause/two.gguf"), "two").await;
    manager.pause_download(&job_id).await.unwrap();
    let cancelled = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id.clone(),
            keep_partial: false,
        })
        .await
        .unwrap();
    assert_eq!((cancelled.phase, cancelled.can_resume), (DownloadJobPhase::Cancelled, false));
    assert!(find_partials(&paths.staging_dir).is_empty(), "nothing of it is kept");
    let anew = manager
        .start_download(plain_request("two-again", &package), DownloadObserver::default())
        .unwrap();
    assert_ne!(anew.job_id, job_id, "a cancelled download is over");
    manager.pause_download(&anew.job_id).await.unwrap();
}

#[tokio::test]
async fn going_on_keeps_the_runtime_and_the_source_that_were_chosen() {
    let server = slow_server(pattern_body(400_000));
    let tmp = tempfile::tempdir().unwrap();
    let manager = manager_on(WINDOWS, tmp.path());
    let runtime = windows_pkg(AC_RUNTIME_ID, AC_RUNTIME_REVISION, "cpu");
    let runtime_dir = tmp.path().join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    write_receipt_atomic(tmp.path(), &fake_receipt(&runtime_dir, &runtime)).unwrap();
    VoiceDefinitionStore::for_config_dir(tmp.path())
        .save(
            VoiceDefinitionKind::Source,
            "mine",
            None,
            None,
            Some(VoiceSourceDefinition {
                id: "mine".to_owned(),
                name: "Mine".to_owned(),
                kind: VoiceSourceKind::Mirror,
                base_url: None,
                repo: None,
                revision: None,
                headers: vec![HttpHeader {
                    name: "X-Source".to_owned(),
                    value: "mine".to_owned(),
                }],
                proxy: None,
                priority: 0,
                mirrors_first: false,
                auth_ref: None,
            }),
        )
        .expect("save source");
    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/kept/model.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let package = PackageRef {
        target: WINDOWS.to_owned(),
        ..direct_package(&resolved.candidates[0])
    };

    let job = manager
        .start_download(
            DownloadVoiceModelRequest {
                runtime: Some(runtime.clone()),
                source_ref: Some("mine".to_owned()),
                ..plain_request("first", &package)
            },
            DownloadObserver::default(),
        )
        .unwrap();
    wait_job_until(&manager, &job.job_id, "partial bytes", Duration::from_secs(5), |j| {
        j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 24 * 1024
    })
    .await;
    manager.pause_download(&job.job_id).await.unwrap();

    let again = manager
        .start_download(plain_request("again", &package), DownloadObserver::default())
        .unwrap();
    assert_eq!(again.job_id, job.job_id);
    assert!(manager.dependents(&runtime).contains(&package), "it still comes with its runtime");
    let done = wait_terminal(&manager, &job.job_id, Duration::from_secs(10)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "{:?}", done.error);
    let parts: Vec<_> = server.requests().into_iter().filter(|r| r.method == "GET").map(|r| r.source).collect();
    assert_eq!(parts, [Some("mine".to_owned()), Some("mine".to_owned())]);
    assert_eq!(done.receipt.unwrap().runtime_ref, Some(runtime));
}

#[tokio::test]
async fn manager_rejects_archive_traversal_and_http_404_without_receipts() {
    // Malicious tar.bz2 containing ../escape.txt served through the real manager path.
    let evil_tar = build_tar(&[
        ("payload/ok.txt", b"ok", b'0', ""),
        ("../escape.txt", b"pwned", b'0', ""),
    ]);
    let evil_bz2 = bz2_compress(&evil_tar);
    let server = TestServer::start(evil_bz2, ServerConfig::default());
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().to_path_buf());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server.url("/evil.tar.bz2")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Tts),
        })
        .await
        .unwrap();
    let candidate = resolved.candidates[0].clone();
    assert_eq!(candidate.packages[0].sources[0].archive, ArchiveKind::TarBz2);
    let package = direct_package(&candidate);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-evil".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let failed = wait_terminal(&manager, &started.job_id, Duration::from_secs(10)).await;
    assert_eq!(failed.phase, DownloadJobPhase::Failed, "job should fail at extract");
    let err = failed.error.expect("error present");
    assert_eq!(err.code, "unsafe_archive_path");
    assert_eq!(err.stage, "extract");
    assert!(!failed.can_resume);
    assert!(failed.receipt.is_none());
    assert!(list_installed_receipts(tmp.path()).is_empty());
    assert!(!tmp.path().join("escape.txt").exists(), "no file may escape the staging dir");
    let paths = VoiceStoragePaths::for_config_dir(tmp.path());
    assert!(!paths.packages_dir.join("escape.txt").exists());
    assert!(!paths.staging_dir.join("escape.txt").exists());
    assert!(find_partials(&paths.staging_dir).is_empty());

    // HTTP 404 on GET (HEAD succeeded) -> Failed with http_error, no receipt.
    let body = pattern_body(20_000);
    let mut cfg = ServerConfig::default();
    cfg.fail_get = Some(404);
    let server404 = TestServer::start(body, cfg);
    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: None,
            url: Some(server404.url("/gone/model.gguf")),
            repo: None,
            revision: None,
            paths: vec![],
            engine_hint: None,
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .unwrap();
    let package404 = direct_package(&resolved.candidates[0]);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-404".to_owned(),
                package: package404.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let failed = wait_terminal(&manager, &started.job_id, Duration::from_secs(10)).await;
    assert_eq!(failed.phase, DownloadJobPhase::Failed);
    let err = failed.error.expect("error present");
    assert_eq!(err.code, "http_error");
    assert_eq!(err.stage, "download");
    assert!(failed.receipt.is_none());
    assert!(list_installed_receipts(tmp.path()).is_empty());
}

// ═════════════════════════ importer / delete / lock / cleanup tests ═════════════════════════

fn gguf_bytes(arch: &str, streaming: bool) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"GGUF");
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&3u64.to_le_bytes());
    let push_str_kv = |out: &mut Vec<u8>, key: &str, value: &str| {
        out.extend_from_slice(&(key.len() as u64).to_le_bytes());
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());
        out.extend_from_slice(&(value.len() as u64).to_le_bytes());
        out.extend_from_slice(value.as_bytes());
    };
    push_str_kv(&mut out, "general.architecture", arch);
    push_str_kv(&mut out, "general.name", "Test Model");
    let key = "stt.capability.streaming";
    out.extend_from_slice(&(key.len() as u64).to_le_bytes());
    out.extend_from_slice(key.as_bytes());
    out.extend_from_slice(&7u32.to_le_bytes());
    out.push(if streaming { 1 } else { 0 });
    out
}

fn link_request(request_id: &str, path: &Path) -> ImportLocalVoiceModelRequest {
    ImportLocalVoiceModelRequest {
        request_id: request_id.to_owned(),
        path: path.to_string_lossy().into_owned(),
        handling: LocalImportHandling::Link,
        engine: None,
        layout: None,
        role: None,
        name: None,
    }
}

#[test]
fn gguf_header_probe_reads_architecture_and_capabilities() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("model.gguf");
    let bytes = gguf_bytes("qwen3_asr", true);
    fs::write(&path, &bytes).unwrap();
    // parse_header reports Truncated when a wanted key's value is cut off.
    let wanted = ["general.architecture", "general.name", "stt.capability.streaming"];
    let err = parse_header(&bytes[..bytes.len() - 1], &wanted).unwrap_err();
    assert!(matches!(err, GgufError::Truncated { .. }));
    assert!(parse_header(&bytes, &wanted).unwrap().kv.contains_key("stt.capability.streaming"));
    let not_gguf = parse_header(b"not gguf at all", &["general.architecture"]).unwrap_err();
    assert!(matches!(not_gguf, GgufError::NotGguf));
    let probe = probe_gguf_file(&path);
    assert_eq!(probe.verdict, Compatibility::Compatible);
    assert_eq!(probe.architecture.as_deref(), Some("qwen3_asr"));
    assert_eq!(probe.display_name.as_deref(), Some("Test Model"));
    assert_eq!(probe.supports_streaming, Some(true));
}

#[tokio::test]
async fn import_link_registers_external_model_and_delete_unregisters_only() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().join("config"));
    // Path with spaces and Chinese characters.
    let model_dir = tmp.path().join("本地 模型 目录");
    fs::create_dir_all(&model_dir).unwrap();
    let model_path = model_dir.join("qwen3-asr.gguf");
    let bytes = gguf_bytes("qwen3_asr", true);
    fs::write(&model_path, &bytes).unwrap();

    let result = manager.import_local(link_request("imp-link-1", &model_dir)).await.unwrap();
    assert!(!result.needs_mapping, "missing: {:?}", result.missing_slots);
    assert!(result.missing_slots.is_empty());
    assert_eq!(result.operation_id, "imp-link-1");
    assert_eq!(result.detected_engine.as_deref(), Some("transcribe_cpp"));
    assert_eq!(result.detected_family.as_deref(), Some("qwen3_asr"));
    let receipt = result.receipt.expect("receipt");
    assert_eq!(receipt.ownership, PackageOwnership::External);
    assert_eq!(receipt.verification_level, VerificationLevel::LocalFingerprint);
    assert_eq!(receipt.engine, "transcribe_cpp");
    assert_eq!(receipt.kind, CatalogEntryKind::Asr);
    assert_eq!(receipt.name, "本地 模型 目录");
    assert!(receipt.package.id.starts_with("local:"));
    assert_eq!(receipt.package.package_key, "local");
    assert_eq!(receipt.package.target, HOST_TARGET);
    assert_eq!(receipt.files.len(), 1);
    assert_eq!(receipt.files[0].relative_path, "qwen3-asr.gguf");
    assert_eq!(receipt.files[0].bytes, bytes.len() as u64);
    assert_eq!(receipt.files[0].sha256, sha256_hex(&bytes));
    assert_eq!(receipt.total_bytes, bytes.len() as u64);
    assert_eq!(receipt.expanded_bytes, bytes.len() as u64);
    assert!(receipt.dependencies.is_empty());
    assert!(!receipt.missing_runtime);
    assert!(receipt.source_summary.as_deref().is_some_and(|s| s.starts_with("local:link:")));
    assert_eq!(receipt.layout.get("model"), Some(&LayoutEntry::Single("qwen3-asr.gguf".into())));
    let probed = receipt.probed_capabilities.as_ref().expect("probed capabilities");
    assert_eq!(probed.input, InputCapability::Online);
    assert!(probed.features.iter().any(|f| f == "streaming"));
    assert_eq!(PathBuf::from(&receipt.root_path), std::path::absolute(&model_dir).unwrap());

    // Inventory lists it among installed receipts.
    let inventory = manager.list_inventory(sample_state());
    assert!(inventory.installed.iter().any(|r| r.package == receipt.package));

    // Deleting an External link only unregisters; the source file stays untouched.
    let deleted = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: receipt.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 7,
            },
            &[],
        )
        .unwrap();
    assert_eq!(deleted.outcome, DeleteOutcome::Unregistered);
    assert_eq!(deleted.selection_revision, 7);
    assert_eq!(deleted.reclaimed_bytes, 0);
    assert_eq!(fs::read(&model_path).unwrap(), bytes, "source bytes untouched");
    assert!(list_installed_receipts(manager.config_dir()).is_empty());
}

#[tokio::test]
async fn import_multiple_ggufs_requests_mapping_then_succeeds_with_layout() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = VoiceModelManager::new(tmp.path().join("config"));
    let dir = tmp.path().join("双 模型");
    fs::create_dir_all(&dir).unwrap();
    let good = gguf_bytes("whisper", false);
    fs::write(dir.join("a.gguf"), gguf_bytes("qwen3_asr", true)).unwrap();
    fs::write(dir.join("b.gguf"), &good).unwrap();

    let first = manager.import_local(link_request("imp-map-1", &dir)).await.unwrap();
    assert!(first.needs_mapping);
    assert!(first.receipt.is_none());
    assert_eq!(first.detected_engine.as_deref(), Some("transcribe_cpp"));
    assert_eq!(first.detected_family.as_deref(), Some("qwen3_asr"));
    let prompt = first
        .missing_slots
        .iter()
        .find(|p| p.slot_key == "model")
        .expect("model slot prompt");
    assert!(prompt.required);
    assert_eq!(prompt.candidates, vec!["a.gguf".to_owned(), "b.gguf".to_owned()]);
    assert!(list_installed_receipts(manager.config_dir()).is_empty());

    // Follow-up with an explicit layout mapping.
    let mut req = link_request("imp-map-2", &dir);
    req.layout = Some(BTreeMap::from([(
        "model".to_owned(),
        LayoutEntry::Single("b.gguf".to_owned()),
    )]));
    let second = manager.import_local(req).await.unwrap();
    assert!(!second.needs_mapping, "missing: {:?}", second.missing_slots);
    let receipt = second.receipt.expect("receipt");
    assert_eq!(receipt.layout.get("model"), Some(&LayoutEntry::Single("b.gguf".into())));
    assert_eq!(receipt.files.len(), 2);
    let probed = receipt.probed_capabilities.as_ref().unwrap();
    assert_eq!(probed.input, InputCapability::Segment, "b.gguf is not streaming");

    // Mapping to a missing file reports the offending slot.
    let mut bad = link_request("imp-map-3", &dir);
    bad.layout = Some(BTreeMap::from([(
        "model".to_owned(),
        LayoutEntry::Single("missing.gguf".to_owned()),
    )]));
    let third = manager.import_local(bad).await.unwrap();
    assert!(third.needs_mapping);
    assert!(third.missing_slots.iter().any(|p| p.slot_key == "model"));
    assert!(third.receipt.is_none());
}

#[tokio::test]
async fn delete_managed_package_respects_shared_lease_then_reclaims() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let manager = VoiceModelManager::new(config.clone());
    let dir = tmp.path().join("copy source");
    fs::create_dir_all(&dir).unwrap();
    let bytes = gguf_bytes("qwen3_asr", true);
    fs::write(dir.join("model.gguf"), &bytes).unwrap();

    let mut req = link_request("imp-copy-1", &dir);
    req.handling = LocalImportHandling::Copy;
    let result = manager.import_local(req).await.unwrap();
    let receipt = result.receipt.expect("receipt");
    assert_eq!(receipt.ownership, PackageOwnership::Managed);
    let root = PathBuf::from(&receipt.root_path);
    let paths = VoiceStoragePaths::for_config_dir(&config);
    assert!(root.starts_with(&paths.packages_dir));
    assert_eq!(fs::read(root.join("model.gguf")).unwrap(), bytes);
    assert!(dir.join("model.gguf").exists(), "copy leaves the source in place");

    // While a shared lease is held (daemon/engine using the package), deletion defers.
    let shared = PackageLeaseLock::acquire_shared(&config, &receipt.package).unwrap();
    let pending = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: receipt.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 4,
            },
            &[],
        )
        .unwrap();
    assert_eq!(pending.outcome, DeleteOutcome::PendingCleanup);
    assert_eq!(pending.reclaimed_bytes, 0);
    assert_eq!(pending.selection_revision, 4);
    assert!(root.exists(), "files stay while lease is held");
    let stored = list_installed_receipts(&config)
        .into_iter()
        .find(|r| r.package == receipt.package)
        .expect("receipt still registered");
    assert!(stored.pending_cleanup);

    drop(shared);
    let removed = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: receipt.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 4,
            },
            &[],
        )
        .unwrap();
    assert_eq!(removed.outcome, DeleteOutcome::Removed);
    assert_eq!(removed.reclaimed_bytes, bytes.len() as u64);
    assert!(!root.exists());
    assert!(list_installed_receipts(&config).is_empty());
}

#[tokio::test]
async fn delete_refuses_packages_referenced_by_receipts_or_active_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let manager = VoiceModelManager::new(config.clone());

    let dir_a = tmp.path().join("dep source");
    fs::create_dir_all(&dir_a).unwrap();
    fs::write(dir_a.join("dep.gguf"), gguf_bytes("qwen3_asr", false)).unwrap();
    let a = manager.import_local(link_request("imp-a", &dir_a)).await.unwrap().receipt.unwrap();

    let dir_b = tmp.path().join("consumer source");
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_b.join("main.gguf"), gguf_bytes("whisper", false)).unwrap();
    let mut req_b = link_request("imp-b", &dir_b);
    req_b.handling = LocalImportHandling::Copy;
    let b = manager.import_local(req_b).await.unwrap().receipt.unwrap();

    // B's receipt records A as a dependency.
    let mut b_dep = b.clone();
    b_dep.dependencies = vec![a.package.clone()];
    write_receipt_atomic(&config, &b_dep).unwrap();

    let retained = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: a.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 1,
            },
            &[],
        )
        .unwrap();
    assert_eq!(retained.outcome, DeleteOutcome::RetainedByReferences);
    assert!(retained.referenced_by.contains(&b.package.canonical_key()));
    assert!(dir_a.join("dep.gguf").exists());

    // Active selection reference (active_refs) also blocks deletion.
    let dir_c = tmp.path().join("active source");
    fs::create_dir_all(&dir_c).unwrap();
    fs::write(dir_c.join("active.gguf"), gguf_bytes("qwen3_asr", true)).unwrap();
    let c = manager.import_local(link_request("imp-c", &dir_c)).await.unwrap().receipt.unwrap();
    let retained = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: c.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 2,
            },
            &[c.package.canonical_key()],
        )
        .unwrap();
    assert_eq!(retained.outcome, DeleteOutcome::RetainedByReferences);
    assert!(retained.referenced_by.contains(&c.package.canonical_key()));
    assert!(dir_c.join("active.gguf").exists());

    // Deleting a package with no references still works.
    let removed = manager
        .delete_model(
            &DeleteVoiceModelRequest {
                package: c.package.clone(),
                replace_with: None,
                disable_slot: false,
                expected_selection_revision: 2,
            },
            &[],
        )
        .unwrap();
    assert_eq!(removed.outcome, DeleteOutcome::Unregistered);
}

#[tokio::test]
async fn cleanup_scans_dry_runs_clears_leftovers_and_keeps_resumable_partials() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let manager = VoiceModelManager::new(config.clone());
    let paths = VoiceStoragePaths::for_config_dir(&config);
    paths.ensure_dirs().unwrap();

    // PendingDelete: a managed copy marked pending_cleanup.
    let pending_src = tmp.path().join("pending source");
    fs::create_dir_all(&pending_src).unwrap();
    let pending_bytes = gguf_bytes("qwen3_asr", false);
    fs::write(pending_src.join("pending.gguf"), &pending_bytes).unwrap();
    let mut req = link_request("imp-pending", &pending_src);
    req.handling = LocalImportHandling::Copy;
    let pending_receipt = manager.import_local(req).await.unwrap().receipt.unwrap();
    let mut marked = pending_receipt.clone();
    marked.pending_cleanup = true;
    write_receipt_atomic(&config, &marked).unwrap();
    let pending_root = PathBuf::from(&pending_receipt.root_path);
    assert!(pending_root.exists());

    // OrphanPackage: package dir without a receipt.
    let orphan = paths.packages_dir.join("orphan_abcdef");
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("blob.bin"), vec![1u8; 100]).unwrap();
    // FailedTemp: crash-leftover backup dir in packages + .tmp in staging.
    let old_backup = paths.packages_dir.join("thing.old-deadbeef");
    fs::create_dir_all(&old_backup).unwrap();
    fs::write(old_backup.join("x.bin"), vec![2u8; 17]).unwrap();
    let tmp_key = paths.staging_dir.join("tmp_key");
    fs::create_dir_all(&tmp_key).unwrap();
    fs::write(tmp_key.join("x.tmp"), vec![3u8; 13]).unwrap();
    // UncommittedStaging: leftover work file + loose file.
    let leftover = paths.staging_dir.join("leftover_key");
    fs::create_dir_all(leftover.join("work")).unwrap();
    fs::write(leftover.join("work").join("workfile.bin"), vec![4u8; 40]).unwrap();
    fs::write(paths.staging_dir.join("loose.bin"), vec![5u8; 7]).unwrap();
    // ResumablePartial with its meta sidecar.
    let partial_key = paths.staging_dir.join("partial_key");
    fs::create_dir_all(&partial_key).unwrap();
    let partial_file = partial_key.join("model.partial");
    fs::write(&partial_file, vec![6u8; 500]).unwrap();
    fs::write(partial_key.join("model.partial.meta.json"), vec![7u8; 50]).unwrap();

    // Dry run lists all five categories and touches nothing.
    let dry = manager
        .cleanup_voice_models(&CleanupVoiceModelsRequest { dry_run: true, items: vec![] }, &[])
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.reclaimed_bytes, 0);
    let kinds: std::collections::HashSet<CleanupItemKind> =
        dry.items.iter().map(|i| i.kind).collect();
    for expected in [
        CleanupItemKind::OrphanPackage,
        CleanupItemKind::UncommittedStaging,
        CleanupItemKind::FailedTemp,
        CleanupItemKind::ResumablePartial,
        CleanupItemKind::PendingDelete,
    ] {
        assert!(kinds.contains(&expected), "dry run missing kind {expected:?}: {:?}", dry.items);
    }
    assert!(dry.items.iter().all(|i| !i.removed && i.error.is_none()));
    let dry_total: u64 = dry.items.iter().map(|i| i.bytes).sum();
    assert_eq!(dry.total_candidate_bytes, dry_total);
    let split: Vec<String> = dry.items.iter().map(|i| i.item_id.clone()).collect();
    assert_eq!(split.len(), dry.items.len());
    assert!(orphan.exists() && pending_root.exists() && partial_file.exists());

    let partial_item = dry
        .items
        .iter()
        .find(|i| i.kind == CleanupItemKind::ResumablePartial)
        .expect("partial candidate")
        .clone();
    assert_eq!(partial_item.bytes, 500);
    let non_partial_total: u64 = dry
        .items
        .iter()
        .filter(|i| i.kind != CleanupItemKind::ResumablePartial)
        .map(|i| i.bytes)
        .sum();

    // Default cleanup removes the four non-resumable categories and keeps the partial.
    let cleaned = manager
        .cleanup_voice_models(&CleanupVoiceModelsRequest { dry_run: false, items: vec![] }, &[])
        .unwrap();
    assert!(!cleaned.dry_run);
    assert!(cleaned.items.iter().all(|i| i.kind != CleanupItemKind::ResumablePartial));
    assert!(cleaned.items.iter().all(|i| i.removed), "items: {:?}", cleaned.items);
    assert_eq!(cleaned.reclaimed_bytes, non_partial_total);
    assert_eq!(cleaned.total_candidate_bytes, non_partial_total);
    assert!(!orphan.exists());
    assert!(!old_backup.exists());
    assert!(!leftover.exists());
    assert!(!tmp_key.exists());
    assert!(!paths.staging_dir.join("loose.bin").exists());
    assert!(!pending_root.exists());
    assert!(list_installed_receipts(&config).is_empty(), "pending receipt removed");
    assert!(partial_file.exists(), "resumable partial preserved by default cleanup");
    assert!(partial_key.join("model.partial.meta.json").exists());
    assert_eq!(find_partials(&paths.staging_dir).len(), 1);

    // Explicitly selecting the partial removes it and its meta sidecar.
    let partial_clean = manager
        .cleanup_voice_models(
            &CleanupVoiceModelsRequest {
                dry_run: false,
                items: vec![partial_item.item_id.clone()],
            },
            &[],
        )
        .unwrap();
    assert_eq!(partial_clean.items.len(), 1);
    assert_eq!(partial_clean.items[0].kind, CleanupItemKind::ResumablePartial);
    assert!(partial_clean.items[0].removed);
    assert_eq!(partial_clean.reclaimed_bytes, 500);
    assert!(!partial_file.exists());
    assert!(!partial_key.join("model.partial.meta.json").exists());
    assert!(!partial_key.exists(), "empty staging dir pruned");
}

#[tokio::test]
async fn local_import_function_works_without_manager_and_copies_into_packages() {
    // Direct importer entry point (sync) used by the manager wrapper.
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("cfg");
    let src = tmp.path().join("plain");
    fs::create_dir_all(&src).unwrap();
    let bytes = gguf_bytes("qwen3_asr", true);
    fs::write(src.join("m.gguf"), &bytes).unwrap();
    let mut req = link_request("imp-direct", &src);
    req.handling = LocalImportHandling::Copy;
    let result = import_local_model(&config, &req).unwrap();
    let receipt = result.receipt.unwrap();
    assert_eq!(receipt.ownership, PackageOwnership::Managed);
    let root = PathBuf::from(&receipt.root_path);
    assert_eq!(fs::read(root.join("m.gguf")).unwrap(), bytes);
    assert!(list_installed_receipts(&config).iter().any(|r| r.package == receipt.package));
}

// ═════════════════════════ R2-W1: configurable timeouts, HF donor transport, unknown arch import ═════════════════════════

#[tokio::test]
async fn downloader_stall_timeout_is_configurable_and_zero_disables_it() {
    let body = pattern_body(8192);
    let mut cfg = ServerConfig::default();
    cfg.chunk_size = 4096;
    cfg.chunk_delay_ms = 1400;
    let server = TestServer::start(body.clone(), cfg);
    let tmp = tempfile::tempdir().unwrap();
    let sha = sha256_hex(&body);
    let no_headers: Vec<(String, String)> = Vec::new();
    let urls = [server.url("/slow.bin")];

    let stalled_partial = tmp.path().join("stalled.partial");
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let ev = events.clone();
    let req = ResumableDownload {
        urls: &urls,
        headers: &no_headers,
        proxy: None,
        partial_path: &stalled_partial,
        expected_size: Some(body.len() as u64),
        expected_sha256: Some(&sha),
        stop: StopFlag::new(),
        timeouts: DownloadTimeouts {
            metadata_secs: 60,
            connect_secs: 30,
            stall_secs: 1,
        },
    };
    let err = download_resumable(req, move |event| {
        if matches!(event, TransferEvent::Progress { .. }) {
            ev.lock().unwrap().push("progress".to_owned());
        }
    })
    .await
    .expect_err("stall_secs=1 must abort a stalled response body");
    assert_eq!(err.code, "network_error");
    assert!(err.message.contains("stalled"), "message={}", err.message);
    assert!(err.retryable);

    // stall_secs=0 disables the watchdog completely: the same slow body completes.
    let zero_partial = tmp.path().join("zero.partial");
    let events2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let ev2 = events2.clone();
    let req2 = ResumableDownload {
        urls: &urls,
        headers: &no_headers,
        proxy: None,
        partial_path: &zero_partial,
        expected_size: Some(body.len() as u64),
        expected_sha256: Some(&sha),
        stop: StopFlag::new(),
        timeouts: DownloadTimeouts {
            metadata_secs: 0,
            connect_secs: 0,
            stall_secs: 0,
        },
    };
    let outcome = download_resumable(req2, move |event| {
        if matches!(event, TransferEvent::Progress { .. }) {
            ev2.lock().unwrap().push("progress".to_owned());
        }
    })
    .await
    .expect("stall_secs=0 disables the idle watchdog");
    match outcome {
        TransferOutcome::Completed {
            bytes,
            sha256,
            verification,
        } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha);
            assert_eq!(verification, VerificationLevel::UpstreamDigest);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(fs::read(&zero_partial).unwrap(), body);
    assert!(!events.lock().unwrap().is_empty());
    assert!(!events2.lock().unwrap().is_empty());
}

fn hf_dynamic_entry(
    id: &str,
    revision: &str,
    repo: &str,
    path: &str,
    endpoint_ref: Option<String>,
    mirrors: Vec<Origin>,
    bytes: u64,
    sha256: &str,
) -> ModelCatalogEntry {
    ModelCatalogEntry {
        id: id.to_owned(),
        revision: revision.to_owned(),
        name: id.to_owned(),
        description: Some("test hugging face entry".to_owned()),
        kind: CatalogEntryKind::Asr,
        engine: "transcribe_cpp".to_owned(),
        family: "test".to_owned(),
        variant: "resolved".to_owned(),
        min_engine: None,
        languages: vec![],
        license: None,
        hardware: vec!["cpu".to_owned()],
        targets: vec![HOST_TARGET.to_owned()],
        recommended_rank: None,
        recommended: false,
        capabilities: ModelCapabilities {
            input: InputCapability::Segment,
            output: OutputCapability::None,
            voices: None,
            features: vec![],
            requires: vec![],
            options: None,
        },
        default_package: "resolved".to_owned(),
        packages: vec![ModelPackageSpec {
            key: "resolved".to_owned(),
            quant: None,
            format: "files".to_owned(),
            sources: vec![Artifact {
                role: "model".to_owned(),
                source: Origin::Hf {
                    repo: repo.to_owned(),
                    revision: revision.to_owned(),
                    path: path.to_owned(),
                    endpoint_ref,
                },
                mirrors,
                install_as: path.to_owned(),
                archive: ArchiveKind::None,
                bytes: Some(bytes),
                expanded_bytes: None,
                sha256: Some(sha256.to_owned()),
            }],
            requires: vec![],
            runtime_choices: vec![],
            layout: BTreeMap::from([(
                "model".to_owned(),
                LayoutEntry::Single(path.to_owned()),
            )]),
            load: BTreeMap::new(),
            session: BTreeMap::new(),
            defaults: BTreeMap::new(),
        }],
    }
}

fn write_dynamic_entries(config: &Path, entries: Vec<ModelCatalogEntry>) {
    let paths = VoiceStoragePaths::for_config_dir(config);
    paths.ensure_dirs().unwrap();
    fs::write(
        paths.root.join("resolved_entries.json"),
        serde_json::to_vec(&entries).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn hf_resolve_and_download_use_hf_hub_app_endpoint_token_and_report_progress() {
    let body = pattern_body(160_000);
    let sha = sha256_hex(&body);
    let resolved_sha = "0123456789abcdef0123456789abcdef01234567";
    let mut cfg = HfMockConfig::new(
        "local/tiny-asr",
        "nested/tiny-asr.gguf",
        resolved_sha,
        body.clone(),
    );
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 80;
    let server = HfMockServer::start(cfg);
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");

    // A dirty host-style token sitting next to the hub cache dir must never be
    // sent; only the application source definition's auth_ref is used.
    fs::create_dir_all(config.join("voice")).unwrap();
    fs::write(
        config.join("voice").join("token"),
        "host-dirty-token-must-not-leak",
    )
    .unwrap();
    let env_store = EnvFileStore::for_config_dir(&config);
    env_store
        .store(
            "VOICE_HF_TEST_TOKEN",
            &SecretValue::new("app-hf-token-777".to_owned()),
        )
        .unwrap();
    VoiceDefinitionStore::for_config_dir(&config)
        .save(
            VoiceDefinitionKind::Source,
            "mock-hf-mirror",
            None,
            None,
            Some(VoiceSourceDefinition {
                id: "mock-hf-mirror".to_owned(),
                name: "Mock HF Mirror".to_owned(),
                kind: VoiceSourceKind::Mirror,
                base_url: Some(server.base_url()),
                repo: None,
                revision: None,
                headers: vec![],
                proxy: None,
                priority: 0,
                mirrors_first: true,
                auth_ref: Some("VOICE_HF_TEST_TOKEN".to_owned()),
            }),
        )
        .expect("save app source definition");
    let manager = VoiceModelManager::new(config.clone());

    let resolved = manager
        .resolve_source(ResolveVoiceSourceRequest {
            source_ref: Some("mock-hf-mirror".to_owned()),
            url: None,
            repo: Some("local/tiny-asr".to_owned()),
            revision: Some("rev-2026".to_owned()),
            paths: vec!["nested/tiny-asr.gguf".to_owned()],
            engine_hint: Some("transcribe_cpp".to_owned()),
            kind_hint: Some(CatalogEntryKind::Asr),
        })
        .await
        .expect("resolve HF repo through app mirror definition");
    assert_eq!(resolved.resolved_revision, resolved_sha);
    assert_eq!(resolved.files.len(), 1);
    assert_eq!(resolved.files[0].path, "nested/tiny-asr.gguf");
    assert_eq!(resolved.files[0].bytes, Some(body.len() as u64));
    assert_eq!(resolved.files[0].sha256.as_deref(), Some(sha.as_str()));
    assert_eq!(
        resolved.files[0].download_url,
        format!(
            "{}/local/tiny-asr/resolve/{}/nested/tiny-asr.gguf",
            server.base_url(),
            resolved_sha
        )
    );
    assert_eq!(resolved.candidates.len(), 1);
    let candidate = resolved.candidates[0].clone();
    assert_eq!(candidate.id, "hf:local/tiny-asr");
    assert_eq!(candidate.revision, resolved_sha);
    assert_eq!(candidate.engine, "transcribe_cpp");
    assert_eq!(candidate.kind, CatalogEntryKind::Asr);
    let spec = candidate
        .packages
        .iter()
        .find(|p| p.key == candidate.default_package)
        .unwrap();
    assert_eq!(spec.sources.len(), 1);
    match &spec.sources[0].source {
        Origin::Hf {
            repo,
            revision,
            path,
            endpoint_ref,
        } => {
            assert_eq!(repo, "local/tiny-asr");
            assert_eq!(revision, resolved_sha);
            assert_eq!(path, "nested/tiny-asr.gguf");
            assert_eq!(endpoint_ref.as_deref(), Some("mock-hf-mirror"));
        }
        other => panic!("expected Origin::Hf, got {other:?}"),
    }

    let resolve_reqs: Vec<HfRecordedRequest> = server
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/api/models/"))
        .collect();
    assert!(!resolve_reqs.is_empty());
    assert!(
        resolve_reqs.iter().any(|r| {
            r.path
                .contains("/api/models/local/tiny-asr/revision/rev-2026")
                && r.path.contains("blobs=true")
                && r.authorization.as_deref() == Some("Bearer app-hf-token-777")
                && r.status == 200
        }),
        "resolve requests: {resolve_reqs:?}"
    );

    let package = direct_package(&candidate);
    let plan = manager
        .plan_download(&PlanVoiceDownloadRequest {
            package: package.clone(),
            runtime: None,
            source_ref: None,
        })
        .unwrap();
    assert_eq!(plan.missing.len(), 1);
    assert_eq!(plan.new_download_bytes, Some(body.len() as u64));

    let progress_events = Arc::new(Mutex::new(Vec::<DownloadJob>::new()));
    let pe = progress_events.clone();
    let observer = DownloadObserver::default()
        .with_progress(move |job| pe.lock().unwrap().push(job.clone()));
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-e2e".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            observer,
        )
        .expect("start HF download");
    let job_id = started.job_id.clone();
    let done = wait_terminal(&manager, &job_id, Duration::from_secs(15)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "job error: {:?}", done.error);
    let receipt = done.receipt.clone().expect("installed receipt");
    assert_eq!(receipt.package, package);
    assert_eq!(receipt.verification_level, VerificationLevel::UpstreamDigest);
    assert_eq!(receipt.total_bytes, body.len() as u64);
    assert_eq!(receipt.engine, "transcribe_cpp");
    assert_eq!(receipt.kind, CatalogEntryKind::Asr);
    assert_eq!(receipt.files.len(), 1);
    assert_eq!(receipt.files[0].relative_path, "nested/tiny-asr.gguf");
    assert_eq!(receipt.files[0].bytes, body.len() as u64);
    assert_eq!(receipt.files[0].sha256, sha);
    assert_eq!(
        receipt.layout.get("model"),
        Some(&LayoutEntry::Single("nested/tiny-asr.gguf".to_owned()))
    );
    let paths = VoiceStoragePaths::for_config_dir(&config);
    let root = PathBuf::from(&receipt.root_path);
    assert!(root.starts_with(&paths.packages_dir));
    assert_eq!(fs::read(root.join("nested/tiny-asr.gguf")).unwrap(), body);
    assert!(!done.can_resume);

    let saw_mid_progress = progress_events.lock().unwrap().iter().any(|j| {
        j.phase == DownloadJobPhase::Downloading
            && j.received_bytes > 0
            && j.received_bytes < body.len() as u64
    });
    assert!(
        saw_mid_progress,
        "expected intermediate Downloading progress, observed {:?}",
        progress_events
            .lock()
            .unwrap()
            .iter()
            .map(|j| (j.phase, j.received_bytes, j.total_bytes))
            .collect::<Vec<_>>()
    );

    let reqs = server.requests();
    let blob_path = format!(
        "/local/tiny-asr/resolve/{}/nested/tiny-asr.gguf",
        resolved_sha
    );
    let data_reqs: Vec<&HfRecordedRequest> = reqs
        .iter()
        .filter(|r| {
            r.path == blob_path
                && r.range
                    .as_deref()
                    .is_some_and(|v| v != "bytes=0-0")
        })
        .collect();
    assert!(!data_reqs.is_empty(), "no blob range requests: {reqs:?}");
    assert!(data_reqs
        .iter()
        .all(|r| r.status == 206 && r.authorization.as_deref() == Some("Bearer app-hf-token-777")));
    assert!(
        reqs.iter()
            .all(|r| r.authorization.as_deref() == Some("Bearer app-hf-token-777")),
        "unexpected auth headers: {reqs:?}"
    );
    assert!(
        reqs.iter().all(|r| r.method == "GET"),
        "unexpected method: {reqs:?}"
    );
    assert!(
        reqs.iter()
            .all(|r| !r.authorization.as_deref().unwrap_or("").contains("dirty"))
    );

    let model_dir = paths.hf_cache_dir.join("models--local--tiny-asr");
    assert!(
        model_dir.is_dir(),
        "hf cache repo dir missing at {}",
        model_dir.display()
    );
    let cached_files = collect_all_files(&model_dir);
    assert!(!cached_files.is_empty());
    assert!(cached_files
        .iter()
        .any(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0) == body.len() as u64));
    assert!(collect_sync_parts(&model_dir).is_empty());
    assert!(find_partials(&paths.staging_dir).is_empty());
}

#[tokio::test]
async fn manager_hf_cancel_keeps_sync_part_resumes_and_discards_when_not_kept() {
    let body = pattern_body(240_000);
    let sha = sha256_hex(&body);
    let mut resume_cfg = HfMockConfig::new(
        "local/tiny-asr",
        "nested/tiny-asr.gguf",
        "rev-resume-1",
        body.clone(),
    );
    resume_cfg.chunk_size = 8 * 1024;
    resume_cfg.chunk_delay_ms = 30;
    let resume_server = HfMockServer::start(resume_cfg);
    let mut discard_cfg = HfMockConfig::new(
        "local/tiny-asr",
        "nested/tiny-asr.gguf",
        "rev-discard-1",
        body.clone(),
    );
    discard_cfg.chunk_size = 8 * 1024;
    discard_cfg.chunk_delay_ms = 30;
    let discard_server = HfMockServer::start(discard_cfg);

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let entry = hf_dynamic_entry(
        "hf:resume",
        "rev-resume-1",
        "local/tiny-asr",
        "nested/tiny-asr.gguf",
        Some(resume_server.base_url()),
        vec![],
        body.len() as u64,
        &sha,
    );
    let discard_entry = hf_dynamic_entry(
        "hf:discard",
        "rev-discard-1",
        "local/tiny-asr",
        "nested/tiny-asr.gguf",
        Some(discard_server.base_url()),
        vec![],
        body.len() as u64,
        &sha,
    );
    write_dynamic_entries(&config, vec![entry.clone(), discard_entry.clone()]);
    let manager = VoiceModelManager::with_download_config(
        config.clone(),
        DownloadTimeouts::default(),
        HfTransferConfig {
            chunk_size: Some(16 * 1024),
            attempt_streams: vec![1],
            backoff_base_ms: 0,
        },
    );
    let paths = VoiceStoragePaths::for_config_dir(&config);
    let model_dir = paths.hf_cache_dir.join("models--local--tiny-asr");

    let package = direct_package(&entry);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-resume".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let job_id = started.job_id.clone();
    wait_job_until(
        &manager,
        &job_id,
        "hf partial committed bytes >= 32768",
        Duration::from_secs(10),
        |j| {
            j.phase == DownloadJobPhase::Downloading
                && collect_sync_parts(&model_dir)
                    .iter()
                    .any(|p| sync_part_committed(p).is_some_and(|c| c >= 32 * 1024))
        },
    )
    .await;
    let cancelled = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id.clone(),
            keep_partial: true,
        })
        .await
        .expect("cancel in-flight hf download");
    assert_eq!(cancelled.phase, DownloadJobPhase::Paused, "error: {:?}", cancelled.error);
    assert!(cancelled.error.is_none());
    assert!(cancelled.can_resume, "hf .sync.part must allow resume");
    assert!(cancelled.receipt.is_none());
    assert!(list_installed_receipts(&config).is_empty());
    assert!(
        find_partials(&paths.staging_dir).is_empty(),
        "hf-hub keeps its partial in hf_cache, not staging"
    );
    let sync_parts = collect_sync_parts(&model_dir);
    assert_eq!(sync_parts.len(), 1, "expected one .sync.part in {}", model_dir.display());
    let sync_bytes = fs::read(&sync_parts[0]).unwrap();
    assert_eq!(sync_bytes.len(), body.len() + 8, "hf .sync.part layout");
    let committed = u64::from_le_bytes(
        sync_bytes[sync_bytes.len() - 8..]
            .try_into()
            .expect("8-byte committed trailer"),
    );
    assert!(committed >= 32 * 1024 && committed <= body.len() as u64, "committed={committed}");
    let requests_before_resume = resume_server.requests().len();

    let resumed = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-resume-2".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: Some(job_id.clone()),
            },
            DownloadObserver::default(),
        )
        .expect("resume hf job");
    assert_eq!(resumed.job_id, job_id);
    let done = wait_terminal(&manager, &job_id, Duration::from_secs(15)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "done={done:?}");
    let receipt = done.receipt.expect("receipt after hf resume");
    assert_eq!(receipt.total_bytes, body.len() as u64);
    assert_eq!(receipt.verification_level, VerificationLevel::UpstreamDigest);
    let root = PathBuf::from(&receipt.root_path);
    assert_eq!(fs::read(root.join("nested/tiny-asr.gguf")).unwrap(), body);
    assert!(collect_sync_parts(&model_dir).is_empty(), "sync.part removed after completed resume");
    assert!(find_partials(&paths.staging_dir).is_empty());
    let all_resume_reqs = resume_server.requests();
    let new_reqs = &all_resume_reqs[requests_before_resume..];
    let data_reqs = data_range_requests(new_reqs, "/nested/tiny-asr.gguf");
    assert!(
        !data_reqs.is_empty(),
        "expected resumed data requests, got {new_reqs:?}"
    );
    let first_range = data_reqs[0]
        .range
        .as_deref()
        .expect("data request carries a Range header");
    let expected_prefix = format!("bytes={committed}-");
    assert!(
        first_range.starts_with(&expected_prefix),
        "first data range after resume must start at committed offset {committed}, got {first_range}; reqs={new_reqs:?}"
    );
    assert!(
        range_start(first_range).is_some_and(|start| start >= 32 * 1024),
        "resume fell back to restarting at a low offset: {first_range}"
    );
    assert!(
        data_reqs
            .iter()
            .all(|r| r.range.as_deref().is_some_and(|v| !v.starts_with("bytes=0-"))),
        "resume must never re-download from byte 0: {data_reqs:?}"
    );

    // keep_partial=false deletes the hf-hub .sync.part immediately.
    let package2 = direct_package(&discard_entry);
    let started2 = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-discard".to_owned(),
                package: package2.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let job_id2 = started2.job_id.clone();
    wait_job_until(
        &manager,
        &job_id2,
        "hf discard partial bytes",
        Duration::from_secs(10),
        |j| j.phase == DownloadJobPhase::Downloading && j.received_bytes >= 16 * 1024,
    )
    .await;
    let cancelled2 = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: job_id2.clone(),
            keep_partial: false,
        })
        .await
        .expect("cancel hf discard job");
    assert_eq!(cancelled2.phase, DownloadJobPhase::Cancelled);
    assert!(!cancelled2.can_resume);
    assert!(
        collect_sync_parts(&model_dir).is_empty(),
        "sync.part must be removed when keep_partial=false"
    );
    assert!(find_partials(&paths.staging_dir).is_empty());
    assert!(!paths
        .staging_dir
        .join(VoiceStoragePaths::safe_package_key(&package2))
        .exists());
    assert!(list_installed_receipts(&config)
        .iter()
        .all(|r| r.package != package2));
}

#[tokio::test]
async fn b1_1_hf_sibling_quant_install_preserves_paused_partial_and_resumes_from_offset() {
    // Same repo/revision, two sibling quantizations with distinct etags/content.
    let q4_body = pattern_body(240_000);
    let q8_body = pattern_body(160_000);
    let q4_sha = sha256_hex(&q4_body);
    let q8_sha = sha256_hex(&q8_body);
    assert_ne!(q4_sha, q8_sha);
    let repo = "local/multi-quant";
    let revision = "rev-sibling-quant-1";
    let mut cfg = HfMockConfig::new(repo, "q4.gguf", revision, q4_body.clone());
    cfg.extra_files = vec![("q8.gguf".to_owned(), q8_body.clone())];
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 30;
    let server = HfMockServer::start(cfg);

    let q4_entry = hf_dynamic_entry(
        "hf:sibling-q4",
        revision,
        repo,
        "q4.gguf",
        Some(server.base_url()),
        vec![],
        q4_body.len() as u64,
        &q4_sha,
    );
    let q8_entry = hf_dynamic_entry(
        "hf:sibling-q8",
        revision,
        repo,
        "q8.gguf",
        Some(server.base_url()),
        vec![],
        q8_body.len() as u64,
        &q8_sha,
    );

    // ── Phase 1: installing sibling q8 must not delete paused q4's `.sync.part`,
    // and resuming q4 must continue from its committed offset.
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    write_dynamic_entries(&config, vec![q4_entry.clone(), q8_entry.clone()]);
    let manager = VoiceModelManager::with_download_config(
        config.clone(),
        DownloadTimeouts::default(),
        HfTransferConfig {
            chunk_size: Some(16 * 1024),
            attempt_streams: vec![1],
            backoff_base_ms: 0,
        },
    );
    let paths = VoiceStoragePaths::for_config_dir(&config);
    let model_dir = paths.hf_cache_dir.join("models--local--multi-quant");
    let q4_part = model_dir.join("blobs").join(format!("{q4_sha}.sync.part"));
    let q8_part = model_dir.join("blobs").join(format!("{q8_sha}.sync.part"));
    let expected_q4_part_name = format!("{q4_sha}.sync.part");

    let q4_package = direct_package(&q4_entry);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-sibling-q4-pause".to_owned(),
                package: q4_package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let q4_job_id = started.job_id.clone();
    wait_job_until(
        &manager,
        &q4_job_id,
        "q4 committed partial >= 32768",
        Duration::from_secs(10),
        |j| {
            j.phase == DownloadJobPhase::Downloading
                && q4_part.is_file()
                && sync_part_committed(&q4_part).is_some_and(|c| c >= 32 * 1024)
        },
    )
    .await;
    let paused = manager
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: q4_job_id.clone(),
            keep_partial: true,
        })
        .await
        .expect("pause q4 with keep_partial");
    assert_eq!(paused.phase, DownloadJobPhase::Paused, "error: {:?}", paused.error);
    assert!(paused.error.is_none());
    assert!(paused.can_resume, "paused q4 .sync.part must allow resume");
    let q4_part_len = fs::metadata(&q4_part).expect("q4 .sync.part exists").len();
    let q4_committed = sync_part_committed(&q4_part).expect("q4 committed trailer");
    assert!(q4_committed >= 32 * 1024, "q4_committed={q4_committed}");
    assert_eq!(q4_part_len, q4_body.len() as u64 + 8);
    let sync_parts = collect_sync_parts(&model_dir);
    assert_eq!(sync_parts.len(), 1, "expected only q4 .sync.part, got {sync_parts:?}");
    assert_eq!(
        sync_parts[0].file_name().and_then(|n| n.to_str()),
        Some(expected_q4_part_name.as_str())
    );
    assert_eq!(sync_parts[0], q4_part);

    // While q4 is paused, install sibling q8 from the same repo/revision.
    let q8_package = direct_package(&q8_entry);
    let q8_started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-sibling-q8-install".to_owned(),
                package: q8_package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let q8_done = wait_terminal(&manager, &q8_started.job_id, Duration::from_secs(15)).await;
    assert_eq!(q8_done.phase, DownloadJobPhase::Installed, "q8_done={q8_done:?}");
    let q8_receipt = q8_done.receipt.expect("q8 receipt");
    assert_eq!(q8_receipt.total_bytes, q8_body.len() as u64);
    assert_eq!(q8_receipt.files[0].sha256, q8_sha);
    assert_eq!(
        fs::read(PathBuf::from(&q8_receipt.root_path).join("q8.gguf")).unwrap(),
        q8_body
    );

    // q4's owned `.sync.part` must remain intact and unchanged after q8 completes.
    assert!(q4_part.is_file(), "q4 .sync.part disappeared after sibling q8 install");
    assert_eq!(fs::metadata(&q4_part).unwrap().len(), q4_part_len);
    assert_eq!(sync_part_committed(&q4_part), Some(q4_committed));
    assert!(!q8_part.exists(), "completed q8 must not leave a .sync.part");
    assert_eq!(collect_sync_parts(&model_dir), vec![q4_part.clone()]);

    // Resume q4: it must continue from its committed offset, never from byte 0.
    let requests_before_resume = server.requests().len();
    let resumed = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-sibling-q4-resume".to_owned(),
                package: q4_package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: Some(q4_job_id.clone()),
            },
            DownloadObserver::default(),
        )
        .expect("resume q4 job");
    assert_eq!(resumed.job_id, q4_job_id);
    let done = wait_terminal(&manager, &q4_job_id, Duration::from_secs(15)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "done={done:?}");
    let receipt = done.receipt.expect("q4 receipt after resume");
    assert_eq!(receipt.total_bytes, q4_body.len() as u64);
    assert_eq!(receipt.files[0].sha256, q4_sha);
    let installed_q4 = fs::read(PathBuf::from(&receipt.root_path).join("q4.gguf")).unwrap();
    assert_eq!(sha256_hex(&installed_q4), q4_sha);
    assert_eq!(installed_q4, q4_body);
    assert!(!q4_part.exists(), "q4 .sync.part consumed by completed resume");
    assert!(!q8_part.exists());

    let all_resume_reqs = server.requests();
    let new_reqs = &all_resume_reqs[requests_before_resume..];
    let data_reqs = data_range_requests(new_reqs, "/q4.gguf");
    assert!(!data_reqs.is_empty(), "no resumed q4 data requests: {new_reqs:?}");
    let first_range = data_reqs[0].range.as_deref().expect("data request carries a Range header");
    assert!(
        first_range.starts_with(&format!("bytes={q4_committed}-")),
        "first resumed q4 range must start at committed offset {q4_committed}, got {first_range}; reqs={new_reqs:?}"
    );
    assert!(
        range_start(first_range).is_some_and(|start| start >= 32 * 1024),
        "q4 resume restarted at offset 0: {first_range}"
    );
    assert!(
        data_reqs
            .iter()
            .all(|r| r.range.as_deref().is_some_and(|v| !v.starts_with("bytes=0-"))),
        "q4 resume re-downloaded from byte 0: {data_reqs:?}"
    );

    // ── Phase 2: discarding a resumed paused job deletes only its own `.sync.part`,
    // never a sibling paused job's partial in the same repo.
    let tmp2 = tempfile::tempdir().unwrap();
    let config2 = tmp2.path().join("config");
    write_dynamic_entries(&config2, vec![q4_entry.clone(), q8_entry.clone()]);
    let manager2 = VoiceModelManager::with_download_config(
        config2.clone(),
        DownloadTimeouts::default(),
        HfTransferConfig {
            chunk_size: Some(16 * 1024),
            attempt_streams: vec![1],
            backoff_base_ms: 0,
        },
    );
    let paths2 = VoiceStoragePaths::for_config_dir(&config2);
    let model_dir2 = paths2.hf_cache_dir.join("models--local--multi-quant");
    let q4_part2 = model_dir2.join("blobs").join(format!("{q4_sha}.sync.part"));
    let q8_part2 = model_dir2.join("blobs").join(format!("{q8_sha}.sync.part"));
    let q4_package2 = direct_package(&q4_entry);
    let q8_package2 = direct_package(&q8_entry);

    let q4_started2 = manager2
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-control-q4-pause".to_owned(),
                package: q4_package2.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let q4_job2 = q4_started2.job_id.clone();
    wait_job_until(
        &manager2,
        &q4_job2,
        "control q4 committed partial >= 32768",
        Duration::from_secs(10),
        |j| {
            j.phase == DownloadJobPhase::Downloading
                && q4_part2.is_file()
                && sync_part_committed(&q4_part2).is_some_and(|c| c >= 32 * 1024)
        },
    )
    .await;
    let q4_paused2 = manager2
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: q4_job2.clone(),
            keep_partial: true,
        })
        .await
        .expect("pause control q4");
    assert_eq!(q4_paused2.phase, DownloadJobPhase::Paused, "error: {:?}", q4_paused2.error);
    assert!(q4_paused2.can_resume);
    let q4_committed2 = sync_part_committed(&q4_part2).expect("control q4 committed");

    let q8_started2 = manager2
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-control-q8-pause".to_owned(),
                package: q8_package2.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let q8_job2 = q8_started2.job_id.clone();
    wait_job_until(
        &manager2,
        &q8_job2,
        "control q8 committed partial >= 32768",
        Duration::from_secs(10),
        |j| {
            j.phase == DownloadJobPhase::Downloading
                && q8_part2.is_file()
                && sync_part_committed(&q8_part2).is_some_and(|c| c >= 32 * 1024)
        },
    )
    .await;
    let q8_paused2 = manager2
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: q8_job2.clone(),
            keep_partial: true,
        })
        .await
        .expect("pause control q8");
    assert_eq!(q8_paused2.phase, DownloadJobPhase::Paused, "error: {:?}", q8_paused2.error);
    assert!(q8_paused2.can_resume);
    let q8_part_len2 = fs::metadata(&q8_part2).expect("control q8 .sync.part exists").len();
    let q8_committed2 = sync_part_committed(&q8_part2).expect("control q8 committed");
    assert_eq!(collect_sync_parts(&model_dir2).len(), 2);

    // Resume q4, let it fetch more data, then cancel with keep_partial=false.
    let resumed2 = manager2
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-control-q4-resume".to_owned(),
                package: q4_package2.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: Some(q4_job2.clone()),
            },
            DownloadObserver::default(),
        )
        .expect("resume control q4");
    assert_eq!(resumed2.job_id, q4_job2);
    wait_job_until(
        &manager2,
        &q4_job2,
        "control q4 resumed progress",
        Duration::from_secs(10),
        |j| j.phase == DownloadJobPhase::Downloading && j.received_bytes > q4_committed2,
    )
    .await;
    let discarded = manager2
        .cancel_download(CancelVoiceDownloadRequest {
            job_id: q4_job2.clone(),
            keep_partial: false,
        })
        .await
        .expect("discard control q4");
    assert_eq!(discarded.phase, DownloadJobPhase::Cancelled, "error: {:?}", discarded.error);
    assert!(!discarded.can_resume);
    assert!(!q4_part2.exists(), "discarded q4 must delete its own .sync.part");
    assert!(
        q8_part2.is_file(),
        "discarding q4 must not delete sibling paused q8's .sync.part"
    );
    assert_eq!(fs::metadata(&q8_part2).unwrap().len(), q8_part_len2);
    assert_eq!(sync_part_committed(&q8_part2), Some(q8_committed2));
    assert_eq!(collect_sync_parts(&model_dir2), vec![q8_part2.clone()]);
    assert!(!paths2
        .staging_dir
        .join(VoiceStoragePaths::safe_package_key(&q4_package2))
        .exists());
    let q8_snapshot = manager2.get_job(&q8_job2).expect("paused q8 job remains");
    // Keeping the partial is a pause, and another job ending does not touch it.
    assert_eq!(q8_snapshot.phase, DownloadJobPhase::Paused);
    assert!(q8_snapshot.can_resume);
}

#[tokio::test]
async fn b1_1_hf_metadata_probe_hang_cancels_promptly_without_blocking_cancel_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let config_dir = tmp.path().join("cfg");
    let repo = "test-org/hang-meta-model";
    let revision = "main";
    let file_a = "weights-q4.gguf";
    let file_b = "weights-q8.gguf";
    let body_a = pattern_body(128 * 1024);
    let body_b = pattern_body(256 * 1024);
    let sha_a = sha256_hex(&body_a);
    let sha_b = sha256_hex(&body_b);
    let metadata_hung = Arc::new(AtomicBool::new(false));

    let mut cfg = HfMockConfig::new(repo, file_a, revision, body_a.clone());
    cfg.extra_files.push((file_b.to_owned(), body_b.clone()));
    cfg.chunk_size = 4 * 1024;
    cfg.chunk_delay_ms = 40;
    cfg.hang_metadata_for = Some((file_a.to_owned(), Arc::clone(&metadata_hung)));
    let server = HfMockServer::start(cfg);

    let entry_a = hf_dynamic_entry(
        "hf:hang-meta-q4",
        revision,
        repo,
        file_a,
        Some(server.base_url()),
        vec![],
        body_a.len() as u64,
        &sha_a,
    );
    let entry_b = hf_dynamic_entry(
        "hf:hang-meta-q8",
        revision,
        repo,
        file_b,
        Some(server.base_url()),
        vec![],
        body_b.len() as u64,
        &sha_b,
    );
    let pkg_a = direct_package(&entry_a);
    let pkg_b = direct_package(&entry_b);
    write_dynamic_entries(&config_dir, vec![entry_a, entry_b]);
    let manager = VoiceModelManager::with_download_config(
        config_dir,
        DownloadTimeouts {
            metadata_secs: 60,
            connect_secs: 30,
            stall_secs: 60,
        },
        HfTransferConfig {
            chunk_size: Some(16 * 1024),
            attempt_streams: vec![1],
            backoff_base_ms: 0,
        },
    );

    let job_a = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hang-a".to_owned(),
                package: pkg_a,
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .expect("start hanging metadata job A");
    let job_b = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-other-b".to_owned(),
                package: pkg_b,
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .expect("start concurrent job B");

    // Wait until the server has genuinely received job A's first `Range: bytes=0-0` metadata
    // probe and is holding the connection open without response headers.
    let wait_start = Instant::now();
    while !metadata_hung.load(Ordering::SeqCst) {
        assert!(
            wait_start.elapsed() < Duration::from_secs(5),
            "server never received job A's initial bytes=0-0 metadata probe"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Cancel BOTH jobs concurrently: job A must abort its hung `api.metadata` immediately and
    // must NOT stall `cancel_gate` for job B (well under the 60s metadata timeout).
    let cancel_started = Instant::now();
    let (res_a, res_b) = tokio::join!(
        manager.cancel_download(CancelVoiceDownloadRequest {
            job_id: job_a.job_id.clone(),
            keep_partial: false,
        }),
        manager.cancel_download(CancelVoiceDownloadRequest {
            job_id: job_b.job_id.clone(),
            keep_partial: false,
        }),
    );
    let cancel_elapsed = cancel_started.elapsed();
    assert!(
        cancel_elapsed < Duration::from_secs(4),
        "B1-1: cancelling hung HF metadata probe must finish promptly without blocking cancel_gate, took {:?}",
        cancel_elapsed
    );
    let snap_a = res_a.expect("cancel job A succeeds");
    let snap_b = res_b.expect("cancel job B succeeds");
    assert_eq!(snap_a.phase, DownloadJobPhase::Cancelled, "{snap_a:?}");
    assert_eq!(snap_b.phase, DownloadJobPhase::Cancelled, "{snap_b:?}");
}

#[tokio::test]
async fn hf_direct_transfer_reports_progress_and_never_uses_dirty_cache_token() {
    let body = pattern_body(80_000);
    let sha = sha256_hex(&body);
    let mut cfg = HfMockConfig::new("org/direct", "weights/model.gguf", "rev-direct-1", body.clone());
    cfg.chunk_size = 8 * 1024;
    cfg.chunk_delay_ms = 5;
    let server = HfMockServer::start(cfg);
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    fs::create_dir_all(config.join("voice")).unwrap();
    fs::write(
        config.join("voice").join("token"),
        "host-dirty-token-must-not-leak",
    )
    .unwrap();
    let paths = VoiceStoragePaths::for_config_dir(&config);
    let cache_dir = paths.hf_cache_dir;
    let staging = tmp.path().join("staging.partial");
    let endpoint = server.base_url();
    let tags = Arc::new(Mutex::new(Vec::<String>::new()));
    let tags_cb = tags.clone();
    let on_event = Arc::new(move |event: TransferEvent| {
        let tag = match event {
            TransferEvent::Started { received, .. } => format!("started:{received}"),
            TransferEvent::Progress { received, .. } => format!("progress:{received}"),
            TransferEvent::ResetPrefix { .. } => "reset".to_owned(),
            TransferEvent::Verifying => "verifying".to_owned(),
        };
        tags_cb.lock().unwrap().push(tag);
    });
    let transfer_cfg = HfTransferConfig {
        chunk_size: Some(16 * 1024),
        attempt_streams: vec![1],
        backoff_base_ms: 0,
    };
    let recorded_partials: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let outcome = download_hf_resumable(
        HfTransferRequest {
            repo: "org/direct",
            revision: "rev-direct-1",
            filename: "weights/model.gguf",
            cache_dir: &cache_dir,
            partial_path: &staging,
            endpoint: &endpoint,
            token: None,
            expected_size: Some(body.len() as u64),
            expected_sha256: Some(&sha),
            config: &transfer_cfg,
            timeouts: DownloadTimeouts::default(),
            stop: StopFlag::new(),
            partial_recorder: Some(&recorded_partials),
        },
        on_event,
    )
    .await
    .expect("direct hf-hub transfer");
    assert!(
        recorded_partials.lock().unwrap().is_empty(),
        "completed transfer must not record any .sync.part"
    );
    match outcome {
        TransferOutcome::Completed {
            bytes,
            sha256,
            verification,
        } => {
            assert_eq!(bytes, body.len() as u64);
            assert_eq!(sha256, sha);
            assert_eq!(verification, VerificationLevel::UpstreamDigest);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert_eq!(fs::read(&staging).unwrap(), body);
    let reqs = server.requests();
    assert!(!reqs.is_empty());
    assert!(
        reqs.iter().all(|r| r.authorization.is_none()),
        "dirty host/cache token leaked into request: {reqs:?}"
    );
    assert!(reqs.iter().any(|r| r.range.as_deref() == Some("bytes=0-0")));
    let observed = tags.lock().unwrap();
    assert!(observed.iter().any(|e| e == "started:0"), "events={observed:?}");
    let full_tag = format!("progress:{}", body.len());
    assert!(
        observed
            .iter()
            .any(|e| e.starts_with("progress:") && e != "progress:0" && e != &full_tag),
        "expected intermediate progress events: {observed:?}"
    );
    assert!(observed.iter().any(|e| e == "verifying"), "events={observed:?}");
    assert!(collect_sync_parts(&cache_dir).is_empty());
}

#[tokio::test]
async fn hf_primary_failure_falls_back_to_hf_endpoint_and_static_http_mirrors() {
    let body = pattern_body(120_000);
    let sha = sha256_hex(&body);
    let mut primary_cfg = HfMockConfig::new(
        "org/repo",
        "weights/model.gguf",
        "rev-mirror-1",
        body.clone(),
    );
    primary_cfg.fail_status = Some(404);
    let primary = HfMockServer::start(primary_cfg);
    let mut mirror_cfg = HfMockConfig::new(
        "org/repo",
        "weights/model.gguf",
        "rev-mirror-1",
        body.clone(),
    );
    mirror_cfg.chunk_size = 16 * 1024;
    let mirror = HfMockServer::start(mirror_cfg);
    let entry = hf_dynamic_entry(
        "hf:mirror-fallback",
        "rev-mirror-1",
        "org/repo",
        "weights/model.gguf",
        Some(primary.base_url()),
        vec![Origin::Url {
            source_ref: mirror.base_url(),
            path: None,
        }],
        body.len() as u64,
        &sha,
    );

    let static_body = pattern_body(90_000);
    let static_sha = sha256_hex(&static_body);
    let mut static_cfg = ServerConfig::default();
    static_cfg.chunk_size = 8 * 1024;
    let static_server = TestServer::start(static_body.clone(), static_cfg);
    let mut primary2_cfg = HfMockConfig::new(
        "org/static",
        "weights/static.gguf",
        "rev-static-1",
        static_body.clone(),
    );
    primary2_cfg.fail_status = Some(404);
    let primary2 = HfMockServer::start(primary2_cfg);
    let entry2 = hf_dynamic_entry(
        "hf:static-fallback",
        "rev-static-1",
        "org/static",
        "weights/static.gguf",
        Some(primary2.base_url()),
        vec![Origin::Url {
            source_ref: static_server.url(""),
            path: Some("weights/static.gguf".to_owned()),
        }],
        static_body.len() as u64,
        &static_sha,
    );

    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    write_dynamic_entries(&config, vec![entry.clone(), entry2.clone()]);
    let manager = VoiceModelManager::new(config.clone());

    let package = direct_package(&entry);
    let started = manager
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-mirror".to_owned(),
                package: package.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let done = wait_terminal(&manager, &started.job_id, Duration::from_secs(15)).await;
    assert_eq!(done.phase, DownloadJobPhase::Installed, "done={done:?}");
    let receipt = done.receipt.expect("receipt after hf mirror fallback");
    assert_eq!(receipt.total_bytes, body.len() as u64);
    assert_eq!(receipt.verification_level, VerificationLevel::UpstreamDigest);
    let root = PathBuf::from(&receipt.root_path);
    assert_eq!(fs::read(root.join("weights/model.gguf")).unwrap(), body);
    assert_eq!(receipt.files[0].sha256, sha);

    let primary_reqs = primary.requests();
    assert!(
        primary_reqs.iter().any(|r| {
            r.path == "/org/repo/resolve/rev-mirror-1/weights/model.gguf"
                && r.range.as_deref() == Some("bytes=0-0")
                && r.status == 404
        }),
        "primary reqs: {primary_reqs:?}"
    );
    let mirror_reqs = mirror.requests();
    assert!(
        mirror_reqs.iter().any(|r| {
            r.path == "/org/repo/resolve/rev-mirror-1/weights/model.gguf"
                && r.range.as_deref() == Some("bytes=0-0")
                && r.status == 206
        }),
        "mirror metadata reqs: {mirror_reqs:?}"
    );
    assert!(
        mirror_reqs.iter().any(|r| {
            r.path == "/org/repo/resolve/rev-mirror-1/weights/model.gguf"
                && r.range
                    .as_deref()
                    .is_some_and(|v| v != "bytes=0-0")
                && r.status == 206
        }),
        "mirror data reqs: {mirror_reqs:?}"
    );

    // Secondary path: HF primary fails over to a static HTTP mirror via Reqwest.
    let manager2 = VoiceModelManager::new(config.clone());
    let package2 = direct_package(&entry2);
    let started2 = manager2
        .start_download(
            DownloadVoiceModelRequest {
                request_id: "req-hf-static".to_owned(),
                package: package2.clone(),
                runtime: None,
                source_ref: None,
                resume_job_id: None,
            },
            DownloadObserver::default(),
        )
        .unwrap();
    let done2 = wait_terminal(&manager2, &started2.job_id, Duration::from_secs(15)).await;
    assert_eq!(done2.phase, DownloadJobPhase::Installed, "done2={done2:?}");
    let receipt2 = done2.receipt.expect("receipt after static http fallback");
    assert_eq!(receipt2.total_bytes, static_body.len() as u64);
    let root2 = PathBuf::from(&receipt2.root_path);
    assert_eq!(fs::read(root2.join("weights/static.gguf")).unwrap(), static_body);
    assert_eq!(receipt2.files[0].sha256, static_sha);
    assert!(!primary2.requests().is_empty());
    assert!(primary2.requests().iter().all(|r| r.status == 404));
    assert!(
        static_server
            .requests()
            .iter()
            .any(|r| r.method == "GET"),
        "static HTTP mirror must be fetched via Reqwest"
    );
}

#[tokio::test]
async fn unknown_gguf_architecture_imports_with_default_and_explicit_engine() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let manager = VoiceModelManager::new(config.clone());
    let dir = tmp.path().join("novel arch");
    fs::create_dir_all(&dir).unwrap();
    let bytes = gguf_bytes("my-new-asr-v2", true);
    let model = dir.join("model.gguf");
    fs::write(&model, &bytes).unwrap();

    let probe = probe_gguf_file(&model);
    assert_eq!(probe.verdict, Compatibility::Unknown);
    assert_eq!(probe.architecture.as_deref(), Some("my-new-asr-v2"));

    let result = manager
        .import_local(link_request("imp-unknown-1", &dir))
        .await
        .unwrap();
    assert!(!result.needs_mapping, "missing: {:?}", result.missing_slots);
    assert!(result.missing_slots.is_empty());
    assert_eq!(result.detected_engine.as_deref(), Some("transcribe_cpp"));
    assert_eq!(result.detected_family.as_deref(), Some("my-new-asr-v2"));
    let receipt = result.receipt.expect("unknown arch default import receipt");
    assert_eq!(receipt.engine, "transcribe_cpp");
    assert_eq!(receipt.kind, CatalogEntryKind::Asr);
    assert_eq!(
        receipt.layout.get("model"),
        Some(&LayoutEntry::Single("model.gguf".to_owned()))
    );
    assert_eq!(receipt.files[0].relative_path, "model.gguf");
    assert_eq!(receipt.files[0].sha256, sha256_hex(&bytes));
    assert!(list_installed_receipts(&config)
        .iter()
        .any(|r| r.package == receipt.package));

    let dir2 = tmp.path().join("novel arch explicit");
    fs::create_dir_all(&dir2).unwrap();
    fs::write(dir2.join("model.gguf"), &bytes).unwrap();
    let mut req = link_request("imp-unknown-2", &dir2);
    req.engine = Some("audio_cpp".to_owned());
    req.role = Some(CatalogEntryKind::Tts);
    let result2 = manager.import_local(req).await.unwrap();
    assert!(!result2.needs_mapping, "missing: {:?}", result2.missing_slots);
    assert_eq!(result2.detected_engine.as_deref(), Some("audio_cpp"));
    assert_eq!(result2.detected_family.as_deref(), Some("my-new-asr-v2"));
    let receipt2 = result2.receipt.expect("unknown arch explicit import receipt");
    assert_eq!(receipt2.engine, "audio_cpp");
    assert_eq!(receipt2.kind, CatalogEntryKind::Tts);
    assert!(receipt2.missing_runtime);
    assert_eq!(receipt2.files[0].sha256, sha256_hex(&bytes));
    assert!(list_installed_receipts(&config)
        .iter()
        .any(|r| r.package == receipt2.package));
}

#[test]
fn split_lexicon_catalog_defaults_are_zero_gpl_and_exclude_espeak_only_packages() {
    let sherpa_entries: Vec<&ModelCatalogEntry> = catalog_entries()
        .iter()
        .filter(|e| e.engine == "sherpa")
        .collect();
    assert!(!sherpa_entries.is_empty());

    // No Sherpa catalog entry may advertise espeak-ng as a feature or required layout role.
    for entry in &sherpa_entries {
        assert!(
            !entry
                .capabilities
                .features
                .iter()
                .any(|f| f.to_ascii_lowercase().contains("espeak")),
            "entry {} still advertises espeak feature: {:?}",
            entry.id,
            entry.capabilities.features
        );
        for pkg in &entry.packages {
            assert!(
                !pkg.layout.keys().any(|k| k.to_ascii_lowercase().contains("espeak")),
                "entry {} package {} still declares espeak layout role: {:?}",
                entry.id,
                pkg.key,
                pkg.layout
            );
        }
    }

    // Legacy espeak-only Piper packages are not offered as downloadable fake-available entries.
    for retired in [
        "sherpa:piper-zh_CN-huayan-medium",
        "sherpa:piper-en_US-amy-low",
        "sherpa:matcha-icefall-en_US-ljspeech",
        "sherpa:kitten-nano-en-v0_2",
    ] {
        assert!(
            find_catalog_entry(retired).is_none(),
            "espeak-only entry {retired} must not be advertised in the catalog"
        );
    }

    // Recommended CPU TTS presets point to zero-GPL Kokoro v1.1-zh FP32 (#1) and MeloTTS (#2).
    let mut recommended_tts: Vec<&ModelCatalogEntry> = sherpa_entries
        .iter()
        .copied()
        .filter(|e| e.kind == CatalogEntryKind::Tts && e.recommended)
        .collect();
    recommended_tts.sort_by_key(|e| e.recommended_rank.unwrap_or(u32::MAX));
    let recommended_ids: Vec<&str> = recommended_tts.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(
        recommended_ids,
        vec!["sherpa:kokoro-multi-lang-v1_1", "sherpa:melo-tts-zh-en"]
    );
    let kokoro = recommended_tts[0];
    assert_eq!(kokoro.default_package, "fp32");
    assert_eq!(kokoro.license.as_deref(), Some("Apache-2.0"));

    // Lexicon-backed Piper entries provide lexicon.txt + rule FSTs.
    for id in [
        "sherpa:piper-zh_CN-chaowen-medium",
        "sherpa:piper-zh_CN-xiao_ya-medium",
    ] {
        let entry = find_catalog_entry(id).unwrap_or_else(|| panic!("missing {id}"));
        let default_pkg = entry
            .packages
            .iter()
            .find(|p| p.key == entry.default_package)
            .expect("default package");
        assert_eq!(
            default_pkg.layout.get("lexicon"),
            Some(&LayoutEntry::Single("lexicon.txt".into()))
        );
        assert!(default_pkg.layout.contains_key("phone"));
        assert!(default_pkg.layout.contains_key("date"));
        assert!(default_pkg.layout.contains_key("number"));
    }
}

#[tokio::test]
async fn split_lexicon_local_import_accepts_lexicon_piper_and_flags_legacy_espeak_piper() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let manager = VoiceModelManager::new(config.clone());

    // 1. Positive (real official archive file list for chaowen & xiao_ya, including `MODEL_CARD`
    //    and `.onnx.json` with `phoneme_type: "pinyin"`): must pick the `.onnx` weight file,
    //    NEVER `MODEL_CARD`, and the verbatim imported receipt must pass `resolve_tts_recipe`.
    for (dir_name, model_name) in [
        ("vits-piper-zh_CN-chaowen-medium", "zh_CN-chaowen-medium.onnx"),
        ("vits-piper-zh_CN-xiao_ya-medium", "zh_CN-xiao_ya-medium.onnx"),
    ] {
        let dir = tmp.path().join(dir_name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("MODEL_CARD"), b"# Model card\n").unwrap();
        fs::write(dir.join(model_name), b"stub-onnx").unwrap();
        fs::write(
            dir.join(format!("{model_name}.json")),
            br#"{"phoneme_type":"pinyin","espeak":{"voice":"zh"}}"#,
        )
        .unwrap();
        fs::write(dir.join("tokens.txt"), b"a 1\n").unwrap();
        fs::write(dir.join("lexicon.txt"), b"ni3 n i3\n").unwrap();
        fs::write(dir.join("phone.fst"), b"fst").unwrap();
        fs::write(dir.join("date.fst"), b"fst").unwrap();
        fs::write(dir.join("number.fst"), b"fst").unwrap();

        let imported = manager
            .import_local(link_request(&format!("imp-{dir_name}"), &dir))
            .await
            .unwrap();
        assert!(
            !imported.needs_mapping,
            "{dir_name} must import cleanly, missing: {:?}",
            imported.missing_slots
        );
        assert_eq!(imported.detected_family.as_deref(), Some("vits_piper"));
        let receipt = imported.receipt.expect("imported lexicon piper receipt");
        assert_eq!(receipt.engine, "sherpa");
        assert_eq!(receipt.kind, CatalogEntryKind::Tts);
        assert_eq!(
            receipt.layout.get("model"),
            Some(&LayoutEntry::Single(model_name.into())),
            "must select the .onnx weight file, never MODEL_CARD"
        );
        assert_eq!(
            receipt.layout.get("lexicon"),
            Some(&LayoutEntry::Single("lexicon.txt".into()))
        );
        assert!(!receipt.layout.contains_key("espeak"));
        let recipe =
            kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(&receipt, &BTreeMap::new())
                .expect("verbatim imported piper receipt resolves cleanly");
        assert_eq!(recipe.kind, kiki_dive_runtime::models::voice::sherpa_tts::TtsRecipeKind::Piper);
        assert!(recipe.config.model.vits.model.as_deref().unwrap().ends_with(model_name));
        assert!(recipe.config.model.vits.lexicon.as_deref().unwrap().ends_with("lexicon.txt"));
    }

    // 2. Positive (real official Kokoro FP32 file list — keeping `model.onnx`, `dict/hmm_model.utf8`,
    //    `espeak-ng-data/phontab`, `LICENSE`, `README.md`, `voices.bin`, 3 lexicons, 3 FSTs — AND
    //    a flat Kokoro directory without `espeak-ng-data/` or `dict/`): BOTH must detect `kokoro`
    //    with `model == model.onnx` (never `dict/hmm_model.utf8`, never misclassified as Piper or
    //    SenseVoice ASR), omit `espeak`, and pass `resolve_tts_recipe` verbatim!
    for (label, with_historical_dirs) in [("kokoro-full", true), ("kokoro-flat", false)] {
        let kokoro_dir = tmp.path().join(label);
        fs::create_dir_all(&kokoro_dir).unwrap();
        fs::write(kokoro_dir.join("LICENSE"), b"Apache-2.0").unwrap();
        fs::write(kokoro_dir.join("README.md"), b"readme").unwrap();
        fs::write(kokoro_dir.join("model.onnx"), b"stub-onnx").unwrap();
        fs::write(kokoro_dir.join("voices.bin"), b"stub-voices").unwrap();
        fs::write(kokoro_dir.join("tokens.txt"), b"a 1\n").unwrap();
        fs::write(kokoro_dir.join("lexicon-zh.txt"), b"ni3 n i3\n").unwrap();
        fs::write(kokoro_dir.join("lexicon-us-en.txt"), b"hello h e l o\n").unwrap();
        fs::write(kokoro_dir.join("lexicon-gb-en.txt"), b"hello h e l o\n").unwrap();
        fs::write(kokoro_dir.join("phone-zh.fst"), b"fst").unwrap();
        fs::write(kokoro_dir.join("date-zh.fst"), b"fst").unwrap();
        fs::write(kokoro_dir.join("number-zh.fst"), b"fst").unwrap();
        if with_historical_dirs {
            fs::create_dir_all(kokoro_dir.join("dict")).unwrap();
            fs::write(kokoro_dir.join("dict/hmm_model.utf8"), b"hmm").unwrap();
            fs::create_dir_all(kokoro_dir.join("espeak-ng-data")).unwrap();
            fs::write(kokoro_dir.join("espeak-ng-data/phontab"), b"historical").unwrap();
        }

        let kokoro_imp = manager
            .import_local(link_request(&format!("imp-{label}"), &kokoro_dir))
            .await
            .unwrap();
        assert!(!kokoro_imp.needs_mapping, "{label} missing: {:?}", kokoro_imp.missing_slots);
        assert_eq!(kokoro_imp.detected_family.as_deref(), Some("kokoro"), "{label}");
        let kokoro_receipt = kokoro_imp.receipt.expect("kokoro receipt");
        assert_eq!(kokoro_receipt.kind, CatalogEntryKind::Tts);
        assert_eq!(
            kokoro_receipt.layout.get("model"),
            Some(&LayoutEntry::Single("model.onnx".into())),
            "{label}: must pick model.onnx, never dict/hmm_model.utf8"
        );
        assert_eq!(
            kokoro_receipt.layout.get("voices"),
            Some(&LayoutEntry::Single("voices.bin".into()))
        );
        assert!(kokoro_receipt.layout.contains_key("lexicon_zh"));
        assert!(kokoro_receipt.layout.contains_key("lexicon_en_us"));
        assert!(kokoro_receipt.layout.contains_key("lexicon_en_gb"));
        assert!(kokoro_receipt.layout.contains_key("phone_zh"));
        assert!(kokoro_receipt.layout.contains_key("date_zh"));
        assert!(kokoro_receipt.layout.contains_key("number_zh"));
        assert!(!kokoro_receipt.layout.contains_key("espeak"));
        let kokoro_recipe =
            kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(&kokoro_receipt, &BTreeMap::new())
                .expect("verbatim imported kokoro resolves cleanly");
        assert_eq!(
            kokoro_recipe.kind,
            kiki_dive_runtime::models::voice::sherpa_tts::TtsRecipeKind::Kokoro
        );
    }

    // 3. Negative (T3): legacy Chinese espeak Piper (`huayan`) MUST fail directly with
    //    `unsupported_package` on auto-import, retry with `tokens.txt`, explicit layout without
    //    lexicon, AND even if a pinyin `lexicon.txt` is dropped beside it — never offering fake
    //    lexicon candidates and never writing a receipt!
    let huayan_dir = tmp.path().join("vits-piper-zh_CN-huayan-medium");
    fs::create_dir_all(huayan_dir.join("espeak-ng-data")).unwrap();
    fs::write(huayan_dir.join("zh_CN-huayan-medium.onnx"), b"legacy-weights").unwrap();
    fs::write(
        huayan_dir.join("zh_CN-huayan-medium.onnx.json"),
        br#"{"phoneme_type":"espeak","espeak":{"voice":"cmn"}}"#,
    )
    .unwrap();
    fs::write(huayan_dir.join("tokens.txt"), b"a 1\n").unwrap();
    fs::write(huayan_dir.join("espeak-ng-data/phontab"), b"legacy-espeak").unwrap();

    let count_before = list_installed_receipts(&config).len();
    let err1 = manager
        .import_local(link_request("imp-huayan-1", &huayan_dir))
        .await
        .expect_err("legacy Chinese espeak Piper must fail directly, not offer fake candidates");
    assert_eq!(err1.code, "unsupported_package");

    let mut retry_tokens = link_request("imp-huayan-2", &huayan_dir);
    retry_tokens.layout = Some(BTreeMap::from([(
        "lexicon".to_owned(),
        LayoutEntry::Single("tokens.txt".to_owned()),
    )]));
    let err2 = manager
        .import_local(retry_tokens)
        .await
        .expect_err("mapping tokens.txt as lexicon on huayan must fail");
    assert_eq!(err2.code, "unsupported_package");

    let mut explicit_no_lex = link_request("imp-huayan-3", &huayan_dir);
    explicit_no_lex.role = Some(CatalogEntryKind::Tts);
    explicit_no_lex.layout = Some(BTreeMap::from([
        ("model".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx".to_owned())),
        ("tokens".to_owned(), LayoutEntry::Single("tokens.txt".to_owned())),
        ("config".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx.json".to_owned())),
    ]));
    let err3 = manager
        .import_local(explicit_no_lex)
        .await
        .expect_err("explicit layout without lexicon on huayan must fail");
    assert_eq!(err3.code, "unsupported_package");

    fs::write(huayan_dir.join("lexicon.txt"), b"ni3 n i3\n").unwrap();
    let err4 = manager
        .import_local(link_request("imp-huayan-4", &huayan_dir))
        .await
        .expect_err("dropping pinyin lexicon beside legacy Chinese espeak huayan must still fail");
    assert_eq!(err4.code, "unsupported_package");
    assert_eq!(
        list_installed_receipts(&config).len(),
        count_before,
        "failed huayan imports must not write any new receipt"
    );
    assert!(huayan_dir.join("zh_CN-huayan-medium.onnx").is_file());

    // 4. Positive multi-lexicon English Piper mapping flow: first import asks ONLY for the two
    //    real lexicon `.txt` files (never `tokens.txt` or `.onnx`), rejecting `tokens.txt` spoof,
    //    and retrying with `lexicon-en-us.txt` merges with inferred `{model, config, tokens}` into
    //    a complete valid receipt.
    let en_dir = tmp.path().join("vits-piper-en_US-lessac-medium");
    fs::create_dir_all(&en_dir).unwrap();
    fs::write(en_dir.join("en_US-lessac-medium.onnx"), b"stub-en-onnx").unwrap();
    fs::write(
        en_dir.join("en_US-lessac-medium.onnx.json"),
        br#"{"phoneme_type":"espeak","espeak":{"voice":"en-us"}}"#,
    )
    .unwrap();
    fs::write(en_dir.join("tokens.txt"), b"a 1\n").unwrap();
    fs::write(en_dir.join("lexicon-en-us.txt"), b"hello h e l o\n").unwrap();
    fs::write(en_dir.join("lexicon-en-gb.txt"), b"hello h e l o\n").unwrap();
    fs::write(en_dir.join("english_tn.fst"), b"fst").unwrap();

    let first_en = manager
        .import_local(link_request("imp-en-1", &en_dir))
        .await
        .unwrap();
    assert!(first_en.needs_mapping);
    assert!(first_en.receipt.is_none());
    let lex_slot = first_en
        .missing_slots
        .iter()
        .find(|s| s.slot_key == "lexicon")
        .expect("multi-lexicon English Piper asks to choose lexicon");
    assert_eq!(
        lex_slot.candidates,
        vec!["lexicon-en-gb.txt".to_owned(), "lexicon-en-us.txt".to_owned()],
        "candidates must include only real lexicon files, never tokens.txt or .onnx"
    );

    let mut spoof_en = link_request("imp-en-spoof", &en_dir);
    spoof_en.layout = Some(BTreeMap::from([(
        "lexicon".to_owned(),
        LayoutEntry::Single("tokens.txt".to_owned()),
    )]));
    manager
        .import_local(spoof_en)
        .await
        .expect_err("pointing lexicon at tokens.txt must be rejected");

    let mut complete_en = link_request("imp-en-2", &en_dir);
    complete_en.layout = Some(BTreeMap::from([(
        "lexicon".to_owned(),
        LayoutEntry::Single("lexicon-en-us.txt".to_owned()),
    )]));
    let done_en = manager.import_local(complete_en).await.unwrap();
    assert!(!done_en.needs_mapping, "missing: {:?}", done_en.missing_slots);
    let en_receipt = done_en.receipt.expect("merged English Piper receipt");
    assert_eq!(
        en_receipt.layout.get("model"),
        Some(&LayoutEntry::Single("en_US-lessac-medium.onnx".into()))
    );
    assert_eq!(
        en_receipt.layout.get("tokens"),
        Some(&LayoutEntry::Single("tokens.txt".into()))
    );
    assert_eq!(
        en_receipt.layout.get("lexicon"),
        Some(&LayoutEntry::Single("lexicon-en-us.txt".into()))
    );
    kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(&en_receipt, &BTreeMap::new())
        .expect("merged English Piper receipt resolves cleanly");

    // 5. Pre-existing legacy `huayan` receipt on disk remains visible in inventory (never deleted)
    //    without blocking other installed packages.
    let legacy_pkg = pkg("sherpa:piper-zh_CN-huayan-medium", "vits-piper-zh_CN-huayan-medium", "default");
    let mut legacy_receipt = fake_receipt(&huayan_dir, &legacy_pkg);
    legacy_receipt.engine = "sherpa".to_owned();
    legacy_receipt.kind = CatalogEntryKind::Tts;
    legacy_receipt.layout = BTreeMap::from([
        ("model".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx".into())),
        ("config".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx.json".into())),
        ("tokens".to_owned(), LayoutEntry::Single("tokens.txt".into())),
        ("espeak".to_owned(), LayoutEntry::Single("espeak-ng-data".into())),
    ]);
    write_receipt_atomic(&config, &legacy_receipt).expect("persist pre-existing legacy receipt");

    let inv = manager.list_inventory(sample_state());
    assert!(inv.installed.iter().any(|r| r.package == legacy_pkg));
    assert!(inv.installed.iter().any(|r| r.package == en_receipt.package));

    // 6. R2 T3 closure: in a multi-weight directory containing both pinyin `chaowen` and legacy
    //    espeak `huayan`, explicitly choosing `model = zh_CN-huayan-medium.onnx` without setting
    //    `config` must pair with `huayan`'s own `.onnx.json` and fail with `unsupported_package`
    //    (writing NO receipt), while explicitly choosing `chaowen` succeeds with `chaowen`'s
    //    sidecar. Even a manually forged receipt pairing `huayan.onnx` + `chaowen.onnx.json` must
    //    be rejected by `sherpa_tts::resolve_tts_recipe` under both default and `recipe=vits`.
    let dual_dir = tmp.path().join("dual-piper-weights");
    fs::create_dir_all(&dual_dir).unwrap();
    fs::write(dual_dir.join("zh_CN-chaowen-medium.onnx"), b"stub-chaowen").unwrap();
    fs::write(
        dual_dir.join("zh_CN-chaowen-medium.onnx.json"),
        r#"{"audio":{"sample_rate":22050},"phoneme_type":"pinyin"}"#,
    )
    .unwrap();
    fs::write(dual_dir.join("zh_CN-huayan-medium.onnx"), b"stub-huayan").unwrap();
    fs::write(
        dual_dir.join("zh_CN-huayan-medium.onnx.json"),
        r#"{"audio":{"sample_rate":22050},"espeak":{"voice":"cmn"},"phoneme_type":"espeak"}"#,
    )
    .unwrap();
    fs::write(dual_dir.join("tokens.txt"), "a 1\n").unwrap();
    fs::write(dual_dir.join("lexicon.txt"), "你好 ni3 hao3\n").unwrap();

    let count_before = manager.list_inventory(sample_state()).installed.len();
    let mut pick_huayan = link_request("imp-dual-huayan", &dual_dir);
    pick_huayan.layout = Some(BTreeMap::from([(
        "model".to_owned(),
        LayoutEntry::Single("zh_CN-huayan-medium.onnx".to_owned()),
    )]));
    let dual_err = manager
        .import_local(pick_huayan)
        .await
        .expect_err("explicitly selecting huayan in multi-weight dir must be rejected");
    assert_eq!(dual_err.code, "unsupported_package");
    assert_eq!(
        manager.list_inventory(sample_state()).installed.len(),
        count_before,
        "rejected multi-weight huayan import must not write any receipt"
    );

    let forged_pkg = pkg("local:forged-huayan-chaowen", "v1", "local");
    let mut forged = fake_receipt(&dual_dir, &forged_pkg);
    forged.engine = "sherpa".to_owned();
    forged.kind = CatalogEntryKind::Tts;
    forged.layout = BTreeMap::from([
        ("model".to_owned(), LayoutEntry::Single("zh_CN-huayan-medium.onnx".into())),
        ("config".to_owned(), LayoutEntry::Single("zh_CN-chaowen-medium.onnx.json".into())),
        ("tokens".to_owned(), LayoutEntry::Single("tokens.txt".into())),
        ("lexicon".to_owned(), LayoutEntry::Single("lexicon.txt".into())),
    ]);
    assert!(
        kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(&forged, &BTreeMap::new()).is_err(),
        "forged receipt pairing huayan.onnx with chaowen.onnx.json must still inspect huayan.onnx.json"
    );
    assert!(
        kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(
            &forged,
            &BTreeMap::from([("recipe".to_owned(), serde_json::json!("vits"))]),
        )
        .is_err(),
        "recipe=vits alias must not bypass huayan.onnx.json check on forged receipt"
    );

    let mut pick_chaowen = link_request("imp-dual-chaowen", &dual_dir);
    pick_chaowen.layout = Some(BTreeMap::from([(
        "model".to_owned(),
        LayoutEntry::Single("zh_CN-chaowen-medium.onnx".to_owned()),
    )]));
    let dual_ok = manager
        .import_local(pick_chaowen)
        .await
        .expect("explicitly selecting chaowen in multi-weight dir must succeed");
    assert!(!dual_ok.needs_mapping);
    let dual_receipt = dual_ok.receipt.expect("chaowen receipt");
    assert_eq!(
        dual_receipt.layout.get("model"),
        Some(&LayoutEntry::Single("zh_CN-chaowen-medium.onnx".into()))
    );
    assert_eq!(
        dual_receipt.layout.get("config"),
        Some(&LayoutEntry::Single("zh_CN-chaowen-medium.onnx.json".into()))
    );
    kiki_dive_runtime::models::voice::sherpa_tts::resolve_tts_recipe(&dual_receipt, &BTreeMap::new())
        .expect("chaowen receipt from multi-weight dir resolves cleanly");
}

/// Real official archive E2E test (silent, zero GUI). Ignored by default because it requires the
/// three downloaded `k2-fsa/sherpa-onnx` `.tar.bz2` archives (`W1_REAL_ARCHIVES_DIR`).
#[tokio::test]
#[ignore = "requires W1_REAL_ARCHIVES_DIR with official sherpa-onnx tts-models archives"]
async fn split_lexicon_real_official_archives_end_to_end() {
    use kiki_dive_contract::{TtsBackendKind, TtsResponseFormat};
    use kiki_dive_contract::voice_hub::{
        ArchiveKind, VoiceBinding, VoiceHostKind, VoiceScope, VoiceSlot, VoiceSlotPhase,
    };
    use kiki_dive_runtime::models::{
        Ctx,
        tts::TtsSynthesisRequest,
        voice::runtime::VoiceRuntime,
    };
    use futures::StreamExt;
    use kiki_desktop_core::{
        commands::DesktopAppState,
        voice_commands::{
            SpeechOutputSource, import_local_voice_model_impl, set_speech_output_source_impl,
        },
        voice_models::extract_archive_safe,
    };

    let archives_dir = std::path::PathBuf::from(
        std::env::var_os("W1_REAL_ARCHIVES_DIR")
            .expect("set W1_REAL_ARCHIVES_DIR to directory containing official .tar.bz2 archives"),
    );
    let out_dir = std::env::var_os("W1_REAL_OUT_DIR").map(std::path::PathBuf::from);
    if let Some(dir) = &out_dir {
        fs::create_dir_all(dir).unwrap();
    }

    let tmp = tempfile::tempdir().unwrap();
    let config_dir = tmp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    let mut app = DesktopAppState::with_config_dir(config_dir.clone());
    app.auto_spawn_embedded_daemon = false;

    for (archive_stem, expected_family, expected_model) in [
        (
            "vits-piper-zh_CN-chaowen-medium",
            "vits_piper",
            "zh_CN-chaowen-medium.onnx",
        ),
        (
            "vits-piper-zh_CN-xiao_ya-medium",
            "vits_piper",
            "zh_CN-xiao_ya-medium.onnx",
        ),
        ("kokoro-multi-lang-v1_1", "kokoro", "model.onnx"),
    ] {
        let archive = archives_dir.join(format!("{archive_stem}.tar.bz2"));
        let extracted = tmp.path().join("extracted").join(archive_stem);
        let stats = extract_archive_safe(&archive, ArchiveKind::TarBz2, &extracted)
            .expect("extract official archive");
        assert!(stats.top_level_stripped);

        // Local import MUST succeed cleanly on the unmodified extracted official archive and
        // produce a receipt usable VERBATIM by VoiceRuntime::tts_adapter (no catalog override!).
        let imported = import_local_voice_model_impl(
            &app,
            None,
            link_request(&format!("real-{archive_stem}"), &extracted),
        )
        .await
        .expect("import official archive");
        assert!(
            !imported.needs_mapping,
            "{archive_stem} needs_mapping=true: {:?}",
            imported.missing_slots
        );
        assert_eq!(imported.detected_family.as_deref(), Some(expected_family));
        let receipt = imported.receipt.expect("verbatim imported receipt");
        assert_eq!(receipt.kind, CatalogEntryKind::Tts);
        assert_eq!(
            receipt.layout.get("model"),
            Some(&LayoutEntry::Single(expected_model.into()))
        );
        assert!(!receipt.layout.contains_key("espeak"));

        // Select the verbatim imported receipt through the real desktop no-daemon path.
        let binding = VoiceBinding::Package {
            package: receipt.package.clone(),
            runtime: None,
            options: BTreeMap::new(),
        };
        let not_applied = set_speech_output_source_impl(
            &app,
            None,
            SpeechOutputSource::VoiceHub {
                binding: binding.clone(),
            },
        )
        .await
        .expect("select verbatim imported receipt");
        assert!(not_applied.is_empty());

        let (cfg, _, err) = app.load_config_checked();
        assert_eq!(err, None);
        let rt = VoiceRuntime::new_with_power(
            config_dir.clone(),
            &cfg.voice,
            VoiceHostKind::Embedded,
            true,
        );
        let tts_slot = rt
            .snapshot()
            .bindings
            .into_iter()
            .find(|s| s.scope == VoiceScope::All && s.slot == VoiceSlot::Tts)
            .unwrap();
        assert_eq!(tts_slot.phase, VoiceSlotPhase::Active);
        assert_eq!(tts_slot.error, None);

        let prompts: &[(&str, &str)] = if archive_stem.contains("kokoro") {
            &[
                ("zh", "你好世界，今天天气很好。"),
                ("en", "The quick brown fox jumps over the lazy dog."),
                ("tech", "Please open RustCUA and Kiki Dive on Windows."),
            ]
        } else {
            &[("zh", "你好世界，今天天气很好。")]
        };

        for (tag, text) in prompts {
            let ctx = Ctx {
                budget: None,
                memory: Default::default(),
                execution_mode: Default::default(),
                command_origin: None,
                session_id: format!("real-{archive_stem}-{tag}"),
                generation_id: 1,
                deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
                cancellation_token: Default::default(),
            };
            let profile = TtsSynthesisRequest {
                backend: TtsBackendKind::VoiceHub,
                endpoint: None,
                model: "sherpa".to_owned(),
                voice: String::new(),
                format: TtsResponseFormat::Pcm,
                verified_pcm_24k_stream: true,
                max_audio_ms: 30_000,
                max_response_bytes: 2_097_152,
                local_only: true,
            };
            let mut stream = rt
                .tts_adapter(VoiceScope::All)
                .open(ctx, (*text).to_owned(), profile);
            let mut samples = Vec::<i16>::new();
            while let Some(chunk) = stream.next().await {
                let pcm = chunk.expect("native sherpa-onnx synthesis chunk");
                samples.extend(pcm);
            }
            assert!(
                samples.len() > 12_000 && samples.iter().any(|&s| s != 0),
                "{archive_stem} {tag}: unexpectedly short/silent PCM ({} samples)",
                samples.len()
            );
            println!(
                "REAL_E2E_OK archive={archive_stem} tag={tag} samples={} duration_s={:.2}",
                samples.len(),
                samples.len() as f64 / 24_000.0
            );
            if let Some(dir) = &out_dir {
                let wav_path = dir.join(format!("r2-{archive_stem}-{tag}.wav"));
                let wav = kiki_dive_runtime::models::voice::audio_norm::encode_pcm16_wav(&samples, 24_000)
                    .expect("encode 24k PCM WAV");
                fs::write(&wav_path, wav).unwrap();
            }
        }
        rt.set_power_state(false, 2);
    }
}
