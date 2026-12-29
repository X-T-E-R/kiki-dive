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
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20|%20macOS%20|%20Linux-555555?style=flat-square">
  <a href="skills/kiki-dive/SKILL.md"><img alt="Works with Claude Code, Codex, OpenCode, Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

</div>

Kiki Dive gives any AI model or coding agent low-latency observation and native input over your local desktop, physical Android phones (ADB + bundled `scrcpy-server` v4.0), and remote computers (UU Remote, Proxmox VE RFB/QMP, VNC, V42), with click-through overlays, voice full-duplex support, and zero Electron shell.

---

## Delivery surfaces & versions

| Surface | Binary / Package | Crate & Version | Build / Packaging |
| --- | --- | --- | --- |
| **CLI, Resident Daemon & stdio MCP** | `kikidive` (`kikidive.exe`) | `apps/rust-cua` (`0.1.0`) | `cargo build --release --locked -p rust-cua --bin kikidive` · Released via `.github/workflows/release.yml` (`kikidive-*` + `SHA256SUMS` + bundled runtime libs + `assets/scrcpy-server-v4.0.jar`) |
| **Native Desktop App** | `kiki-dive` (`kiki-dive.exe` / `Kiki Dive.app`) | `apps/kiki-dive` (`0.6.0`) | `scripts/package-desktop.ps1` (Windows x64) / `scripts/package-desktop.sh` (macOS 13+) · Bundles speech libs, `voice-transcribe`, and `assets/scrcpy-server-v4.0.jar` |
| **Desktop-only Form A compatibility** | `deskdive` / `cua-kiki-bridge` | root `deskdive` (`0.4.1`) | `cargo check -p cua-kiki-bridge --no-default-features` · Pure local desktop bridge (`cua-kiki-bridge` MCP exposes 2 desktop + 3 session tools; compat JS layer exposes 4 desktop tools) without model, voice, phone, or browser stacks |

> **Two-layer separation**: Controlled devices (**Local Desktop**, **Remote Desktops** `uu:*`/`pve:*`/`vnc:*`/`v42:*`, and **Android Phones** `phone:*`) are unified under `cua-devices` (4 device tools in `cua-devices` schema projection; 6 tools in the Kiki Dive plugin = 4 device tools + 2 Operator tools). Software capabilities (**Ego browser**, **workspace/terminal**, **external MCP**) belong to a separate capability layer — selecting a device never enables software capabilities automatically.
>
> Check live service capabilities with `kikidive doctor --no-hud --json` and `kikidive daemon status --json` rather than comparing crate SemVer numbers across surfaces.

---

## Install `kikidive`

Both installers default to `~/.kikidive/bin` (Windows: `%USERPROFILE%\.kikidive\bin`; override with `KIKIDIVE_INSTALL_DIR`), unpack each release into an immutable private versioned directory with its runtime libraries and `assets/scrcpy-server-v4.0.jar`, and switch the command entrypoint atomically without modifying unrelated libraries.

### Set up with your coding agent

Paste this into Claude Code, Codex, OpenCode, or Cursor (or add the skill directly with `npx skills add X-T-E-R/kiki-dive`):

```text
Read https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/skills/kiki-dive/SKILL.md and set up Kiki Dive for me. Install the binary, run `kikidive doctor --no-hud --json`, and register its stdio MCP config with `kikidive mcp --print-config --client <claude|codex|cursor|generic>` (or start a SkyDive session with `kikidive skydive connect`) without changing existing providers or environment variables.
```

### Install directly

```sh
# Linux or macOS (default install dir: ~/.kikidive/bin)
curl -fsSL https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.sh | sh

# Build CLI from source (Rust 1.90+)
cargo build --release --locked -p rust-cua --bin kikidive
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

- **Windows**: Verify against `SHA256SUMS`. Each archive includes required voice runtime DLLs and `assets\scrcpy-server-v4.0.jar`.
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
| **Coding agent stdio MCP (0–1 coords)** | `kikidive mcp --print-config --client claude` | Prints launcher config (`claude`, `codex`, `cursor`, `generic`) for `kikidive mcp` (6 desktop tools using 0–1 full-source coordinates, plus `operator_run` / `operator_control` when Operator is online). |

### Native desktop app (`kiki-dive`)

Floating capsule, native settings window, system tray, and embedded resident service for Windows and macOS:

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
- **Private credential storage**: Secrets are stored in the private credential file or environment variables, never written in plaintext to `config.toml` or committed to Git.

---

## Documentation & governance

- **Agent Skill**: [`skills/kiki-dive/SKILL.md`](skills/kiki-dive/SKILL.md) ([atomic CLI](skills/kiki-dive/references/atomic.md) · [Operator v2](skills/kiki-dive/references/operator.md) · [SkyDive](skills/kiki-dive/references/skydive.md) · [MCP](skills/kiki-dive/references/mcp.md) · [Troubleshooting](skills/kiki-dive/references/troubleshooting.md))
- **Guides**: [Architecture](docs/architecture.md) · [Desktop App](docs/architecture/desktop-app.md) · [Configuration](docs/configuration.md) · [macOS](docs/macos.md) · [Wayland &amp; X11](docs/wayland.md)
- **Governance & License**: [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [NOTICE](NOTICE) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)
