# `voice-transcribe` Worker Wire Protocol (`PROTOCOL_VERSION = 1`)

Source-compatible with Handy's `src-tauri/src/engine_supervisor/{protocol,worker}.rs`
(author: `cjpais`, Handy `v0.10.3` / snapshot `da0efb5`, MIT license) and `transcribe-cpp =0.6.0`.

This document is the authoritative contract between Kiki Dive's parent supervisor
(`deskdive` / `apps/rust-cua`) and the standalone `voice-transcribe` worker process.
The parent does **not** link `transcribe-cpp` or `transcribe-cpp-sys`; it speaks this
framed JSON + f32 PCM protocol over `stdin` / `stdout`.

---

## 1. Process Invocation & Streams

```text
voice-transcribe --transcribe-worker [--cpu-only]
```

| Flag | Meaning |
| --- | --- |
| `--transcribe-worker` | Runs the framed stdio worker loop (also the default when omitted). |
| `--cpu-only` | Calls `transcribe_cpp::init_backends_with(None, BackendMask::CPU)` instead of `init_backends_default()`, so no GPU driver code is loaded. |
| `-V`, `--version` | Prints `voice-transcribe <pkg_ver> (protocol v1)` and exits `0`. |
| `-h`, `--help` | Prints usage and exits `0`. |

### Environment Variables

- `KIKI_TRANSCRIBE_LOG_LEVEL` (fallback `HANDY_TRANSCRIBE_WORKER_LOG`): log filter (`error`, `warn`, `info`, `debug`, `trace`; default `info`). Matches `TRANSCRIBE_LOG_LEVEL_ENV` in `crates/cua-contract/src/transcribe_wire.rs`.
- `VK_LOADER_LAYERS_DISABLE`: on Windows, defaults to `~implicit~` before backend init unless already set or `KIKI_KEEP_VULKAN_IMPLICIT_LAYERS=1` / `HANDY_KEEP_VULKAN_IMPLICIT_LAYERS=1`.
- `KIKI_WORKER_FAULT` / `HANDY_WORKER_FAULT` (debug builds only): `<abort|segv|hang|backend>@<init|list|load|run|feed|finalize>`, optional `*_ONCE=<marker>` and `*_GPU_ONLY=1`.

### Standard Streams

- **`stdin`**: binary framed `Request` messages from parent to worker. Closing `stdin` at a frame boundary causes clean worker exit (`0`).
- **`stdout`**: dedicated exclusively to binary framed `Response` messages. Before any native library runs, the worker duplicates fd `1` for protocol output and redirects CRT/POSIX fd `1` to fd `2` (`stderr`) so stray `ggml` / C++ stdout writes never corrupt protocol framing.
- **`stderr`**:
  - Structured worker log lines prefixed with `\x01`:
    ```text
    \x01<LEVEL>\t<target>\t<message>\n
    ```
  - Unprefixed lines are raw native `transcribe.cpp` / `ggml` diagnostics (e.g. `GGML_ASSERT` before abort). Parents MUST continuously drain `stderr` to prevent pipe deadlock.

### Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | Clean shutdown via `Request::Shutdown` or clean `stdin` EOF. |
| `1` | Protocol read/write error or broken pipe. |
| `2` | Invalid CLI arguments or failure to claim stdout / spawn reader thread. |

---

## 2. Binary Frame Format

Strict request/response: **every `Request` produces exactly one `Response`**.

Each frame on `stdin` and `stdout` has the exact little-endian layout:

```text
+--------------------+--------------------+-------------------+-------------------+
| u32 json_len (LE)  | UTF-8 JSON bytes   | u32 pcm_len (LE)  | f32 LE PCM bytes  |
| 4 bytes            | json_len bytes     | 4 bytes           | pcm_len bytes     |
+--------------------+--------------------+-------------------+-------------------+
```

- `MAX_SECTION_BYTES = 1 << 30` (1 GiB, inclusive). Both `json_len` and `pcm_len` MUST be `<= MAX_SECTION_BYTES`.
- `pcm_len` MUST be a multiple of `4` (`pcm_len / 4` little-endian IEEE-754 `f32` mono 16 kHz samples).
- Requests without audio (`Hello`, `Load`, `StreamBegin`, `Finalize`, `StreamReset`, `Unload`, `Shutdown`) and all `Response` frames set `pcm_len = 0`.
- JSON (not bincode) is intentional: `transcribe-cpp` serializes `NaN` token/segment confidences as JSON `null`, requiring a self-describing format.

---

## 3. Requests (`Request`, externally tagged serde JSON)

| Variant | Wire JSON | PCM Section | Reply |
| --- | --- | --- | --- |
| `Hello` | `{"Hello":{"list_devices":true}}` | empty | `Response::Hello` or `Response::Error` (if backend init registered zero devices) |
| `Load` | `{"Load":{"path":"C:/models/qwen3.gguf","backend":"Auto","device":"Auto"}}` | empty | `Response::Loaded(LoadedInfo)` or `Response::Error` |
| `Run` | `{"Run":{"options":{...}}}` | 16 kHz mono f32 | `Response::Transcript(Transcript)`, `Response::Error`, or `Response::BackendError` |
| `StreamBegin` | `{"StreamBegin":{"run":{...},"stream":{...}}}` | empty | `Response::Ok`, `Response::Error`, or `Response::BackendError` |
| `Feed` | `"Feed"` | 16 kHz mono f32 | `Response::Fed { update, text }`, `Response::Error`, or `Response::BackendError` |
| `Finalize` | `{"Finalize":{"want_language":false}}` | empty | `Response::Finalized { update, text, language }`, `Response::Error`, or `Response::BackendError` |
| `StreamReset` | `"StreamReset"` | empty | `Response::Ok` |
| `Unload` | `"Unload"` | empty | `Response::Ok` (drops loaded model/session; worker remains alive) |
| `Shutdown` | `"Shutdown"` | empty | `Response::Ok`, flushes stdout, exits `0` (also breaks out of an active stream) |

### `DeviceSelector`

- `"Auto"`
- `{"Key":"[\"vulkan\",\"id\",\"0000:01:00.0\"]"}` (stable key from `device_key(kind, device_id, name)`; falls back to auto if absent)
- `{"Index":0}` (explicit device index; fails if absent or non-hostable)

### `Backend` (`transcribe-cpp-types =0.6.0`, PascalCase serde string)

`"Auto"`, `"Cpu"`, `"CpuAccel"`, `"Metal"`, `"Vulkan"`, `"Cuda"`, `"Rocm"`.

### `DeviceType` (`transcribe-cpp-types =0.6.0`, PascalCase serde string)

`"Cpu"`, `"Gpu"`, `"Igpu"`, `"Accel"`, `"Unknown"`.

### `RunOptions` & `StreamOptions` (`transcribe-cpp-types =0.6.0`)

Serialized directly via `transcribe-cpp-types` serde impls (`#[serde(default)]` on
both structs, so `{}` decodes to `RunOptions::default()` / `StreamOptions::default()`).
Parents that do not link `transcribe-cpp` can either depend on the pure-Rust, zero-FFI
`transcribe-cpp-types =0.6.0` crate (`features = ["serde"]`) or emit compatible JSON
objects.

---

## 4. Responses (`Response`, externally tagged serde JSON)

### `Response::Hello`

```json
{
  "Hello": {
    "protocol_version": 1,
    "devices": [
      {
        "name": "CPU",
        "description": "AMD Ryzen ...",
        "kind": "cpu",
        "device_type": "Cpu",
        "device_id": null,
        "device_uuid": null,
        "memory_total": 0,
        "index": 0,
        "key": "[\"cpu\",\"name\",\"CPU\"]"
      }
    ]
  }
}
```

- `protocol_version`: `1`. (A legacy Handy parent deserializing `Hello { devices }` without `deny_unknown_fields` ignores `protocol_version` safely.)
- `devices`: `null` when `list_devices: false`, otherwise `Vec<DeviceInfo>`.

### `Response::Loaded`

```json
{
  "Loaded": {
    "arch": "qwen3_asr",
    "variant": "0.6b",
    "backend": "CPU",
    "device": "CPU",
    "device_uuid": null,
    "on_gpu": false,
    "capabilities": {
      "native_sample_rate": 16000,
      "languages": ["zh", "en"],
      "translate_target_languages": [],
      "max_timestamp_kind": "Auto",
      "supports_language_detect": true,
      "supports_translate": false,
      "supports_streaming": false,
      "supports_spec_decode": false,
      "max_audio_ms": 0
    },
    "supports_initial_prompt": false,
    "supports_long_form": false,
    "supports_vocabulary": false
  }
}
```

### `Response::Transcript`

Wraps `transcribe_cpp::Transcript` (`text`, `segments`, `language`, etc.). `NaN` confidences encode as `null`.

### `Response::Fed` & `Response::Finalized`

- `Fed`: `{"Fed":{"update":{...},"text":null|{...}}}` (`text` is present only when `update.committed_changed || update.tentative_changed`).
- `Finalized`: `{"Finalized":{"update":{...},"text":{...},"language":null|"en"}}` (ends the active stream even if an error occurred).

### `Response::Ok` / `Response::Error` / `Response::BackendError`

- `"Ok"`
- `{"Error":"<human-readable message>"}` — request failed cleanly; worker process remains healthy and accepts the next frame.
- `{"BackendError":"<human-readable message>"}` — native compute backend error (`ErrorKind::Backend`, e.g., lost GPU device); parent should replace the worker (and fall back to `--cpu-only` when appropriate).

---

## 5. Runtime DLL Staging Layout (`build.rs`)

When built with `dynamic-backends` (default) or `vulkan`:

- `build.rs` reads `DEP_TRANSCRIBE_CPP_RUNTIME_DIR` and `DEP_TRANSCRIBE_CPP_MODULE_DIR` directly from `transcribe-cpp` and stages:
  - Core libs: `transcribe.dll`, `ggml.dll`, `ggml-base.dll` (or versioned `.so` on Linux)
  - Dynamic compute modules: per-ISA `ggml-cpu-*.dll` and `ggml-vulkan.dll` (when `--features vulkan`)
  - Optional app-local VC++/OpenMP redist DLLs (`msvcp140*.dll`, `vcruntime140*.dll`, `vcomp140*.dll`) when `KIKI_VC_REDIST_DIRS` (or `HANDY_VC_REDIST_DIRS`) is set.
- Staged libraries are collected into `workers/voice-transcribe/transcribe-libs/` (gitignored) and mirrored alongside the built `voice-transcribe.exe` in `target/<profile>/` on Windows so the worker directory stays completely isolated from the desktop GUI and `audio.cpp` directories.
