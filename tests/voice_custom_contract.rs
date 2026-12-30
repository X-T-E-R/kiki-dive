#![cfg(feature = "voice-hub")]
//! End-to-end contract tests for zero-gate custom script/HTTP providers and silent self-test.
//!
//! Every test runs local stub programs or loopback HTTP servers only; nothing touches a real
//! audio device and no sound is ever played to speakers.

use std::collections::BTreeMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use kiki_dive_contract::TtsBackendKind;
use kiki_dive_contract::voice_hub::{
    CatalogEntryKind, CustomProviderKind, DaemonVoiceSelfTestPayload, HttpBodySpec, HttpHeader,
    HttpResponseSpec, HttpSpec, HttpTlsSpec, InstalledPackageReceipt, LayoutEntry, PackageOwnership,
    PackageRef, PcmSampleFormat, ScriptAudioFormat, ScriptAudioVia, ScriptInputMode, ScriptLaunch,
    ScriptOutputSpec, ScriptSpec, VerificationLevel, VoiceDefinitionKind, VoiceHostKind,
    VoiceProviderDefinition, VoiceScope, VoiceSlot,
};
use kiki_dive_runtime::config::{MemoryConfig, VoiceConfig};
use kiki_dive_runtime::control::{ControlConfig, ExecutionMode};
use kiki_dive_runtime::models::tts::TtsSynthesisRequest;
use kiki_dive_runtime::models::voice::VoiceDefinitionStore;
use kiki_dive_runtime::models::voice::VoiceRuntime;
use kiki_dive_runtime::models::voice::audio_norm::{
    BUILTIN_ASR_EXPECTED_KEYWORDS, builtin_asr_probe_pcm_16k, encode_pcm16_wav,
};
use kiki_dive_runtime::models::voice::receipts::{PackageLeaseLock, write_receipt_atomic};
use kiki_dive_runtime::models::voice::custom_http::{
    open_http_asr, open_http_tts, open_http_tts_stream, run_http_asr_once,
};
use kiki_dive_runtime::models::voice::custom_script::{
    open_script_asr, open_script_tts, open_script_tts_stream, run_script_asr_once,
};
use kiki_dive_runtime::models::voice::self_test::{execute_daemon_self_test, execute_draft_self_test};
use kiki_dive_runtime::models::speech::open_controlled;
use kiki_dive_runtime::models::{Ctx, Input, ModelError, Output, Pcm, Speech, SpeechEvent};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

// ───────────────────────── Python helpers (written into per-test temp dirs) ─────────────────────────

const INSPECT_ARGV_PY: &str = r##"import sys, os, json, hashlib

with open(sys.argv[1], "rb") as f:
    data = f.read()
record = {
    "argv": sys.argv[1:],
    "cwd": os.getcwd(),
    "custom_env": os.environ.get("CUSTOM_ENV"),
    "kiki_text": os.environ.get("KIKI_TEXT"),
    "kiki_audio_path": os.environ.get("KIKI_AUDIO_PATH"),
    "kiki_output_path": os.environ.get("KIKI_OUTPUT_PATH"),
    "kiki_model": os.environ.get("KIKI_MODEL"),
    "kiki_voice": os.environ.get("KIKI_VOICE"),
    "kiki_sample_rate": os.environ.get("KIKI_SAMPLE_RATE"),
    "kiki_channels": os.environ.get("KIKI_CHANNELS"),
    "audio_sha256": hashlib.sha256(data).hexdigest(),
    "audio_magic_ok": data[:4] == b"RIFF" and data[8:12] == b"WAVE",
}
print(json.dumps({"result": {"text": json.dumps(record, ensure_ascii=False)}}, ensure_ascii=False))
"##;

const ASR_MODES_PY: &str = r##"import sys, os, json

mode = sys.argv[1]
if mode == "path":
    with open(os.environ["KIKI_AUDIO_PATH"], "rb") as f:
        data = f.read()
    print(json.dumps({"result": {"text": "path:" + str(len(data))}}))
elif mode == "wav":
    data = sys.stdin.buffer.read()
    head_ok = data[:4] == b"RIFF"
    wave_ok = data[8:12] == b"WAVE"
    print(json.dumps({"result": {"text": "wav:" + str(head_ok) + ":" + str(wave_ok) + ":" + str(len(data))}}))
elif mode == "pcm":
    data = sys.stdin.buffer.read()
    print(json.dumps({"result": {"text": "pcm:" + str(len(data))}}))
elif mode == "bad":
    print(json.dumps({"result": {}}))
"##;

const TTS_STDIN_STREAM_PY: &str = r##"import sys, os, json, math, struct, time

text = sys.stdin.buffer.read().decode("utf-8")
record_path = os.environ.get("TTS_RECORD")
if record_path:
    with open(record_path, "w", encoding="utf-8") as f:
        json.dump({
            "text": text,
            "env_text": os.environ.get("KIKI_TEXT"),
            "kiki_out": os.environ.get("KIKI_OUTPUT_PATH"),
        }, f, ensure_ascii=False)
rate = 22050
n = int(rate * 0.2)
samples = [int(9000 * math.sin(2.0 * math.pi * 440.0 * i / rate)) for i in range(n)]
raw = struct.pack("<" + "h" * n, *samples)
half = len(raw) // 2
sys.stdout.buffer.write(raw[:half])
sys.stdout.buffer.flush()
time.sleep(0.35)
sys.stdout.buffer.write(raw[half:])
sys.stdout.buffer.flush()
"##;

const RECORD_TTS_PY: &str = r##"import sys, os, json, math, struct, wave

args = sys.argv[1:]
with open(os.environ["RECORD_FILE"], "w", encoding="utf-8") as f:
    json.dump({
        "argv": args,
        "env_text": os.environ.get("KIKI_TEXT"),
        "env_model": os.environ.get("KIKI_MODEL"),
        "env_voice": os.environ.get("KIKI_VOICE"),
        "env_output_path": os.environ.get("KIKI_OUTPUT_PATH"),
    }, f, ensure_ascii=False)
out_path = args[args.index("--out") + 1]
rate = 16000
n = int(rate * 0.15)
with wave.open(out_path, "wb") as wav:
    wav.setnchannels(1)
    wav.setsampwidth(2)
    wav.setframerate(rate)
    samples = [int(8000 * math.sin(2.0 * math.pi * 440.0 * i / rate)) for i in range(n)]
    wav.writeframes(struct.pack("<" + "h" * n, *samples))
"##;

const SLEEP_TTS_OUTPUT_PY: &str = r##"import sys, time, wave, math, struct
time.sleep(0.35)
out = sys.argv[1]
rate = 24000
n = 1200
with wave.open(out, "wb") as wav:
    wav.setnchannels(1)
    wav.setsampwidth(2)
    wav.setframerate(rate)
    samples = [int(7000 * math.sin(2.0 * math.pi * 440.0 * i / rate)) for i in range(n)]
    wav.writeframes(struct.pack("<" + "h" * n, *samples))
"##;

const FLOOD_ASR_PY: &str = r##"import sys, json
sys.stderr.buffer.write(b"E" * 220000)
sys.stderr.buffer.flush()
print(json.dumps({"result": {"text": "flood-ok"}}))
"##;

const HANG_ASR_PY: &str = r##"import sys, os, json, time, subprocess

record_path = sys.argv[1]
child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
with open(record_path, "w", encoding="utf-8") as f:
    json.dump({"parent": os.getpid(), "child": child.pid, "audio": os.environ.get("KIKI_AUDIO_PATH")}, f)
time.sleep(60)
"##;

const SLEEP_ASR_PY: &str = r##"import time, json
time.sleep(1.1)
print(json.dumps({"result": {"text": "slept-ok"}}))
"##;

const FAIL_ASR_PY: &str = r##"import sys
sys.stderr.write("fatal token sk-script-leak-canary-55555 rejected\n")
sys.stderr.flush()
sys.exit(7)
"##;

const DUMP_CMD_PY: &str = r##"import sys, os, json
record = {"argv": sys.argv[1:], "cwd": os.getcwd(), "env": os.environ.get("CMD_ENV")}
print(json.dumps({"result": {"text": json.dumps(record, ensure_ascii=False)}}, ensure_ascii=False))
"##;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dir");
    }
    std::fs::write(path, content).expect("write helper file");
}

fn test_ctx(cancel: CancellationToken, deadline: tokio::time::Instant) -> Ctx {
    Ctx {
        budget: None,
        memory: MemoryConfig::default(),
        execution_mode: ExecutionMode::default(),
        command_origin: None,
        session_id: "voice-custom-contract".to_owned(),
        generation_id: 1,
        deadline,
        cancellation_token: cancel,
    }
}

fn fresh_ctx(cancel: CancellationToken) -> Ctx {
    test_ctx(cancel, tokio::time::Instant::now() + Duration::from_secs(120))
}

fn expired_ctx(cancel: CancellationToken) -> Ctx {
    test_ctx(cancel, tokio::time::Instant::now())
}

fn normalize_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_text(&resolved.to_string_lossy())
}

fn normalize_text(raw: &str) -> String {
    let candidate = raw.strip_prefix("\\\\?\\").unwrap_or(raw);
    let canonical = std::fs::canonicalize(candidate)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| candidate.to_owned());
    let canonical = canonical.replace('/', "\\");
    let stripped = canonical
        .strip_prefix("\\\\?\\")
        .unwrap_or(&canonical)
        .to_owned();
    stripped.to_ascii_lowercase()
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn encoded_forms(secret: &str) -> Vec<String> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(secret.as_bytes());
    let url = url::form_urlencoded::byte_serialize(secret.as_bytes()).collect::<String>();
    vec![secret.to_owned(), b64, url]
}

fn assert_no_secret_forms(context: &str, text: &str, secret: &str) {
    for form in encoded_forms(secret) {
        assert!(
            !text.contains(&form),
            "{context}: leaked secret form {form:?} in {text}"
        );
    }
}

fn pcm_peak(samples: &[i16]) -> f32 {
    samples
        .iter()
        .map(|sample| (*sample as f32).abs())
        .fold(0.0f32, f32::max)
        / 32768.0
}

async fn collect_pcm_result(
    mut stream: Output<Pcm>,
    limit: Duration,
) -> Result<Vec<i16>, ModelError> {
    tokio::time::timeout(limit, async move {
        let mut samples = Vec::new();
        while let Some(item) = stream.next().await {
            samples.extend_from_slice(&item?);
        }
        Ok(samples)
    })
    .await
    .expect("pcm stream timed out")
}

async fn collect_pcm_ok(stream: Output<Pcm>, limit: Duration) -> Vec<i16> {
    collect_pcm_result(stream, limit)
        .await
        .expect("pcm stream failed")
}

async fn wait_for_json_file(path: &Path, within: Duration) -> Value {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<Value>(&raw)
        {
            return value;
        }
        if Instant::now() >= deadline {
            panic!(
                "record file {} did not appear within {:?}",
                path.display(),
                within
            );
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            text.lines().any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|candidate| candidate == pid.to_string())
            })
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(not(any(windows, unix)))]
fn process_alive(_pid: u32) -> bool {
    false
}

async fn wait_pid_dead(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ───────────────────────── WAV + loopback HTTP helpers ─────────────────────────

fn make_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("wav writer");
        for &sample in samples {
            writer.write_sample(sample).expect("wav sample");
        }
        writer.finalize().expect("wav finalize");
    }
    cursor.into_inner()
}

fn sine_i16(rate: u32, seconds: f32, freq: f32, amp: f32) -> Vec<i16> {
    let count = (rate as f32 * seconds) as usize;
    (0..count)
        .map(|index| {
            let t = index as f32 / rate as f32;
            ((2.0 * std::f32::consts::PI * freq * t).sin() * amp * 32767.0) as i16
        })
        .collect()
}

fn contains_subsequence(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|window| window == needle)
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn headers_all(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
            .collect()
    }
}

type HttpFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type HttpHandler = Arc<dyn Fn(TcpStream, CapturedRequest, usize) -> HttpFuture + Send + Sync>;

struct TestServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

impl TestServer {
    fn url(&self, path_and_query: &str) -> String {
        format!("http://{}{}", self.addr, path_and_query)
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.requests.lock().expect("captured lock").clone()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.handle.await;
    }
}

async fn start_server(handler: HttpHandler) -> TestServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let shutdown = CancellationToken::new();
    let reqs = Arc::clone(&requests);
    let shut = shutdown.clone();
    let handle = tokio::spawn(async move {
        let mut index = 0usize;
        loop {
            let accepted = tokio::select! {
                biased;
                _ = shut.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut stream, _)) = accepted else { break };
            let Some(request) = read_http_request(&mut stream).await else {
                continue;
            };
            reqs.lock().expect("captured lock").push(request.clone());
            let handler = Arc::clone(&handler);
            let idx = index;
            index += 1;
            tokio::spawn(async move {
                handler(stream, request, idx).await;
            });
        }
    });
    TestServer {
        addr,
        requests,
        shutdown,
        handle,
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn try_decode_chunked(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = find_subsequence(raw, b"\r\n")?;
        let size_line = std::str::from_utf8(&raw[..line_end]).ok()?;
        let size_str = size_line.split(';').next()?.trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        if raw.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Option<CapturedRequest> {
    let mut buf: Vec<u8> = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut temp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&temp[..n]);
        if buf.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    let mut chunked = false;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name_l = name.trim().to_ascii_lowercase();
            let value_t = value.trim().to_owned();
            if name_l == "content-length" {
                content_length = value_t.parse().unwrap_or(0);
            }
            if name_l == "transfer-encoding"
                && value_t.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
            headers.push((name_l, value_t));
        }
    }
    let mut body = buf[header_end..].to_vec();
    if chunked {
        loop {
            if let Some(decoded) = try_decode_chunked(&body) {
                return Some(CapturedRequest {
                    method,
                    target,
                    headers,
                    body: decoded,
                });
            }
            let n = stream.read(&mut temp).await.ok()?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&temp[..n]);
            if body.len() > 32 * 1024 * 1024 {
                return None;
            }
        }
        let decoded = try_decode_chunked(&body).unwrap_or_default();
        return Some(CapturedRequest {
            method,
            target,
            headers,
            body: decoded,
        });
    }
    while body.len() < content_length {
        let n = stream.read(&mut temp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&temp[..n]);
    }
    body.truncate(content_length);
    Some(CapturedRequest {
        method,
        target,
        headers,
        body,
    })
}

async fn write_fixed_response(
    stream: &mut TcpStream,
    status_line: &str,
    content_type: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

// ───────────────────────── Script execution tests ─────────────────────────

#[tokio::test]
async fn script_argv_fidelity_and_placeholders_with_chinese_space_cwd() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    let cwd_rel = "配置 目录";
    write_file(
        &config_dir.join(cwd_rel).join("Sub Dir").join("inspect_argv.py"),
        INSPECT_ARGV_PY,
    );

    let pcm: Pcm = builtin_asr_probe_pcm_16k();
    let expected_wav = encode_pcm16_wav(&pcm, 16_000).expect("encode wav");
    let expected_sha = hex_sha256(&expected_wav);

    let special = "a & b | c % d ! e $(f) \"g\"";
    let mut env = BTreeMap::new();
    env.insert("CUSTOM_ENV".to_owned(), "值 with space & | %".to_owned());
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());

    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec![
                "Sub Dir/inspect_argv.py".to_owned(),
                "{audio_path}".to_owned(),
                String::new(),
                special.to_owned(),
                "{unknown}".to_owned(),
                "{{text}}".to_owned(),
            ],
        },
        cwd: Some(cwd_rel.to_owned()),
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };

    let transcript = tokio::time::timeout(
        Duration::from_secs(20),
        run_script_asr_once(&spec, &config_dir, &pcm, &CancellationToken::new()),
    )
    .await
    .expect("script run timed out")
    .expect("script ASR failed");
    let record: Value = serde_json::from_str(&transcript).expect("record is JSON");

    let argv = record["argv"].as_array().expect("argv array");
    assert_eq!(argv.len(), 5, "argv={argv:?}");
    let audio_path = argv[0].as_str().expect("audio path arg");
    assert_eq!(
        audio_path,
        record["kiki_audio_path"].as_str().expect("KIKI_AUDIO_PATH")
    );
    assert!(
        audio_path.replace('\\', "/").ends_with("audio.wav"),
        "audio_path={audio_path}"
    );
    assert_eq!(argv[1], "");
    assert_eq!(argv[2], special);
    assert_eq!(argv[3], "{unknown}");
    assert_eq!(argv[4], "{text}");
    assert!(
        !Path::new(audio_path).exists(),
        "temp audio file not cleaned: {audio_path}"
    );

    let expected_cwd = normalize_path(&config_dir.join(cwd_rel));
    assert_eq!(
        normalize_text(record["cwd"].as_str().expect("cwd")),
        expected_cwd
    );
    assert_eq!(record["custom_env"], "值 with space & | %");
    assert_eq!(record["kiki_sample_rate"], "16000");
    assert_eq!(record["kiki_channels"], "1");
    assert_eq!(record["kiki_text"], "");
    assert_eq!(record["kiki_model"], "");
    assert_eq!(record["kiki_voice"], "");
    assert!(record["kiki_output_path"].is_null());
    assert_eq!(record["audio_sha256"], expected_sha);
    assert_eq!(record["audio_magic_ok"], true);
}

#[tokio::test]
async fn script_asr_three_input_modes_and_json_pointer() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("asr_modes.py"), ASR_MODES_PY);

    let pcm: Pcm = vec![0, 1200, -1200, 2400, -2400, 0, 800, -800];
    let wav = encode_pcm16_wav(&pcm, 16_000).expect("encode wav");
    let cancel = CancellationToken::new();

    let make_spec = |mode: ScriptInputMode, arg: &str| ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["asr_modes.py".to_owned(), arg.to_owned()],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms: 0,
        input: mode,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };

    let path_text = run_script_asr_once(
        &make_spec(ScriptInputMode::AudioPath, "path"),
        &config_dir,
        &pcm,
        &cancel,
    )
    .await
    .expect("audio-path mode");
    assert_eq!(path_text, format!("path:{}", wav.len()));

    let wav_text = run_script_asr_once(
        &make_spec(ScriptInputMode::StdinWav, "wav"),
        &config_dir,
        &pcm,
        &cancel,
    )
    .await
    .expect("stdin-wav mode");
    assert_eq!(wav_text, format!("wav:True:True:{}", wav.len()));

    let pcm_text = run_script_asr_once(
        &make_spec(ScriptInputMode::StdinPcm, "pcm"),
        &config_dir,
        &pcm,
        &cancel,
    )
    .await
    .expect("stdin-pcm mode");
    assert_eq!(pcm_text, format!("pcm:{}", pcm.len() * 2));

    let mut events = open_script_asr(
        make_spec(ScriptInputMode::StdinPcm, "pcm"),
        config_dir.clone(),
        fresh_ctx(CancellationToken::new()),
        stream::iter(vec![pcm.clone()]).boxed(),
    );
    let event = tokio::time::timeout(Duration::from_secs(15), events.next())
        .await
        .expect("speech event timed out")
        .expect("speech event missing")
        .expect("speech event failed");
    match event {
        SpeechEvent::Final(text) => assert_eq!(text, format!("pcm:{}", pcm.len() * 2)),
        _ => panic!("expected Final speech event"),
    }

    let err = run_script_asr_once(
        &make_spec(ScriptInputMode::StdinPcm, "bad"),
        &config_dir,
        &pcm,
        &cancel,
    )
    .await
    .expect_err("bad pointer must fail");
    let message = err.to_string();
    assert!(message.contains("JSON pointer"), "message={message}");
}

#[tokio::test]
async fn script_tts_stream_first_chunk_before_eof_and_draft_self_test() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("tts_stdin_stream.py"), TTS_STDIN_STREAM_PY);
    let record_path = workspace.path().join("tts_stream_record.json");

    let mut env = BTreeMap::new();
    env.insert(
        "TTS_RECORD".to_owned(),
        record_path.to_string_lossy().into_owned(),
    );
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["tts_stdin_stream.py".to_owned()],
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::StdinText,
        output: ScriptOutputSpec::Audio {
            via: ScriptAudioVia::Stdout,
            format: ScriptAudioFormat::Pcm,
            streaming: true,
            sample_rate_hz: Some(22_050),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        },
    };

    let text = "你好 {voice} & \"quoted\" | $(x) %PATH%\n第二行".to_owned();
    let (first_chunk, end_time, samples) = tokio::time::timeout(Duration::from_secs(20), async {
        let mut stream = open_script_tts_stream(
            spec.clone(),
            config_dir.clone(),
            text.clone(),
            CancellationToken::new(),
        );
        let mut first_chunk: Option<Instant> = None;
        let mut samples: Pcm = Vec::new();
        while let Some(item) = stream.next().await {
            let chunk = item.expect("tts chunk");
            if !chunk.is_empty() {
                if first_chunk.is_none() {
                    first_chunk = Some(Instant::now());
                }
                samples.extend_from_slice(&chunk);
            }
        }
        (first_chunk, Instant::now(), samples)
    })
    .await
    .expect("script TTS stream timed out");

    let first_chunk = first_chunk.expect("first chunk present");
    assert!(
        end_time.duration_since(first_chunk) >= Duration::from_millis(120),
        "first chunk did not arrive before EOF: gap={:?}",
        end_time.duration_since(first_chunk)
    );
    assert!(
        (4600..=5000).contains(&samples.len()),
        "unexpected normalized frame count: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1, "peak too low: {}", pcm_peak(&samples));

    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).expect("read record"))
            .expect("record JSON");
    assert_eq!(record["text"], text);
    assert_eq!(record["env_text"], text);
    let kiki_out = record["kiki_out"].as_str().expect("kiki_out path");
    assert!(
        !Path::new(kiki_out).exists(),
        "temp output path not cleaned: {kiki_out}"
    );

    let draft = VoiceProviderDefinition {
        id: "draft-script-tts".to_owned(),
        name: "Draft Script TTS".to_owned(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Script,
        script: Some(spec.clone()),
        http: None,
        idle_unload_secs: 0,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(20),
        execute_draft_self_test(
            config_dir.clone(),
            VoiceSlot::Tts,
            draft,
            None,
            Some(text.clone()),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("draft self test timed out");
    assert!(receipt.ok, "receipt error: {:?}", receipt.error);
    assert_eq!(receipt.provider_kind, "script");
    assert_eq!(receipt.stage, "decode");
    assert!(receipt.audio_observed);
    assert_eq!(receipt.source_sample_rate_hz, Some(22_050));
    assert_eq!(receipt.normalized_sample_rate_hz, Some(24_000));
    let frames = receipt.frames.expect("frames");
    assert!(
        (4500..=5100).contains(&frames),
        "unexpected self-test frames: {frames}"
    );
    let peak = receipt.peak.expect("peak");
    assert!(peak > 0.1, "unexpected self-test peak: {peak}");
    assert!(receipt.first_pcm_ms.is_some());
    assert!(receipt.chunk_count.expect("chunk_count") >= 1);
    let duration = receipt.duration_ms.expect("duration_ms");
    assert!(
        (180..=240).contains(&duration),
        "unexpected self-test duration: {duration}"
    );
    assert_eq!(receipt.device.as_deref(), Some("capture_silent"));
    assert_eq!(receipt.actual_backend.as_deref(), Some("script"));
}

#[tokio::test]
async fn script_tts_outputpath_placeholders_and_open_script_tts() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("record_tts.py"), RECORD_TTS_PY);
    let record_path = workspace.path().join("tts_placeholders_record.json");

    let mut env = BTreeMap::new();
    env.insert(
        "RECORD_FILE".to_owned(),
        record_path.to_string_lossy().into_owned(),
    );
    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec![
                "record_tts.py".to_owned(),
                "--text".to_owned(),
                "{text}".to_owned(),
                "--model".to_owned(),
                "{model}".to_owned(),
                "--voice".to_owned(),
                "{voice}".to_owned(),
                "--unknown".to_owned(),
                "{unknown}".to_owned(),
                "--escaped".to_owned(),
                "{{text}}".to_owned(),
                "--rate".to_owned(),
                "{sample_rate}".to_owned(),
                "--ch".to_owned(),
                "{channels}".to_owned(),
                "--out".to_owned(),
                "{output_path}".to_owned(),
            ],
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::TextArg,
        output: ScriptOutputSpec::Audio {
            via: ScriptAudioVia::OutputPath,
            format: ScriptAudioFormat::Wav,
            streaming: false,
            sample_rate_hz: Some(16_000),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        },
    };

    let text = "你好 {voice} & \"q\" | $(x)".to_owned();
    let profile = TtsSynthesisRequest {
        backend: TtsBackendKind::VoiceHub,
        model: "script-model-7".to_owned(),
        voice: "script-voice-9".to_owned(),
        ..Default::default()
    };
    let samples = collect_pcm_ok(
        open_script_tts(
            spec,
            config_dir.clone(),
            fresh_ctx(CancellationToken::new()),
            text.clone(),
            profile,
        ),
        Duration::from_secs(20),
    )
    .await;
    assert!(
        (3500..=3700).contains(&samples.len()),
        "unexpected frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1, "peak too low: {}", pcm_peak(&samples));

    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).expect("read record"))
            .expect("record JSON");
    let argv = record["argv"]
        .as_array()
        .expect("argv array")
        .iter()
        .map(|item| item.as_str().expect("argv str").to_owned())
        .collect::<Vec<_>>();
    let value_after = |flag: &str| -> String {
        let index = argv
            .iter()
            .position(|arg| arg == flag)
            .unwrap_or_else(|| panic!("flag {flag} missing from argv: {argv:?}"));
        argv.get(index + 1)
            .cloned()
            .unwrap_or_else(|| panic!("flag {flag} missing value"))
    };
    assert_eq!(value_after("--text"), text);
    assert_eq!(value_after("--model"), "script-model-7");
    assert_eq!(value_after("--voice"), "script-voice-9");
    assert_eq!(value_after("--unknown"), "{unknown}");
    assert_eq!(value_after("--escaped"), "{text}");
    assert_eq!(value_after("--rate"), "16000");
    assert_eq!(value_after("--ch"), "1");
    let out_path = value_after("--out");
    assert!(
        out_path.replace('\\', "/").ends_with("output.wav"),
        "out_path={out_path}"
    );
    assert_eq!(record["env_output_path"].as_str(), Some(out_path.as_str()));
    assert_eq!(record["env_text"], text);
    assert_eq!(record["env_model"], "script-model-7");
    assert_eq!(record["env_voice"], "script-voice-9");
    assert!(
        !Path::new(&out_path).exists(),
        "temp output not cleaned: {out_path}"
    );
}

#[tokio::test]
async fn script_stderr_flood_does_not_deadlock_and_stderr_secrets_redact() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("flood_asr.py"), FLOOD_ASR_PY);
    write_file(&config_dir.join("fail_asr.py"), FAIL_ASR_PY);

    let pcm: Pcm = vec![0, 1200, -1200, 2400];
    let cancel = CancellationToken::new();

    let flood_spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["flood_asr.py".to_owned()],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };
    let flood_text = tokio::time::timeout(
        Duration::from_secs(15),
        run_script_asr_once(&flood_spec, &config_dir, &pcm, &cancel),
    )
    .await
    .expect("flood run deadlocked")
    .expect("flood run failed");
    assert_eq!(flood_text, "flood-ok");

    let canary = "sk-script-leak-canary-55555";
    let mut env = BTreeMap::new();
    env.insert("API_TOKEN".to_owned(), canary.to_owned());
    let fail_spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["fail_asr.py".to_owned()],
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };
    let err = run_script_asr_once(&fail_spec, &config_dir, &pcm, &cancel)
        .await
        .expect_err("non-zero exit must fail");
    let message = err.to_string();
    assert!(message.contains("exited with code 7"), "message={message}");
    assert!(message.contains("[REDACTED]"), "message={message}");
    assert!(!message.contains(canary), "secret leaked: {message}");
}

fn hang_spec(config_dir: &Path, record_path: &Path, timeout_ms: u64) -> ScriptSpec {
    let _ = config_dir;
    ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec![
                "hang_asr.py".to_owned(),
                record_path.to_string_lossy().into_owned(),
            ],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    }
}

#[tokio::test]
async fn script_timeout_zero_waits_cancel_kills_tree_and_cleans_tempdir() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("hang_asr.py"), HANG_ASR_PY);
    write_file(&config_dir.join("sleep_asr.py"), SLEEP_ASR_PY);

    let pcm: Pcm = vec![0, 1000, -1000, 2000];
    let record_path = workspace.path().join("hang_record.json");
    let spec = hang_spec(&config_dir, &record_path, 0);
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let spec_task = spec.clone();
    let config_task = config_dir.clone();
    let pcm_task = pcm.clone();
    let mut handle = tokio::spawn(async move {
        run_script_asr_once(&spec_task, &config_task, &pcm_task, &cancel_task).await
    });

    let record = wait_for_json_file(&record_path, Duration::from_secs(10)).await;
    let parent_pid = record["parent"].as_u64().expect("parent pid") as u32;
    let child_pid = record["child"].as_u64().expect("child pid") as u32;
    let audio_path = record["audio"].as_str().expect("audio path").to_owned();
    assert!(process_alive(parent_pid), "parent should still be running");
    assert!(process_alive(child_pid), "grandchild should still be running");

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !handle.is_finished(),
        "timeoutMs=0 must not finish or truncate on its own"
    );

    cancel.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(4), &mut handle)
        .await
        .expect("cancellation did not settle");
    let result = joined.expect("task panicked");
    assert!(
        matches!(result, Err(ModelError::Cancelled)),
        "expected Cancelled, got {result:?}"
    );
    assert!(
        wait_pid_dead(parent_pid, Duration::from_secs(3)).await,
        "parent process leaked: {parent_pid}"
    );
    assert!(
        wait_pid_dead(child_pid, Duration::from_secs(3)).await,
        "grandchild process leaked: {child_pid}"
    );
    assert!(
        !Path::new(&audio_path).exists(),
        "temp audio file leaked: {audio_path}"
    );

    let sleep_spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["sleep_asr.py".to_owned()],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };
    let started = Instant::now();
    let slept = tokio::time::timeout(
        Duration::from_secs(15),
        run_script_asr_once(&sleep_spec, &config_dir, &pcm, &CancellationToken::new()),
    )
    .await
    .expect("sleep run timed out")
    .expect("sleep run failed");
    assert_eq!(slept, "slept-ok");
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "timeoutMs=0 truncated the run: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn script_positive_timeout_reports_timeout_stage_and_kills_tree() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("hang_asr.py"), HANG_ASR_PY);

    let record_path = workspace.path().join("timeout_record.json");
    let spec = hang_spec(&config_dir, &record_path, 1200);
    let draft = VoiceProviderDefinition {
        id: "draft-timeout-script".to_owned(),
        name: "Timeout Draft".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(spec),
        http: None,
        idle_unload_secs: 0,
    };
    let started = Instant::now();
    let receipt = tokio::time::timeout(
        Duration::from_secs(10),
        execute_draft_self_test(
            config_dir.clone(),
            VoiceSlot::Asr,
            draft,
            None,
            None,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("positive-timeout self test hung");
    assert!(!receipt.ok, "timed out self test must fail");
    assert_eq!(receipt.stage, "timeout");
    let error = receipt.error.expect("error present");
    assert_eq!(error.stage, "timeout");
    assert_eq!(error.code, "timeout");
    assert!(error.message.contains("timed out"), "message={}", error.message);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "timeout took too long: {:?}",
        started.elapsed()
    );

    let record = wait_for_json_file(&record_path, Duration::from_secs(2)).await;
    let parent_pid = record["parent"].as_u64().expect("parent pid") as u32;
    let child_pid = record["child"].as_u64().expect("child pid") as u32;
    let audio_path = record["audio"].as_str().expect("audio path").to_owned();
    assert!(
        wait_pid_dead(parent_pid, Duration::from_secs(3)).await,
        "parent leaked after timeout: {parent_pid}"
    );
    assert!(
        wait_pid_dead(child_pid, Duration::from_secs(3)).await,
        "grandchild leaked after timeout: {child_pid}"
    );
    assert!(
        !Path::new(&audio_path).exists(),
        "temp audio file leaked after timeout: {audio_path}"
    );

    let record2 = workspace.path().join("timeout_record2.json");
    let quick_spec = hang_spec(&config_dir, &record2, 250);
    let pcm: Pcm = vec![0, 1000, -1000, 2000];
    let started = Instant::now();
    let err = run_script_asr_once(
        &quick_spec,
        &config_dir,
        &pcm,
        &CancellationToken::new(),
    )
    .await
    .expect_err("expected timeout error");
    assert!(err.to_string().contains("timed out"), "err={err}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "quick timeout took too long: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn script_shell_mode_preserves_command_and_binds_text_via_env_and_stdin() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let record_path = workspace.path().join("shell_record.json");

    let mut env = BTreeMap::new();
    env.insert(
        "SHELL_RECORD".to_owned(),
        record_path.to_string_lossy().into_owned(),
    );
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    let python_shell_code = r##"import sys, os, json, math, struct
text = sys.stdin.buffer.read().decode("utf-8")
marker = "a & b | c > d < e \"q\" 'single'"
with open(os.environ["SHELL_RECORD"], "w", encoding="utf-8") as f:
    json.dump({"text": text, "env_text": os.environ.get("KIKI_TEXT"), "marker": marker}, f, ensure_ascii=False)
n = 2400
samples = [int(6000 * math.sin(2.0 * math.pi * 440.0 * i / 24000.0)) for i in range(n)]
sys.stdout.buffer.write(struct.pack("<" + "h" * n, *samples))
"##;
    let spec = ScriptSpec {
        launch: ScriptLaunch::Shell {
            program: "python".to_owned(),
            args: vec!["-u".to_owned(), "-c".to_owned()],
            command: python_shell_code.to_owned(),
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::StdinText,
        output: ScriptOutputSpec::Audio {
            via: ScriptAudioVia::Stdout,
            format: ScriptAudioFormat::Pcm,
            streaming: true,
            sample_rate_hz: Some(24_000),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        },
    };
    let text = "shell 文本 & | % ! $() \"引号\"\n第二行".to_owned();
    let samples = collect_pcm_ok(
        open_script_tts_stream(
            spec,
            config_dir.clone(),
            text.clone(),
            CancellationToken::new(),
        ),
        Duration::from_secs(20),
    )
    .await;
    assert!(
        (2380..=2420).contains(&samples.len()),
        "unexpected frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1, "peak too low: {}", pcm_peak(&samples));
    let record: Value =
        serde_json::from_str(&std::fs::read_to_string(&record_path).expect("read record"))
            .expect("record JSON");
    assert_eq!(record["text"], text);
    assert_eq!(record["env_text"], text);
    assert_eq!(record["marker"], "a & b | c > d < e \"q\" 'single'");

    #[cfg(windows)]
    {
        let cmd_spec = ScriptSpec {
            launch: ScriptLaunch::Shell {
                program: "cmd".to_owned(),
                args: vec!["/D".to_owned(), "/S".to_owned(), "/C".to_owned()],
                command: "echo hello^&world & echo \"quoted value\" | findstr quoted"
                    .to_owned(),
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 0,
            input: ScriptInputMode::AudioPath,
            output: ScriptOutputSpec::Text,
        };
        let pcm: Pcm = vec![0, 1000, -1000, 2000];
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            run_script_asr_once(&cmd_spec, &config_dir, &pcm, &CancellationToken::new()),
        )
        .await
        .expect("cmd shell timed out")
        .expect("cmd shell failed");
        assert!(output.contains("hello&world"), "output={output:?}");
        assert!(output.contains("quoted value"), "output={output:?}");
    }
}

#[cfg(windows)]
#[tokio::test]
async fn script_batch_program_argv_mode_on_windows() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    let dir = config_dir.join("中文 目录");
    write_file(&dir.join("dump_cmd.py"), DUMP_CMD_PY);
    write_file(
        &dir.join("run.cmd"),
        "@echo off\r\npython \"%~dp0dump_cmd.py\" %*\r\n",
    );

    let mut env = BTreeMap::new();
    env.insert("CMD_ENV".to_owned(), "cmd-值".to_owned());
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: ".\\run.cmd".to_owned(),
            args: vec![
                "--flag".to_owned(),
                "value with spaces".to_owned(),
                String::new(),
                "a & b | c".to_owned(),
            ],
        },
        cwd: Some("中文 目录".to_owned()),
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };
    let pcm: Pcm = vec![0, 1000, -1000, 2000];
    let transcript = tokio::time::timeout(
        Duration::from_secs(20),
        run_script_asr_once(&spec, &config_dir, &pcm, &CancellationToken::new()),
    )
    .await
    .expect("batch run timed out")
    .expect("batch run failed");
    let record: Value = serde_json::from_str(&transcript).expect("record JSON");
    assert_eq!(
        record["argv"],
        json!(["--flag", "value with spaces", "", "a & b | c"])
    );
    assert_eq!(
        normalize_text(record["cwd"].as_str().expect("cwd")),
        normalize_path(&dir)
    );
    assert_eq!(record["env"], "cmd-值");
}

#[tokio::test]
async fn script_tts_and_http_tts_ignore_ctx_deadline_and_profile_caps() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("sleep_tts_output.py"), SLEEP_TTS_OUTPUT_PY);

    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec![
                "sleep_tts_output.py".to_owned(),
                "{output_path}".to_owned(),
            ],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::TextArg,
        output: ScriptOutputSpec::Audio {
            via: ScriptAudioVia::OutputPath,
            format: ScriptAudioFormat::Wav,
            streaming: false,
            sample_rate_hz: Some(24_000),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        },
    };
    let profile = TtsSynthesisRequest {
        backend: TtsBackendKind::VoiceHub,
        ..Default::default()
    };
    let samples = collect_pcm_ok(
        open_script_tts(
            spec,
            config_dir.clone(),
            expired_ctx(CancellationToken::new()),
            "截止时间测试".to_owned(),
            profile,
        ),
        Duration::from_secs(20),
    )
    .await;
    assert!(
        (1150..=1250).contains(&samples.len()),
        "unexpected script frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1);

    let wav_samples = sine_i16(24_000, 0.2, 440.0, 0.5);
    let wav_body = make_wav(24_000, &wav_samples);
    let server = start_server(Arc::new(move |mut stream, _request, _idx| {
        let body = wav_body.clone();
        Box::pin(async move {
            write_fixed_response(&mut stream, "200 OK", "audio/wav", &body).await;
        })
    }))
    .await;
    let http_spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/tts"),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"input": "{text}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Audio {
            format: ScriptAudioFormat::Wav,
            streaming: false,
            sample_rate_hz: None,
            channels: None,
            sample_format: None,
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let tiny_profile = TtsSynthesisRequest {
        backend: TtsBackendKind::VoiceHub,
        model: "ignored-model".to_owned(),
        voice: "ignored-voice".to_owned(),
        max_audio_ms: 1,
        max_response_bytes: 8,
        local_only: true,
        verified_pcm_24k_stream: false,
        ..Default::default()
    };
    let samples = collect_pcm_ok(
        open_http_tts(
            http_spec,
            vec![],
            expired_ctx(CancellationToken::new()),
            "贴图截断测试".to_owned(),
            tiny_profile,
        ),
        Duration::from_secs(20),
    )
    .await;
    assert!(
        (4700..=4900).contains(&samples.len()),
        "unexpected http frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1);
    server.stop().await;
}

// ───────────────────────── HTTP execution tests ─────────────────────────

#[tokio::test]
async fn http_asr_multipart_query_headers_and_json_pointer() {
    let server = start_server(Arc::new(|mut stream, _request, _idx| {
        Box::pin(async move {
            let body = r#"{"data":{"transcript":"你好 HTTP 转写 & ok"}}"#;
            write_fixed_response(&mut stream, "200 OK", "application/json", body.as_bytes()).await;
        })
    }))
    .await;

    let mut fields = BTreeMap::new();
    fields.insert("engine".to_owned(), "{model}".to_owned());
    fields.insert("lang".to_owned(), "zh".to_owned());
    fields.insert("zh_field".to_owned(), "值 & |".to_owned());
    let spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/listen?lang=zh&mode=fast"),
        headers: vec![
            HttpHeader {
                name: "X-Custom-Header".to_owned(),
                value: "Value-123".to_owned(),
            },
            HttpHeader {
                name: "Authorization".to_owned(),
                value: "Bearer sk-http-secret-abc123".to_owned(),
            },
        ],
        model: Some("my-asr-model".to_owned()),
        voice: None,
        body: HttpBodySpec::Multipart {
            file_field: "recording".to_owned(),
            file_format: ScriptAudioFormat::Auto,
            fields,
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let pcm: Pcm = builtin_asr_probe_pcm_16k();
    let text = tokio::time::timeout(
        Duration::from_secs(15),
        run_http_asr_once(&spec, &[], &pcm, &CancellationToken::new()),
    )
    .await
    .expect("http asr timed out")
    .expect("http asr failed");
    assert_eq!(text, "你好 HTTP 转写 & ok");

    let speech_pcm: Pcm = sine_i16(16_000, 0.25, 440.0, 0.5);
    let mut speech = open_http_asr(
        spec.clone(),
        vec![],
        fresh_ctx(CancellationToken::new()),
        stream::iter(vec![speech_pcm]).boxed(),
    );
    let event = tokio::time::timeout(Duration::from_secs(15), speech.next())
        .await
        .expect("speech event timed out")
        .expect("speech event missing")
        .expect("speech event failed");
    match event {
        SpeechEvent::Final(event_text) => assert_eq!(event_text, "你好 HTTP 转写 & ok"),
        _ => panic!("expected Final speech event"),
    }

    let mut no_auth = spec.clone();
    no_auth.headers.clear();
    let third = tokio::time::timeout(
        Duration::from_secs(15),
        run_http_asr_once(&no_auth, &[], &pcm, &CancellationToken::new()),
    )
    .await
    .expect("third http asr timed out")
    .expect("third http asr failed");
    assert_eq!(third, "你好 HTTP 转写 & ok");

    let captured = server.captured();
    assert_eq!(captured.len(), 3, "captured requests: {}", captured.len());
    let first = &captured[0];
    assert_eq!(first.method, "POST");
    assert_eq!(first.target, "/listen?lang=zh&mode=fast");
    assert_eq!(first.header("x-custom-header"), Some("Value-123"));
    assert_eq!(
        first.headers_all("authorization"),
        vec!["Bearer sk-http-secret-abc123"]
    );
    let content_type = first.header("content-type").expect("content-type");
    assert!(
        content_type.starts_with("multipart/form-data; boundary="),
        "content_type={content_type}"
    );
    let body_text = String::from_utf8_lossy(&first.body).into_owned();
    assert!(body_text.contains("name=\"recording\""), "body={body_text}");
    assert!(body_text.contains("filename=\"audio.wav\""), "body={body_text}");
    assert!(body_text.contains("name=\"engine\""), "body={body_text}");
    assert!(body_text.contains("my-asr-model"), "body={body_text}");
    assert!(body_text.contains("name=\"zh_field\""), "body={body_text}");
    assert!(body_text.contains("值 & |"), "body={body_text}");
    let wav = encode_pcm16_wav(&pcm, 16_000).expect("encode wav");
    assert!(
        contains_subsequence(&first.body, &wav),
        "multipart body missing exact WAV bytes"
    );

    let third_captured = &captured[2];
    assert!(third_captured.headers_all("authorization").is_empty());
    assert!(third_captured.header("x-custom-header").is_none());
    server.stop().await;
}

#[tokio::test]
async fn http_tts_json_template_extra_json_48k_wav_and_draft_self_test() {
    let wav_samples = sine_i16(48_000, 0.1, 440.0, 0.6);
    let wav_body = make_wav(48_000, &wav_samples);
    let server = start_server(Arc::new(move |mut stream, _request, _idx| {
        let body = wav_body.clone();
        Box::pin(async move {
            write_fixed_response(&mut stream, "200 OK", "audio/wav", &body).await;
        })
    }))
    .await;

    let text = "你好 \"引号\" & \n换行 {voice}".to_owned();
    let template = json!({
        "speaker": "{voice}",
        "sentence": "{text}",
        "speed": 1.08,
        "nested": {"a": "{model}", "keep": true},
        "arr": ["{voice}", "keep1"]
    });
    let extra = json!({
        "speed": 1.25,
        "nested": {"b": "extra"},
        "arr": ["replaced"],
        "extra": "{text}"
    });
    let spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/say"),
        headers: vec![],
        model: Some("m-1".to_owned()),
        voice: Some("v-9".to_owned()),
        body: HttpBodySpec::Json { template },
        extra_json: Some(extra),
        response: HttpResponseSpec::Audio {
            format: ScriptAudioFormat::Wav,
            streaming: false,
            sample_rate_hz: None,
            channels: None,
            sample_format: None,
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let samples = collect_pcm_ok(
        open_http_tts_stream(
            spec.clone(),
            vec![],
            text.clone(),
            CancellationToken::new(),
        ),
        Duration::from_secs(15),
    )
    .await;
    assert!(
        (2350..=2450).contains(&samples.len()),
        "unexpected frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.1, "peak too low: {}", pcm_peak(&samples));

    let profile = TtsSynthesisRequest {
        backend: TtsBackendKind::VoiceHub,
        ..Default::default()
    };
    let direct = collect_pcm_ok(
        open_http_tts(
            spec.clone(),
            vec![],
            fresh_ctx(CancellationToken::new()),
            text.clone(),
            profile,
        ),
        Duration::from_secs(15),
    )
    .await;
    assert!(
        (2350..=2450).contains(&direct.len()),
        "unexpected direct frames: {}",
        direct.len()
    );

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let draft = VoiceProviderDefinition {
        id: "draft-http-tts".to_owned(),
        name: "Draft HTTP TTS".to_owned(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(spec.clone()),
        idle_unload_secs: 0,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_draft_self_test(
            config_dir,
            VoiceSlot::Tts,
            draft,
            None,
            Some(text.clone()),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("draft HTTP self test timed out");
    assert!(receipt.ok, "receipt error: {:?}", receipt.error);
    assert_eq!(receipt.provider_kind, "http");
    assert_eq!(receipt.stage, "decode");
    assert!(receipt.audio_observed);
    assert_eq!(receipt.source_sample_rate_hz, Some(48_000));
    assert_eq!(receipt.normalized_sample_rate_hz, Some(24_000));
    let frames = receipt.frames.expect("frames");
    assert!(
        (2350..=2450).contains(&frames),
        "unexpected self-test frames: {frames}"
    );
    assert!(receipt.peak.expect("peak") > 0.0);
    assert!(receipt.chunk_count.expect("chunk_count") >= 1);
    let duration = receipt.duration_ms.expect("duration_ms");
    assert!(
        (90..=115).contains(&duration),
        "unexpected duration: {duration}"
    );
    assert_eq!(receipt.actual_backend.as_deref(), Some("http"));
    assert_eq!(receipt.device.as_deref(), Some("capture_silent"));

    let captured = server.captured();
    assert!(captured.len() >= 3, "captured={}", captured.len());
    let body_json: Value = serde_json::from_slice(&captured[0].body).expect("json body");
    assert_eq!(body_json["speaker"], "v-9");
    assert_eq!(body_json["sentence"], text);
    assert_eq!(body_json["speed"], 1.25);
    assert_eq!(body_json["nested"]["a"], "m-1");
    assert_eq!(body_json["nested"]["keep"], true);
    assert_eq!(body_json["nested"]["b"], "extra");
    assert_eq!(body_json["arr"], json!(["replaced"]));
    assert_eq!(body_json["extra"], "{text}");
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].target, "/say");
    assert_eq!(
        captured[0].header("content-type"),
        Some("application/json")
    );
    server.stop().await;
}

#[tokio::test]
async fn http_tts_sse_base64_streams_first_chunk_before_eof() {
    let segment = sine_i16(48_000, 0.05, 520.0, 0.5);
    let raw: Vec<u8> = segment
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&raw);
    let server = start_server(Arc::new(move |mut stream, _request, _idx| {
        let encoded = encoded.clone();
        Box::pin(async move {
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes()).await;
            let event = format!(
                "data: {{\"type\":\"speech.audio.delta\",\"audio\":\"{encoded}\"}}\n\n"
            );
            let _ = stream.write_all(event.as_bytes()).await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_millis(400)).await;
            let _ = stream.write_all(event.as_bytes()).await;
            let _ = stream
                .write_all(b"data: {\"type\":\"speech.audio.done\"}\n\n")
                .await;
            let _ = stream.write_all(b"data: [DONE]\n\n").await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        })
    }))
    .await;

    let spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/v1/audio/speech/stream"),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"input": "{text}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::SseBase64Audio {
            audio_field: "audio".to_owned(),
            event_type: Some("speech.audio.delta".to_owned()),
            done_event_type: Some("speech.audio.done".to_owned()),
            done_sentinel: Some("[DONE]".to_owned()),
            format: ScriptAudioFormat::Pcm,
            sample_rate_hz: Some(48_000),
            channels: Some(1),
            sample_format: Some(PcmSampleFormat::S16le),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let (first_chunk, end_time, samples) = tokio::time::timeout(Duration::from_secs(15), async {
        let mut stream = open_http_tts_stream(
            spec.clone(),
            vec![],
            "sse 文本".to_owned(),
            CancellationToken::new(),
        );
        let mut first_chunk: Option<Instant> = None;
        let mut samples: Pcm = Vec::new();
        while let Some(item) = stream.next().await {
            let chunk = item.expect("sse chunk");
            if !chunk.is_empty() {
                if first_chunk.is_none() {
                    first_chunk = Some(Instant::now());
                }
                samples.extend_from_slice(&chunk);
            }
        }
        (first_chunk, Instant::now(), samples)
    })
    .await
    .expect("sse stream timed out");

    let first_chunk = first_chunk.expect("first chunk present");
    assert!(
        end_time.duration_since(first_chunk) >= Duration::from_millis(200),
        "first chunk did not arrive before EOF: gap={:?}",
        end_time.duration_since(first_chunk)
    );
    assert!(
        (2300..=2500).contains(&samples.len()),
        "unexpected normalized frames: {}",
        samples.len()
    );
    assert!(pcm_peak(&samples) > 0.2, "peak too low: {}", pcm_peak(&samples));
    server.stop().await;
}

#[tokio::test]
async fn http_401_500_echo_redacts_secrets_and_preserves_status_stage() {
    let canary = "sk-test-leak-canary-98765";
    let server = start_server(Arc::new(move |mut stream, request, _idx| {
        Box::pin(async move {
            let (status, body) = if request.target.contains("/fail500") {
                (
                    "500 Internal Server Error",
                    format!(
                        "{{\"error\":\"server exploded with Bearer {canary}\",\"key\":\"{canary}\"}}"
                    ),
                )
            } else {
                (
                    "401 Unauthorized",
                    format!(
                        "{{\"error\":\"invalid api key {canary}\",\"echo\":\"Bearer {canary}\"}}"
                    ),
                )
            };
            write_fixed_response(&mut stream, status, "application/json", body.as_bytes()).await;
        })
    }))
    .await;

    let make_spec = |path: &str| HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url(&format!("{path}?key={canary}")),
        headers: vec![HttpHeader {
            name: "Authorization".to_owned(),
            value: format!("Bearer {canary}"),
        }],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"audio": "{audio_base64}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let pcm: Pcm = builtin_asr_probe_pcm_16k();
    let err = run_http_asr_once(&make_spec("/fail401"), &[], &pcm, &CancellationToken::new())
        .await
        .expect_err("401 must fail");
    let message = err.to_string();
    assert!(message.contains("401"), "message={message}");
    assert!(
        message.contains("HTTP 401 Unauthorized"),
        "message={message}"
    );
    assert!(
        message.contains("upstream response body withheld"),
        "message={message}"
    );
    assert_no_secret_forms("run_http_asr_once 401", &message, canary);
    assert!(!message.contains("invalid api key"), "message={message}");
    assert!(!message.contains("server exploded"), "message={message}");
    assert!(!message.contains("Bearer"), "message={message}");

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    for (path, status) in [("/fail401", "401"), ("/fail500", "500")] {
        let draft = VoiceProviderDefinition {
            id: format!("draft-http-status-{status}"),
            name: format!("Draft HTTP {status}"),
            slot: VoiceSlot::Asr,
            kind: CustomProviderKind::Http,
            script: None,
            http: Some(make_spec(path)),
            idle_unload_secs: 0,
        };
        let receipt = tokio::time::timeout(
            Duration::from_secs(15),
            execute_draft_self_test(
                config_dir.clone(),
                VoiceSlot::Asr,
                draft,
                None,
                None,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("status self test timed out");
        assert!(!receipt.ok, "status {status} must fail");
        assert_eq!(receipt.stage, "status", "receipt={receipt:?}");
        let error = receipt.error.expect("error present");
        assert_eq!(error.stage, "status");
        assert_eq!(error.code, "http_status");
        assert!(error.message.contains(status), "message={}", error.message);
        assert!(
            error.message.contains("upstream response body withheld"),
            "message missing withheld marker: {}",
            error.message
        );
        assert_no_secret_forms(&format!("draft receipt {status}"), &error.message, canary);
        assert!(
            !error.message.contains("invalid api key"),
            "upstream body echoed in {status}: {}",
            error.message
        );
        assert!(
            !error.message.contains("server exploded"),
            "upstream body echoed in {status}: {}",
            error.message
        );
        assert!(
            !error.message.contains("Bearer"),
            "upstream header echoed in {status}: {}",
            error.message
        );
    }
    server.stop().await;
}

#[tokio::test]
async fn http_200_bad_payloads_fail_instead_of_false_success() {
    let server = start_server(Arc::new(|mut stream, request, _idx| {
        Box::pin(async move {
            match request.target.as_str() {
                "/bad-json" => {
                    write_fixed_response(&mut stream, "200 OK", "text/plain", b"not-json").await;
                }
                "/missing-pointer" => {
                    write_fixed_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        br#"{"data":{}}"#,
                    )
                    .await;
                }
                "/empty-audio" => {
                    write_fixed_response(&mut stream, "200 OK", "audio/wav", b"").await;
                }
                "/garbage-audio" => {
                    write_fixed_response(
                        &mut stream,
                        "200 OK",
                        "audio/wav",
                        b"not-a-wav-payload",
                    )
                    .await;
                }
                "/empty-b64" => {
                    write_fixed_response(
                        &mut stream,
                        "200 OK",
                        "application/json",
                        br#"{"audio":""}"#,
                    )
                    .await;
                }
                _ => {
                    write_fixed_response(&mut stream, "404 Not Found", "text/plain", b"missing")
                        .await;
                }
            }
        })
    }))
    .await;

    let pcm: Pcm = builtin_asr_probe_pcm_16k();
    let asr_spec = |path: &str| HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url(path),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"audio": "{audio_base64}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let tts_spec = |path: &str, response: HttpResponseSpec| HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url(path),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"input": "{text}"}),
        },
        extra_json: None,
        response,
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let err = run_http_asr_once(&asr_spec("/bad-json"), &[], &pcm, &CancellationToken::new())
        .await
        .expect_err("bad json must fail");
    assert!(
        err.to_string().contains("not valid JSON"),
        "err={err}"
    );
    let err = run_http_asr_once(
        &asr_spec("/missing-pointer"),
        &[],
        &pcm,
        &CancellationToken::new(),
    )
    .await
    .expect_err("missing pointer must fail");
    assert!(
        err.to_string().contains("JSON pointer"),
        "err={err}"
    );

    let audio_response = |format: ScriptAudioFormat| HttpResponseSpec::Audio {
        format,
        streaming: false,
        sample_rate_hz: None,
        channels: None,
        sample_format: None,
    };
    let err = collect_pcm_result(
        open_http_tts_stream(
            tts_spec("/empty-audio", audio_response(ScriptAudioFormat::Wav)),
            vec![],
            "空音频".to_owned(),
            CancellationToken::new(),
        ),
        Duration::from_secs(15),
    )
    .await
    .expect_err("empty audio must fail");
    assert!(err.to_string().contains("empty"), "err={err}");

    let err = collect_pcm_result(
        open_http_tts_stream(
            tts_spec("/garbage-audio", audio_response(ScriptAudioFormat::Wav)),
            vec![],
            "坏音频".to_owned(),
            CancellationToken::new(),
        ),
        Duration::from_secs(15),
    )
    .await
    .expect_err("garbage audio must fail");
    assert!(
        err.to_string().contains("RIFF"),
        "err={err}"
    );

    let err = collect_pcm_result(
        open_http_tts_stream(
            tts_spec(
                "/empty-b64",
                HttpResponseSpec::JsonBase64Audio {
                    pointer: "/audio".to_owned(),
                    format: ScriptAudioFormat::Wav,
                    sample_rate_hz: None,
                    channels: None,
                    sample_format: None,
                },
            ),
            vec![],
            "空 base64".to_owned(),
            CancellationToken::new(),
        ),
        Duration::from_secs(15),
    )
    .await
    .expect_err("empty base64 must fail");
    assert!(
        err.to_string().contains("empty"),
        "err={err}"
    );

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");

    let bad_json_draft = VoiceProviderDefinition {
        id: "draft-bad-json".to_owned(),
        name: "Draft Bad JSON".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(asr_spec("/bad-json")),
        idle_unload_secs: 0,
    };
    let receipt = execute_draft_self_test(
        config_dir.clone(),
        VoiceSlot::Asr,
        bad_json_draft,
        None,
        None,
        CancellationToken::new(),
    )
    .await;
    assert!(!receipt.ok);
    assert_eq!(receipt.stage, "parse");
    assert_eq!(
        receipt.error.as_ref().map(|error| error.stage.as_str()),
        Some("parse")
    );

    let empty_audio_draft = VoiceProviderDefinition {
        id: "draft-empty-audio".to_owned(),
        name: "Draft Empty Audio".to_owned(),
        slot: VoiceSlot::Tts,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(tts_spec(
            "/empty-audio",
            audio_response(ScriptAudioFormat::Wav),
        )),
        idle_unload_secs: 0,
    };
    let receipt = execute_draft_self_test(
        config_dir,
        VoiceSlot::Tts,
        empty_audio_draft,
        None,
        None,
        CancellationToken::new(),
    )
    .await;
    assert!(!receipt.ok);
    assert_eq!(receipt.stage, "decode");
    assert_eq!(
        receipt.error.as_ref().map(|error| error.stage.as_str()),
        Some("decode")
    );
    assert_eq!(
        receipt.error.as_ref().map(|error| error.code.as_str()),
        Some("empty_audio")
    );
    server.stop().await;
}

#[tokio::test]
async fn http_timeout_zero_waits_and_positive_timeout_reports_timeout() {
    let server = start_server(Arc::new(|mut stream, request, _idx| {
        Box::pin(async move {
            let delay = if request.target.contains("/slow4") {
                400
            } else {
                900
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let body = br#"{"data":{"transcript":"slow-ok"}}"#;
            write_fixed_response(&mut stream, "200 OK", "application/json", body).await;
        })
    }))
    .await;

    let make_spec = |path: &str, timeout_ms: u64| HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url(path),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"audio": "{audio_base64}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let pcm: Pcm = builtin_asr_probe_pcm_16k();

    let started = Instant::now();
    let text = tokio::time::timeout(
        Duration::from_secs(10),
        run_http_asr_once(
            &make_spec("/slow4", 0),
            &[],
            &pcm,
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("zero-timeout slow run hung")
    .expect("zero-timeout slow run failed");
    assert_eq!(text, "slow-ok");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "elapsed={:?}",
        started.elapsed()
    );

    let started = Instant::now();
    let err = tokio::time::timeout(
        Duration::from_secs(10),
        run_http_asr_once(
            &make_spec("/slow4", 120),
            &[],
            &pcm,
            &CancellationToken::new(),
        ),
    )
    .await
    .expect("positive-timeout run hung")
    .expect_err("expected timeout");
    assert!(
        err.to_string().contains("timed out"),
        "err={err}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "elapsed={:?}",
        started.elapsed()
    );
    server.stop().await;
}

#[tokio::test]
async fn daemon_self_test_runs_saved_profile_and_reports_missing_package() {
    let server = start_server(Arc::new(|mut stream, _request, _idx| {
        Box::pin(async move {
            let body = r#"{"data":{"transcript":"daemon 转写 ok"}}"#;
            write_fixed_response(&mut stream, "200 OK", "application/json", body.as_bytes()).await;
        })
    }))
    .await;

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("daemon_config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/v1/audio/transcriptions"),
        headers: vec![HttpHeader {
            name: "Authorization".to_owned(),
            value: "Bearer sk-daemon-secret-1234".to_owned(),
        }],
        model: Some("whisper-1".to_owned()),
        voice: None,
        body: HttpBodySpec::Multipart {
            file_field: "file".to_owned(),
            file_format: ScriptAudioFormat::Wav,
            fields: BTreeMap::new(),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let saved = VoiceProviderDefinition {
        id: "saved-http-asr".to_owned(),
        name: "Saved HTTP ASR".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(spec),
        idle_unload_secs: 0,
    };
    let store = VoiceDefinitionStore::for_config_dir(&config_dir);
    store
        .save(
            VoiceDefinitionKind::Provider,
            "saved-http-asr",
            None,
            Some(saved),
            None,
        )
        .expect("save provider definition");

    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let payload = DaemonVoiceSelfTestPayload {
        config_dir_id: "cfg-test".to_owned(),
        operation_id: "op-saved-1".to_owned(),
        slot: VoiceSlot::Asr,
        profile_id: Some("saved-http-asr".to_owned()),
        package: None,
        runtime: None,
        options: BTreeMap::new(),
        sample_id: None,
        sample_path: None,
        text: None,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_daemon_self_test(
            Arc::clone(&runtime),
            payload,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("daemon self test timed out");
    assert!(receipt.ok, "receipt error: {:?}", receipt.error);
    assert_eq!(receipt.provider_kind, "http");
    assert_eq!(receipt.stage, "decode");
    assert_eq!(receipt.transcript.as_deref(), Some("daemon 转写 ok"));

    let missing = DaemonVoiceSelfTestPayload {
        config_dir_id: "cfg-test".to_owned(),
        operation_id: "op-missing-2".to_owned(),
        slot: VoiceSlot::Asr,
        profile_id: None,
        package: Some(PackageRef {
            id: "sherpa:missing-pkg".to_owned(),
            revision: "2026-01-01".to_owned(),
            package_key: "int8".to_owned(),
            target: "win-x64".to_owned(),
        }),
        runtime: None,
        options: BTreeMap::new(),
        sample_id: None,
        sample_path: None,
        text: None,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_daemon_self_test(Arc::clone(&runtime), missing, CancellationToken::new()),
    )
    .await
    .expect("missing package self test timed out");
    assert!(!receipt.ok);
    assert_eq!(receipt.stage, "load");
    let error = receipt.error.expect("error present");
    assert_eq!(error.stage, "load");
    assert_eq!(error.code, "load_failed");
    assert_eq!(error.operation_id.as_deref(), Some("op-missing-2"));
    server.stop().await;
}

const LEAK_ENV_ARG_PY: &str = r##"import sys, os, base64, urllib.parse

values = [os.environ.get("MY_FLAVOR", "")]
for arg in sys.argv[1:]:
    if "=" in arg:
        values.append(arg.split("=", 1)[1])
for value in values:
    encoded_b64 = base64.b64encode(value.encode("utf-8")).decode("ascii")
    encoded_url = urllib.parse.quote(value, safe="")
    sys.stderr.write("env-arg-leak raw=%s b64=%s url=%s\n" % (value, encoded_b64, encoded_url))
sys.stderr.flush()
sys.exit(9)
"##;

#[tokio::test]
async fn http_template_and_extra_json_secrets_never_echo_on_401_500() {
    const BODY_CANARY: &str = "sk-http-body/A+B-canary-24680";
    const EXTRA_CANARY: &str = "sk-extra-json/C+D-canary-86420";
    const HEADER_CANARY: &str = "sk-http-header-secret-13579";
    const QUERY_CANARY: &str = "sk-http-query-secret-77777";
    let all_secrets = [BODY_CANARY, EXTRA_CANARY, HEADER_CANARY, QUERY_CANARY];

    let server = start_server(Arc::new(move |mut stream, request, _idx| {
        Box::pin(async move {
            let echo = all_secrets
                .iter()
                .map(|secret| encoded_forms(secret).join(" "))
                .collect::<Vec<_>>()
                .join(" ");
            let body = format!("{{\"error\":\"UPSTREAM_ECHO_BODY_MARKER {echo}\"}}");
            let status = if request.target.contains("fail500") {
                "500 Internal Server Error"
            } else {
                "401 Unauthorized"
            };
            write_fixed_response(&mut stream, status, "application/json", body.as_bytes()).await;
        })
    }))
    .await;

    let make_spec = |path: &str| HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url(&format!("{path}?api_key={QUERY_CANARY}")),
        headers: vec![HttpHeader {
            name: "X-Api-Key".to_owned(),
            value: HEADER_CANARY.to_owned(),
        }],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({
                "api_key": BODY_CANARY,
                "audio": "{audio_base64}",
            }),
        },
        extra_json: Some(json!({
            "nested": {
                "extraToken": EXTRA_CANARY,
                "repeat": [BODY_CANARY],
            }
        })),
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };

    let pcm: Pcm = builtin_asr_probe_pcm_16k();
    for (path, status) in [("/fail401", "401"), ("/fail500", "500")] {
        let err = run_http_asr_once(&make_spec(path), &[], &pcm, &CancellationToken::new())
            .await
            .expect_err("non-2xx must fail");
        let message = err.to_string();
        assert!(message.contains(status), "message={message}");
        assert!(
            message.contains("upstream response body withheld"),
            "message={message}"
        );
        assert!(
            !message.contains("UPSTREAM_ECHO_BODY_MARKER"),
            "upstream body echoed in {status}: {message}"
        );
        for secret in all_secrets {
            assert_no_secret_forms(&format!("run_http_asr_once {status}"), &message, secret);
        }
    }

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    for (path, status) in [("/fail401", "401"), ("/fail500", "500")] {
        let draft = VoiceProviderDefinition {
            id: format!("draft-http-secret-{status}"),
            name: format!("Draft HTTP secrets {status}"),
            slot: VoiceSlot::Asr,
            kind: CustomProviderKind::Http,
            script: None,
            http: Some(make_spec(path)),
            idle_unload_secs: 0,
        };
        let receipt = tokio::time::timeout(
            Duration::from_secs(15),
            execute_draft_self_test(
                config_dir.clone(),
                VoiceSlot::Asr,
                draft,
                None,
                None,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("draft secret self test timed out");
        assert!(!receipt.ok, "status {status} must fail");
        assert_eq!(receipt.stage, "status", "receipt={receipt:?}");
        let error = receipt.error.expect("error present");
        assert_eq!(error.stage, "status");
        assert_eq!(error.code, "http_status");
        assert!(error.message.contains(status), "message={}", error.message);
        assert!(
            error.message.contains("upstream response body withheld"),
            "message={}",
            error.message
        );
        assert!(
            !error.message.contains("UPSTREAM_ECHO_BODY_MARKER"),
            "upstream body echoed in draft {status}: {}",
            error.message
        );
        for secret in all_secrets {
            assert_no_secret_forms(
                &format!("draft receipt {status}"),
                &error.message,
                secret,
            );
        }
    }

    let saved = VoiceProviderDefinition {
        id: "saved-http-secret-status".to_owned(),
        name: "Saved HTTP secret status".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(make_spec("/fail401")),
        idle_unload_secs: 0,
    };
    VoiceDefinitionStore::for_config_dir(&config_dir)
        .save(
            VoiceDefinitionKind::Provider,
            "saved-http-secret-status",
            None,
            Some(saved),
            None,
        )
        .expect("save secret provider");
    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let payload = DaemonVoiceSelfTestPayload {
        config_dir_id: "cfg-secret-test".to_owned(),
        operation_id: "op-secret-saved".to_owned(),
        slot: VoiceSlot::Asr,
        profile_id: Some("saved-http-secret-status".to_owned()),
        package: None,
        runtime: None,
        options: BTreeMap::new(),
        sample_id: None,
        sample_path: None,
        text: None,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_daemon_self_test(Arc::clone(&runtime), payload, CancellationToken::new()),
    )
    .await
    .expect("saved secret self test timed out");
    assert!(!receipt.ok);
    assert_eq!(receipt.stage, "status");
    let error = receipt.error.expect("error present");
    assert_eq!(error.code, "http_status");
    assert!(error.message.contains("401"), "message={}", error.message);
    assert!(
        !error.message.contains("UPSTREAM_ECHO_BODY_MARKER"),
        "upstream body echoed in saved receipt: {}",
        error.message
    );
    for secret in all_secrets {
        assert_no_secret_forms("saved receipt 401", &error.message, secret);
    }

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind closed port");
    let closed_addr = listener.local_addr().expect("closed addr");
    drop(listener);
    let closed_spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: format!("http://{closed_addr}/v1/asr?api_key={QUERY_CANARY}"),
        headers: vec![HttpHeader {
            name: "X-Api-Key".to_owned(),
            value: HEADER_CANARY.to_owned(),
        }],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"api_key": BODY_CANARY, "audio": "{audio_base64}"}),
        },
        extra_json: Some(json!({"extraToken": EXTRA_CANARY})),
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let err = run_http_asr_once(
        &closed_spec,
        &[],
        &pcm,
        &CancellationToken::new(),
    )
    .await
    .expect_err("connection refused must fail");
    let message = err.to_string();
    assert!(
        message.contains("HTTP request failed"),
        "message={message}"
    );
    for secret in all_secrets {
        assert_no_secret_forms("transport error", &message, secret);
    }

    let mut bad_method_spec = closed_spec;
    bad_method_spec.method = format!("BAD METHOD {QUERY_CANARY}");
    let err = run_http_asr_once(
        &bad_method_spec,
        &[],
        &pcm,
        &CancellationToken::new(),
    )
    .await
    .expect_err("invalid HTTP method must fail");
    let message = err.to_string();
    assert!(
        message.contains("invalid HTTP method"),
        "message={message}"
    );
    assert!(message.contains("[REDACTED]"), "message={message}");
    for secret in all_secrets {
        assert_no_secret_forms("config error", &message, secret);
    }

    server.stop().await;
}

#[tokio::test]
async fn script_env_and_kv_arg_secrets_redact_from_stderr() {
    const ENV_CANARY: &str = "sk-script-env/C+D-11111";
    const ARG_CANARY: &str = "sk-script-arg/A+B-22222";
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("leak_env_arg.py"), LEAK_ENV_ARG_PY);

    let mut env = BTreeMap::new();
    env.insert("MY_FLAVOR".to_owned(), ENV_CANARY.to_owned());
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    let spec = ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec![
                "leak_env_arg.py".to_owned(),
                format!("--auth={ARG_CANARY}"),
            ],
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    };

    let pcm: Pcm = vec![0, 1200, -1200, 2400, -2400, 0];
    let err = run_script_asr_once(&spec, &config_dir, &pcm, &CancellationToken::new())
        .await
        .expect_err("non-zero exit must fail");
    let message = err.to_string();
    assert!(message.contains("exited with code 9"), "message={message}");
    assert!(message.contains("[REDACTED]"), "message={message}");
    for secret in [ENV_CANARY, ARG_CANARY] {
        assert_no_secret_forms("script run stderr", &message, secret);
    }

    let draft = VoiceProviderDefinition {
        id: "draft-script-env-arg-secret".to_owned(),
        name: "Draft Script env arg secret".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Script,
        script: Some(spec),
        http: None,
        idle_unload_secs: 0,
    };
    let receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_draft_self_test(
            config_dir.clone(),
            VoiceSlot::Asr,
            draft,
            None,
            None,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("script secret self test timed out");
    assert!(!receipt.ok);
    assert_eq!(receipt.stage, "exit", "receipt={receipt:?}");
    let error = receipt.error.expect("error present");
    assert_eq!(error.stage, "exit");
    assert_eq!(error.code, "exit_nonzero");
    assert!(
        error.message.contains("exited with code 9"),
        "message={}",
        error.message
    );
    assert!(
        error.message.contains("[REDACTED]"),
        "message={}",
        error.message
    );
    for secret in [ENV_CANARY, ARG_CANARY] {
        assert_no_secret_forms("draft script stderr", &error.message, secret);
    }
}

#[tokio::test]
async fn self_test_consumes_builtin_zh_en_sample_and_reports_expected_keywords() {
    let server = start_server(Arc::new(|mut stream, _request, _idx| {
        Box::pin(async move {
            let body = r#"{"data":{"transcript":"你好 语音测试 OK"}}"#;
            write_fixed_response(&mut stream, "200 OK", "application/json", body.as_bytes()).await;
        })
    }))
    .await;

    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("sample_config");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let spec = HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/v1/asr"),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"audio": "{audio_base64}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    };
    let saved = VoiceProviderDefinition {
        id: "saved-sample-http-asr".to_owned(),
        name: "Saved sample HTTP ASR".to_owned(),
        slot: VoiceSlot::Asr,
        kind: CustomProviderKind::Http,
        script: None,
        http: Some(spec),
        idle_unload_secs: 0,
    };
    VoiceDefinitionStore::for_config_dir(&config_dir)
        .save(
            VoiceDefinitionKind::Provider,
            "saved-sample-http-asr",
            None,
            Some(saved),
            None,
        )
        .expect("save sample provider");

    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let make_payload = |operation_id: &str, sample_id: Option<&str>| DaemonVoiceSelfTestPayload {
        config_dir_id: "cfg-sample-test".to_owned(),
        operation_id: operation_id.to_owned(),
        slot: VoiceSlot::Asr,
        profile_id: Some("saved-sample-http-asr".to_owned()),
        package: None,
        runtime: None,
        options: BTreeMap::new(),
        sample_id: sample_id.map(str::to_owned),
        sample_path: None,
        text: None,
    };
    let expected_keywords: Vec<String> = BUILTIN_ASR_EXPECTED_KEYWORDS
        .iter()
        .map(|keyword| (*keyword).to_owned())
        .collect();
    assert!(!expected_keywords.is_empty());

    for (operation_id, sample_id) in [
        ("op-builtin-sample-1", Some("builtin-zh-en-short")),
        ("op-builtin-default-2", None),
    ] {
        let receipt = tokio::time::timeout(
            Duration::from_secs(15),
            execute_daemon_self_test(
                Arc::clone(&runtime),
                make_payload(operation_id, sample_id),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("sample self test timed out");
        assert!(receipt.ok, "receipt error: {:?}", receipt.error);
        assert_eq!(receipt.stage, "decode");
        assert_eq!(receipt.provider_kind, "http");
        assert_eq!(
            receipt.expected_keywords.as_deref(),
            Some(expected_keywords.as_slice())
        );
        assert!(receipt.transcript.as_deref().is_some_and(|t| !t.is_empty()));
    }

    let captured = server.captured();
    assert_eq!(captured.len(), 2, "expected one request per self-test run");
    let fixture_pcm = builtin_asr_probe_pcm_16k();
    let expected_wav = encode_pcm16_wav(&fixture_pcm, 16_000).expect("encode fixture wav");
    for request in &captured {
        let parsed: Value = serde_json::from_slice(&request.body).expect("request json");
        let audio_b64 = parsed
            .get("audio")
            .and_then(Value::as_str)
            .expect("audio field");
        let wav = base64::engine::general_purpose::STANDARD
            .decode(audio_b64)
            .expect("request audio base64");
        assert_eq!(
            wav, expected_wav,
            "self-test must send the real built-in zh-en short speech WAV"
        );
        let mut reader =
            hound::WavReader::new(std::io::Cursor::new(wav.as_slice())).expect("wav parse");
        let spec = reader.spec();
        assert_eq!(spec.channels, 1);
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.bits_per_sample, 16);
        let samples: Vec<i16> = reader
            .samples::<i16>()
            .collect::<Result<Vec<_>, _>>()
            .expect("wav samples");
        assert_eq!(samples, fixture_pcm);
        assert!(
            samples.len() >= 16_000 * 2,
            "expected >2s real speech sample, got {} samples",
            samples.len()
        );
        let seconds = samples.len() as f32 / 16_000.0;
        assert_ne!(
            samples,
            sine_i16(16_000, seconds, 220.0, 0.5),
            "built-in sample must not be a pure 220Hz sine"
        );
        assert_ne!(
            samples,
            sine_i16(16_000, seconds, 440.0, 0.5),
            "built-in sample must not be a pure 440Hz sine"
        );
    }

    let bad_receipt = tokio::time::timeout(
        Duration::from_secs(15),
        execute_daemon_self_test(
            Arc::clone(&runtime),
            make_payload("op-builtin-unknown-3", Some("not-a-builtin-sample")),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("unknown sample self test timed out");
    assert!(!bad_receipt.ok);
    assert_eq!(bad_receipt.stage, "config", "receipt={bad_receipt:?}");
    let error = bad_receipt.error.expect("error present");
    assert_eq!(error.stage, "config");
    assert_eq!(error.code, "config_invalid");
    assert_eq!(server.captured().len(), 2, "unknown sample must not issue requests");
    server.stop().await;
}

const PACKAGE_LOCK_MOCK_WORKER_SRC: &str = r##"
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

fn main() {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    let marker = exe_dir.join("load_started.marker");
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    while let Some(json) = read_frame(&mut reader) {
        let text = String::from_utf8_lossy(&json).to_string();
        if text.contains("\"Hello\"") {
            write_json(&mut writer, r#"{"Hello":{"protocol_version":1}}"#);
        } else if text.contains("\"Load\"") {
            let _ = fs::write(&marker, b"load");
            thread::sleep(Duration::from_millis(1500));
            write_json(&mut writer, r#"{"Loaded":{"arch":"qwen3-asr","variant":"mock","backend":"cpu","device":"CPU","device_uuid":null,"on_gpu":false,"capabilities":{"native_sample_rate":16000,"languages":["zh","en"],"translate_target_languages":[],"max_timestamp_kind":"Auto","supports_language_detect":true,"supports_translate":false,"supports_streaming":false,"supports_spec_decode":false,"max_audio_ms":30000},"supports_initial_prompt":true,"supports_long_form":true,"supports_vocabulary":true}}"#);
        } else if text.contains("\"Run\"") {
            write_json(&mut writer, r#"{"Transcript":{"text":"你好 语音 测试 ok","raw_text":"你好 语音 测试 ok","language":"zh","timestamp_kind":"Auto","segments":[],"speaker_segments":[],"words":[],"tokens":[],"timings":{"load_ms":0.0,"mel_ms":0.0,"encode_ms":0.0,"decode_ms":0.0}}}"#);
        } else if text.contains("\"StreamBegin\"") || text.contains("\"StreamReset\"") || text.contains("\"Unload\"") || text.contains("\"Shutdown\"") {
            write_json(&mut writer, r#""Ok""#);
            if text.contains("\"Shutdown\"") {
                break;
            }
        } else if text.contains("\"Feed\"") {
            write_json(&mut writer, r#"{"Fed":{"update":{"result_changed":true,"is_final":false,"revision":1,"input_received_ms":0,"audio_committed_ms":0,"buffered_ms":0,"committed_changed":true,"tentative_changed":false},"text":{"full":"你好","committed":"你好","tentative":""}}}"#);
        } else if text.contains("\"Finalize\"") {
            write_json(&mut writer, r#"{"Finalized":{"update":{"result_changed":true,"is_final":true,"revision":2,"input_received_ms":0,"audio_committed_ms":0,"buffered_ms":0,"committed_changed":true,"tentative_changed":false},"text":{"full":"你好 语音 测试 ok","committed":"你好 语音 测试 ok","tentative":""},"language":"zh"}}"#);
        } else {
            write_json(&mut writer, r#"{"Error":"unexpected request"}"#);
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

#[tokio::test]
async fn package_self_test_holds_shared_leases_and_waits_for_real_load_before_resident() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    let bin_dir = config_dir.join("voice").join("bin");
    std::fs::create_dir_all(&bin_dir).expect("worker bin dir");
    let mock_src = workspace.path().join("mock_package_worker.rs");
    std::fs::write(&mock_src, PACKAGE_LOCK_MOCK_WORKER_SRC).expect("write mock source");
    let mock_exe = bin_dir.join(format!("voice-transcribe{}", std::env::consts::EXE_SUFFIX));
    let mut compile_cmd = std::process::Command::new("rustc");
    compile_cmd
        .arg("--edition=2021")
        .arg("-o")
        .arg(&mock_exe)
        .arg(&mock_src);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        compile_cmd.creation_flags(0x0800_0000);
    }
    let compile = compile_cmd
        .output()
        .expect("rustc must be available on PATH");
    assert!(
        compile.status.success(),
        "failed to compile mock worker: {}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let model_dir = workspace.path().join("model");
    std::fs::create_dir_all(&model_dir).expect("model dir");
    std::fs::write(model_dir.join("dummy.gguf"), b"GGUFmock").expect("dummy model");
    let main_pkg = PackageRef {
        id: "tc:mock-package".to_owned(),
        revision: "r1".to_owned(),
        package_key: "int8".to_owned(),
        target: "win-x64".to_owned(),
    };
    let dep_pkg = PackageRef {
        id: "tc:mock-dependency".to_owned(),
        revision: "r1".to_owned(),
        package_key: "int8".to_owned(),
        target: "win-x64".to_owned(),
    };
    let runtime_ref = PackageRef {
        id: "tc:mock-runtime".to_owned(),
        revision: "r1".to_owned(),
        package_key: "cpu".to_owned(),
        target: "win-x64".to_owned(),
    };
    let payload_runtime = PackageRef {
        id: "tc:mock-runtime-requested".to_owned(),
        revision: "r1".to_owned(),
        package_key: "cpu".to_owned(),
        target: "win-x64".to_owned(),
    };
    let receipt = InstalledPackageReceipt {
        package: main_pkg.clone(),
        engine: "transcribe_cpp".to_owned(),
        kind: CatalogEntryKind::Asr,
        name: "Mock package ASR".to_owned(),
        ownership: PackageOwnership::Managed,
        verification_level: VerificationLevel::UpstreamDigest,
        installed_at_ms: 0,
        root_path: model_dir.to_string_lossy().into_owned(),
        total_bytes: 0,
        expanded_bytes: 0,
        files: Vec::new(),
        layout: BTreeMap::from([(
            "model".to_owned(),
            LayoutEntry::Single("dummy.gguf".to_owned()),
        )]),
        dependencies: vec![dep_pkg.clone()],
        runtime_ref: Some(runtime_ref.clone()),
        missing_runtime: false,
        source_summary: None,
        needs_relocate: false,
        pending_cleanup: false,
        probed_capabilities: None,
    };
    write_receipt_atomic(&config_dir, &receipt).expect("write package receipt");

    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => unsafe { std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", v) },
                None => unsafe { std::env::remove_var("KIKI_VOICE_TRANSCRIBE_EXE") },
            }
        }
    }
    let _env_guard = EnvRestore(std::env::var_os("KIKI_VOICE_TRANSCRIBE_EXE"));
    unsafe {
        std::env::set_var("KIKI_VOICE_TRANSCRIBE_EXE", &mock_exe);
    }

    let runtime = VoiceRuntime::new(
        config_dir.clone(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
    );
    let payload = DaemonVoiceSelfTestPayload {
        config_dir_id: "cfg-package-lock".to_owned(),
        operation_id: "op-package-lock".to_owned(),
        slot: VoiceSlot::Asr,
        profile_id: None,
        package: Some(main_pkg.clone()),
        runtime: Some(payload_runtime.clone()),
        options: BTreeMap::new(),
        sample_id: None,
        sample_path: None,
        text: None,
    };
    let task_runtime = Arc::clone(&runtime);
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(async move {
        execute_daemon_self_test(task_runtime, payload, cancel).await
    });

    let marker = bin_dir.join("load_started.marker");
    let marker_deadline = Instant::now() + Duration::from_secs(8);
    while !marker.exists() {
        assert!(
            Instant::now() < marker_deadline,
            "mock worker never entered Load"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    for pkg in [&main_pkg, &dep_pkg, &runtime_ref, &payload_runtime] {
        let lock = PackageLeaseLock::try_acquire_exclusive(&config_dir, pkg)
            .expect("probe exclusive lock");
        assert!(
            lock.is_none(),
            "package {} must be protected by a shared self-test lease",
            pkg.canonical_key()
        );
    }
    let snapshot = runtime.snapshot();
    let asr_binding = snapshot
        .bindings
        .iter()
        .find(|binding| binding.scope == VoiceScope::All && binding.slot == VoiceSlot::Asr)
        .expect("All/Asr slot binding must exist");
    assert!(
        !asr_binding.resident,
        "package self-test must not mark resident=true before the model actually loads"
    );

    let receipt = tokio::time::timeout(Duration::from_secs(25), handle)
        .await
        .expect("package self test timed out")
        .expect("package self test task panicked");
    runtime.get_or_init_tc_supervisor().shutdown();
    assert!(receipt.ok, "package self test failed: {:?}", receipt.error);
    assert_eq!(receipt.stage, "decode");
    assert_eq!(receipt.provider_kind, "transcribe_cpp");
    assert_eq!(receipt.transcript.as_deref(), Some("你好 语音 测试 ok"));
    let expected_keywords: Vec<String> = BUILTIN_ASR_EXPECTED_KEYWORDS
        .iter()
        .map(|keyword| (*keyword).to_owned())
        .collect();
    assert_eq!(
        receipt.expected_keywords.as_deref(),
        Some(expected_keywords.as_slice())
    );

    for pkg in [&main_pkg, &dep_pkg, &runtime_ref, &payload_runtime] {
        let lock = PackageLeaseLock::try_acquire_exclusive(&config_dir, pkg)
            .expect("probe exclusive lock after test")
            .unwrap_or_else(|| {
                panic!(
                    "shared lease for {} must be released after self-test",
                    pkg.canonical_key()
                )
            });
        drop(lock);
    }
}

const LIVE_ASR_PY: &str = r##"import sys, os, json

log_path = os.environ["LIVE_ASR_LOG"]
count = 0
if os.path.exists(log_path):
    with open(log_path, "r", encoding="utf-8") as f:
        count = sum(1 for line in f if line.strip())
with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps({"n": count + 1, "audio_bytes": os.path.getsize(os.environ["KIKI_AUDIO_PATH"])}) + "\n")
print(json.dumps({"result": {"text": "utterance-%d" % (count + 1)}}))
"##;

fn live_mic_utterances() -> (Pcm, Pcm, Pcm, Pcm) {
    (
        sine_i16(16_000, 0.4, 440.0, 0.5),
        vec![0i16; 16_000],
        sine_i16(16_000, 0.4, 660.0, 0.5),
        vec![0i16; 16_000],
    )
}

fn live_script_spec(log_path: &Path) -> ScriptSpec {
    let mut env = BTreeMap::new();
    env.insert(
        "LIVE_ASR_LOG".to_owned(),
        log_path.to_string_lossy().into_owned(),
    );
    env.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: "python".to_owned(),
            args: vec!["live_asr.py".to_owned()],
        },
        cwd: None,
        env,
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Json {
            pointer: "/result/text".to_owned(),
        },
    }
}

fn live_http_spec(server: &TestServer) -> HttpSpec {
    HttpSpec {
        preset: None,
        method: "POST".to_owned(),
        endpoint: server.url("/asr"),
        headers: vec![],
        model: None,
        voice: None,
        body: HttpBodySpec::Json {
            template: json!({"audio": "{audio_base64}"}),
        },
        extra_json: None,
        response: HttpResponseSpec::Json {
            pointer: "/data/transcript".to_owned(),
        },
        timeout_ms: 0,
        tls: HttpTlsSpec::default(),
        proxy: None,
        redirects: None,
    }
}

async fn next_speech_final(events: &mut Output<SpeechEvent>, within: Duration) -> String {
    tokio::time::timeout(within, async {
        loop {
            let event = events
                .next()
                .await
                .expect("speech stream ended before Final")
                .expect("speech event failed");
            if let SpeechEvent::Final(text) = event {
                return text;
            }
        }
    })
    .await
    .expect("timed out waiting for Final speech event")
}

fn controlled_live_config() -> ControlConfig {
    let mut config = ControlConfig::default();
    config.wake_enabled = false;
    config.early_asr_ms = 100;
    config.min_silence_ms = 250;
    config.min_speech_ms = 80;
    config
}

struct LiveScriptSpeech {
    spec: ScriptSpec,
    config_dir: PathBuf,
}

impl Speech for LiveScriptSpeech {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        open_script_asr(self.spec.clone(), self.config_dir.clone(), ctx, pcm)
    }
}

struct LiveHttpSpeech {
    spec: HttpSpec,
}

impl Speech for LiveHttpSpeech {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        open_http_asr(self.spec.clone(), Vec::new(), ctx, pcm)
    }
}

#[tokio::test]
async fn live_mic_custom_asr_emits_one_final_per_utterance_without_closing_stream() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("live_asr.py"), LIVE_ASR_PY);
    let log_path = workspace.path().join("live_script_calls.log");

    let (voice_a, silence, voice_b, _) = live_mic_utterances();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Pcm>();
    let mut events = open_script_asr(
        live_script_spec(&log_path),
        config_dir,
        fresh_ctx(CancellationToken::new()),
        rx.boxed(),
    );
    tx.unbounded_send(voice_a).expect("send script voice a");
    tx.unbounded_send(silence.clone()).expect("send script silence a");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "utterance-1"
    );
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("script call log")
            .lines()
            .count(),
        1
    );
    tx.unbounded_send(voice_b).expect("send script voice b");
    tx.unbounded_send(silence).expect("send script silence b");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "utterance-2"
    );
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("script call log")
            .lines()
            .count(),
        2
    );
    tx.unbounded_send(vec![0i16; 16_000])
        .expect("send script extra silence");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("script call log")
            .lines()
            .count(),
        2,
        "silence must not trigger another script invocation"
    );
    drop(tx);
    drop(events);

    let server = start_server(Arc::new(|mut stream, _request, idx| {
        Box::pin(async move {
            let body = format!(
                "{{\"data\":{{\"transcript\":\"http-utterance-{}\"}}}}",
                idx + 1
            );
            write_fixed_response(&mut stream, "200 OK", "application/json", body.as_bytes()).await;
        })
    }))
    .await;
    let (voice_a, silence, voice_b, _) = live_mic_utterances();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Pcm>();
    let mut events = open_http_asr(
        live_http_spec(&server),
        vec![],
        fresh_ctx(CancellationToken::new()),
        rx.boxed(),
    );
    tx.unbounded_send(voice_a).expect("send http voice a");
    tx.unbounded_send(silence.clone()).expect("send http silence a");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "http-utterance-1"
    );
    assert_eq!(server.captured().len(), 1);
    tx.unbounded_send(voice_b).expect("send http voice b");
    tx.unbounded_send(silence).expect("send http silence b");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "http-utterance-2"
    );
    assert_eq!(server.captured().len(), 2);
    tx.unbounded_send(vec![0i16; 16_000])
        .expect("send http extra silence");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        server.captured().len(),
        2,
        "silence must not trigger another HTTP ASR request"
    );
    drop(tx);
    drop(events);
    server.stop().await;
}

#[tokio::test]
async fn controlled_live_mic_custom_asr_emits_one_final_per_utterance_without_closing_stream() {
    let workspace = tempfile::tempdir().expect("tempdir");
    let config_dir = workspace.path().join("config");
    write_file(&config_dir.join("live_asr.py"), LIVE_ASR_PY);
    let log_path = workspace.path().join("live_controlled_script_calls.log");
    let control = controlled_live_config();

    let (voice_a, silence, voice_b, _) = live_mic_utterances();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Pcm>();
    let speech = LiveScriptSpeech {
        spec: live_script_spec(&log_path),
        config_dir,
    };
    let mut events = open_controlled(
        &speech,
        fresh_ctx(CancellationToken::new()),
        rx.boxed(),
        &control,
    );
    tx.unbounded_send(voice_a).expect("send controlled voice a");
    tx.unbounded_send(silence.clone())
        .expect("send controlled silence a");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "utterance-1"
    );
    tx.unbounded_send(voice_b).expect("send controlled voice b");
    tx.unbounded_send(silence).expect("send controlled silence b");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "utterance-2"
    );
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("controlled script call log")
            .lines()
            .count(),
        2
    );
    tx.unbounded_send(vec![0i16; 16_000])
        .expect("send controlled extra silence");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("controlled script call log")
            .lines()
            .count(),
        2,
        "controlled silence must not trigger another script invocation"
    );
    tx.unbounded_send(sine_i16(16_000, 0.4, 520.0, 0.5))
        .expect("send controlled final voice");
    drop(tx);
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "utterance-3"
    );
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("controlled script call log")
            .lines()
            .count(),
        3,
        "closing a controlled stream must flush the pending utterance once"
    );
    drop(events);

    let server = start_server(Arc::new(|mut stream, _request, idx| {
        Box::pin(async move {
            let body = format!(
                "{{\"data\":{{\"transcript\":\"controlled-http-{}\"}}}}",
                idx + 1
            );
            write_fixed_response(&mut stream, "200 OK", "application/json", body.as_bytes()).await;
        })
    }))
    .await;
    let (voice_a, silence, voice_b, _) = live_mic_utterances();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Pcm>();
    let speech = LiveHttpSpeech {
        spec: live_http_spec(&server),
    };
    let mut events = open_controlled(
        &speech,
        fresh_ctx(CancellationToken::new()),
        rx.boxed(),
        &control,
    );
    tx.unbounded_send(voice_a).expect("send controlled http voice a");
    tx.unbounded_send(silence.clone())
        .expect("send controlled http silence a");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "controlled-http-1"
    );
    assert_eq!(server.captured().len(), 1);
    tx.unbounded_send(voice_b).expect("send controlled http voice b");
    tx.unbounded_send(silence).expect("send controlled http silence b");
    assert_eq!(
        next_speech_final(&mut events, Duration::from_secs(15)).await,
        "controlled-http-2"
    );
    assert_eq!(server.captured().len(), 2);
    tx.unbounded_send(vec![0i16; 16_000])
        .expect("send controlled http extra silence");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        server.captured().len(),
        2,
        "controlled silence must not trigger another HTTP ASR request"
    );
    drop(tx);
    drop(events);
    server.stop().await;
}

#[tokio::test]
async fn b5_1_script_positional_and_kv_args_never_leak_via_stderr_into_receipt_or_model_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_dir = dir.path();
    let script_path = config_dir.join("fail_echo_last_arg.py");
    std::fs::write(
        &script_path,
        r#"import sys
_ = sys.stdin.buffer.read()
sys.stderr.write(f"fatal auth fail last={sys.argv[-1]}\n")
sys.stderr.flush()
sys.exit(37)
"#,
    )
    .expect("write python fixture");

    let pos_marker = "POS_SECRET_MARKER_9911";
    let kv_marker = "KV_SECRET_MARKER_8822";

    let cases = [
        (
            "positional-key",
            vec![
                script_path.to_string_lossy().into_owned(),
                "--key".to_owned(),
                pos_marker.to_owned(),
            ],
            pos_marker,
        ),
        (
            "kv-key",
            vec![
                script_path.to_string_lossy().into_owned(),
                format!("--key={kv_marker}"),
            ],
            kv_marker,
        ),
    ];

    let store = VoiceDefinitionStore::for_config_dir(config_dir);
    let runtime = VoiceRuntime::new(
        config_dir.to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::External,
    );

    for (id, args, marker) in cases {
        let spec = ScriptSpec {
            launch: ScriptLaunch::Argv {
                program: "python".to_owned(),
                args,
            },
            cwd: None,
            env: BTreeMap::new(),
            inherit_env: true,
            timeout_ms: 15_000,
            input: ScriptInputMode::StdinWav,
            output: ScriptOutputSpec::Text,
        };
        let def = VoiceProviderDefinition {
            id: id.to_owned(),
            name: id.to_owned(),
            slot: VoiceSlot::Asr,
            kind: CustomProviderKind::Script,
            script: Some(spec.clone()),
            http: None,
            idle_unload_secs: 0,
        };
        store
            .save(VoiceDefinitionKind::Provider, id, None, Some(def.clone()), None)
            .expect("save custom script definition");

        // Local explicit definition readback must still preserve plaintext args (no script gate).
        let readback = store
            .get(VoiceDefinitionKind::Provider, id, None)
            .expect("readback saved definition");
        let saved_json = serde_json::to_string(&readback).expect("serialize readback");
        assert!(
            saved_json.contains(marker),
            "local settings readback must keep user script args verbatim"
        );

        // 1. Daemon self-test receipt error path.
        let receipt = execute_daemon_self_test(
            Arc::clone(&runtime),
            DaemonVoiceSelfTestPayload {
                config_dir_id: config_dir.to_string_lossy().into_owned(),
                operation_id: format!("op-b5-1-{id}"),
                slot: VoiceSlot::Asr,
                package: None,
                runtime: None,
                profile_id: Some(id.to_owned()),
                options: BTreeMap::new(),
                text: None,
                sample_id: None,
                sample_path: None,
            },
            CancellationToken::new(),
        )
        .await;
        assert!(!receipt.ok, "non-zero script exit must fail self-test");
        assert_eq!(receipt.stage, "exit");
        let err = receipt.error.as_ref().expect("structured error");
        assert_eq!(err.code, "exit_nonzero");
        assert!(
            err.message.contains("37"),
            "exit code must be preserved: {}",
            err.message
        );
        let receipt_json = serde_json::to_string(&receipt).expect("serialize receipt");
        assert!(
            !receipt_json.contains(marker),
            "B5-1: script arg marker leaked into self-test receipt: {receipt_json}"
        );

        // 2. Live runtime ASR ModelError path (logged by dialogue.rs warn).
        let model_err = run_script_asr_once(
            &spec,
            config_dir,
            &builtin_asr_probe_pcm_16k(),
            &CancellationToken::new(),
        )
        .await
        .expect_err("non-zero script exit must return ModelError");
        let err_text = model_err.to_string();
        assert!(err_text.contains("37"), "exit code must appear: {err_text}");
        assert!(
            !err_text.contains(marker),
            "B5-1: script arg marker leaked into runtime ModelError / dialogue warn: {err_text}"
        );
    }
}

// ───────────────────────── Live microphone resilience and wake words ─────────────────────────

fn echo_script_spec(text: &str) -> ScriptSpec {
    let (program, flag) = if cfg!(windows) { ("cmd", "/C") } else { ("sh", "-c") };
    ScriptSpec {
        launch: ScriptLaunch::Argv {
            program: program.to_owned(),
            args: vec![flag.to_owned(), format!("echo {text}")],
        },
        cwd: None,
        env: BTreeMap::new(),
        inherit_env: true,
        timeout_ms: 0,
        input: ScriptInputMode::AudioPath,
        output: ScriptOutputSpec::Text,
    }
}

fn wake_config() -> ControlConfig {
    let mut config = controlled_live_config();
    config.wake_enabled = true;
    config.wake_words = vec!["Dive".to_owned()];
    config
}

/// Everything the recognizer reports for two utterances on a microphone that then closes.
async fn hear_two_utterances(speech: &dyn Speech, config: &ControlConfig) -> Vec<SpeechEvent> {
    let (voice_a, silence, voice_b, _) = live_mic_utterances();
    let events = open_controlled(
        speech,
        fresh_ctx(CancellationToken::new()),
        stream::iter([voice_a, silence.clone(), voice_b, silence]).boxed(),
        config,
    );
    tokio::time::timeout(Duration::from_secs(30), events.collect::<Vec<_>>())
        .await
        .expect("speech stream must close with the microphone")
        .into_iter()
        .map(|event| event.expect("one bad utterance must not end the stream"))
        .collect()
}

#[tokio::test]
async fn a_failed_custom_asr_request_drops_only_its_utterance() {
    let server = start_server(Arc::new(|mut stream, _request, idx| {
        Box::pin(async move {
            let (status, body) = match idx {
                0 => ("500 Internal Server Error", "{}"),
                _ => ("200 OK", "{\"data\":{\"transcript\":\"second\"}}"),
            };
            write_fixed_response(&mut stream, status, "application/json", body.as_bytes()).await;
        })
    }))
    .await;
    let speech = LiveHttpSpeech {
        spec: live_http_spec(&server),
    };
    assert_eq!(
        hear_two_utterances(&speech, &controlled_live_config()).await,
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::SpeechEnded,
            SpeechEvent::SpeechStarted,
            SpeechEvent::Final("second".to_owned()),
        ]
    );
    server.stop().await;
}

#[tokio::test]
async fn wake_words_work_with_custom_asr_on_this_machine() {
    let config_dir = tempfile::tempdir().expect("tempdir");
    let script = LiveScriptSpeech {
        spec: echo_script_spec("dive in"),
        config_dir: config_dir.path().to_path_buf(),
    };
    let finals = |events: Vec<SpeechEvent>| {
        events
            .into_iter()
            .filter(|event| *event == SpeechEvent::Final("dive in".to_owned()))
            .count()
    };
    assert_eq!(finals(hear_two_utterances(&script, &wake_config()).await), 2);

    let server = start_server(Arc::new(|mut stream, _request, _idx| {
        Box::pin(async move {
            let body = b"{\"data\":{\"transcript\":\"dive in\"}}";
            write_fixed_response(&mut stream, "200 OK", "application/json", body).await;
        })
    }))
    .await;
    let http = LiveHttpSpeech {
        spec: live_http_spec(&server),
    };
    assert_eq!(finals(hear_two_utterances(&http, &wake_config()).await), 2);

    // The same request through a proxy elsewhere leaves this machine.
    let mut proxied = live_http_spec(&server);
    proxied.proxy = Some("http://proxy.invalid:8080".to_owned());
    let mut events = open_controlled(
        &LiveHttpSpeech { spec: proxied },
        fresh_ctx(CancellationToken::new()),
        stream::poll_fn(|_| panic!("remote recognizer read audio before the wake word")).boxed(),
        &wake_config(),
    );
    assert!(matches!(events.next().await, Some(Err(ModelError::Config(_)))));
    server.stop().await;
}

#[tokio::test]
async fn selecting_remote_custom_asr_with_wake_words_on_is_refused_with_the_reason() {
    use kiki_dive_contract::voice_hub::{DaemonVoiceApplyPayload, SelectVoiceStatus, VoiceBinding};
    let dir = tempfile::tempdir().expect("tempdir");
    let server = start_server(Arc::new(|_, _, _| Box::pin(async {}))).await;
    let store = VoiceDefinitionStore::for_config_dir(dir.path());
    let mut remote = live_http_spec(&server);
    remote.endpoint = "https://asr.invalid/v1".to_owned();
    for (id, spec) in [("local", live_http_spec(&server)), ("remote", remote)] {
        let provider = VoiceProviderDefinition {
            id: id.to_owned(),
            name: id.to_owned(),
            slot: VoiceSlot::Asr,
            kind: CustomProviderKind::Http,
            http: Some(spec),
            script: None,
            idle_unload_secs: 0,
        };
        store
            .save(VoiceDefinitionKind::Provider, id, None, Some(provider), None)
            .expect("save provider");
    }
    let runtime = VoiceRuntime::new_with_power(
        dir.path().to_path_buf(),
        &VoiceConfig::default(),
        VoiceHostKind::Embedded,
        true,
    );
    let select = |revision: u64, id: &str| {
        runtime
            .apply_selection(DaemonVoiceApplyPayload {
                config_dir_id: String::new(),
                session_epoch: 1,
                selection_revision: revision,
                operation_id: format!("op-{revision}"),
                scope: VoiceScope::All,
                slot: VoiceSlot::Asr,
                binding: VoiceBinding::Profile {
                    profile_id: id.to_owned(),
                },
                mic_route: None,
            })
            .expect("selection handled")
    };
    let slot_error = || {
        runtime
            .snapshot()
            .bindings
            .into_iter()
            .find(|slot| slot.scope == VoiceScope::All && slot.slot == VoiceSlot::Asr)
            .expect("asr slot")
            .error
            .map(|err| err.code)
    };

    runtime.set_wake_required(true);
    let refused = select(1, "remote");
    assert_eq!(refused.status, SelectVoiceStatus::Reverted);
    let error = refused.error.expect("reason");
    assert_eq!(error.code, "wake_requires_local_asr");
    assert!(error.message.contains("唤醒词"));
    assert_eq!(select(2, "local").status, SelectVoiceStatus::Active);
    assert_eq!(slot_error(), None);

    // Turning wake words on later reports the conflict on the slot, and off clears it.
    runtime.set_wake_required(false);
    assert_eq!(select(3, "remote").status, SelectVoiceStatus::Active);
    runtime.set_wake_required(true);
    assert_eq!(slot_error().as_deref(), Some("wake_requires_local_asr"));
    runtime.set_wake_required(false);
    assert_eq!(slot_error(), None);
    server.stop().await;
}

#[tokio::test]
async fn a_custom_asr_that_keeps_failing_is_reported_instead_of_hearing_nothing() {
    // (HTTP status, utterances the stream sits through before it reports the error)
    for (status, dropped) in [("503 Service Unavailable", 2), ("401 Unauthorized", 0)] {
        let server = start_server(Arc::new(move |mut stream, _request, _idx| {
            Box::pin(async move {
                write_fixed_response(&mut stream, status, "application/json", b"{}").await;
            })
        }))
        .await;
        let speech = LiveHttpSpeech {
            spec: live_http_spec(&server),
        };
        let (voice, silence, ..) = live_mic_utterances();
        let microphone = stream::iter((0..12).map(move |frame| match frame % 2 {
            0 => voice.clone(),
            _ => silence.clone(),
        }))
        .chain(stream::pending())
        .boxed();
        let mut events = open_controlled(
            &speech,
            fresh_ctx(CancellationToken::new()),
            microphone,
            &controlled_live_config(),
        );
        let mut ended = 0;
        let error = loop {
            match tokio::time::timeout(Duration::from_secs(20), events.next())
                .await
                .expect("stream must react")
            {
                Some(Ok(SpeechEvent::SpeechEnded)) => ended += 1,
                Some(Ok(_)) => {}
                Some(Err(error)) => break error,
                None => panic!("the stream closed without saying why"),
            }
        };
        assert_eq!(ended, dropped, "{status}");
        assert!(error.to_string().contains(&status[..3]), "{error}");
        server.stop().await;
    }
}
