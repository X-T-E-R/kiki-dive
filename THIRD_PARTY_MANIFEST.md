# Third-Party Provenance Manifest

Public inventory of upstream projects, vendored crates, sidecar runtimes, and separate model packs referenced or integrated in Kiki Dive (`X-T-E-R/kiki-dive`).

- Component licenses are recorded objectively from upstream manifests and license files.
- Components with special licenses and model weights remain isolated in their own crates, sidecar workers, or separate model packs with their original license texts preserved.
- See `LICENSE`, `NOTICE`, and `THIRD_PARTY_LICENSES/` for full license texts and attribution.

## Core & Vendored Components

| Component | Upstream Repository | Pinned Version / Commit | License | Repository Path | Distribution Form | Notes |
|---|---|---|---|---|---|---|
| **DeskDive** (upstream base) | `https://github.com/lymvista/DeskDive` | `83eb2ae4b345e237af459d67cc2fa426b4d9b6b4` (`0.4.1`) | `MIT OR Apache-2.0` | Root `Cargo.toml`, `src/**`, `tests/**`, `NOTICE`, `THIRD_PARTY_LICENSES/` | Core workspace crate | Upstream desktop-control runtime, overlay foundations, and CLI. Extended with modular feature flags (`byok`, `audio`, `recording`, `tui`, `i18n`, `tray`, `wayland`), `cua-contract` types, and Kiki Dive desktop shell integration. |
| **Native Shell (`nsh`)** | `https://github.com/longbridge/nsh` | `4d053723fb0cb44f6f424b5d5bd25aa31f0adfe5` (`0.10.0`) | `Apache-2.0` (`vendor/nsh/LICENSE-APACHE`) | `vendor/nsh/` | Vendored workspace dependency of `apps/kiki-dive` | Native Rust UI framework powering the Kiki Dive desktop app (no Electron or WebView). Packaging notes in `vendor/nsh/README.vendored.md`. |
| **crossterm** | `https://github.com/crossterm-rs/crossterm` | `0.29.0` (patched) | `MIT` (`vendor/crossterm/LICENSE`) | `vendor/crossterm/` | Vendored crate (`[patch.crates-io]`) | Adds `event::reset_event_reader` required by the embedded agent runtime on Unix. |
| **zenpi-embedded** | `https://github.com/weiyangzen/zenpi` | Embedded runtime snapshot | `MITNC-1.0` (`crates/zenpi-embedded/LICENSE`) | `crates/zenpi-embedded/` | Workspace crate | Embedded agent runtime and pairing primitives; carries its own license terms in `crates/zenpi-embedded/LICENSE`. |
| **xa11y** | `https://github.com/xa11y/xa11y` | `1d834b4f421bcc25d6fa1bf39f0c255d3d00612c` (`0.16.4`) | `MIT` | `crates/cua-a11y/xa11y-{core,windows,macos,linux}/` | Workspace crates | Cross-platform accessibility tree bindings. Windows backend sets `SetAutoSetFocus(false)`, 2,000 ms UIA transaction timeout, and UIPI integrity preflight. |
| **Lucide Icons** | `https://github.com/lucide-icons/lucide` | Selected SVG icons | `ISC`, portions `MIT` (`apps/kiki-dive/assets/icons/LICENSE`) | `apps/kiki-dive/assets/icons/` | Desktop app SVG assets | Unmodified SVG icons bundled in `apps/kiki-dive`. |
| **IronRDP** | `https://github.com/Devolutions/IronRDP` | `6a9e1a89dfab7c339acda6d24518942b232b96c1` | `MIT OR Apache-2.0` | `rustfmt.toml`, `clippy.toml`, `Cargo.toml` lints, `src/daemon/ipc/` | Adapted patterns & tooling config | Formatting/lint baseline and Windows Named Pipe DACL / `EqualSid` IPC transport hardening patterns. |
| **agent-desktop** | `https://github.com/vercel-labs/agent-desktop` | `5cea3a7d4a06193191602e34b11f61e2d70ddbd6` (`1.4.1`) | `Apache-2.0` | `crates/cua-a11y/src/resolve.rs`, `src/desktop/win32/actions/`, `src/desktop/macos/background_keyboard.rs` | Adapted Rust modules | Saved reference resolution, Win32 action delivery chain, and macOS UTF-16 chunked keyboard delivery with focus verification. |
| **arcbox** | `https://github.com/arcboxlabs/arcbox` | `31419ccf96e624f9e40724c936c86147e1ca92bc` (`0.11.3`) | `MIT OR Apache-2.0` | Root `Cargo.toml` dev profile & clippy lint config | Build configuration | Adopted `[profile.dev.package."*"] opt-level = 2` and system-code clippy lint settings. |
| **kiki-cua plugin** | `https://github.com/X-T-E-R/kiki-plugins` | `ec699e7d24169e076d6a618eb274fc58deb8fdd7` (`0.1.9`) | `MIT` | `integrations/kiki-cua/`, `crates/cua-kiki-bridge/` | Plugin & bridge crate | Host plugin integration and minimal four-tool desktop bridge (`cua-kiki-bridge`) plus `kiki.cua.provider.v1` remote provider bus compatibility. |
| **cua** (`cua-driver-sdk`, `cua-perception`, `platform-macos`) | `https://github.com/trycua/cua` | `b3a4fcebd8f089a362d06e4df4e1a5db95491189` (`0.79.1` / `0.2.3`) | `MIT` (imported driver/perception crates only; non-MIT upstream subcomponents are not imported) | `sdk/`, `src/desktop/macos/window_scope.rs`, `crates/cua-vision/`, `workers/cua-perception/` | SDK crates, macOS module, sidecar worker | IPC driver SDK/bindgen, macOS multi-window/dialog scope helpers, capture registry, and optional perception sidecar worker. |
| **open-computer-use** | `https://github.com/QwenLM/open-computer-use` | `bb825fd7fcd4aaf8306aea0d06b3472d7e0adc4b` (`0.33.1`) | `Apache-2.0` (repo) / `MIT` (Rust driver manifest) | `crates/cua-vision/src/observation_revision.rs` | Workspace crate module | Observation revision and stale-frame eviction semantics for derived crops. |
| **hypr-cua-mcp** | Upstream Wayland/Hyprland virtual input reference | Reference excerpt | Upstream reference | `src/desktop/wayland/native/hypr_input.c` | Unlinked C reference source | Standalone C reference for reverse-order key/button release and `xkb_state` reset on Wayland. |
| **Handy** | Upstream local transcription worker patterns | Reference patterns | `MIT` | `workers/voice-transcribe/`, `crates/kiki-desktop-core/src/voice_models/` | Sidecar worker | Resident `transcribe.cpp` ASR worker process architecture and voice model downloader patterns. |

## Separate Model Packs & Optional Sidecar Runtimes

Model weights and optional native perception runtimes are **not** compiled into the core Rust crates or bundled into the source repository. When fetched separately via `model-packs/`, their upstream licenses and checksums apply independently:

| Artifact | Upstream Source | Pinned Revision / Tag | License | Location | Notes |
|---|---|---|---|---|---|
| **OmniParser-v2.0 (`icon_detect`)** | `https://huggingface.co/microsoft/OmniParser-v2.0` | `6600256cb0f1b07651e3bc86166196307bad7e2d` | `AGPL-3.0-only` (source weights and Ultralytics-derived ONNX export) | `model-packs/`, `workers/cua-perception/` | Separate opt-in model pack only; never bundled into base crates. |
| **OmniParser-v3 (`icon_detect_v3`)** | `https://huggingface.co/microsoft/OmniParser-v2.0` | Manifest-pinned on intake | `MIT` (per upstream model card) | `workers/omniparser-v3/`, `model-packs/` | Optional TorchScript detector sidecar manifest. |
| **PP-OCRv5 mobile ONNX** | `https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_det_onnx`, `en_PP-OCRv5_mobile_rec_onnx` | det `e6f4fa85f00e168c862bc462aebca69eef9b3d3d`, rec `3fafbc3b5dcf93dd72add9f48368be8a3a2cd33b` | `Apache-2.0` | `model-packs/` | Optional companion OCR weights for `workers/cua-perception/`. |
| **ONNX Runtime (CPU)** | `https://github.com/microsoft/onnxruntime` | `v1.26.0` | `MIT` | External shared library (`onnxruntime.dll` / `.dylib` / `.so`) | Loaded dynamically by the desktop speech runtime and optional perception worker. |
