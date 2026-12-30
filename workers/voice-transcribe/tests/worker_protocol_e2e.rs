// SPDX-License-Identifier: MIT
// Real-subprocess, 100% silent end-to-end tests for `voice-transcribe`.
//
// Exercises the compiled `voice-transcribe` binary across stdin/stdout
// little-endian framed JSON+PCM IPC without touching any audio hardware.

#![allow(clippy::panic, clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use kiki_dive_contract::transcribe_wire::{
    TranscribeBackend as Backend, TranscribeDeviceType as DeviceType, TranscribeRunOptions as RunOptions,
    WorkerRequest as Request, WorkerResponse as Response,
};
use voice_transcribe::{
    encode_message, read_message, write_message, DeviceSelector, CPU_ONLY_FLAG, PROTOCOL_VERSION,
    WORKER_FLAG,
};

struct WorkerChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_thread: Option<thread::JoinHandle<()>>,
}

impl WorkerChild {
    fn spawn(extra_args: &[&str]) -> Self {
        let exe = env!("CARGO_BIN_EXE_voice-transcribe");
        let mut cmd = Command::new(exe);
        cmd.arg(WORKER_FLAG);
        for arg in extra_args {
            cmd.arg(arg);
        }
        cmd.env("KIKI_TRANSCRIBE_LOG_LEVEL", "debug")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().unwrap_or_else(|e| panic!("failed to spawn {exe}: {e}"));
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout piped"));
        let stderr = child.stderr.take().expect("stderr piped");

        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stderr_lines);
        let stderr_thread = thread::spawn(move || {
            for line in BufReader::new(stderr).split(b'\n') {
                let Ok(bytes) = line else { break };
                let text = String::from_utf8_lossy(&bytes).trim_end_matches('\r').to_string();
                if let Ok(mut guard) = sink.lock() {
                    guard.push(text);
                }
            }
        });

        Self {
            child,
            stdin: Some(stdin),
            stdout: Some(stdout),
            stderr_lines,
            stderr_thread: Some(stderr_thread),
        }
    }

    fn call(&mut self, request: &Request, pcm: Option<&[f32]>) -> Response {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        write_message(stdin, request, pcm).expect("write request frame");
        let stdout = self.stdout.as_mut().expect("stdout still open");
        let (response, response_pcm): (Response, Vec<f32>) = read_message(stdout)
            .unwrap_or_else(|e| panic!("read response frame failed: {e}; stderr={:?}", self.stderr_snapshot()))
            .unwrap_or_else(|| panic!("worker closed stdout unexpectedly; stderr={:?}", self.stderr_snapshot()));
        assert!(response_pcm.is_empty(), "responses must carry an empty PCM section");
        response
    }

    fn call_raw_json(&mut self, request: &Value, pcm: Option<&[f32]>) -> Value {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        let frame = encode_message(request, pcm).expect("encode raw JSON frame");
        stdin.write_all(&frame).expect("write raw frame");
        stdin.flush().expect("flush raw frame");
        let stdout = self.stdout.as_mut().expect("stdout still open");
        let (response, response_pcm): (Value, Vec<f32>) = read_message(stdout)
            .unwrap_or_else(|e| {
                panic!(
                    "read raw JSON response failed: {e}; stderr={:?}",
                    self.stderr_snapshot()
                )
            })
            .expect("worker closed stdout unexpectedly");
        assert!(response_pcm.is_empty());
        response
    }

    fn close_stdin(&mut self) {
        self.stdin = None;
    }

    fn close_stdout(&mut self) {
        self.stdout = None;
    }

    fn send_only(&mut self, request: &Request, pcm: Option<&[f32]>) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        write_message(stdin, request, pcm).expect("write request frame");
    }

    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("try_wait worker") {
                Some(status) => {
                    if let Some(handle) = self.stderr_thread.take() {
                        let _ = handle.join();
                    }
                    return status;
                }
                None if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                None => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!(
                        "worker (pid {}) did not exit within {:?}; stderr={:?}",
                        self.child.id(),
                        timeout,
                        self.stderr_snapshot()
                    );
                }
            }
        }
    }

    fn assert_stdout_eof(&mut self) {
        let stdout = self.stdout.as_mut().expect("stdout still open");
        let mut buf = [0u8; 1];
        let n = stdout.read(&mut buf).expect("read stdout after shutdown");
        assert_eq!(n, 0, "expected clean EOF on stdout after Shutdown");
    }

    fn stderr_snapshot(&self) -> Vec<String> {
        self.stderr_lines.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for WorkerChild {
    fn drop(&mut self) {
        self.stdin = None;
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn cpu_only_worker_hello_invalid_load_survives_and_clean_shutdown() {
    let mut worker = WorkerChild::spawn(&[CPU_ONLY_FLAG]);

    // 1. Hello with list_devices=true must return real protocol version & CPU device(s).
    let hello = worker.call(&Request::Hello { list_devices: true }, None);
    let (version, devices) = match hello {
        Response::Hello {
            protocol_version,
            devices,
        } => (protocol_version, devices),
        other => panic!("expected Response::Hello, got {other:?}"),
    };
    assert_eq!(version, Some(PROTOCOL_VERSION));
    let devices = devices.expect("devices must be present when list_devices=true");
    assert!(
        !devices.is_empty(),
        "transcribe.cpp CPU-only backend must register at least one real compute device; stderr={:?}",
        worker.stderr_snapshot()
    );
    assert!(
        devices
            .iter()
            .any(|d| d.device_type == DeviceType::Cpu && !d.name.is_empty() && !d.key.is_empty()),
        "expected at least one enumerated CPU device, got: {devices:?}"
    );
    eprintln!("[e2e] Hello protocol_version={version:?}, devices={devices:?}");

    // 2. Load with a nonexistent model path must return a structured Response::Error
    //    without crashing the worker process.
    let bad_path = PathBuf::from("nonexistent_dir_voice_transcribe_test/does_not_exist.gguf");
    let load_resp = worker.call(
        &Request::Load {
            path: bad_path,
            backend: Backend::Cpu,
            device: DeviceSelector::Auto,
        },
        None,
    );
    match load_resp {
        Response::Error(msg) => {
            assert!(
                !msg.trim().is_empty(),
                "error message for invalid model path must be non-empty"
            );
            eprintln!("[e2e] Invalid Load structured error: {msg}");
        }
        other => panic!("expected structured Response::Error for invalid model path, got {other:?}"),
    }

    // 3. Prove the worker process survived the failed Load and still answers subsequent frames.
    let run_without_model = worker.call(
        &Request::Run {
            options: RunOptions::default(),
        },
        Some(&[0.0f32; 160]),
    );
    match run_without_model {
        Response::Error(msg) => assert!(
            msg.contains("no model loaded"),
            "unexpected error for Run without loaded model: {msg}"
        ),
        other => panic!("expected Response::Error(no model loaded), got {other:?}"),
    }

    let unload_resp = worker.call(&Request::Unload, None);
    assert!(
        matches!(unload_resp, Response::Ok),
        "expected Response::Ok from Unload, got {unload_resp:?}"
    );

    let hello_no_list = worker.call(&Request::Hello { list_devices: false }, None);
    match hello_no_list {
        Response::Hello {
            protocol_version,
            devices,
        } => {
            assert_eq!(protocol_version, Some(PROTOCOL_VERSION));
            assert!(devices.is_none(), "devices should be None when list_devices=false");
        }
        other => panic!("expected second Response::Hello, got {other:?}"),
    }

    // 4. Shutdown must return Response::Ok, close stdout cleanly, and exit with code 0.
    let shutdown_resp = worker.call(&Request::Shutdown, None);
    assert!(
        matches!(shutdown_resp, Response::Ok),
        "expected Response::Ok from Shutdown, got {shutdown_resp:?}"
    );
    worker.assert_stdout_eof();
    let status = worker.wait_exit(Duration::from_secs(5));
    assert!(
        status.success(),
        "expected exit code 0 on Shutdown, got {status:?}; stderr={:?}",
        worker.stderr_snapshot()
    );

    // 5. Verify structured `\x01` worker log lines reached stderr under KIKI_TRANSCRIBE_LOG_LEVEL=debug
    //    while stdout stayed 100% pure binary frames.
    let stderr = worker.stderr_snapshot();
    assert!(
        stderr
            .iter()
            .any(|line| line.starts_with(voice_transcribe::LOG_LINE_PREFIX)
                && line.contains("transcribe.cpp allowed backends")),
        "expected \\x01-prefixed debug log line on stderr, got: {stderr:?}"
    );
}

#[test]
fn worker_exits_cleanly_on_stdin_eof_and_speaks_frozen_contract_wire_format() {
    // Verifies byte-level interoperability with `crates/kiki-dive-contract/src/transcribe_wire.rs`
    // and `contracts/wave3_voice_hub_samples.json` (`transcribeWorkerWire`).
    let mut worker = WorkerChild::spawn(&[CPU_ONLY_FLAG]);

    // 1. Exact contract Hello request -> exact contract WorkerResponse::Hello compatibility.
    let hello_json = worker.call_raw_json(&serde_json::json!({ "Hello": { "list_devices": true } }), None);
    let hello_obj = hello_json
        .get("Hello")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("expected {{\"Hello\":...}}, got {hello_json}"));
    assert_eq!(
        hello_obj.get("protocol_version").and_then(Value::as_u64),
        Some(u64::from(PROTOCOL_VERSION))
    );
    let devices = hello_obj
        .get("devices")
        .and_then(Value::as_array)
        .expect("devices array present");
    assert!(!devices.is_empty());
    assert_eq!(devices[0].get("device_type").and_then(Value::as_str), Some("Cpu"));

    // 2. Exact contract Load sample shape (from contracts/wave3_voice_hub_samples.json).
    let load_err = worker.call_raw_json(
        &serde_json::json!({
            "Load": {
                "backend": "Auto",
                "device": "Auto",
                "path": "nonexistent_contract_sample_model.gguf"
            }
        }),
        None,
    );
    assert!(
        load_err.get("Error").and_then(Value::as_str).is_some(),
        "expected {{\"Error\": string}} for missing sample model, got {load_err}"
    );

    // 3. Exact contract Run sample shape (from contracts/wave3_voice_hub_samples.json).
    let run_err = worker.call_raw_json(
        &serde_json::json!({
            "Run": {
                "options": {
                    "diarize": "Default",
                    "family": null,
                    "itn": "Default",
                    "keep_special_tags": false,
                    "language": "zh",
                    "pnc": "Default",
                    "prefix": null,
                    "prompt": null,
                    "spec_k_drafts": -1,
                    "target_language": null,
                    "task": "Transcribe",
                    "timestamps": "Auto",
                    "transcript_style": "Default",
                    "vocabulary": []
                }
            }
        }),
        Some(&[0.0f32; 160]),
    );
    assert_eq!(run_err.get("Error").and_then(Value::as_str), Some("no model loaded"));

    // 4. Verify contract Loaded & NaN-confidence Transcript samples decode into our exact types.
    let loaded_sample = serde_json::json!({
        "Loaded": {
            "arch": "qwen3_asr",
            "backend": "vulkan",
            "capabilities": {
                "languages": ["zh", "en"],
                "max_audio_ms": 0,
                "max_timestamp_kind": "Auto",
                "native_sample_rate": 16000,
                "supports_language_detect": false,
                "supports_spec_decode": false,
                "supports_streaming": false,
                "supports_translate": false,
                "translate_target_languages": []
            },
            "device": "NVIDIA GeForce RTX 4070 SUPER",
            "device_uuid": "GPU-00000000-0000-0000-0000-000000000000",
            "on_gpu": true,
            "supports_initial_prompt": true,
            "supports_long_form": false,
            "supports_vocabulary": true,
            "variant": "1.7B"
        }
    });
    let parsed_loaded: Response = serde_json::from_value(loaded_sample).expect("contract Loaded sample must decode");
    assert!(matches!(parsed_loaded, Response::Loaded(ref info) if info.arch == "qwen3_asr" && info.on_gpu));

    let nan_transcript_sample = r#"{"Transcript":{"text":"你好世界","raw_text":"你好世界","language":"zh","timestamp_kind":"Token","segments":[],"speaker_segments":[{"t0_ms":0,"t1_ms":500,"speaker_id":1,"p":null}],"words":[],"tokens":[{"id":42,"p":null,"t0_ms":0,"t1_ms":100,"seg_index":0,"word_index":0,"text":"你好"}],"timings":{"load_ms":1.0,"mel_ms":2.0,"encode_ms":3.0,"decode_ms":4.0}}}"#;
    let parsed_transcript: Response =
        serde_json::from_str(nan_transcript_sample).expect("NaN-null Transcript sample must decode");
    match parsed_transcript {
        Response::Transcript(t) => {
            assert_eq!(t.text, "你好世界");
            assert!(t.tokens[0].p.is_nan());
            assert!(t.speaker_segments[0].p.is_nan());
        }
        other => panic!("expected Response::Transcript, got {other:?}"),
    }

    // 5. Handy-style shutdown: closing stdin at a clean frame boundary exits 0.
    worker.close_stdin();
    let status = worker.wait_exit(Duration::from_secs(5));
    assert!(
        status.success(),
        "expected exit code 0 on clean stdin EOF, got {status:?}; stderr={:?}",
        worker.stderr_snapshot()
    );
}

#[test]
fn shutdown_after_broken_stdout_exits_nonzero_and_logs_write_error() {
    let mut worker = WorkerChild::spawn(&[CPU_ONLY_FLAG]);

    // 1. Complete Hello so we prove the worker initialized and answered normally.
    let hello = worker.call(&Request::Hello { list_devices: true }, None);
    assert!(
        matches!(
            hello,
            Response::Hello {
                protocol_version,
                devices: Some(ref devices),
            } if protocol_version == Some(PROTOCOL_VERSION) && !devices.is_empty()
        ),
        "expected valid Hello before closing stdout, got {hello:?}"
    );

    // 2. Close parent's stdout read end while keeping stdin and stderr open,
    //    then send a valid Shutdown frame.
    worker.close_stdout();
    worker.send_only(&Request::Shutdown, None);

    // 3. Worker must fail to deliver Response::Ok, log the protocol write error
    //    to stderr, and exit with code 1 (not 0).
    let status = worker.wait_exit(Duration::from_secs(5));
    assert_eq!(
        status.code(),
        Some(1),
        "expected exit code 1 when stdout breaks before Shutdown reply, got {status:?}; stderr={:?}",
        worker.stderr_snapshot()
    );
    let stderr = worker.stderr_snapshot();
    assert!(
        stderr.iter().any(|line| {
            line.starts_with(voice_transcribe::LOG_LINE_PREFIX)
                && line.contains("ERROR")
                && line.contains("Protocol write failed")
        }),
        "expected structured ERROR write-failure log on stderr, got: {stderr:?}"
    );
}
