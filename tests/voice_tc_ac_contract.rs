//! Wave 3-A3/A4 contract tests: Handy `TranscribeSupervisor` + transcribe-cpp adapter, and
//! audio.cpp v0.9.9 loopback server manager + SSE/WAV TTS adapter.
//!
//! All tests are silent: no physical audio devices are touched and synthesized PCM stays in
//! memory. The real `voice-transcribe.exe` is exercised when present in the sibling worker
//! worktree; deterministic behaviors use std-only mock executables compiled with `rustc` at
//! test time and raw loopback HTTP servers.
#![cfg(feature = "voice-hub")]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use kiki_dive_contract::transcribe_wire::{
    DeviceSelector, TranscribeBackend, TranscribeRunOptions, TranscribeStreamOptions,
};
use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, InstalledPackageReceipt, LayoutEntry, ModelCapabilities, PackageOwnership,
    PackageRef, PcmSampleFormat, SetVoiceResidencyRequest, VerificationLevel, VoiceBinding,
    VoiceHostKind, VoiceResidencyAction, VoiceScope, VoiceSlot,
};
use kiki_dive_runtime::config::{MemoryConfig, VoiceConfig};
use kiki_dive_runtime::control::ExecutionMode;
use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
use kiki_dive_runtime::models::voice::audiocpp_server::{
    AudioCppLaunchSpec, AudioCppServerConfig, AudioCppServerManager,
};
use kiki_dive_runtime::models::voice::audiocpp_tts::{
    AudiocppVariant, open_audiocpp_tts, plan_audiocpp_request, synthesize_audiocpp_http_stream,
};
use kiki_dive_runtime::models::voice::receipts::{PackageLeaseLock, write_receipt_atomic};
use kiki_dive_runtime::models::voice::runtime::VoiceRuntime;
use kiki_dive_runtime::models::voice::transcribe_asr::{open_transcribe_asr, refine_utterance};
use kiki_dive_runtime::models::voice::transcribe_supervisor::{
    LoadSpec, TranscribeSupervisor,
};
use kiki_dive_runtime::models::{Ctx, ModelError, Output, Pcm, SpeechEvent};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn env_guard() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn test_ctx() -> Ctx {
    Ctx {
        budget: None,
        memory: MemoryConfig::default(),
        execution_mode: ExecutionMode::default(),
        command_origin: None,
        session_id: "voice-tc-ac-contract".to_owned(),
        generation_id: 1,
        deadline: tokio::time::Instant::now() + Duration::from_secs(30),
        cancellation_token: CancellationToken::new(),
    }
}

fn layout(entries: &[(&str, &str)]) -> BTreeMap<String, LayoutEntry> {
    entries
        .iter()
        .map(|(role, path)| ((*role).to_owned(), LayoutEntry::Single((*path).to_owned())))
        .collect()
}

fn make_receipt(
    root: &Path,
    id: &str,
    engine: &str,
    kind: CatalogEntryKind,
    layout: BTreeMap<String, LayoutEntry>,
    probed: Option<ModelCapabilities>,
) -> InstalledPackageReceipt {
    make_receipt_with_package_key(
        root,
        id,
        &id.replace(':', "-"),
        engine,
        kind,
        layout,
        probed,
    )
}

fn make_receipt_with_package_key(
    root: &Path,
    id: &str,
    package_key: &str,
    engine: &str,
    kind: CatalogEntryKind,
    layout: BTreeMap<String, LayoutEntry>,
    probed: Option<ModelCapabilities>,
) -> InstalledPackageReceipt {
    InstalledPackageReceipt {
        package: PackageRef {
            id: id.to_owned(),
            revision: "r1".to_owned(),
            package_key: package_key.to_owned(),
            target: "windows-x64".to_owned(),
        },
        engine: engine.to_owned(),
        kind,
        name: id.to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: root.to_string_lossy().into_owned(),
        total_bytes: 0,
        expanded_bytes: 0,
        files: Vec::new(),
        layout,
        dependencies: Vec::new(),
        runtime_ref: None,
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: probed,
    }
}

fn copy_with_suffix(src: &Path, dir: &Path, stem: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let dst = dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(src, &dst).unwrap();
    dst
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // A killed worker stays around as a zombie until the supervisor next looks at it.
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    let state = String::from_utf8_lossy(&state.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    // SAFETY: Only called with the pid of a mock this test started.
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

async fn wait_until(mut check: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ───────────────────────────── Mock executables ─────────────────────────────

static MOCK_WORKER_EXE: OnceLock<PathBuf> = OnceLock::new();
static MOCK_SERVER_EXE: OnceLock<PathBuf> = OnceLock::new();

fn compile_mock(name: &str, source: &str) -> PathBuf {
    let root = std::env::temp_dir().join("deskdive-voice-tc-ac-mocks");
    std::fs::create_dir_all(&root).unwrap();
    let src = root.join(format!("{name}.rs"));
    let exe = root.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&src, source).unwrap();
    let mut cmd = std::process::Command::new("rustc");
    cmd.arg("--edition=2021")
        .arg("-O")
        .arg("-o")
        .arg(&exe)
        .arg(&src);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd
        .status()
        .expect("rustc must be available on PATH");
    assert!(status.success(), "failed to compile mock executable {name}");
    exe
}

fn mock_worker_exe() -> PathBuf {
    MOCK_WORKER_EXE
        .get_or_init(|| compile_mock("mock_tc_worker", MOCK_WORKER_SRC))
        .clone()
}

fn mock_server_exe() -> PathBuf {
    MOCK_SERVER_EXE
        .get_or_init(|| compile_mock("mock_audiocpp_server", MOCK_SERVER_SRC))
        .clone()
}

const MOCK_WORKER_SRC: &str = r##"
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cpu_only = args.iter().any(|a| a == "--cpu-only");
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg_text = fs::read_to_string(exe_dir.join("mock.cfg")).unwrap_or_default();
    let mut cfg = HashMap::new();
    for line in cfg_text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            cfg.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let log_path = exe_dir.join("log.txt");
    let pid = std::process::id();
    let log = |event: &str, extra: &str| {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(f, "pid={pid} cpu_only={} event={event} {extra}", if cpu_only { 1 } else { 0 });
        }
    };
    log("start", "");
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let gpu_backend = cfg.get("gpu_backend").cloned().unwrap_or_default();
    let fail_load = cfg.get("fail_load").map(|v| v == "1").unwrap_or(false);
    let supports_streaming = cfg.get("supports_streaming").map(|v| v == "1").unwrap_or(false);
    let hang = cfg.get("hang").map(|v| v == "1").unwrap_or(false);
    let hang_once = cfg.get("hang_once").map(|v| v == "1").unwrap_or(false);
    let fail_once = cfg.get("fail_once").map(|v| v == "1").unwrap_or(false);
    let crash_once = cfg.get("crash_once").map(|v| v == "1").unwrap_or(false);
    let backend_error = cfg.get("backend_error").map(|v| v == "1").unwrap_or(false);
    let text_override = cfg.get("text").cloned();
    let mut loaded_on_gpu = false;
    let mut loaded_backend = String::from("cpu");
    while let Some(json) = read_frame(&mut reader) {
        let text = String::from_utf8_lossy(&json).to_string();
        if text.contains("\"Hello\"") {
            if text.contains("\"list_devices\":true") {
                write_json(&mut writer, "{\"Hello\":{\"protocol_version\":1,\"devices\":[{\"name\":\"CPU\",\"description\":\"Mock CPU\",\"kind\":\"cpu\",\"device_type\":\"Cpu\",\"device_id\":null,\"device_uuid\":null,\"memory_total\":1024,\"index\":0,\"key\":\"[\\\"cpu\\\",\\\"name\\\",\\\"CPU\\\"]\"}]}}");
            } else {
                write_json(&mut writer, "{\"Hello\":{\"protocol_version\":1}}");
            }
        } else if text.contains("\"Load\"") {
            let want_gpu = !cpu_only && !gpu_backend.is_empty() && !text.contains("\"backend\":\"Cpu\"");
            log("load", &format!("backend={} on_gpu={}", if want_gpu { gpu_backend.as_str() } else { "cpu" }, if want_gpu { 1 } else { 0 }));
            if fail_load {
                write_json(&mut writer, "{\"Error\":\"mock load failure\"}");
                continue;
            }
            loaded_on_gpu = want_gpu;
            loaded_backend = if want_gpu { gpu_backend.clone() } else { "cpu".to_string() };
            let device = if want_gpu { "GPU0" } else { "CPU" };
            let response = format!("{{\"Loaded\":{{\"arch\":\"qwen3-asr\",\"variant\":\"mock\",\"backend\":\"{}\",\"device\":\"{}\",\"device_uuid\":null,\"on_gpu\":{},\"capabilities\":{{\"native_sample_rate\":16000,\"languages\":[\"en\"],\"translate_target_languages\":[],\"max_timestamp_kind\":\"Auto\",\"supports_language_detect\":true,\"supports_translate\":false,\"supports_streaming\":{},\"supports_spec_decode\":false,\"max_audio_ms\":30000}},\"supports_initial_prompt\":true,\"supports_long_form\":true,\"supports_vocabulary\":true}}}}", loaded_backend, device, loaded_on_gpu, supports_streaming);
            write_json(&mut writer, &response);
        } else if text.contains("\"Run\"") {
            log("run", &format!("backend={}", loaded_backend));
            if backend_error && loaded_on_gpu {
                write_json(&mut writer, "{\"BackendError\":\"injected gpu failure\"}");
                continue;
            }
            if hang {
                thread::sleep(Duration::from_secs(60));
                continue;
            }
            if fail_once {
                let marker = exe_dir.join("fail_once.marker");
                if !marker.exists() {
                    let _ = fs::write(&marker, "1");
                    write_json(&mut writer, "{\"Error\":\"injected decode failure\"}");
                    continue;
                }
            }
            if crash_once {
                let marker = exe_dir.join("crash_once.marker");
                if !marker.exists() {
                    let _ = fs::write(&marker, "1");
                    std::process::exit(9);
                }
            }
            if hang_once {
                let marker = exe_dir.join("hang_once.marker");
                if !marker.exists() {
                    let _ = fs::write(&marker, "1");
                    thread::sleep(Duration::from_secs(60));
                    continue;
                }
            }
            let reply_text = text_override.clone().unwrap_or_else(|| "hello world".to_string());
            let response = format!("{{\"Transcript\":{{\"text\":\"{}\",\"raw_text\":\"{}\",\"language\":\"en\",\"timestamp_kind\":\"Auto\",\"segments\":[],\"speaker_segments\":[{{\"t0_ms\":0,\"t1_ms\":100,\"speaker_id\":0,\"p\":null}}],\"words\":[],\"tokens\":[{{\"id\":1,\"p\":null,\"t0_ms\":0,\"t1_ms\":50,\"seg_index\":0,\"word_index\":0,\"text\":\"{}\"}}],\"timings\":{{\"load_ms\":0.0,\"mel_ms\":0.0,\"encode_ms\":0.0,\"decode_ms\":0.0}}}}}}", reply_text, reply_text, reply_text);
            write_json(&mut writer, &response);
        } else if text.contains("\"StreamBegin\"") {
            log("stream_begin", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Feed\"") {
            log("feed", "");
            write_json(&mut writer, "{\"Fed\":{\"update\":{\"result_changed\":true,\"is_final\":false,\"revision\":1,\"input_received_ms\":40,\"audio_committed_ms\":20,\"buffered_ms\":0,\"committed_changed\":true,\"tentative_changed\":false},\"text\":{\"full\":\"hello\",\"committed\":\"hello\",\"tentative\":\"\"}}}");
        } else if text.contains("\"Finalize\"") {
            log("finalize", "");
            let reply_text = text_override.clone().unwrap_or_else(|| "hello world".to_string());
            let response = format!("{{\"Finalized\":{{\"update\":{{\"result_changed\":true,\"is_final\":true,\"revision\":2,\"input_received_ms\":80,\"audio_committed_ms\":80,\"buffered_ms\":0,\"committed_changed\":true,\"tentative_changed\":false}},\"text\":{{\"full\":\"{}\",\"committed\":\"{}\",\"tentative\":\"\"}},\"language\":\"en\"}}}}", reply_text, reply_text);
            write_json(&mut writer, &response);
        } else if text.contains("\"StreamReset\"") {
            log("stream_reset", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Unload\"") {
            log("unload", "");
            write_json(&mut writer, "\"Ok\"");
        } else if text.contains("\"Shutdown\"") {
            log("shutdown", "");
            write_json(&mut writer, "\"Ok\"");
            let _ = writer.flush();
            break;
        } else {
            write_json(&mut writer, "{\"Error\":\"unexpected request\"}");
        }
    }
}

fn read_frame(reader: &mut impl Read) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    let mut filled = 0;
    while filled < 4 {
        match reader.read(&mut len[filled..]) {
            Ok(0) => return None,
            Ok(n) => filled += n,
            Err(_) => return None,
        }
    }
    let json_len = u32::from_le_bytes(len) as usize;
    let mut json = vec![0u8; json_len];
    if reader.read_exact(&mut json).is_err() {
        return None;
    }
    let mut plen = [0u8; 4];
    if reader.read_exact(&mut plen).is_err() {
        return None;
    }
    let pcm_len = u32::from_le_bytes(plen) as usize;
    let mut pcm = vec![0u8; pcm_len];
    if pcm_len > 0 && reader.read_exact(&mut pcm).is_err() {
        return None;
    }
    Some(json)
}

fn write_json(writer: &mut impl Write, json: &str) {
    let bytes = json.as_bytes();
    let len = (bytes.len() as u32).to_le_bytes();
    let _ = writer.write_all(&len);
    let _ = writer.write_all(bytes);
    let _ = writer.write_all(&0u32.to_le_bytes());
    let _ = writer.flush();
}
"##;

const MOCK_SERVER_SRC: &str = r##"
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process;
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut config_path = String::new();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--config" && i + 1 < args.len() {
            config_path = args[i + 1].clone();
        }
        i += 1;
    }
    let cfg_text = fs::read_to_string(&config_path).unwrap_or_default();
    let port = extract_number(&cfg_text, "\"port\"").unwrap_or(0) as u16;
    let model_id = extract_string(&cfg_text, "\"id\"").unwrap_or_default();
    let mode = extract_string(&cfg_text, "\"mode\"").unwrap_or_else(|| "streaming".to_string());
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let cfg = read_cfg(&exe_dir.join("mock_server.cfg"));
    let log_path = exe_dir.join("server.log");
    let pid = process::id();
    append(&log_path, &format!("pid={pid} config={config_path} port={port} id={model_id} mode={mode}"));
    if let Some(ms) = cfg.get("startup_delay_ms").and_then(|v| v.parse::<u64>().ok()) {
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(_) => process::exit(2),
    };
    for incoming in listener.incoming() {
        let Ok(mut stream) = incoming else { continue; };
        handle(&mut stream, &exe_dir, &log_path, &model_id, &mode, &cfg);
    }
}

fn read_cfg(path: &std::path::Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let text = fs::read_to_string(path).unwrap_or_default();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    map
}

fn json_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn handle(
    stream: &mut TcpStream,
    exe_dir: &std::path::Path,
    log_path: &std::path::Path,
    model_id: &str,
    mode: &str,
    cfg: &HashMap<String, String>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 128 * 1024 {
            return;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let first_line = head.lines().next().unwrap_or("").to_string();
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut content_length = 0usize;
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => body.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let body_text = String::from_utf8_lossy(&body).to_string();
    let path = target.split('?').next().unwrap_or("");
    if method == "GET" && path == "/health" {
        let mut payload = String::from("{\"status\":\"ok\"");
        let backend = cfg.get("health_backend").map(String::as_str).unwrap_or("cpu");
        if backend != "none" && !backend.is_empty() {
            payload.push_str(&format!(",\"backend\":\"{}\"", json_escape(backend)));
        }
        if let Some(device) = cfg.get("health_device") {
            if device != "none" && !device.is_empty() {
                payload.push_str(&format!(",\"device_name\":\"{}\"", json_escape(device)));
            }
        }
        payload.push_str(",\"models\":1,\"version\":\"mock\"}");
        respond(stream, "200 OK", "application/json", payload.as_bytes());
        if cfg.get("exit_after_health").is_some_and(|v| v == "1") {
            process::exit(0);
        }
    } else if method == "GET" && path == "/openapi.json" {
        respond(stream, "200 OK", "application/json", b"{\"openapi\":\"3.1.0\",\"paths\":{}}");
    } else if method == "GET" && path == "/v1/models" {
        let reported_id = cfg
            .get("foreign_model_id")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| model_id.to_string());
        let mut entry = format!(
            "{{\"id\":\"{}\",\"configured\":true,\"task\":\"tts\",\"mode\":\"{}\",\"spec\":{{\"output_sample_rate\":24000,\"sampleRate\":24000}},\"params\":[]",
            json_escape(&reported_id),
            json_escape(mode)
        );
        if let Some(backend) = cfg.get("models_backend").filter(|v| *v != "none" && !v.is_empty()) {
            entry.push_str(&format!(",\"backend\":\"{}\"", json_escape(backend)));
        }
        if let Some(device) = cfg.get("models_device").filter(|v| *v != "none" && !v.is_empty()) {
            entry.push_str(&format!(",\"device\":\"{}\"", json_escape(device)));
        }
        entry.push('}');
        let payload = format!("{{\"object\":\"list\",\"data\":[{}]}}", entry);
        respond(stream, "200 OK", "application/json", payload.as_bytes());
    } else if method == "GET" && path == "/v1/audio/voices" {
        respond(stream, "200 OK", "application/json", b"{\"voices\":[]}");
    } else if method == "POST" && path == "/v1/tasks/unload_models" {
        append(&exe_dir.join("unload.log"), &body_text);
        match cfg.get("unload_mode").map(String::as_str).unwrap_or("ok") {
            "http500" => respond(
                stream,
                "500 Internal Server Error",
                "application/json",
                b"{\"error\":{\"message\":\"mock unload rejected\"}}",
            ),
            "error_field" => respond(
                stream,
                "200 OK",
                "application/json",
                b"{\"error\":\"mock unload failed\"}",
            ),
            "ok_false" => respond(
                stream,
                "200 OK",
                "application/json",
                b"{\"ok\":false}",
            ),
            "hang" => {
                std::thread::sleep(Duration::from_secs(10));
                respond(stream, "200 OK", "application/json", b"{\"status\":\"ok\"}");
            }
            _ => respond(stream, "200 OK", "application/json", b"{\"status\":\"ok\"}"),
        }
    } else if method == "POST" && path == "/v1/audio/speech" {
        append(&exe_dir.join("speech.log"), &body_text);
        if body_text.contains("\"stream_format\"") {
            let mut raw: Vec<u8> = Vec::new();
            for i in 0..240i32 {
                let value = ((i * 37) % 4000 - 2000) as i16;
                raw.extend_from_slice(&value.to_le_bytes());
            }
            let encoded = base64_encode(&raw);
            let sse = format!("data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{}\"}}\n\ndata: {{\"type\":\"speech.audio.done\",\"timing\":{{}}}}\n\ndata: [DONE]\n\n", encoded);
            respond(stream, "200 OK", "text/event-stream", sse.as_bytes());
        } else {
            let samples: Vec<i16> = vec![1000; 960];
            let wav = wav48k_mono(&samples);
            respond(stream, "200 OK", "audio/wav", &wav);
        }
    } else {
        respond(stream, "404 Not Found", "application/json", b"{\"error\":{\"message\":\"not found\"}}");
    }
    let _ = log_path;
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status, content_type, body.len());
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

fn append(path: &std::path::Path, line: &str) {
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_string(text: &str, key: &str) -> Option<String> {
    let pos = text.find(key)?;
    let rest = &text[pos + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let inner = after.strip_prefix('"')?;
    let end = inner.find('"')?;
    Some(inner[..end].to_string())
}

fn extract_number(text: &str, key: &str) -> Option<i64> {
    let pos = text.find(key)?;
    let rest = &text[pos + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = data.len() - i;
    if rem == 1 {
        let n = (data[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

fn wav48k_mono(samples: &[i16]) -> Vec<u8> {
    let data_len = samples.len() * 2;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}
"##;

fn install_mock_worker(dir: &Path, cfg: &str) -> PathBuf {
    let exe = copy_with_suffix(&mock_worker_exe(), dir, "voice-transcribe");
    std::fs::write(dir.join("mock.cfg"), cfg).unwrap();
    exe
}

fn install_mock_server(dir: &Path, cfg: &str) -> PathBuf {
    let exe = copy_with_suffix(&mock_server_exe(), dir, "audiocpp_server");
    std::fs::write(dir.join("mock_server.cfg"), cfg).unwrap();
    exe
}

// ───────────────────────────── Wave 3-A3: TranscribeSupervisor ─────────────────────────────

#[test]
fn real_worker_probe_load_failure_and_shutdown() {
    let Some(real) = std::env::var_os("KIKI_TEST_VOICE_TRANSCRIBE_EXE").map(PathBuf::from) else {
        eprintln!("KIKI_TEST_VOICE_TRANSCRIBE_EXE not set; skipping");
        return;
    };
    if !real.is_file() {
        eprintln!("real voice-transcribe.exe not present at {}; skipping", real.display());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let model = dir.path().join("dummy.gguf");
    std::fs::write(&model, b"GGUF\x00\x00\x00\x00").unwrap();
    let sup = TranscribeSupervisor::with_worker_exe(dir.path().to_path_buf(), real);

    let devices = sup.probe_devices().expect("real worker must list devices");
    assert!(!devices.is_empty(), "device list must not be empty");
    assert!(
        devices
            .iter()
            .any(|device| device.kind == "cpu" || device.name == "CPU"),
        "expected CPU device in {devices:?}"
    );

    // Deliberately loading a bogus GGUF must fail cleanly without leaving a resident worker.
    let result = sup.load(LoadSpec {
        path: model,
        backend: TranscribeBackend::Auto,
        device: DeviceSelector::Auto,
    });
    assert!(result.is_err(), "bogus GGUF load must fail");
    assert!(sup.worker_pid().is_none());
    assert!(sup.current_loaded().is_none());

    // The supervisor remains usable after the failed load (device probe still works).
    let devices_again = sup.probe_devices().expect("device probe after failed load");
    assert!(!devices_again.is_empty());

    sup.unload().wait();
    assert!(sup.worker_pid().is_none());
    sup.shutdown();
    assert!(sup.worker_pid().is_none());
    assert!(sup.current_loaded().is_none());
}

#[tokio::test]
async fn mock_worker_load_run_reuse_and_nan_confidence() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_worker(dir.path(), "");
    let model = dir.path().join("model.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let sup = TranscribeSupervisor::with_worker_exe(dir.path().to_path_buf(), exe);
    let spec = LoadSpec {
        path: model,
        backend: TranscribeBackend::Auto,
        device: DeviceSelector::Auto,
    };

    let info = sup.ensure_loaded(spec.clone()).expect("load mock model");
    assert_eq!(info.backend, "cpu");
    assert!(!info.on_gpu);
    assert_eq!(info.capabilities.native_sample_rate, 16_000);
    let pid1 = sup.worker_pid().expect("worker pid after load");
    assert!(pid_alive(pid1), "worker process {pid1} must be alive");

    let pcm = vec![0.05f32; 16_000];
    let transcript = sup
        .transcribe(pcm.clone(), TranscribeRunOptions::default())
        .expect("mock run");
    assert_eq!(transcript.text, "hello world");
    assert_eq!(transcript.language.as_deref(), Some("en"));
    let token = transcript.tokens.first().expect("token present");
    assert!(token.p.is_nan(), "null token confidence must deserialize to NaN");
    let speaker = transcript.speaker_segments.first().expect("speaker segment");
    assert!(speaker.p.is_nan(), "null speaker confidence must deserialize to NaN");

    // Same-spec ensure_loaded reuses the resident worker and its PID.
    let info2 = sup.ensure_loaded(spec).expect("ensure loaded again");
    assert_eq!(info2.backend, "cpu");
    assert_eq!(sup.worker_pid(), Some(pid1), "same-spec load must reuse worker PID");
    let transcript2 = sup
        .transcribe(pcm, TranscribeRunOptions::default())
        .expect("second run");
    assert_eq!(transcript2.text, "hello world");
    assert_eq!(sup.worker_pid(), Some(pid1), "multi-round transcription must reuse worker PID");

    let log = read_text(&dir.path().join("log.txt"));
    let starts: Vec<&str> = log.lines().filter(|l| l.contains("event=start")).collect();
    let loads: Vec<&str> = log.lines().filter(|l| l.contains("event=load")).collect();
    let runs: Vec<&str> = log.lines().filter(|l| l.contains("event=run")).collect();
    assert_eq!(starts.len(), 1, "expected one worker process, log:\n{log}");
    assert_eq!(loads.len(), 1, "expected one model load, log:\n{log}");
    assert!(runs.len() >= 2, "expected two runs, log:\n{log}");
    assert!(loads[0].contains(&format!("pid={pid1}")));

    sup.unload().wait();
    assert!(sup.worker_pid().is_none());
    assert!(
        wait_until(|| !pid_alive(pid1), Duration::from_secs(3)).await,
        "worker {pid1} must exit after unload"
    );
    sup.shutdown();
    assert!(sup.current_loaded().is_none());
}

#[tokio::test]
async fn mock_worker_gpu_backend_error_falls_back_to_cpu_only() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_worker(dir.path(), "gpu_backend=vulkan\nbackend_error=1\n");
    let model = dir.path().join("model.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let sup = TranscribeSupervisor::with_worker_exe(dir.path().to_path_buf(), exe);
    let spec = LoadSpec {
        path: model,
        backend: TranscribeBackend::Vulkan,
        device: DeviceSelector::Auto,
    };

    let info = sup.ensure_loaded(spec).expect("initial gpu load");
    assert!(info.on_gpu, "mock GPU worker must report on_gpu=true");
    assert_eq!(info.backend, "vulkan");

    let transcript = sup
        .transcribe(vec![0.1f32; 3200], TranscribeRunOptions::default())
        .expect("transcribe must recover onto CPU-only worker");
    assert_eq!(transcript.text, "hello world");

    let loaded = sup.current_loaded().expect("loaded info after fallback");
    assert!(!loaded.on_gpu, "fallback must report honest CPU backend");
    assert_eq!(loaded.backend, "cpu");

    let log = read_text(&dir.path().join("log.txt"));
    let loads: Vec<&str> = log.lines().filter(|l| l.contains("event=load")).collect();
    assert_eq!(loads.len(), 3, "expected initial GPU + fresh GPU + CPU-only loads, log:\n{log}");
    assert!(
        log.lines().any(|l| l.contains("event=load") && l.contains("cpu_only=1")),
        "a CPU-only worker must have been spawned, log:\n{log}"
    );
    assert!(
        log.lines().any(|l| l.contains("event=load") && l.contains("on_gpu=1")),
        "GPU worker was spawned first, log:\n{log}"
    );
    let runs: Vec<&str> = log.lines().filter(|l| l.contains("event=run")).collect();
    assert_eq!(runs.len(), 3, "two GPU backend errors then one CPU success, log:\n{log}");
    sup.shutdown();
}

#[tokio::test]
async fn mock_worker_streaming_progress_and_finalize() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_worker(dir.path(), "supports_streaming=1\n");
    let model = dir.path().join("model.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let sup = TranscribeSupervisor::with_worker_exe(dir.path().to_path_buf(), exe);
    let info = sup
        .ensure_loaded(LoadSpec {
            path: model,
            backend: TranscribeBackend::Auto,
            device: DeviceSelector::Auto,
        })
        .expect("load streaming mock");
    assert!(info.capabilities.supports_streaming);

    let previews: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&previews);
    let handle = sup
        .stream_begin(
            TranscribeRunOptions::default(),
            TranscribeStreamOptions::default(),
            move |progress| {
                if let Some(text) = progress.text {
                    sink.lock().unwrap().push(text.display());
                }
            },
        )
        .expect("stream_begin");
    sup.stream_feed(&handle, vec![0.1f32; 320]);
    sup.stream_feed(&handle, vec![0.1f32; 320]);
    let finalized = sup
        .stream_finalize(handle, true)
        .expect("stream_finalize")
        .expect("mock finalize result");
    assert_eq!(finalized.text.full, "hello world");
    assert_eq!(finalized.language.as_deref(), Some("en"));
    assert!(
        wait_until(|| !previews.lock().unwrap().is_empty(), Duration::from_secs(2)).await,
        "progress callback must have observed Fed previews"
    );
    assert!(previews.lock().unwrap().iter().any(|text| text == "hello"));

    let log = read_text(&dir.path().join("log.txt"));
    assert!(log.contains("event=stream_begin"), "log:\n{log}");
    assert_eq!(
        log.lines().filter(|l| l.contains("event=feed")).count(),
        2,
        "log:\n{log}"
    );
    assert!(log.contains("event=finalize"), "log:\n{log}");
    assert!(!log.contains("event=run"), "streaming must not fall back to Run, log:\n{log}");
    sup.shutdown();
}

#[tokio::test]
async fn mock_worker_external_kill_respawns_without_stale_replay() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_worker(dir.path(), "");
    let model = dir.path().join("model.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let sup = TranscribeSupervisor::with_worker_exe(dir.path().to_path_buf(), exe);
    let spec = LoadSpec {
        path: model,
        backend: TranscribeBackend::Auto,
        device: DeviceSelector::Auto,
    };
    sup.ensure_loaded(spec).expect("load");
    let pid1 = sup.worker_pid().expect("pid1");
    let first = sup
        .transcribe(vec![0.2f32; 3200], TranscribeRunOptions::default())
        .expect("first run");
    assert_eq!(first.text, "hello world");

    kill_pid(pid1);
    assert!(
        wait_until(|| !pid_alive(pid1), Duration::from_secs(3)).await,
        "killed worker must exit"
    );

    let recovered = sup
        .transcribe(vec![0.2f32; 3200], TranscribeRunOptions::default())
        .expect("transcribe after external kill must respawn");
    assert_eq!(recovered.text, "hello world");
    let pid2 = sup.worker_pid().expect("pid2");
    assert_ne!(pid2, pid1, "respawned worker must have a new PID");
    assert!(pid_alive(pid2));

    let log = read_text(&dir.path().join("log.txt"));
    let pid2_lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains(&format!("pid={pid2} ")))
        .collect();
    let load_index = pid2_lines
        .iter()
        .position(|line| line.contains("event=load"))
        .expect("new worker loaded the model");
    let run_index = pid2_lines
        .iter()
        .position(|line| line.contains("event=run"))
        .expect("new worker ran transcription");
    assert!(
        load_index < run_index,
        "new worker must load before run (no stale replay), lines: {pid2_lines:?}"
    );
    assert_eq!(
        pid2_lines.iter().filter(|line| line.contains("event=run")).count(),
        1,
        "killed run must not be replayed; lines: {pid2_lines:?}"
    );
    sup.shutdown();
}

// ───────────────────────────── Wave 3-A3: transcribe_asr adapter ─────────────────────────────

async fn collect_speech(mut stream: Output<SpeechEvent>) -> Vec<Result<SpeechEvent, ModelError>> {
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item);
    }
    out
}

fn speech_summary(items: &[Result<SpeechEvent, ModelError>]) -> (usize, usize, usize, usize, Option<String>) {
    let mut started = 0;
    let mut partials = 0;
    let mut finals = 0;
    let mut ended = 0;
    let mut final_text = None;
    for item in items {
        match item {
            Ok(SpeechEvent::SpeechStarted) => started += 1,
            Ok(SpeechEvent::Partial(_)) => partials += 1,
            Ok(SpeechEvent::Final(text)) => {
                finals += 1;
                final_text = Some(text.clone());
            }
            Ok(SpeechEvent::SpeechEnded) => ended += 1,
            _ => {}
        }
    }
    (started, partials, finals, ended, final_text)
}

fn transcribe_fixture(dir: &Path, cfg: &str) -> InstalledPackageReceipt {
    let exe = install_mock_worker(dir, cfg);
    let model = dir.join("model.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let receipt = make_receipt(
        dir,
        "transcribe-cpp:qwen3-asr-0.6b",
        "transcribe_cpp",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.gguf")]),
        None,
    );
    write_receipt_atomic(dir, &receipt).unwrap();
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &exe);
    }
    receipt
}

#[tokio::test]
async fn open_transcribe_asr_run_final_semantics() {
    let _guard = env_guard();
    let dir = tempfile::tempdir().unwrap();
    let receipt = transcribe_fixture(dir.path(), "");
    let runtime = VoiceRuntime::new(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );

    let speech_pcm: Pcm = vec![2_000i16; 8_000];
    let events = collect_speech(open_transcribe_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        receipt.clone(),
        BTreeMap::new(),
        test_ctx(),
        Box::pin(stream::iter(vec![speech_pcm])),
    ))
    .await;
    for item in &events {
        assert!(item.is_ok(), "unexpected error event: {item:?}");
    }
    let (started, _partials, finals, ended, final_text) = speech_summary(&events);
    assert_eq!(started, 1, "events: {events:?}");
    assert_eq!(finals, 1, "exactly one Final per utterance, events: {events:?}");
    assert_eq!(ended, 0, "non-empty Final must not be followed by SpeechEnded, events: {events:?}");
    assert_eq!(final_text.as_deref(), Some("hello world"));

    // Blank (all-zero) audio produces SpeechEnded only.
    let blank: Pcm = vec![0i16; 8_000];
    let blank_events = collect_speech(open_transcribe_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        receipt,
        BTreeMap::new(),
        test_ctx(),
        Box::pin(stream::iter(vec![blank])),
    ))
    .await;
    for item in &blank_events {
        assert!(item.is_ok(), "unexpected error event: {item:?}");
    }
    let (started, _partials, finals, ended, _) = speech_summary(&blank_events);
    assert_eq!(started, 0, "blank audio must not emit SpeechStarted: {blank_events:?}");
    assert_eq!(finals, 0, "blank audio must not emit Final: {blank_events:?}");
    assert_eq!(ended, 1, "blank audio must emit SpeechEnded: {blank_events:?}");

    let log = read_text(&dir.path().join("log.txt"));
    assert!(log.contains("event=run"), "non-streaming model must use Run, log:\n{log}");
    assert!(!log.contains("event=stream_begin"), "log:\n{log}");
    runtime.get_or_init_tc_supervisor().shutdown();
    unsafe {
        std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
    }
}

#[tokio::test]
async fn open_transcribe_asr_streaming_uses_stream_begin_feed_finalize() {
    let _guard = env_guard();
    let dir = tempfile::tempdir().unwrap();
    let receipt = transcribe_fixture(dir.path(), "supports_streaming=1\n");
    let runtime = VoiceRuntime::new(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let speech_pcm: Pcm = vec![2_500i16; 8_000];
    let events = collect_speech(open_transcribe_asr(
        Arc::clone(&runtime),
        VoiceScope::All,
        receipt,
        BTreeMap::new(),
        test_ctx(),
        Box::pin(stream::iter(vec![speech_pcm])),
    ))
    .await;
    for item in &events {
        assert!(item.is_ok(), "unexpected error event: {item:?}");
    }
    let (started, _partials, finals, ended, final_text) = speech_summary(&events);
    assert_eq!(started, 1, "events: {events:?}");
    assert_eq!(finals, 1, "exactly one Final per utterance, events: {events:?}");
    assert_eq!(ended, 0, "events: {events:?}");
    assert_eq!(final_text.as_deref(), Some("hello world"));

    let log = read_text(&dir.path().join("log.txt"));
    assert!(log.contains("event=stream_begin"), "log:\n{log}");
    assert!(log.contains("event=feed"), "log:\n{log}");
    assert!(log.contains("event=finalize"), "log:\n{log}");
    assert!(!log.contains("event=run"), "streaming model must not use Run, log:\n{log}");
    runtime.get_or_init_tc_supervisor().shutdown();
    unsafe {
        std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
    }
}

struct RefinerFixture {
    dir: tempfile::TempDir,
    runtime: Arc<VoiceRuntime>,
    receipt: InstalledPackageReceipt,
}

fn refiner_fixture(cfg: &str) -> RefinerFixture {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_worker(dir.path(), cfg);
    std::fs::write(dir.path().join("model.gguf"), b"GGUFmock").unwrap();
    let receipt = make_receipt(
        dir.path(),
        "transcribe-cpp:qwen3-asr-refiner",
        "transcribe_cpp",
        CatalogEntryKind::Asr,
        layout(&[("model", "model.gguf")]),
        None,
    );
    write_receipt_atomic(dir.path(), &receipt).unwrap();
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &exe);
    }
    let mut cfg = VoiceConfig::default();
    cfg.desired_bindings.insert(
        VoiceConfig::slot_key(VoiceScope::All, VoiceSlot::Refiner),
        VoiceBinding::Package {
            package: receipt.package.clone(),
            runtime: None,
            options: BTreeMap::new(),
        },
    );
    let runtime = VoiceRuntime::new(dir.path().to_path_buf(), &cfg, VoiceHostKind::Embedded);
    RefinerFixture {
        dir,
        runtime,
        receipt,
    }
}

#[tokio::test]
async fn refine_utterance_success_lease_residency_and_timeout_cancel() {
    let _guard = env_guard();
    // Success path: real load + Run, residency reflects the worker-reported backend/device.
    let fx = refiner_fixture("");
    let refined = refine_utterance(
        Arc::clone(&fx.runtime),
        VoiceScope::All,
        vec![1_500i16; 3_200],
        "first pass",
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(refined, "hello world");
    let snapshot = fx.runtime.snapshot();
    let refiner = snapshot
        .bindings
        .iter()
        .find(|binding| binding.scope == VoiceScope::All && binding.slot == VoiceSlot::Refiner)
        .expect("refiner slot present");
    assert!(refiner.resident, "refiner must be resident after real load");
    assert_eq!(refiner.actual_backend.as_deref(), Some("cpu"));
    assert_eq!(refiner.device.as_deref(), Some("CPU"));
    let supervisor = fx.runtime.get_or_init_tc_supervisor();
    assert!(supervisor.worker_pid().is_some(), "worker must stay resident after success");
    let log = read_text(&fx.dir.path().join("log.txt"));
    assert!(log.contains("event=load"), "log:\n{log}");
    assert!(log.contains("event=run"), "log:\n{log}");
    supervisor.shutdown();

    // Timeout path: hanging in-flight inference is really cancelled and first pass kept promptly.
    let fx2 = refiner_fixture("hang_once=1\n");
    let runtime = Arc::clone(&fx2.runtime);
    let started = Instant::now();
    let task = {
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move {
            refine_utterance(
                runtime,
                VoiceScope::All,
                vec![1_500i16; 3_200],
                "first pass",
                Duration::from_millis(350),
            )
            .await
        })
    };
    assert!(
        wait_until(
            || read_text(&fx2.dir.path().join("log.txt")).contains("event=run"),
            Duration::from_secs(5)
        )
        .await,
        "worker must have accepted Run before timeout"
    );
    let supervisor2 = runtime.get_or_init_tc_supervisor();
    let pid_hung = supervisor2.worker_pid().expect("worker pid while refine in flight");
    assert!(pid_alive(pid_hung), "worker {pid_hung} must be alive while running");
    assert!(
        PackageLeaseLock::try_acquire_exclusive(fx2.dir.path(), &fx2.receipt.package)
            .unwrap()
            .is_none(),
        "shared package lease must be held for the whole refinement"
    );
    {
        let snap = runtime.snapshot();
        let state = snap
            .bindings
            .iter()
            .find(|binding| binding.scope == VoiceScope::All && binding.slot == VoiceSlot::Refiner)
            .expect("refiner slot present");
        assert!(state.resident, "loaded refiner must be resident while running");
        assert_eq!(state.actual_backend.as_deref(), Some("cpu"));
    }
    let kept = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("timeout must return promptly")
        .expect("refine task join");
    assert_eq!(kept, "first pass");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "timeout must return promptly, took {:?}",
        started.elapsed()
    );
    assert!(
        wait_until(|| supervisor2.worker_pid().is_none(), Duration::from_secs(3)).await,
        "timed-out worker must be cancelled and removed"
    );
    assert!(
        wait_until(|| !pid_alive(pid_hung), Duration::from_secs(3)).await,
        "cancel must terminate the hung worker process {pid_hung}"
    );
    assert!(
        wait_until(
            || PackageLeaseLock::try_acquire_exclusive(fx2.dir.path(), &fx2.receipt.package)
                .unwrap()
                .is_some(),
            Duration::from_secs(2)
        )
        .await,
        "shared package lease must be released after fallback"
    );
    {
        let snap = runtime.snapshot();
        let state = snap
            .bindings
            .iter()
            .find(|binding| binding.scope == VoiceScope::All && binding.slot == VoiceSlot::Refiner)
            .expect("refiner slot present");
        assert!(!state.resident, "cancelled refiner must not stay resident");
        assert_eq!(state.actual_backend, None);
        assert_eq!(state.device, None);
    }
    // Late/follow-up call is not blocked by the timed-out worker; the stale run is not replayed.
    let follow_started = Instant::now();
    let follow = refine_utterance(
        Arc::clone(&runtime),
        VoiceScope::All,
        vec![1_500i16; 3_200],
        "first pass",
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(follow, "hello world");
    assert!(
        follow_started.elapsed() < Duration::from_secs(4),
        "follow-up took {:?}",
        follow_started.elapsed()
    );
    let pid_after = supervisor2.worker_pid().expect("fresh worker pid after follow-up");
    assert_ne!(pid_after, pid_hung, "follow-up must spawn a fresh worker");
    let log2 = read_text(&fx2.dir.path().join("log.txt"));
    assert_eq!(
        log2.lines()
            .filter(|line| line.contains(&format!("pid={pid_hung} ")) && line.contains("event=run"))
            .count(),
        1,
        "timed-out run must not be replayed, log:\n{log2}"
    );
    assert!(
        log2.lines()
            .any(|line| line.contains(&format!("pid={pid_after} ")) && line.contains("event=load")),
        "fresh worker loaded the model, log:\n{log2}"
    );
    assert!(
        log2.lines()
            .any(|line| line.contains(&format!("pid={pid_after} ")) && line.contains("event=run")),
        "fresh worker ran transcription, log:\n{log2}"
    );
    supervisor2.shutdown();
    unsafe {
        std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
    }
}

#[tokio::test]
async fn refine_utterance_load_failure_does_not_claim_residency() {
    let _guard = env_guard();
    let fx = refiner_fixture("fail_load=1\n");
    let out = refine_utterance(
        Arc::clone(&fx.runtime),
        VoiceScope::All,
        vec![1_500i16; 3_200],
        "first pass",
        Duration::from_secs(4),
    )
    .await;
    assert_eq!(out, "first pass");
    let snapshot = fx.runtime.snapshot();
    let state = snapshot
        .bindings
        .iter()
        .find(|binding| binding.scope == VoiceScope::All && binding.slot == VoiceSlot::Refiner)
        .expect("refiner slot present");
    assert!(!state.resident, "failed load must not mark resident");
    assert_eq!(state.actual_backend, None);
    assert_eq!(state.device, None);
    assert!(fx.runtime.get_or_init_tc_supervisor().worker_pid().is_none());
    assert!(
        PackageLeaseLock::try_acquire_exclusive(fx.dir.path(), &fx.receipt.package)
            .unwrap()
            .is_some(),
        "package lease must be released on fallback"
    );
    fx.runtime.get_or_init_tc_supervisor().shutdown();
    unsafe {
        std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
    }
}

#[tokio::test]
async fn refine_utterance_timeout_cancel_unblocks_concurrent_call() {
    let _guard = env_guard();
    let fx = refiner_fixture("hang_once=1\n");
    let runtime = Arc::clone(&fx.runtime);
    let first = {
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move {
            refine_utterance(
                runtime,
                VoiceScope::All,
                vec![1_500i16; 3_200],
                "first pass",
                Duration::from_millis(400),
            )
            .await
        })
    };
    assert!(
        wait_until(
            || {
                read_text(&fx.dir.path().join("log.txt")).contains("event=run")
                    && fx.dir.path().join("hang_once.marker").exists()
            },
            Duration::from_secs(5)
        )
        .await,
        "first worker must be inside the hanging Run"
    );
    let supervisor = runtime.get_or_init_tc_supervisor();
    let pid_first = supervisor.worker_pid().expect("first worker pid");
    let second_started = Instant::now();
    let second = {
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move {
            refine_utterance(
                runtime,
                VoiceScope::All,
                vec![1_500i16; 3_200],
                "first pass",
                Duration::from_secs(10),
            )
            .await
        })
    };
    let first_out = tokio::time::timeout(Duration::from_secs(3), first)
        .await
        .expect("first refine must return promptly")
        .expect("first refine join");
    assert_eq!(first_out, "first pass");
    let second_out = tokio::time::timeout(Duration::from_secs(6), second)
        .await
        .expect("second refine must not be blocked by the cancelled in-flight run")
        .expect("second refine join");
    assert_eq!(second_out, "hello world");
    assert!(
        second_started.elapsed() < Duration::from_secs(5),
        "concurrent refine took {:?}",
        second_started.elapsed()
    );
    let pid_second = supervisor.worker_pid().expect("fresh worker pid for second refine");
    assert_ne!(pid_second, pid_first);
    assert!(
        wait_until(|| !pid_alive(pid_first), Duration::from_secs(3)).await,
        "first hung worker must be gone"
    );
    supervisor.shutdown();
    unsafe {
        std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
    }
}

// ───────────────────────────── Loopback HTTP helpers ─────────────────────────────

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

async fn read_http_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end.min(buf.len())]).to_string();
    let mut content_length = 0usize;
    for line in head.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("content-length:") {
            content_length = rest.trim().parse().unwrap_or(0);
        }
    }
    let mut body = if header_end <= buf.len() {
        buf[header_end..].to_vec()
    } else {
        Vec::new()
    };
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    (head, body)
}

async fn spawn_one_shot<F, Fut>(handler: F) -> String
where
    F: FnOnce(TcpStream, String, Vec<u8>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_http_request(&mut stream).await;
        handler(stream, head, body).await;
    });
    format!("http://{addr}")
}

async fn write_http_response(stream: &mut TcpStream, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

async fn write_chunk(stream: &mut TcpStream, data: &[u8]) {
    let frame = format!("{:x}\r\n", data.len());
    let _ = stream.write_all(frame.as_bytes()).await;
    let _ = stream.write_all(data).await;
    let _ = stream.write_all(b"\r\n").await;
    let _ = stream.flush().await;
}

async fn collect_pcm_async(mut stream: Output<Pcm>) -> Vec<Result<Pcm, ModelError>> {
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item);
    }
    out
}

fn first_error(items: &[Result<Pcm, ModelError>]) -> String {
    for item in items {
        if let Err(err) = item {
            return format!("{err:?}: {err}");
        }
    }
    panic!("expected an error, got {items:?}");
}

fn concat_pcm(items: &[Result<Pcm, ModelError>]) -> Pcm {
    let mut out = Vec::new();
    for item in items {
        match item {
            Ok(chunk) => out.extend_from_slice(chunk),
            Err(err) => panic!("unexpected error: {err:?}"),
        }
    }
    out
}

// ───────────────────────────── Wave 3-A4: SSE / WAV transport ─────────────────────────────

#[tokio::test]
async fn sse_stream_splits_utf8_and_base64_across_tcp_chunks_emits_first_chunk_early() {
    // 480 expected 24 kHz s16le samples; odd byte pieces force residual carry across events.
    let expected_pcm: Vec<i16> = (0..480i32)
        .map(|i| ((i * 29) % 6000 - 3000) as i16)
        .collect();
    let raw: Vec<u8> = expected_pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    assert_eq!(raw.len(), 960);
    let piece1 = &raw[..301];
    let piece2 = &raw[301..602];
    let piece3 = &raw[602..];
    let b64_1 = base64::engine::general_purpose::STANDARD.encode(piece1);
    let b64_2 = base64::engine::general_purpose::STANDARD.encode(piece2);
    let b64_3 = base64::engine::general_purpose::STANDARD.encode(piece3);

    let proceed = Arc::new(tokio::sync::Semaphore::new(0));
    let captured_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured_head: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let body_capture = Arc::clone(&captured_body);
    let head_capture = Arc::clone(&captured_head);
    let proceed_server = Arc::clone(&proceed);

    let base_url = spawn_one_shot(move |mut stream, head, body| async move {
        *head_capture.lock().unwrap() = Some(head);
        *body_capture.lock().unwrap() = Some(String::from_utf8_lossy(&body).to_string());
        let _ = stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .await;
        let _ = stream.flush().await;
        let event1 = format!(
            "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{b64_1}\",\"note\":\"中文分片测试\"}}\n\ndata: {{\"type\":\"speech.audio.delta\",\"audio\":\"{b64_2}\"}}\n\n"
        );
        // Split inside a multi-byte UTF-8 character and inside JSON/base64 across TCP writes.
        let bytes = event1.as_bytes();
        let split1 = bytes
            .windows(3)
            .position(|window| window == "中".as_bytes())
            .map(|pos| pos + 1)
            .unwrap_or(bytes.len() / 3)
            .min(bytes.len().saturating_sub(1));
        let mid = (bytes.len() / 2).max(split1 + 1).min(bytes.len().saturating_sub(1));
        write_chunk(&mut stream, &bytes[..split1]).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        write_chunk(&mut stream, &bytes[split1..mid]).await;
        tokio::time::sleep(Duration::from_millis(15)).await;
        write_chunk(&mut stream, &bytes[mid..]).await;
        // Hold the final events until the client confirms it received the first normalized chunk.
        let _permit = proceed_server.acquire().await;
        let tail = format!(
            "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{b64_3}\"}}\n\ndata: {{\"type\":\"speech.audio.done\",\"timing\":{{}}}}\n\ndata: [DONE]\n\n"
        );
        write_chunk(&mut stream, tail.as_bytes()).await;
        let _ = stream.write_all(b"0\r\n\r\n").await;
        let _ = stream.flush().await;
    })
    .await;

    let ctx = test_ctx();
    let mut output = synthesize_audiocpp_http_stream(
        base_url.clone(),
        json!({"model": "m", "input": "hi", "response_format": "pcm", "stream_format": "sse"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        ctx,
    );

    // The first normalized chunk must arrive while the server is still holding the tail.
    let first = tokio::time::timeout(Duration::from_secs(3), output.next())
        .await
        .expect("first chunk must arrive before server finishes")
        .expect("first chunk present")
        .expect("first chunk ok");
    assert_eq!(
        first,
        expected_pcm[..150].to_vec(),
        "first 301 raw bytes decode to 150 samples with 1 residual byte"
    );
    proceed.add_permits(1);
    let mut rest = Vec::new();
    while let Some(item) = output.next().await {
        rest.push(item);
    }
    let remaining = concat_pcm(&rest);
    let mut all = first;
    all.extend_from_slice(&remaining);
    assert_eq!(all, expected_pcm, "concatenated waveform must match raw PCM exactly");
    assert!(
        rest.iter().all(|item| matches!(item, Ok(chunk) if !chunk.is_empty())),
        "no empty or error chunks expected: {rest:?}"
    );

    let head = captured_head.lock().unwrap().clone().unwrap();
    assert!(head.to_ascii_lowercase().contains("accept: text/event-stream"), "head: {head}");
    assert!(head.contains("/v1/audio/speech"), "head: {head}");
    let body = captured_body.lock().unwrap().clone().unwrap();
    let body_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body_json["stream_format"], "sse");
    assert_eq!(body_json["response_format"], "pcm");
}

#[tokio::test]
async fn sse_error_event_corrupt_base64_missing_done_eof_and_trailing_byte() {
    // 200 then {"type":"error"}.
    let base_url = spawn_one_shot(|mut stream, _head, _body| async move {
        write_http_response(
            &mut stream,
            "text/event-stream",
            b"data: {\"type\":\"error\",\"error\":\"cuda oom\"}\n\n",
        )
        .await;
    })
    .await;
    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    let err = first_error(&items);
    assert!(err.contains("Protocol"), "error must be Protocol: {err}");
    assert!(err.contains("audio.cpp SSE error"), "error: {err}");
    assert!(err.contains("cuda oom"), "error: {err}");

    // Corrupted base64.
    let base_url = spawn_one_shot(|mut stream, _head, _body| async move {
        write_http_response(
            &mut stream,
            "text/event-stream",
            b"data: {\"type\":\"speech.audio.delta\",\"audio\":\"@@@bad-base64@@@\"}\n\ndata: [DONE]\n\n",
        )
        .await;
    })
    .await;
    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    let err = first_error(&items);
    assert!(err.contains("invalid base64"), "error: {err}");

    // Missing speech.audio.done but [DONE] present.
    let chunk = base64::engine::general_purpose::STANDARD.encode([1u8, 0, 2, 0]);
    let body = format!(
        "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{chunk}\"}}\n\ndata: [DONE]\n\n"
    );
    let base_url = spawn_one_shot(move |mut stream, _head, _body| async move {
        write_http_response(&mut stream, "text/event-stream", body.as_bytes()).await;
    })
    .await;
    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    let err = first_error(&items);
    assert!(err.contains("without speech.audio.done"), "error: {err}");

    // EOF before [DONE] (even though speech.audio.done arrived).
    let body = format!(
        "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{chunk}\"}}\n\ndata: {{\"type\":\"speech.audio.done\"}}\n\n"
    );
    let base_url = spawn_one_shot(move |mut stream, _head, _body| async move {
        write_http_response(&mut stream, "text/event-stream", body.as_bytes()).await;
    })
    .await;
    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    // The valid first chunk may already have been emitted; the final item must be an error.
    assert!(items.len() >= 1);
    let last = items.last().unwrap();
    let err = format!("{:?}", last.as_ref().unwrap_err());
    assert!(err.contains("before [DONE]"), "error: {err}");

    // Unpaired trailing byte at stream end.
    let odd = base64::engine::general_purpose::STANDARD.encode([0x7fu8]);
    let body = format!(
        "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{odd}\"}}\n\ndata: {{\"type\":\"speech.audio.done\"}}\n\ndata: [DONE]\n\n"
    );
    let base_url = spawn_one_shot(move |mut stream, _head, _body| async move {
        write_http_response(&mut stream, "text/event-stream", body.as_bytes()).await;
    })
    .await;
    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi"}),
        true,
        24_000,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    let err = first_error(&items);
    assert!(err.contains("unpaired trailing byte"), "error: {err}");
}

fn make_wav_48k_stereo(samples_l: &[i16], samples_r: &[i16]) -> Vec<u8> {
    let channels = 2u16;
    let data_len = (samples_l.len() + samples_r.len()) * 2;
    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&48_000u32.to_le_bytes());
    out.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for (left, right) in samples_l.iter().zip(samples_r.iter()) {
        out.extend_from_slice(&left.to_le_bytes());
        out.extend_from_slice(&right.to_le_bytes());
    }
    out
}

#[tokio::test]
async fn offline_wav_48k_stereo_decodes_to_24k_mono() {
    let frames = 960usize;
    let left: Vec<i16> = (0..frames).map(|i| ((i as i32 * 41) % 8000 - 4000) as i16).collect();
    let right: Vec<i16> = left.clone();
    let wav = make_wav_48k_stereo(&left, &right);
    let (expected, rate) =
        kiki_dive_runtime::models::voice::audio_norm::decode_wav_any_to_24k(&wav).unwrap();
    assert_eq!(rate, 48_000);
    assert_eq!(expected.len(), 480);
    assert!(expected.iter().any(|&s| s != 0));

    let captured_body: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let sink = Arc::clone(&captured_body);
    let base_url = spawn_one_shot(move |mut stream, _head, body| async move {
        *sink.lock().unwrap() = Some(String::from_utf8_lossy(&body).to_string());
        write_http_response(&mut stream, "audio/wav", &wav).await;
    })
    .await;

    let items = collect_pcm_async(synthesize_audiocpp_http_stream(
        base_url,
        json!({"model": "m", "input": "hi", "response_format": "wav"}),
        false,
        0,
        1,
        PcmSampleFormat::S16le,
        test_ctx(),
    ))
    .await;
    let pcm = concat_pcm(&items);
    assert_eq!(pcm, expected, "offline WAV must match direct decode baseline");
    let body = captured_body.lock().unwrap().clone().unwrap();
    assert!(body.contains("\"response_format\":\"wav\""));
    assert!(!body.contains("stream_format"));
}

// ───────────────────────────── Wave 3-A4: server manager + adapter end-to-end ─────────────────────────────

#[tokio::test]
async fn audiocpp_manager_config_reuse_rebuild_unload_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_server(dir.path(), "");
    let exe_path = exe.clone();
    let model = dir.path().join("qwen3-tts.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let manager = AudioCppServerManager::new(dir.path().to_path_buf());
    let spec = kiki_dive_runtime::models::voice::audiocpp_server::AudioCppLaunchSpec {
        exe: Some(exe),
        family: "qwen3_tts".into(),
        mode: "streaming".into(),
        model_path: model.clone(),
        load_options: Some(json!({"language": "english"})),
        session_options: Some(json!({"qwen3tts.mem_saver": true})),
        ..Default::default()
    };

    let ep1 = manager.ensure_server(spec.clone()).await.expect("start server");
    assert!(ep1.base_url.starts_with("http://127.0.0.1:"), "{}", ep1.base_url);
    assert!(ep1.model_id.starts_with("kiki-qwen3tts-"), "{}", ep1.model_id);
    assert!(ep1.pid != 0 && pid_alive(ep1.pid), "server pid {} must be alive", ep1.pid);
    assert!(ep1.config_path.is_file(), "config file must exist");
    let config: Value = serde_json::from_str(&read_text(&ep1.config_path)).unwrap();
    assert_eq!(config["host"], "127.0.0.1");
    assert_eq!(config["ui"], false);
    assert_eq!(config["ui_management"], false);
    assert_eq!(config["lazy_load"], true);
    assert_eq!(config["max_loaded_models"], 1);
    assert_eq!(config["backend"], "cpu");
    let port: u16 = ep1.base_url.rsplit(':').next().unwrap().parse().unwrap();
    assert_eq!(config["port"], u64::from(port));
    let model_entry = &config["models"][0];
    assert_eq!(model_entry["id"], ep1.model_id);
    assert_eq!(model_entry["family"], "qwen3_tts");
    assert_eq!(model_entry["task"], "tts");
    assert_eq!(model_entry["mode"], "streaming");
    assert_eq!(model_entry["load_options"]["language"], "english");
    assert_eq!(model_entry["session_options"]["qwen3tts.mem_saver"], "true");
    assert!(ep1.log_path.is_file());

    // Same spec reuses the running process and config.
    let ep1b = manager.ensure_server(spec.clone()).await.unwrap();
    assert_eq!(ep1b.pid, ep1.pid, "unchanged spec must reuse the server process");
    assert_eq!(ep1b.config_path, ep1.config_path);
    assert_eq!(ep1b.generation, ep1.generation);
    assert_eq!(ep1b.model_id, ep1.model_id, "reuse keeps the launched instance model id");

    // Changing mode rebuilds the server with a new PID/config.
    let mut offline = spec.clone();
    offline.mode = "offline".into();
    let ep2 = manager.ensure_server(offline.clone()).await.unwrap();
    assert_ne!(ep2.pid, ep1.pid, "mode change must respawn the server");
    assert_ne!(ep2.model_id, ep1.model_id, "each managed launch needs a unique model id");
    assert!(ep2.model_id.starts_with("kiki-qwen3tts-"), "{}", ep2.model_id);
    assert!(pid_alive(ep2.pid));
    assert!(wait_until(|| !pid_alive(ep1.pid), Duration::from_secs(3)).await);
    assert!(!ep1.config_path.exists(), "old config must be removed");
    let config2: Value = serde_json::from_str(&read_text(&ep2.config_path)).unwrap();
    assert_eq!(config2["models"][0]["mode"], "offline");
    assert_eq!(config2["models"][0]["id"], ep2.model_id);

    // Changing session options rebuilds again.
    let mut changed = offline.clone();
    changed.session_options = Some(json!({"qwen3tts.mem_saver": false}));
    let ep3 = manager.ensure_server(changed).await.unwrap();
    assert_ne!(ep3.pid, ep2.pid, "session option change must respawn the server");
    assert_ne!(ep3.model_id, ep2.model_id, "rebuild gets a fresh unique model id");
    assert!(wait_until(|| !pid_alive(ep2.pid), Duration::from_secs(3)).await);

    // Unload models calls the HTTP endpoint with the model id and keeps the server alive.
    manager.unload_models_blocking().expect("mock unload ok");
    let unload_log = dir.path().join("unload.log");
    assert!(
        wait_until(
            || read_text(&unload_log).contains(&ep3.model_id),
            Duration::from_secs(3)
        )
        .await,
        "unload request log: {}",
        read_text(&unload_log)
    );
    let unload_body = read_text(&unload_log);
    assert!(unload_body.contains("\"model_ids\""), "unload body: {unload_body}");
    assert!(pid_alive(ep3.pid), "unload must keep the server alive");
    assert_eq!(manager.current_endpoint().unwrap().pid, ep3.pid);

    // Shutdown kills the process tree and removes config/log; repeated calls are safe.
    manager.shutdown_blocking();
    assert!(manager.current_endpoint().is_none());
    assert!(wait_until(|| !pid_alive(ep3.pid), Duration::from_secs(3)).await);
    assert!(!ep3.config_path.exists());
    assert!(!ep3.log_path.exists());
    manager.shutdown_blocking();

    // Missing executable / model error paths.
    let mut missing_exe = spec.clone();
    missing_exe.exe = Some(dir.path().join("nope.exe"));
    let err = manager.ensure_server(missing_exe).await.unwrap_err();
    assert!(matches!(err, ModelError::Config(_) | ModelError::Unavailable(_)), "{err:?}");
    let mut missing_model = spec;
    missing_model.exe = Some(exe_path);
    missing_model.model_path = dir.path().join("absent.gguf");
    let err = manager.ensure_server(missing_model).await.unwrap_err();
    assert!(matches!(err, ModelError::Config(_)), "{err:?}");
}

#[tokio::test]
async fn open_audiocpp_tts_end_to_end_streaming_and_offline() {
    let dir = tempfile::tempdir().unwrap();
    // Fake runtime package holding the mock audiocpp_server executable.
    let runtime_root = dir.path().join("runtime-pkg");
    std::fs::create_dir_all(&runtime_root).unwrap();
    install_mock_server(&runtime_root, "");
    let runtime_receipt = make_receipt(
        &runtime_root,
        "audio-cpp:runtime-0.9.9",
        "audio_cpp",
        CatalogEntryKind::Runtime,
        layout(&[("server", &format!("audiocpp_server{}", std::env::consts::EXE_SUFFIX))]),
        None,
    );
    write_receipt_atomic(dir.path(), &runtime_receipt).unwrap();
    let runtime_pkg = runtime_receipt.package.clone();

    let model_root = dir.path().join("model-pkg");
    std::fs::create_dir_all(&model_root).unwrap();
    std::fs::write(model_root.join("qwen3-tts.gguf"), b"GGUFmock").unwrap();
    let model_receipt = make_receipt(
        &model_root,
        "audio-cpp:qwen3-tts-1.7b-customvoice",
        "audio_cpp",
        CatalogEntryKind::Tts,
        layout(&[("model", "qwen3-tts.gguf")]),
        None,
    );
    write_receipt_atomic(dir.path(), &model_receipt).unwrap();

    let runtime = VoiceRuntime::new(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );

    // Streaming mode.
    let mut streaming_options = BTreeMap::new();
    streaming_options.insert("family".into(), Value::String("qwen3_tts".into()));
    streaming_options.insert("mode".into(), Value::String("streaming".into()));
    streaming_options.insert("voice".into(), Value::String("Vivian".into()));
    let ctx = test_ctx();
    let events = collect_pcm_async(open_audiocpp_tts(
        Arc::clone(&runtime),
        VoiceScope::All,
        model_receipt.clone(),
        Some(runtime_pkg.clone()),
        streaming_options,
        ctx,
        "hello there".into(),
        TtsSynthesisRequest::default(),
    ))
    .await;
    let streamed = concat_pcm(&events);
    let expected: Vec<i16> = (0..240i32)
        .map(|i| ((i * 37) % 4000 - 2000) as i16)
        .collect();
    assert_eq!(streamed, expected, "streamed PCM must match mock SSE audio exactly");

    let speech_log = read_text(&runtime_root.join("speech.log"));
    let first_body: Value =
        serde_json::from_str(speech_log.lines().next().expect("speech request logged")).unwrap();
    assert_eq!(first_body["input"], "hello there");
    assert_eq!(first_body["voice"], "Vivian");
    assert_eq!(first_body["stream_format"], "sse");
    assert_eq!(first_body["response_format"], "pcm");
    let first_model = first_body["model"].as_str().unwrap();
    assert!(first_model.starts_with("kiki-qwen3tts-"), "{first_model}");

    let ep_stream = runtime.get_or_init_ac_server().current_endpoint().unwrap();
    assert_eq!(ep_stream.model_id, first_model);
    assert!(pid_alive(ep_stream.pid));

    // Offline WAV mode reuses the manager, rebuilds for the mode change, and returns 24 kHz mono.
    let mut offline_options = BTreeMap::new();
    offline_options.insert("family".into(), Value::String("qwen3_tts".into()));
    offline_options.insert("mode".into(), Value::String("offline".into()));
    offline_options.insert("voice".into(), Value::String("Vivian".into()));
    let events = collect_pcm_async(open_audiocpp_tts(
        Arc::clone(&runtime),
        VoiceScope::All,
        model_receipt.clone(),
        Some(runtime_pkg.clone()),
        offline_options,
        test_ctx(),
        "offline text".into(),
        TtsSynthesisRequest::default(),
    ))
    .await;
    let offline_pcm = concat_pcm(&events);
    assert_eq!(offline_pcm.len(), 480, "48 kHz 960 samples -> 24 kHz 480 samples");
    assert!(
        offline_pcm.iter().all(|&s| (i32::from(s) - 1000).abs() <= 2),
        "expected ~1000 constant after 48k->24k decode, got {:?}",
        &offline_pcm[..8.min(offline_pcm.len())]
    );
    let speech_log = read_text(&runtime_root.join("speech.log"));
    let second_line = speech_log.lines().nth(1).expect("second speech request logged");
    let second_body: Value = serde_json::from_str(second_line).unwrap();
    assert_eq!(second_body["input"], "offline text");
    assert_eq!(second_body["response_format"], "wav");
    assert!(second_body.get("stream_format").is_none());

    let ep_offline = runtime.get_or_init_ac_server().current_endpoint().unwrap();
    assert_ne!(ep_offline.pid, ep_stream.pid, "mode change must restart the loopback server");
    assert!(wait_until(|| !pid_alive(ep_stream.pid), Duration::from_secs(3)).await);
    assert!(pid_alive(ep_offline.pid));

    // Power-off tears the managed loopback server down.
    runtime.set_power_state(false, 2);
    assert!(
        wait_until(|| !pid_alive(ep_offline.pid), Duration::from_secs(3)).await,
        "power-off must terminate the audio.cpp server"
    );
    assert!(runtime.get_or_init_ac_server().current_endpoint().is_none());
}

fn slot_state(
    runtime: &VoiceRuntime,
    scope: VoiceScope,
    slot: VoiceSlot,
) -> kiki_dive_contract::voice_hub::VoiceSlotState {
    runtime
        .snapshot()
        .bindings
        .into_iter()
        .find(|binding| binding.scope == scope && binding.slot == slot)
        .unwrap_or_else(|| panic!("slot {scope:?}/{slot:?} missing from snapshot"))
}

struct AudiocppFixture {
    _dir: tempfile::TempDir,
    runtime: Arc<VoiceRuntime>,
    model_receipt: InstalledPackageReceipt,
    runtime_pkg: PackageRef,
}

fn audiocpp_fixture(runtime_id: &str, package_key: &str, server_cfg: &str) -> AudiocppFixture {
    let dir = tempfile::tempdir().unwrap();
    let runtime_root = dir.path().join("runtime-pkg");
    std::fs::create_dir_all(&runtime_root).unwrap();
    install_mock_server(&runtime_root, server_cfg);
    let runtime_receipt = make_receipt_with_package_key(
        &runtime_root,
        runtime_id,
        package_key,
        "audio_cpp",
        CatalogEntryKind::Runtime,
        layout(&[(
            "server",
            &format!("audiocpp_server{}", std::env::consts::EXE_SUFFIX),
        )]),
        None,
    );
    write_receipt_atomic(dir.path(), &runtime_receipt).unwrap();
    let runtime_pkg = runtime_receipt.package.clone();

    let model_root = dir.path().join("model-pkg");
    std::fs::create_dir_all(&model_root).unwrap();
    std::fs::write(model_root.join("qwen3-tts.gguf"), b"GGUFmock").unwrap();
    let mut model_receipt = make_receipt(
        &model_root,
        "audio-cpp:qwen3-tts-1.7b-customvoice",
        "audio_cpp",
        CatalogEntryKind::Tts,
        layout(&[("model", "qwen3-tts.gguf")]),
        None,
    );
    model_receipt.runtime_ref = Some(runtime_pkg.clone());
    write_receipt_atomic(dir.path(), &model_receipt).unwrap();

    let runtime = VoiceRuntime::new(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    AudiocppFixture {
        _dir: dir,
        runtime,
        model_receipt,
        runtime_pkg,
    }
}

fn audiocpp_streaming_options(extra: &[(&str, Value)]) -> BTreeMap<String, Value> {
    let mut options = BTreeMap::new();
    options.insert("family".into(), Value::String("qwen3_tts".into()));
    options.insert("mode".into(), Value::String("streaming".into()));
    options.insert("voice".into(), Value::String("Vivian".into()));
    for (key, value) in extra {
        options.insert((*key).to_owned(), value.clone());
    }
    options
}

async fn run_audiocpp_tts_once(
    fixture: &AudiocppFixture,
    extra_options: &[(&str, Value)],
) -> Vec<Result<Pcm, ModelError>> {
    collect_pcm_async(open_audiocpp_tts(
        Arc::clone(&fixture.runtime),
        VoiceScope::All,
        fixture.model_receipt.clone(),
        Some(fixture.runtime_pkg.clone()),
        audiocpp_streaming_options(extra_options),
        test_ctx(),
        "hello there".into(),
        TtsSynthesisRequest::default(),
    ))
    .await
}

#[tokio::test]
async fn audiocpp_runtime_backend_derivation_and_reported_actual_backend_device() {
    // 1. Vulkan runtime package derives backend "vulkan"; server reports vulkan + device in /health.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "vulkan",
        "health_backend=vulkan\nhealth_device=Mock Vulkan GPU\n",
    );
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .expect("vulkan server running");
    let config: Value = serde_json::from_str(&read_text(&ep.config_path)).unwrap();
    assert_eq!(config["backend"], "vulkan", "config: {config}");
    assert_eq!(config["models"][0]["id"], ep.model_id);
    assert!(ep.model_id.starts_with("kiki-qwen3tts-"), "{}", ep.model_id);
    assert_eq!(ep.actual_backend.as_deref(), Some("vulkan"));
    assert_eq!(ep.actual_device.as_deref(), Some("Mock Vulkan GPU"));
    let state = slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Tts);
    assert!(state.resident);
    assert_eq!(state.actual_backend.as_deref(), Some("vulkan"));
    assert_eq!(state.device.as_deref(), Some("Mock Vulkan GPU"));
    fx.runtime.set_power_state(false, 2);

    // 2. CUDA runtime package derives "cuda" even when the server falls back to CPU:
    // actual_backend comes from the server response, never the requested config label.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cuda12.4",
        "health_backend=cpu\nhealth_device=Fallback CPU\n",
    );
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .unwrap();
    let config: Value = serde_json::from_str(&read_text(&ep.config_path)).unwrap();
    assert_eq!(config["backend"], "cuda");
    assert_eq!(ep.actual_backend.as_deref(), Some("cpu"));
    assert_eq!(ep.actual_device.as_deref(), Some("Fallback CPU"));
    let state = slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Tts);
    assert_eq!(
        state.actual_backend.as_deref(),
        Some("cpu"),
        "must report server fallback, not requested cuda label"
    );
    assert_eq!(state.device.as_deref(), Some("Fallback CPU"));
    fx.runtime.set_power_state(false, 2);

    // 3. cpu-portable derives "cpu"; server reports backend/device only on /v1/models.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cpu-portable",
        "health_backend=none\nmodels_backend=vulkan\nmodels_device=Models GPU 1\n",
    );
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .unwrap();
    let config: Value = serde_json::from_str(&read_text(&ep.config_path)).unwrap();
    assert_eq!(config["backend"], "cpu");
    assert_eq!(ep.actual_backend.as_deref(), Some("vulkan"));
    assert_eq!(ep.actual_device.as_deref(), Some("Models GPU 1"));
    let state = slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Tts);
    assert_eq!(state.actual_backend.as_deref(), Some("vulkan"));
    assert_eq!(state.device.as_deref(), Some("Models GPU 1"));
    fx.runtime.set_power_state(false, 2);

    // 4. Explicit options.backend wins over the runtime package; unreported fields stay None.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "vulkan",
        "health_backend=none\nhealth_device=none\nmodels_backend=none\nmodels_device=none\n",
    );
    let items = run_audiocpp_tts_once(&fx, &[("backend", Value::String("cpu".into()))]).await;
    assert!(!concat_pcm(&items).is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .unwrap();
    let config: Value = serde_json::from_str(&read_text(&ep.config_path)).unwrap();
    assert_eq!(config["backend"], "cpu", "explicit options.backend must win");
    assert_eq!(ep.actual_backend, None, "unreported backend must stay None");
    assert_eq!(ep.actual_device, None, "unreported device must stay None");
    let state = slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Tts);
    assert!(state.resident);
    assert_eq!(state.actual_backend, None, "must not fake actual backend from request label");
    assert_eq!(state.device, None, "must not fake device from request label");
    fx.runtime.set_power_state(false, 2);
}

#[tokio::test]
async fn audiocpp_unload_failures_report_unconfirmed_and_manager_errors() {
    // HTTP 500 through VoiceRuntime::set_residency(Unload) -> confirmed=false + explicit error.
    let fx = audiocpp_fixture("ac:runtime-windows-x64", "cpu", "unload_mode=http500\n");
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .unwrap();
    let rt = Arc::clone(&fx.runtime);
    let result = tokio::task::spawn_blocking(move || {
        rt.set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
    })
    .await
    .expect("set_residency join")
    .expect("set_residency returns a result");
    assert!(!result.confirmed, "failed unload must not confirm: {result:?}");
    let err = result.error.expect("unload error present");
    assert_eq!(err.code, "unload_unconfirmed", "{err:?}");
    assert!(err.message.contains("audio.cpp unload failed"), "{}", err.message);
    assert!(err.message.contains("500"), "{}", err.message);
    assert!(pid_alive(ep.pid), "rejected unload must keep the server alive");
    assert_eq!(
        fx.runtime
            .get_or_init_ac_server()
            .current_endpoint()
            .unwrap()
            .pid,
        ep.pid
    );
    fx.runtime.set_power_state(false, 2);

    // Explicit failure field in a 2xx body (`{"ok":false}`) is also an error.
    let fx = audiocpp_fixture("ac:runtime-windows-x64", "cpu", "unload_mode=ok_false\n");
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let manager = fx.runtime.get_or_init_ac_server();
    let err = tokio::task::spawn_blocking(move || manager.unload_models_blocking())
        .await
        .unwrap()
        .unwrap_err();
    let text = format!("{err:?}: {err}");
    assert!(text.contains("ok=false"), "{text}");
    fx.runtime.set_power_state(false, 2);

    // Timeout: a hanging unload request returns Err instead of silently succeeding.
    let fx = audiocpp_fixture("ac:runtime-windows-x64", "cpu", "unload_mode=hang\n");
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty());
    let manager = fx.runtime.get_or_init_ac_server();
    let started = Instant::now();
    let err = tokio::task::spawn_blocking(move || manager.unload_models_blocking())
        .await
        .unwrap()
        .unwrap_err();
    let text = format!("{err:?}: {err}");
    assert!(
        matches!(err, ModelError::Transport(_) | ModelError::DeadlineExceeded),
        "{text}"
    );
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "timeout must wait for the HTTP deadline, took {:?}",
        started.elapsed()
    );
    fx.runtime.set_power_state(false, 2);
}

#[tokio::test]
async fn audiocpp_rejects_foreign_model_listing_and_dead_child() {
    let dir = tempfile::tempdir().unwrap();
    let exe = install_mock_server(dir.path(), "foreign_model_id=kiki-qwen3tts-foreign-stale\n");
    let model = dir.path().join("qwen3-tts.gguf");
    std::fs::write(&model, b"GGUFmock").unwrap();
    let manager = AudioCppServerManager::new(dir.path().to_path_buf());
    let spec = AudioCppLaunchSpec {
        exe: Some(exe),
        family: "qwen3_tts".into(),
        mode: "streaming".into(),
        model_path: model,
        ..Default::default()
    };
    let started = Instant::now();
    let err = manager.ensure_server(spec).await.unwrap_err();
    let text = format!("{err:?}: {err}");
    assert!(text.contains("did not list configured model"), "{text}");
    assert!(manager.current_endpoint().is_none());
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    assert!(
        wait_until(
            || {
                read_text(&dir.path().join("server.log"))
                    .lines()
                    .filter_map(|line| line.strip_prefix("pid="))
                    .filter_map(|rest| rest.split_whitespace().next())
                    .filter_map(|pid| pid.parse::<u32>().ok())
                    .all(|pid| !pid_alive(pid))
            },
            Duration::from_secs(3)
        )
        .await,
        "rejected mock server must be terminated"
    );

    // A child that exits right after /health must not be accepted as ready.
    let dir2 = tempfile::tempdir().unwrap();
    let exe2 = install_mock_server(dir2.path(), "exit_after_health=1\n");
    let model2 = dir2.path().join("qwen3-tts.gguf");
    std::fs::write(&model2, b"GGUFmock").unwrap();
    let manager2 = AudioCppServerManager::new(dir2.path().to_path_buf());
    let spec2 = AudioCppLaunchSpec {
        exe: Some(exe2),
        family: "qwen3_tts".into(),
        mode: "streaming".into(),
        model_path: model2,
        ..Default::default()
    };
    let started = Instant::now();
    let err = manager2.ensure_server(spec2).await.unwrap_err();
    let text = format!("{err:?}: {err}");
    assert!(
        text.contains("exited") || text.contains("failed to start"),
        "{text}"
    );
    assert!(manager2.current_endpoint().is_none());
    assert!(started.elapsed() < Duration::from_secs(6), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn audiocpp_manager_startup_timeout_config_and_zero() {
    let make_spec = |dir: &Path| {
        let exe = install_mock_server(dir, "startup_delay_ms=350\n");
        let model = dir.join("qwen3-tts.gguf");
        std::fs::write(&model, b"GGUFmock").unwrap();
        AudioCppLaunchSpec {
            exe: Some(exe),
            family: "qwen3_tts".into(),
            mode: "streaming".into(),
            model_path: model,
            ..Default::default()
        }
    };

    // Manager config with a short timeout fails cleanly against a slow server.
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(dir.path());
    let manager = AudioCppServerManager::with_config(
        dir.path().to_path_buf(),
        AudioCppServerConfig {
            startup_timeout_ms: 80,
        },
    );
    let err = manager.ensure_server(spec).await.unwrap_err();
    let text = format!("{err:?}: {err}");
    assert!(text.contains("did not report healthy within 80ms"), "{text}");
    assert!(manager.current_endpoint().is_none());
    assert!(
        wait_until(
            || {
                read_text(&dir.path().join("server.log"))
                    .lines()
                    .filter_map(|line| line.strip_prefix("pid="))
                    .filter_map(|rest| rest.split_whitespace().next())
                    .filter_map(|pid| pid.parse::<u32>().ok())
                    .all(|pid| !pid_alive(pid))
            },
            Duration::from_secs(3)
        )
        .await,
        "timed-out child must be terminated"
    );

    // `0` disables the overall wall-clock limit: the same slow server becomes ready.
    let dir = tempfile::tempdir().unwrap();
    let spec = make_spec(dir.path());
    let manager = AudioCppServerManager::with_config(
        dir.path().to_path_buf(),
        AudioCppServerConfig {
            startup_timeout_ms: 0,
        },
    );
    let ep = manager
        .ensure_server(spec)
        .await
        .expect("zero startup timeout waits for readiness");
    assert!(pid_alive(ep.pid));
    manager.shutdown_blocking();

    // Spec override: Some(0) is unbounded even when the manager config is short.
    let dir = tempfile::tempdir().unwrap();
    let mut spec = make_spec(dir.path());
    spec.startup_timeout_ms = Some(0);
    let manager = AudioCppServerManager::with_config(
        dir.path().to_path_buf(),
        AudioCppServerConfig {
            startup_timeout_ms: 50,
        },
    );
    let ep = manager
        .ensure_server(spec)
        .await
        .expect("spec Some(0) overrides manager timeout");
    assert!(pid_alive(ep.pid));
    manager.shutdown_blocking();

    // Spec override: a short positive timeout wins over manager `0`.
    let dir = tempfile::tempdir().unwrap();
    let mut spec = make_spec(dir.path());
    spec.startup_timeout_ms = Some(60);
    let manager = AudioCppServerManager::with_config(
        dir.path().to_path_buf(),
        AudioCppServerConfig {
            startup_timeout_ms: 0,
        },
    );
    let err = manager.ensure_server(spec).await.unwrap_err();
    assert!(format!("{err:?}: {err}").contains("did not report healthy within 60ms"));
}

#[tokio::test]
async fn audiocpp_options_startup_timeout_zero_and_positive() {
    // Positive timeout via options.startupTimeoutMs fails against a delayed server.
    let fx = audiocpp_fixture("ac:runtime-windows-x64", "cpu", "startup_delay_ms=400\n");
    let items = run_audiocpp_tts_once(&fx, &[("startupTimeoutMs", json!(60))]).await;
    let err = first_error(&items);
    assert!(err.contains("did not report healthy within 60ms"), "{err}");
    assert!(
        fx.runtime
            .get_or_init_ac_server()
            .current_endpoint()
            .is_none()
    );
    fx.runtime.set_power_state(false, 2);

    // `0` disables the wall-clock limit: the delayed server becomes ready and synthesizes.
    let fx = audiocpp_fixture("ac:runtime-windows-x64", "cpu", "startup_delay_ms=400\n");
    let items = run_audiocpp_tts_once(&fx, &[("startupTimeoutMs", json!(0))]).await;
    let pcm = concat_pcm(&items);
    assert!(!pcm.is_empty());
    let ep = fx
        .runtime
        .get_or_init_ac_server()
        .current_endpoint()
        .expect("server ready with startupTimeoutMs=0");
    let config: Value = serde_json::from_str(&read_text(&ep.config_path)).unwrap();
    assert_eq!(config["backend"], "cpu");
    fx.runtime.set_power_state(false, 2);
}

#[test]
fn plan_audiocpp_request_shapes_cover_families() {
    // VoxCPM2 streaming forces retry_badcase=false and defaults 48 kHz.
    let mut vx = BTreeMap::new();
    vx.insert("speed".into(), json!(1.25));
    let plan = plan_audiocpp_request(
        "voxcpm2",
        "vox",
        "streaming",
        AudiocppVariant::Generic,
        "hello",
        &vx,
        None,
        None,
    )
    .unwrap();
    assert_eq!(plan.source_hz, 48_000);
    assert_eq!(plan.body["options"]["retry_badcase"], false);
    assert_eq!(plan.body["speed"], 1.25);
    assert_eq!(plan.body["stream_format"], "sse");
    assert_eq!(plan.body["response_format"], "pcm");

    // Offline request has wav response_format and no stream_format.
    let plan_offline = plan_audiocpp_request(
        "voxcpm2",
        "vox",
        "offline",
        AudiocppVariant::Generic,
        "hello",
        &BTreeMap::new(),
        None,
        None,
    )
    .unwrap();
    assert!(!plan_offline.streaming_sse);
    assert_eq!(plan_offline.body["response_format"], "wav");
    assert!(plan_offline.body.get("stream_format").is_none());
    assert!(plan_offline.body.get("options").is_none());
}

#[tokio::test]
async fn b0_3_on_state_forged_gguf_trial_load_reverts_and_selection_revision_zero_is_rejected() {
    let _guard = env_guard();
    let dir = tempfile::tempdir().unwrap();
    let mock_worker_dir = dir.path().join("mock-worker");
    std::fs::create_dir_all(&mock_worker_dir).unwrap();
    let _env_reset: Option<String> = if std::env::var_os("KIKI_VOICE_TRANSCRIBE_EXE").is_none() {
        let exe = install_mock_worker(&mock_worker_dir, "fail_load=1\n");
        unsafe {
            std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &exe);
        }
        Some(String::new())
    } else {
        None
    };

    let bad_dir = dir.path().join("bad-gguf");
    std::fs::create_dir_all(&bad_dir).unwrap();
    // Exact R2 counterexample: 4-byte valid GGUF magic + 4 zero bytes (previously bypassed magic check).
    std::fs::write(bad_dir.join("broken.gguf"), b"GGUF\0\0\0\0").unwrap();
    let bad_receipt = make_receipt(
        &bad_dir,
        "tc:qwen3-asr-corrupt",
        "transcribe_cpp",
        CatalogEntryKind::Asr,
        layout(&[("model", "broken.gguf")]),
        None,
    );
    write_receipt_atomic(dir.path(), &bad_receipt).unwrap();

    let mut cfg = VoiceConfig::default();
    cfg.selection_revision = 14;
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &cfg,
        VoiceHostKind::External,
        true,
    );
    let baseline = runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 14,
            operation_id: "op-base".to_owned(),
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::NativeEngine,
            mic_route: None,
        })
        .expect("baseline active");
    assert_eq!(baseline.status, kiki_dive_contract::voice_hub::SelectVoiceStatus::Active);

    // 1. Corrupt GGUF with valid 4-byte magic MUST fail real trial-load and revert, preserving baseline.
    let res = runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 15,
            operation_id: "op-bad-gguf".to_owned(),
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Package {
                package: bad_receipt.package.clone(),
                runtime: None,
                options: BTreeMap::new(),
            },
            mic_route: None,
        })
        .expect("corrupt GGUF returns Reverted receipt");
    assert_eq!(
        res.status,
        kiki_dive_contract::voice_hub::SelectVoiceStatus::Reverted,
        "B0-3: corrupt GGUF with valid magic must fail real trial-load and revert: {res:?}"
    );
    assert!(res.error.is_some());
    assert_eq!(
        res.active_binding,
        VoiceBinding::NativeEngine,
        "B0-3: failed On-state trial-load must keep previous Active binding"
    );

    // 2. selection_revision = 0 when current = 14 MUST be rejected with selection_conflict (no 0 exemption).
    let err_zero = runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: dir.path().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: 0,
            operation_id: "op-rev-zero".to_owned(),
            scope: VoiceScope::Chat,
            slot: VoiceSlot::Asr,
            binding: VoiceBinding::Disabled,
            mic_route: None,
        })
        .expect_err("B0-3: selection_revision 0 < 14 must be rejected");
    assert_eq!(err_zero.code, "selection_conflict");
    assert_eq!(
        runtime.effective_binding(VoiceScope::Chat, VoiceSlot::Asr),
        VoiceBinding::NativeEngine,
        "B0-3: rejected rev=0 must not overwrite active binding"
    );

    if _env_reset.is_some() {
        unsafe {
            std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
        }
    }
}

#[tokio::test]
async fn b1_2_tc_and_ac_real_loaders_hold_shared_package_leases_while_resident_and_release_on_unload() {
    let _guard = env_guard();
    // 1. Transcribe-cpp main ASR loader holds shared package lease while resident, releases on unload.
    let dir = tempfile::tempdir().unwrap();
    let mock_dir = dir.path().join("tc-worker");
    std::fs::create_dir_all(&mock_dir).unwrap();
    let mock_exe = install_mock_worker(&mock_dir, "streaming=1\ntext=hello-tc\n");
    let prev_env = std::env::var_os("KIKI_VOICE_TRANSCRIBE_EXE");
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &mock_exe);
    }

    let model_dir = dir.path().join("tc-model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("qwen3.gguf"), b"GGUFmock-stream").unwrap();
    let tc_receipt = make_receipt(
        &model_dir,
        "tc:qwen3-asr-lock-test",
        "transcribe_cpp",
        CatalogEntryKind::Asr,
        layout(&[("model", "qwen3.gguf")]),
        None,
    );
    write_receipt_atomic(dir.path(), &tc_receipt).unwrap();

    let rt_tc = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
        true,
    );
    let pcm: Pcm = vec![2000i16; 3200];
    let mut stream = open_transcribe_asr(
        Arc::clone(&rt_tc),
        VoiceScope::All,
        tc_receipt.clone(),
        BTreeMap::new(),
        test_ctx(),
        Box::pin(stream::iter(vec![pcm])),
    );
    let mut saw_final = false;
    while let Some(ev) = stream.next().await {
        if matches!(ev, Ok(SpeechEvent::Final(_))) {
            saw_final = true;
        }
    }
    assert!(saw_final, "TC main ASR must complete and produce Final");
    assert!(
        rt_tc.get_or_init_tc_supervisor().worker_pid().is_some(),
        "TC worker must stay resident after On-mode inference"
    );
    // While TC worker is resident, an exclusive deletion lock MUST NOT be acquired (`B1-2`).
    assert!(
        PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_receipt.package)
            .expect("exclusive lock probe")
            .is_none(),
        "B1-2: resident TC loader must hold shared package lease preventing exclusive deletion"
    );
    // Unload releases worker & package lease.
    let unload = rt_tc
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload TC");
    assert!(unload.confirmed);
    let _excl_tc = PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_receipt.package)
        .expect("exclusive lock probe after TC unload")
        .expect("B1-2: exclusive lock must succeed after TC unload");
    rt_tc.set_power_state(false, 2);

    match prev_env {
        Some(v) => unsafe { std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", v) },
        None => unsafe { std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE") },
    }

    // 2. Audio.cpp TTS loader holds BOTH model and runtime shared leases while resident.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cpu",
        "health_backend=cpu\nhealth_device=CPU\n",
    );
    fx.runtime.set_power_state(true, 1);
    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty(), "AC TTS must synthesize PCM");
    assert!(
        PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.model_receipt.package)
            .expect("model exclusive lock probe")
            .is_none(),
        "B1-2: resident AC server must hold model shared package lease"
    );
    assert!(
        PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.runtime_pkg)
            .expect("runtime exclusive lock probe")
            .is_none(),
        "B1-2: resident AC server must hold runtime shared package lease"
    );
    let unload_ac = fx
        .runtime
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload AC");
    assert!(unload_ac.confirmed);
    let _excl_model =
        PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.model_receipt.package)
            .expect("model exclusive lock probe after AC unload")
            .expect("B1-2: model exclusive lock must succeed after AC model unload");
    fx.runtime.set_power_state(false, 2);
    let _excl_rt = PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.runtime_pkg)
        .expect("runtime exclusive lock probe after AC shutdown")
        .expect("B1-2: runtime exclusive lock must succeed after AC server shutdown");
}

#[tokio::test]
async fn b4_1_b2_1_audiocpp_self_test_reports_actual_backend_and_off_mode_releases_server_and_locks() {
    // Case A: server reports `cpu` / `CPU` while assistant power is Off.
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cpu",
        "health_backend=cpu\nhealth_device=CPU\n",
    );
    assert!(!fx.runtime.is_powered_on());
    let receipt = kiki_dive_runtime::models::voice::self_test::execute_daemon_self_test(
        Arc::clone(&fx.runtime),
        kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload {
            config_dir_id: fx._dir.path().to_string_lossy().into_owned(),
            operation_id: "op-ac-st-reported".to_owned(),
            slot: VoiceSlot::Tts,
            package: Some(fx.model_receipt.package.clone()),
            runtime: Some(fx.runtime_pkg.clone()),
            profile_id: None,
            options: audiocpp_streaming_options(&[]),
            text: Some("hello audiocpp".to_owned()),
            sample_id: None,
            sample_path: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(receipt.ok, "AC Off-mode self-test must succeed: {receipt:?}");
    assert_eq!(
        receipt.actual_backend.as_deref(),
        Some("cpu"),
        "B4-1: self-test must report actual server backend, never hardcoded 'audio_cpp'"
    );
    assert_eq!(
        receipt.device.as_deref(),
        Some("CPU"),
        "B4-1: self-test must report actual server device, never hardcoded 'capture_silent'"
    );
    // B2-1: Off-mode self-test must NOT claim residency and must release server + all locks immediately.
    assert!(
        fx.runtime.snapshot().bindings.iter().all(|b| !b.resident),
        "B2-1: Off-mode AC self-test must not mark TTS slot resident"
    );
    let _excl_model =
        PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.model_receipt.package)
            .expect("model exclusive lock probe")
            .expect("B2-1: Off-mode AC self-test must release model lease on exit");
    let _excl_rt = PackageLeaseLock::try_acquire_exclusive(fx._dir.path(), &fx.runtime_pkg)
        .expect("runtime exclusive lock probe")
        .expect("B2-1: Off-mode AC self-test must shut down temp server and release runtime lease");

    // Case B: server omits backend/device fields -> receipt must report None (never fake strings).
    let fx_none = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cpu",
        "health_backend=none\nhealth_device=none\n",
    );
    let receipt_none = kiki_dive_runtime::models::voice::self_test::execute_daemon_self_test(
        Arc::clone(&fx_none.runtime),
        kiki_dive_contract::voice_hub::DaemonVoiceSelfTestPayload {
            config_dir_id: fx_none._dir.path().to_string_lossy().into_owned(),
            operation_id: "op-ac-st-none".to_owned(),
            slot: VoiceSlot::Tts,
            package: Some(fx_none.model_receipt.package.clone()),
            runtime: Some(fx_none.runtime_pkg.clone()),
            profile_id: None,
            options: audiocpp_streaming_options(&[]),
            text: Some("hello unreported".to_owned()),
            sample_id: None,
            sample_path: None,
        },
        CancellationToken::new(),
    )
    .await;
    assert!(receipt_none.ok, "unreported AC self-test must succeed: {receipt_none:?}");
    assert_eq!(
        receipt_none.actual_backend, None,
        "B4-1: unreported actual_backend must stay None"
    );
    assert_eq!(
        receipt_none.device, None,
        "B4-1: unreported device must stay None"
    );
}

#[tokio::test]
async fn b4_2_ttl_sweep_preserves_residency_and_records_error_when_audiocpp_unload_fails_500() {
    let fx = audiocpp_fixture(
        "ac:runtime-windows-x64",
        "cpu",
        "health_backend=cpu\nhealth_device=CPU\nunload_mode=http500\n",
    );
    fx.runtime.set_power_state(true, 1);
    fx.runtime
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Tts,
            action: VoiceResidencyAction::SetTtl,
            idle_unload_secs: Some(1),
        })
        .expect("set short TTL");

    let items = run_audiocpp_tts_once(&fx, &[]).await;
    assert!(!concat_pcm(&items).is_empty(), "AC synthesis must succeed");
    let before = fx
        .runtime
        .snapshot()
        .bindings
        .into_iter()
        .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Tts)
        .expect("TTS slot present");
    assert!(before.resident);

    // Advance monotonic clock past TTL=1s while server returns HTTP 500 on /v1/tasks/unload_models.
    let swept = fx.runtime.sweep_idle_unloads(Instant::now() + Duration::from_secs(10));
    assert!(
        !swept.contains(&VoiceSlot::Tts),
        "B4-2: failed HTTP 500 TTL unload must NOT report TTS as swept: {swept:?}"
    );
    let after = fx
        .runtime
        .snapshot()
        .bindings
        .into_iter()
        .find(|b| b.scope == VoiceScope::All && b.slot == VoiceSlot::Tts)
        .expect("TTS slot present");
    assert!(
        after.resident,
        "B4-2: failed TTL unload must preserve resident=true: {after:?}"
    );
    assert_ne!(
        after.phase,
        kiki_dive_contract::voice_hub::VoiceSlotPhase::Unloaded,
        "B4-2: failed TTL unload must not mark slot Unloaded"
    );
    let err = after
        .error
        .as_ref()
        .expect("B4-2: failed TTL unload must record structured VoiceError on slot");
    assert_eq!(err.code, "unload_unconfirmed");
    assert!(err.message.contains("500"), "error must surface HTTP 500: {}", err.message);

    fx.runtime.set_power_state(false, 2);
}

#[tokio::test]
async fn b1_2_tc_auto_restart_after_worker_crash_preserves_package_lease_until_unload() {
    let _guard = env_guard();
    let dir = tempfile::tempdir().unwrap();
    let mock_dir = dir.path().join("tc-worker");
    std::fs::create_dir_all(&mock_dir).unwrap();
    // First batch Run exits immediately, forcing TranscribeSupervisor::transcribe to restart a
    // fresh worker for the same LoadSpec automatically (`B1-2`).
    let mock_exe = install_mock_worker(
        &mock_dir,
        "crash_once=1\ntext=recovered-after-restart\n",
    );
    let prev_env = std::env::var_os("KIKI_VOICE_TRANSCRIBE_EXE");
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &mock_exe);
    }

    let model_dir = dir.path().join("tc-model");
    std::fs::create_dir_all(&model_dir).unwrap();
    std::fs::write(model_dir.join("qwen3.gguf"), b"GGUFmock-restart").unwrap();
    let tc_receipt = make_receipt(
        &model_dir,
        "tc:qwen3-asr-restart-lock",
        "transcribe_cpp",
        CatalogEntryKind::Asr,
        layout(&[("model", "qwen3.gguf")]),
        None,
    );
    write_receipt_atomic(dir.path(), &tc_receipt).unwrap();

    // Cold-start config WITHOUT calling `apply_selection` so slot-level `package_leases` is empty.
    let mut cfg = VoiceConfig::default();
    cfg.set_desired_binding(
        VoiceScope::All,
        VoiceSlot::Asr,
        VoiceBinding::Package {
            package: tc_receipt.package.clone(),
            runtime: None,
            options: BTreeMap::new(),
        },
    );
    let rt = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &cfg,
        VoiceHostKind::Embedded,
        true,
    );

    // Run one finite-EOF stream (matching On-mode self-test of the active package: `ephemeral=false`).
    let pcm: Pcm = vec![2000i16; 3200];
    let mut stream = open_transcribe_asr(
        Arc::clone(&rt),
        VoiceScope::All,
        tc_receipt.clone(),
        BTreeMap::new(),
        test_ctx(),
        Box::pin(stream::iter(vec![pcm])),
    );
    let mut finals = Vec::new();
    while let Some(ev) = stream.next().await {
        if let Ok(SpeechEvent::Final(text)) = ev {
            finals.push(text);
        }
    }
    drop(stream);
    assert_eq!(finals, vec!["recovered-after-restart".to_owned()]);
    assert!(
        mock_dir.join("crash_once.marker").exists(),
        "B1-2: first worker must have crashed once and triggered auto-restart"
    );
    let log_text = read_text(&mock_dir.join("log.txt"));
    let start_pids: Vec<&str> = log_text
        .lines()
        .filter(|l| l.contains("event=start"))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(
        start_pids.len() >= 2 && start_pids[0] != start_pids[1],
        "B1-2: supervisor must have spawned a fresh replacement worker process: {log_text}"
    );
    assert!(
        rt.get_or_init_tc_supervisor().worker_pid().is_some(),
        "B1-2: replacement worker must stay resident after stream EOF"
    );
    // Stream guard is dropped, slot-level leases were empty, yet the replacement resident worker
    // MUST still hold the shared package lease until explicit unload!
    assert!(
        PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_receipt.package)
            .expect("exclusive lock probe while restarted worker resident")
            .is_none(),
        "B1-2: auto-restarted resident TC worker must preserve shared package lease until unload"
    );

    let unload = rt
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot: VoiceSlot::Asr,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload restarted TC");
    assert!(unload.confirmed);
    let _excl = PackageLeaseLock::try_acquire_exclusive(dir.path(), &tc_receipt.package)
        .expect("exclusive lock probe after unload")
        .expect("B1-2: exclusive lock must be Some after unloading restarted TC worker");
    rt.set_power_state(false, 2);

    match prev_env {
        Some(v) => unsafe { std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", v) },
        None => unsafe { std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE") },
    }
}

// ───────────────────────────── Shared engine lifetime ─────────────────────────────

fn package_binding(receipt: &InstalledPackageReceipt) -> VoiceBinding {
    VoiceBinding::Package {
        package: receipt.package.clone(),
        runtime: None,
        options: BTreeMap::new(),
    }
}

fn select(
    runtime: &VoiceRuntime,
    revision: u64,
    slot: VoiceSlot,
    binding: VoiceBinding,
) -> kiki_dive_contract::voice_hub::SelectVoiceResult {
    runtime
        .apply_selection(kiki_dive_contract::voice_hub::DaemonVoiceApplyPayload {
            config_dir_id: runtime.config_dir().to_string_lossy().into_owned(),
            session_epoch: 1,
            selection_revision: revision,
            operation_id: format!("op-{revision}"),
            scope: VoiceScope::All,
            slot,
            binding,
            mic_route: None,
        })
        .expect("selection accepted")
}

fn unload(runtime: &VoiceRuntime, slot: VoiceSlot) {
    let receipt = runtime
        .set_residency(SetVoiceResidencyRequest {
            scope: VoiceScope::All,
            slot,
            action: VoiceResidencyAction::Unload,
            idle_unload_secs: None,
        })
        .expect("unload");
    assert!(receipt.confirmed);
}

/// Mock worker with an ASR and a refiner package, both selected for `All`.
struct TwoSlots {
    _dir: tempfile::TempDir,
    runtime: Arc<VoiceRuntime>,
    asr: InstalledPackageReceipt,
    log: PathBuf,
}

impl TwoSlots {
    fn new(worker_cfg: &str, power_on: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let asr = transcribe_fixture(dir.path(), worker_cfg);
        let mut refiner = asr.clone();
        refiner.package.id = "transcribe-cpp:refiner".to_owned();
        refiner.package.package_key = "refiner".to_owned();
        write_receipt_atomic(dir.path(), &refiner).unwrap();
        let mut cfg = VoiceConfig::default();
        cfg.set_desired_binding(VoiceScope::All, VoiceSlot::Asr, package_binding(&asr));
        cfg.set_desired_binding(VoiceScope::All, VoiceSlot::Refiner, package_binding(&refiner));
        let runtime = VoiceRuntime::new_with_power(
            dir.path().to_path_buf(),
            &cfg,
            VoiceHostKind::Embedded,
            power_on,
        );
        let log = dir.path().join("log.txt");
        Self {
            _dir: dir,
            runtime,
            asr,
            log,
        }
    }

    /// One spoken file through the recognizer the daemon would use.
    async fn listen(&self) -> Vec<Result<SpeechEvent, ModelError>> {
        use kiki_dive_runtime::models::Speech;
        let adapter = Arc::clone(&self.runtime).speech_adapter(VoiceScope::All);
        collect_speech(adapter.open(
            test_ctx(),
            Box::pin(stream::iter(vec![vec![2_000i16; 8_000]])),
        ))
        .await
    }

    async fn hear(&self) -> u32 {
        let events = self.listen().await;
        let (_, _, finals, _, text) = speech_summary(&events);
        assert_eq!(finals, 1, "events: {events:?}");
        assert_eq!(text.as_deref(), Some("hello world"));
        self.runtime
            .get_or_init_tc_supervisor()
            .worker_pid()
            .expect("worker stays resident")
    }

    fn resident(&self, slot: VoiceSlot) -> bool {
        slot_state(&self.runtime, VoiceScope::All, slot).resident
    }

    fn count(&self, event: &str) -> usize {
        read_text(&self.log)
            .lines()
            .filter(|line| line.contains(&format!("event={event} ")))
            .count()
    }
}

impl Drop for TwoSlots {
    fn drop(&mut self) {
        self.runtime.set_power_state(false, 9);
        unsafe {
            std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE");
        }
    }
}

#[tokio::test]
async fn switching_the_last_slot_away_stops_the_shared_worker() {
    let _guard = env_guard();
    let fx = TwoSlots::new("", true);
    select(&fx.runtime, 1, VoiceSlot::Refiner, VoiceBinding::Disabled);
    let pid = fx.hear().await;
    assert!(pid_alive(pid));

    let result = select(&fx.runtime, 2, VoiceSlot::Asr, VoiceBinding::NativeEngine);
    assert_eq!(result.status, kiki_dive_contract::voice_hub::SelectVoiceStatus::Active);
    assert!(
        wait_until(|| !pid_alive(pid), Duration::from_secs(3)).await,
        "worker {pid} must not outlive the only slot that used it"
    );
    assert!(!fx.resident(VoiceSlot::Asr));
}

#[tokio::test]
async fn a_worker_another_slot_uses_survives_switch_sweep_and_unload() {
    let _guard = env_guard();
    let fx = TwoSlots::new("", true);
    fx.hear().await;
    let refined = refine_utterance(
        Arc::clone(&fx.runtime),
        VoiceScope::All,
        vec![2_000i16; 8_000],
        "hello",
        Duration::from_secs(20),
    )
    .await;
    assert_eq!(refined, "hello world");
    let pid = fx.runtime.get_or_init_tc_supervisor().worker_pid().unwrap();
    assert!(fx.resident(VoiceSlot::Refiner));

    // Switching the recognizer away leaves the refiner its worker.
    select(&fx.runtime, 1, VoiceSlot::Asr, VoiceBinding::NativeEngine);
    assert!(pid_alive(pid));
    assert!(fx.resident(VoiceSlot::Refiner));

    select(&fx.runtime, 2, VoiceSlot::Asr, package_binding(&fx.asr));
    fx.hear().await;
    assert!(
        !fx.resident(VoiceSlot::Refiner),
        "the worker holds one model, so loading the recognizer replaced the refiner's"
    );
    unload(&fx.runtime, VoiceSlot::Refiner);
    assert!(pid_alive(pid), "unloading an idle slot must not stop the recognizer's worker");
    assert!(fx.resident(VoiceSlot::Asr));

    // Only the refiner is past its TTL; the recognizer is set to stay loaded.
    for (slot, ttl) in [(VoiceSlot::Asr, 0), (VoiceSlot::Refiner, 1)] {
        fx.runtime
            .set_residency(SetVoiceResidencyRequest {
                scope: VoiceScope::All,
                slot,
                action: VoiceResidencyAction::SetTtl,
                idle_unload_secs: Some(ttl),
            })
            .unwrap();
    }
    fx.runtime
        .sweep_idle_unloads(Instant::now() + Duration::from_secs(3_600));
    assert!(pid_alive(pid));
    assert!(fx.resident(VoiceSlot::Asr));
}

#[tokio::test]
async fn a_manual_unload_lasts_until_the_slot_is_used_again() {
    let _guard = env_guard();
    let fx = TwoSlots::new("", true);
    let pid = fx.hear().await;
    unload(&fx.runtime, VoiceSlot::Asr);
    assert!(wait_until(|| !pid_alive(pid), Duration::from_secs(3)).await);
    let state = slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Asr);
    assert_eq!(state.phase, kiki_dive_contract::voice_hub::VoiceSlotPhase::Paused);
    assert_eq!(state.desired, package_binding(&fx.asr), "the selection is kept");

    fx.hear().await;
    assert!(fx.resident(VoiceSlot::Asr));
    assert_eq!(
        slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Asr).phase,
        kiki_dive_contract::voice_hub::VoiceSlotPhase::Active
    );
}

#[tokio::test]
async fn a_manual_unload_does_not_survive_a_power_cycle() {
    let _guard = env_guard();
    let fx = TwoSlots::new("", true);
    fx.hear().await;
    unload(&fx.runtime, VoiceSlot::Asr);
    fx.runtime.set_power_state(false, 2);
    fx.runtime.set_power_state(true, 3);
    assert_eq!(
        fx.runtime.effective_binding(VoiceScope::All, VoiceSlot::Asr),
        package_binding(&fx.asr)
    );
    fx.hear().await;
}

#[tokio::test]
async fn selecting_a_model_without_its_worker_fails_with_the_power_off_too() {
    let _guard = env_guard();
    for power_on in [false, true] {
        let fx = TwoSlots::new("", power_on);
        select(&fx.runtime, 1, VoiceSlot::Asr, VoiceBinding::NativeEngine);
        unsafe {
            std::env::set_var(
                "KIKI_VOICE_TRANSCRIBE_EXE",
                fx.runtime.config_dir().join("no-such-worker"),
            );
        }
        let result = select(&fx.runtime, 2, VoiceSlot::Asr, package_binding(&fx.asr));
        assert_eq!(
            result.status,
            kiki_dive_contract::voice_hub::SelectVoiceStatus::Reverted,
            "power_on={power_on}: {result:?}"
        );
        assert_eq!(result.error.expect("reason").code, "worker_missing");
        assert_eq!(
            slot_state(&fx.runtime, VoiceScope::All, VoiceSlot::Asr).desired,
            VoiceBinding::NativeEngine,
            "the previous selection is kept"
        );
        let status = fx
            .runtime
            .snapshot()
            .capabilities
            .engine_status
            .into_iter()
            .find(|status| status.engine == "transcribe_cpp")
            .expect("transcribe_cpp is reported");
        assert!(!status.available);
        assert!(status.reason.is_some_and(|reason| !reason.is_empty()));
    }
}

#[tokio::test]
async fn a_failed_transcription_drops_only_its_utterance_on_a_live_microphone() {
    let _guard = env_guard();
    let fx = TwoSlots::new("fail_once=1\n", true);
    select(&fx.runtime, 1, VoiceSlot::Refiner, VoiceBinding::Disabled);
    let adapter = Arc::clone(&fx.runtime).speech_adapter(VoiceScope::All);
    let voice: Pcm = vec![2_000i16; 8_000];
    let silence: Pcm = vec![0i16; 16_000];
    let events = kiki_dive_runtime::models::speech::open_controlled(
        adapter.as_ref(),
        test_ctx(),
        Box::pin(stream::iter([voice.clone(), silence.clone(), voice, silence])),
        &kiki_dive_runtime::control::ControlConfig::default(),
    );
    let events: Vec<_> = tokio::time::timeout(Duration::from_secs(20), events.collect::<Vec<_>>())
        .await
        .expect("stream closes with the microphone")
        .into_iter()
        .map(|event| event.expect("one bad utterance must not end the stream"))
        .filter(|event| !matches!(event, SpeechEvent::Partial(_)))
        .collect();
    assert_eq!(
        events,
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::SpeechEnded,
            SpeechEvent::SpeechStarted,
            SpeechEvent::Final("hello world".to_owned()),
        ]
    );
    assert_eq!(fx.count("start"), 1, "a decode error must not cost the worker");
}
