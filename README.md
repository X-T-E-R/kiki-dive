<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="Kiki Dive" src="assets/deskdive-logo-light.png" width="300">
</picture>

# Kiki Dive

**Native Rust personal desktop, Android phone, and remote-computer assistant for Windows, macOS, and Linux.**
**Direct execution. Instant emergency stop. Local BYOK, live SkyDive, CLI, stdio MCP, and native desktop app.**

<p>
  English |
  <a href="README.zh-CN.md">简体中文</a>
</p>

<p>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="GitHub Releases" src="https://img.shields.io/badge/releases-kikidive-D94E28?style=flat-square"></a>
  <a href="#licensing--component-composition"><img alt="Mixed-License Product Repo (See Licensing Breakdown)" src="https://img.shields.io/badge/license-Mixed%20%28MIT%2FApache--2.0%20%2B%20MITNC--1.0%29-B45309?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20|%20macOS%20|%20Linux-555555?style=flat-square">
</p>

</div>

> **Important Licensing & Two-Repository Notice**:
> Default builds of this product repository (`kiki-dive`, `kikidive`, and `kiki-desktop-core` — whose default `engine-zenpi` feature enables `cua-brain/zenpi`; `cua-brain` itself has `default = []`) compile in a separately licensed restrictive component: **`crates/zenpi-embedded`** under **`LicenseRef-MITNC-1.0` (MIT + NO CLAUDE License — NOT OSI-approved MIT, and "MITNC" does NOT mean "Non-Commercial")**.
> Consequently, **default combined builds and prebuilt release packages from this repository CANNOT be treated or redistributed as unconditional `MIT` or `Apache-2.0`**.
>
> - **Need a pure open-source Computer Use action layer?** Use the separate, clean-history **[`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)** repository (`MIT OR Apache-2.0` original code, pinned here at `c6c83bfb6c9e8960477cb541b677f6527726f4f1`), which contains zero product AI engines, GUI shells, voice runtimes, or non-OSI components.
> - **Need an engine-free build of this repository?** Build with `--no-default-features` (omitting `engine-zenpi`) to compile with zero `zenpi-embedded` dependency while preserving the neutral `TurnEngine` boundary, read-only legacy session reader, and PKCE OAuth. `crates/zenpi-embedded` is a short-term embedded BYOK engine planned for replacement by an MIT-licensed Kiki Rust engine.
> - **Interoperability vs. license grant**: Protocol support for external coding agents via CLI or stdio MCP describes wire-level interoperability only and does **not** waive or modify any restriction in `crates/zenpi-embedded/LICENSE`.
>
> Read the full component-by-component breakdown in [Licensing & Component Composition](#licensing--component-composition), [`NOTICE`](NOTICE), and [`THIRD_PARTY_MANIFEST.md`](THIRD_PARTY_MANIFEST.md).

---

Kiki Dive gives AI models and coding agents low-latency observation and native input over your local desktop, physical Android phones (ADB + staged `scrcpy-server` v4.0), and remote computers (UU Remote, Proxmox VE RFB/QMP, VNC, V42), with click-through overlays, configurable full-duplex voice support, and a native Rust GUI shell (zero Electron).

---

## Delivery surfaces & versions

| Surface | Binary / Package | Crate & Version | Build / Packaging | Default `engine-zenpi` (`MITNC-1.0`) Included? |
| --- | --- | --- | --- | --- |
| **Standalone CLI, Resident Daemon & stdio MCP** | `kikidive` (`kikidive.exe`) | `apps/kiki-dive-cli` (`0.6.0`), root `kiki-dive-runtime` (`0.4.1`) | `cargo build --release --locked -p kiki-dive-cli --bin kikidive` · Released via `.github/workflows/release.yml` (`kikidive-*` + `SHA256SUMS` + Sherpa/ORT runtime libs + `assets/scrcpy-server-v4.0.jar`) | **Yes** (default `engine-zenpi` on; omit with `--no-default-features`) |
| **Native Desktop App (single-core)** | `kiki-dive` (`kiki-dive.exe` / `Kiki Dive.app`) + `kikidive` shim | `apps/kiki-dive` (`0.6.0`), `crates/kiki-desktop-core` (`0.6.0`), `tools/kikidive-shim` (`0.6.0`) | `scripts/package-desktop.ps1` (Windows x64) / `scripts/package-desktop.sh` (macOS 13+) · Bundles `vendor/nsh` native UI, Sherpa-ONNX 2.0.4 + ONNX Runtime libs, `workers/voice-transcribe`, `kikidive` shim (`kiki-dive --cli`), and `assets/scrcpy-server-v4.0.jar` | **Yes** (default `engine-zenpi` on; omit with `--no-default-features`) |
| **Kiki Dive 6-Tool Plugin** | `integrations/kiki-dive` | Plugin `0.2.0` (`MIT`) | Node.js ESM plugin talking over native device IPC (4 SDK device tools generated from `X-T-E-R/divekit` + 2 Operator tools) | No (JS plugin only; invokes external `kikidive` daemon) |
| **Pure Open-Source Action Layer & Form A Bridge** | Separate **[`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)** repository (`c6c83bfb6c9e8960477cb541b677f6527726f4f1`) | `divekit-core`, `divekit-devices`, `divekit-desktop`, `divekit-bridge`, `bindings/`, `integrations/kiki-cua` | Built from `divekit` directly (`cargo check -p divekit-bridge --no-default-features`, `divekit-core --no-default-features`, etc.) | **Never** (separate clean-history repo; zero `zenpi-embedded`) |

> **Two-layer separation**: Controlled devices (**Local Desktop**, **Remote Desktops** `uu:*`/`pve:*`/`vnc:*`/`v42:*`, and **Android Phones** `phone:*`) are unified under `X-T-E-R/divekit`'s `divekit-devices` (4 device tools in `divekit-tools` schema projection; 6 tools in `integrations/kiki-dive` = 4 device tools + 2 Operator tools). Software capabilities (**Ego browser**, **workspace/terminal**, **external MCP**) live in a separate product capability layer — selecting a device never enables software capabilities automatically.
>
> Check live service capabilities with `kikidive doctor --no-hud --json` and `kikidive daemon status --json` rather than comparing crate SemVer numbers across surfaces.

---

## Install `kikidive`

Both installers default to `~/.kikidive/bin` (Windows: `%USERPROFILE%\.kikidive\bin`; override with `KIKIDIVE_INSTALL_DIR`), unpack each release into an immutable private versioned directory with its runtime libraries (`onnxruntime`, `sherpa-onnx`, zero Piper/espeak DLLs) and `assets/scrcpy-server-v4.0.jar`, and switch the command entrypoint atomically without modifying unrelated libraries.

### Install directly

```sh
# Linux or macOS (default install dir: ~/.kikidive/bin)
curl -fsSL https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.sh | sh

# Build standalone CLI from source (Rust 1.90+; Rust 1.97+ for apps/kiki-dive desktop app)
cargo build --release --locked -p kiki-dive-cli --bin kikidive

# Build CLI without zenpi-embedded (zero LicenseRef-MITNC-1.0 code; BYOK turns return EngineUnavailable)
cargo check --locked -p kiki-dive-cli --no-default-features
```

```powershell
# Windows PowerShell (default install dir: $HOME\.kikidive\bin)
irm https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.ps1 | iex
```

Official prebuilt CLI archives (`kikidive-*`) and `SHA256SUMS` are published on [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases):

| Platform | Archive (`SHA256SUMS` alongside) | Target triple |
| --- | --- | --- |
| Windows x64 | `kikidive-x86_64-pc-windows-msvc.zip` | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | `kikidive-aarch64-apple-darwin.tar.gz` | `aarch64-apple-darwin` |
| macOS Intel | `kikidive-x86_64-apple-darwin.tar.gz` | `x86_64-apple-darwin` |
| Linux x86_64 | `kikidive-x86_64-unknown-linux-gnu.tar.gz` | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `kikidive-aarch64-unknown-linux-gnu.tar.gz` | `aarch64-unknown-linux-gnu` |

- **Windows**: Verify against `SHA256SUMS`. Each archive includes `onnxruntime*.dll`, `sherpa-onnx-*.dll`, `assets\scrcpy-server-v4.0.jar`, and license notices (`LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, `THIRD_PARTY_LICENSES/`). No GPL Piper/espeak DLLs are included.
- **macOS**: Clear quarantine (`xattr -d com.apple.quarantine "$(command -v kikidive)"`) after checking `SHA256SUMS`, then grant Screen Recording and Accessibility. See [docs/macos.md](docs/macos.md).
- **Linux X11 / Wayland**: Built on Ubuntu 24.04 (`GLIBC 2.39`). See [docs/wayland.md](docs/wayland.md).

---

## Usage

| Workflow | Command | Notes |
| --- | --- | --- |
| **Diagnose environment** | `kikidive doctor --no-hud --json` | Checks daemon/IPC readiness, local display, Android ADB + bundled `scrcpy-server` v4.0, and configured routes. |
| **Atomic CLI (0–1000 coords)** | `kikidive targets list --json`<br>`kikidive observe --target local:primary --json`<br>`kikidive act --target local:primary --click 500,500 --observe-after --json` | Supports 1–128 ordered actions per batch across local displays/windows, Android phones (`phone:<serial>`), and native remote desktops (`uu:*`, `pve:*`, `vnc:*`, `v42:*`). |
| **Operator v2 delegation** | `kikidive operator discover --json`<br>`kikidive operator run --task task.json --detach --json` | Bounded task execution (`observe`, `read_only`, `execute`) over BYOK or SkyDive with independent host evidence and steering. |
| **Live SkyDive session** | `kikidive skydive connect --surfaces "display:primary,phone:auto"` | Real-time video + full-duplex voice and multi-surface mosaic control. Note: `kikidive skydive replay` re-executes desktop input unless `--dry-run` is passed. |
| **External stdio MCP clients (0–1 coords)** | `kikidive mcp --print-config --client generic` | Prints launcher config (`generic`, `codex`, `cursor`, `claude`) for `kikidive mcp` (6 desktop tools using 0–1 full-source coordinates, plus `operator_run` / `operator_control` when Operator is online). Wire interoperability does not alter component license terms (see below). |

### Native desktop app (`kiki-dive`)

Floating capsule, native settings window, system tray, and embedded resident service for Windows and macOS (MSRV Rust `1.97`):

```sh
cargo run -p kiki-dive             # launch from source
scripts/package-desktop.sh         # macOS: dist/Kiki Dive.app
scripts/package-desktop.ps1        # Windows: dist/kiki-dive-<version>-windows-x64.zip
```

See [docs/architecture/desktop-app.md](docs/architecture/desktop-app.md) and [skills/kiki-dive/SKILL.md](skills/kiki-dive/SKILL.md) for detailed usage.

---

## Control & data boundaries

- **Direct execution by default**: Actions run directly without blocking confirmation prompts. Optional `execution_mode = "step_confirm"` can be enabled in `~/.kikidive/config.toml`.
- **Global emergency stop vs. local takeover & ordinary Stop**:
  - **Global Emergency Stop** (`Ctrl+Alt+Shift+Backspace` by default, plus optional double-`Escape` when enabled): immediately halts automation across ALL active domains (local desktop, Android phones, and remote desktops), releases held keyboard/pointer inputs, and latches until explicitly cleared (`kikidive estop clear` or the capsule "Clear E-Stop" button). Read-only observation stays available.
  - **Local manual takeover toggle** (`Alt+T`): symmetrically toggles a local desktop `ManualLock` (press once to pause local automation, press again to return control); it does not trigger a global emergency stop on phones or remote desktops.
  - **Transient gesture yield**: moving the mouse or typing yields briefly according to configurable `auto_yield` and `deadband_px` (which can be disabled).
  - **Ordinary Stop** (tray Stop / `kikidive daemon stop`): stops local desktop work or the local service without acting as a global remote-device emergency stop.
- **Configurable voice duplex**: Voice duplex settings are user-configurable (default full-duplex does not force-mute the microphone while AI speaks).
- **Private credential storage**: Secrets are stored in `~/.kikidive/env` or environment variables, never written in plaintext to `config.toml` or committed to Git.

---

## Licensing & Component Composition

This repository is a **multi-component product workspace**. Its own product source code is dual-licensed `MIT OR Apache-2.0`, **but default builds (`engine-zenpi` enabled) incorporate `crates/zenpi-embedded` (`LicenseRef-MITNC-1.0`)**. Notices in this README, `NOTICE`, and `THIRD_PARTY_MANIFEST.md` document each component's real terms and **do not replace or relax any upstream license**. Neither does `LicenseRef-MITNC-1.0` extend retroactively to unrelated standalone `MIT`/`Apache-2.0` source files or to the separate [`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit) repository.

| Component Group | Directories / Crates / Artifacts | Upstream Origin & Pinned Revision | License & Primary Terms | Included in Default Builds / Releases? |
| --- | --- | --- | --- | --- |
| **1. Standalone Action SDK (`X-T-E-R/divekit`), Own Product Source & DeskDive Fork Base** | **External SDK**: [`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit) `@ c6c83bfb6c9e8960477cb541b677f6527726f4f1` (`divekit-contract`, `divekit-screen-wire`, `divekit-a11y`/`xa11y-*`, `divekit-frame`, `divekit-local-ipc`, `divekit-desktop`, `divekit-core`, `divekit-tools`, `divekit-devices*`).<br>**Own product crates**: root `kiki-dive-runtime` (`src/`), `crates/{kiki-dive-contract,cua-brain*,cua-browser,cua-hud-overlay,cua-targets,kiki-desktop-core}`, `apps/{kiki-dive,kiki-dive-cli}`, `tools/kikidive-shim`, `integrations/kiki-dive`. (*excluding `zenpi-embedded`) | Own code + fork base `lymvista/DeskDive` `0.4.1` @ `83eb2ae4b345e237af459d67cc2fa426b4d9b6b4`; in `X-T-E-R/divekit`: `xa11y` `=0.16.4` (`1d834b4f`), `agent-desktop` (`5cea3a7d`), `trycua/cua` selected MIT parts (`b3a4fceb`), `computer-use-linux` (`56785f20`), `IronRDP` (`6a9e1a89`), `arcbox` (`31419ccf`), `DeskVNC`, `kiki-plugins` (`ec699e7d`). | Own source & DeskDive fork: **`MIT OR Apache-2.0`** ([`LICENSE-MIT`](LICENSE-MIT), [`LICENSE-APACHE`](LICENSE-APACHE)).<br>Retains DeskDive modifications & author credits, `xa11y` `MIT` + IAccessible2 IDL `BSD-3-Clause`, `agent-desktop` `Apache-2.0`, `trycua/cua` selected `MIT` subsets only, `Kiki` plugins `MIT`, design credits (`opendyv`, `open-skydive`, `freefall`, `OPENDIVE` Apache-2.0 parts only, `Steelman-Labs/dexter`). | **Yes** (own source + locked `divekit` crates; pure SDK available independently in [`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)) |
| **2. Short-Term Embedded BYOK Engine (`crates/zenpi-embedded`)** *(planned replacement: MIT Kiki Rust engine)* | `crates/zenpi-embedded/` (package `zenpi-embedded` `0.3.0`, lib/bin `zenpi`), gated behind single feature switch `engine-zenpi` -> `cua-brain/zenpi` | `weiyangzen/zenpi` @ `4089754ff680e25547bb60c6efef5876fff92c45` with local patches listed in `crates/zenpi-embedded/Cargo.toml:3-11` | **`LicenseRef-MITNC-1.0` — MIT + NO CLAUDE License** ([`crates/zenpi-embedded/LICENSE`](crates/zenpi-embedded/LICENSE), Copyright (c) 2026 Weiyang; reproduced verbatim in [`NOTICE`](NOTICE)).<br>• **NOT OSI-approved MIT; "MITNC" does NOT mean "Non-Commercial".**<br>• **Excluded Party (§2(a))**: Anthropic, PBC, its Affiliates, personnel/contractors acting on its behalf, Anthropic crawlers/agents (`ClaudeBot`, `Claude-Web`, `Claude-User`, `Claude-SearchBot`, `anthropic-ai`), models/products/pipelines/harnesses operated by/for Anthropic (`Claude`, `Claude Code`, etc.), and intermediaries/proxies.<br>• **Prohibited Uses & Transfer (§2(b)–(c))**: Zero rights granted to Excluded Parties; transferring/providing the Work or derivatives/datasets/weights to an Excluded Party causes immediate material breach and automatic termination.<br>• **Flow-down (§1)**: All copies, redistributions, sublicenses, and derivatives must carry the copyright notice, permission notice, and Section 2.<br>• **Interoperability note**: CLI/MCP wire compatibility with external tools does **not** grant any license exception under `LicenseRef-MITNC-1.0`. | **Yes in default builds**: default `kiki-dive`, `kikidive`, `kiki-desktop-core`, and `cua-brain --features zenpi`.<br>**No when built with `--no-default-features`** (omits `engine-zenpi`, zero `zenpi-embedded` compiled; preserves `TurnEngine` fail-closed boundary, read-only legacy v1 session reader, and PKCE OAuth). |
| **3. GUI Shell, Networking, Bundled Assets & Native Patches** | • `vendor/nsh/` (`nsh-*` `0.10.0`)<br>• `vendor/crossterm/` (`0.29.0`, `[patch.crates-io]`)<br>• `apps/kiki-dive-cli/vendor/webrtc-sctp/` (`0.17.4`, `[patch.crates-io]`)<br>• `apps/kiki-dive/assets/icons/` (Lucide)<br>• `site/assets/fonts/`<br>• `assets/scrcpy-server-v4.0.jar` (staged from `X-T-E-R/divekit`)<br>• `openh264` / `openh264-sys2` (`0.9.10`)<br>• Selected crates.io deps (`self_cell`, `r-efi`, `tiny-skia`, `zbus`, `zocket`, `option-ext`, `hf-hub`, `wlr-protocols`) | • Native Shell `4d053723fb0cb44f6f424b5d5bd25aa31f0adfe5`<br>• `crossterm-rs/crossterm` `0.29.0` (+ Unix `reset_event_reader`)<br>• `webrtc-rs/webrtc` `0.17.4`<br>• `lucide-icons/lucide`<br>• `Genymobile/scrcpy` `v4.0` (`SHA-256: 84924bd564a1eb6089c872c7521f968058977f91f5ff02514a8c74aff3210f3a`)<br>• `cisco/openh264` | • `vendor/nsh`: **`Apache-2.0`** (`vendor/nsh/LICENSE-APACHE`), plus bundled KaTeX fonts **`OFL-1.1`** (`vendor/nsh/crates/nsh-base/fonts/katex.LICENSE.txt`), `emojibase-data` **`MIT`** & Unicode CLDR **`Unicode-3.0`** (`vendor/nsh/crates/nsh-base/src/emoji_picker/emoji.LICENSE.txt`), `llrt-types` **`Apache-2.0`**.<br>• `vendor/crossterm`: **`MIT`**.<br>• `webrtc-sctp`: **`MIT OR Apache-2.0`**.<br>• Lucide icons: **`ISC`** / **`MIT`** (`apps/kiki-dive/assets/icons/LICENSE`).<br>• Site fonts (JetBrains Mono, Plus Jakarta Sans, Space Grotesk): **`OFL-1.1`**.<br>• `scrcpy-server-v4.0.jar`: **`Apache-2.0`** (staged with `scrcpy-server-LICENSE` from locked `X-T-E-R/divekit`).<br>• OpenH264: **`BSD-2-Clause`**.<br>• `self_cell` `1.3.0`: **`Apache-2.0`** elected (from `Apache-2.0 OR GPL-2.0-only`); `r-efi`: **`Apache-2.0`/`MIT`** elected (from `MIT OR Apache-2.0 OR LGPL-2.1-or-later`); `tiny-skia`: **`BSD-3-Clause`**; `option-ext`: **`MPL-2.0`**. | `vendor/nsh` & Lucide: **desktop app (`kiki-dive`) only**.<br>`crossterm` / `webrtc-sctp` / `scrcpy-server-v4.0.jar` / `OpenH264`: **yes** in CLI & desktop bundles (`crossterm` patch required on Unix when `engine-zenpi` is enabled). |
| **4. Voice Runtimes, Model Weights, Optional Workers & External CLIs** | • `workers/voice-transcribe/` (`transcribe-cpp =0.6.0`)<br>• `sherpa-onnx =2.0.4` + ONNX Runtime shared libs<br>• `audio.cpp` `v0.9.9` (`0xShug0/audio.cpp`, optional download)<br>• Downloadable voice dictionaries/voices/weights<br>• `workers/cua-perception/` & `workers/omniparser-v3/` + `model-packs/`<br>• `engine/{dexter,grounder,vlx}/`<br>• External CLIs: NetEase UU GameViewer/`uuyc-cli`, V42 CLI, Android `adb` | • Handy `da0efb5` + `handy-computer/transcribe.cpp =0.6.0`<br>• `k2-fsa/sherpa-onnx` `2.0.4` & `microsoft/onnxruntime`<br>• `model-packs/artifacts.lock.json` (OmniParser v2/v3, PP-OCRv5, ONNX Runtime `v1.26.0`) | • `workers/voice-transcribe`: **`MIT`** (separate process).<br>• Sherpa-ONNX `2.0.4`: **`Apache-2.0`**; ONNX Runtime: **`MIT`**.<br>• **Model weights & dictionaries**: **inference library licenses do NOT cover model weights**; each downloadable voice pack or `model-packs/` entry carries its own license (`omniparser-v2-onnx-agpl` icon_detect + ONNX exporter: **`AGPL-3.0-only`** with corresponding-source pointers; `omniparser-v3-torchscript-mit` & `omniparser-icon-caption-mit`: **`MIT`**; `ppocrv5-en-onnx-apache2`: **`Apache-2.0`**).<br>• **GPL `piper-phonemize` removed**: `piper-phonemize-sys` (GPLv3) and its two GPL DLLs (`espeak-ng.dll`, `piper_phonemize.dll`) have been **completely removed from current production code, active dependency trees, and default release packages** (prior Git commits remain as historical archive).<br>• **External CLIs** (UU GameViewer/`uuyc-cli`, V42 CLI, `adb`): user-installed external programs, **not bundled**. | `voice-transcribe`: **bundled in desktop packages**.<br>Sherpa-ONNX + ORT libs: **bundled when `voice-hub` is enabled**.<br>`audio.cpp`, voice weights, `model-packs/`, `cua-perception`, `omniparser-v3`, `engine/*`, external CLIs: **NOT bundled** (opt-in / user-downloaded / external). |

---

## Documentation & governance

- **Agent Skill**: [`skills/kiki-dive/SKILL.md`](skills/kiki-dive/SKILL.md) ([atomic CLI](skills/kiki-dive/references/atomic.md) · [Operator v2](skills/kiki-dive/references/operator.md) · [SkyDive](skills/kiki-dive/references/skydive.md) · [MCP](skills/kiki-dive/references/mcp.md) · [Troubleshooting](skills/kiki-dive/references/troubleshooting.md))
- **Guides**: [Architecture](docs/architecture.md) · [Desktop App](docs/architecture/desktop-app.md) · [Unified Device Contract](docs/architecture/unified-dive-contract-v1.md) · [CLI & MCP](docs/cli-and-tui.md) · [Configuration](docs/configuration.md) · [macOS](docs/macos.md) · [Wayland &amp; X11](docs/wayland.md) · [Benchmarks](docs/benchmarks.md)
- **Governance & Licensing**: [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [NOTICE](NOTICE) · [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md) · Own code: [`LICENSE-MIT`](LICENSE-MIT) / [`LICENSE-APACHE`](LICENSE-APACHE) · Embedded BYOK engine (`engine-zenpi`): [`crates/zenpi-embedded/LICENSE`](crates/zenpi-embedded/LICENSE) (`LicenseRef-MITNC-1.0`)
