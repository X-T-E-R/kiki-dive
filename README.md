# Kiki Dive — a Windows desktop AI you can take over

**Watch it work. Take over for a step. Hand it back.**

Kiki Dive works in the apps already open on your PC. Follow the pointer and key presses in a live overlay, press `Alt+T` to make a change yourself, then press it again to hand control back. Bring your own compatible model. No VM or Electron required.

[![Status: 0.6.0 Candidate](https://img.shields.io/badge/Desktop_0.6.0-Pre--release_Source-305644?style=flat-square)](#build-and-contribute) [![Takeover: Alt+T](https://img.shields.io/badge/Takeover-Alt%2BT-305644?style=flat-square)](#takeover-and-stop) [![Models: BYOK](https://img.shields.io/badge/Models-BYOK-305644?style=flat-square)](#models-and-data) [![License: Dual](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-111214?style=flat-square)](LICENSE)

[Build from source](#build-and-contribute) · [First task](#first-task) · [Takeover and stop](#takeover-and-stop) · [CLI & MCP](#cli-mcp) · [Website](https://x-t-e-r.github.io/kiki-dive/) · [简体中文](README.zh-CN.md)

> **Status:** Desktop `0.6.0` pre-release source snapshot (no public binary ZIP has been tagged yet). The desktop UI (`apps/kiki-dive`) uses Chinese labels. Direct execution is the default; double-tap `Esc` or press `Ctrl+Alt+Shift+Backspace` for emergency stop. A hosted model can receive screenshots and text and may charge for usage.

## Why Kiki Dive

Kiki Dive is built for taking turns inside the Windows apps you already have open, without moving your session into a separate VM or rewriting your prompt after stepping in:

- **Explicit human-AI handoff (`Alt+T`)**: Press `Alt+T` (or click the floating assistant card) to pause queued actions and take back the keyboard and mouse. In General Chat (`通用对话`), revoking control invalidates stale actionable observations so pressing `Alt+T` again prompts the assistant to re-observe the updated screen before continuing the turn (verify on your machine with the Notepad handoff check below).
- **Visible input HUD with capture exclusion**: On Windows, a click-through native overlay shows the pointer trail, click ripples, and keystroke bubbles while requesting `WDA_EXCLUDEFROMCAPTURE` so the model's screenshots stay free of its own hints (subject to OS support and capture path).
- **Separate controls for speed, confirmation, and emergency stop**: Direct execution is the default. Optional pause-on-mouse-move (`我移动鼠标时暂停`, off by default, configurable pixel threshold), step-by-step confirmation (`逐步确认`), and hardware emergency stop (`Esc` ×2 or `Ctrl+Alt+Shift+Backspace`) are configured independently.
- **Native Rust desktop shell**: Built on Native Shell (`vendor/nsh`) with no Electron or WebView2 runtime. The Windows x64 package (~43 MB ZIP) bundles companion speech libraries and the `voice-transcribe` worker beside `kiki-dive.exe`.

## First task

### Desktop app (Windows x64)

1. **Build or install:** While `0.6.0` is a pre-release source snapshot, build the Windows x64 package locally with `.\scripts\package-desktop.ps1` (outputs `dist\kiki-dive-0.6.0-windows-x64.zip`; see [Build and contribute](#build-and-contribute)). Once `v0.6.0` is published on [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases), verify `kiki-dive-0.6.0-windows-x64.zip` against `SHA256SUMS`, extract the **entire** folder, and run `kiki-dive.exe`. Keep the companion DLLs and `bin/` folder beside the executable. Closing the settings window keeps the app in the system tray; use the tray menu's **退出** to exit completely.
2. **Preview the overlay without an API key:** Open **执行与快捷键** and confirm **本机控制服务在线** (click **重新连接** if offline). Then open **外观与提示 → 试看操作提示 → 试看**. You should see pointer and key hints render on your primary screen without clicking or typing anywhere.
3. **Connect a vision-capable model:** Open **通用对话 → 添加一个模型服务**, choose OpenAI, Anthropic, Gemini, Ollama, or **自定义兼容服务** (for DeepSeek or another OpenAI-compatible endpoint—verify that the selected model ID supports tool calls and image input and check **支持看图**), test the connection, and set it as preferred. Make sure the floating assistant card is set to **通用对话**.
4. **Run a verifiable Notepad check:** Open a blank, non-elevated Notepad window and send: *"Click Notepad, type `hello world` at the end, then press Ctrl+A to select it. Do not save."* Verify the actual text `hello world` (including the space) is selected in Notepad—never rely on the chat reply alone.

## Takeover and stop

Try a two-step handoff in a fresh Notepad window:

> *"Type `AI 1`, wait 5 seconds, then on a new line type `AI 2`. Do not save."*

1. As soon as `AI 1` appears, press **`Alt+T`** and confirm the floating card shows **已接管**.
2. Click into Notepad, press Enter, type `ME`, and wait past the original 5-second pause to verify no AI input arrives while you hold control.
3. Press **`Alt+T`** again to hand control back on the same turn. Notepad should contain `AI 1`, `ME`, and `AI 2` in order.

**Control modes at a glance:**

| Control | Default | Behavior |
| --- | --- | --- |
| Manual takeover / handback | `Alt+T` (or floating card button) | Halts queued inputs, invalidates stale observations, and lets you resume the same task after editing. |
| Pause on mouse movement (`auto_yield`) | Off (6 px threshold when enabled) | Optional automatic pause when you move the physical mouse. |
| Step-by-step confirmation | Off (`直接执行` is default) | Waits for local approval before executing each action when enabled. |
| Emergency stop | `Esc` double-tap or `Ctrl+Alt+Shift+Backspace` | Immediately halts automation and releases held keys/buttons. Re-enable via **恢复** in **执行与快捷键**. Saying "stop" by voice only cancels the current turn. |

If input does not reach the target window, check whether **只在后台** is enabled, whether the target window is running as Administrator (Windows UIPI blocks non-elevated input into elevated windows), or whether focus moved away from Notepad.

## When not to choose Kiki Dive

| If you want… | Start with | Trade-off |
| --- | --- | --- |
| A visible handoff in the Windows apps you already have open | **Kiki Dive** | Native Rust shell, configurable mouse yield, and `Alt+T` handoff. Foreground actions share your real desktop; desktop UI labels are currently in Chinese. |
| Real-time voice and screen control inside ChatGPT | [OpenAI Skydive](https://developers.openai.com/codex/features/skydive) | Supports Windows, annotations, and takeover inside ChatGPT; subject to account eligibility and usage limits. |
| A terminal-first native Rust controller with TUI and single-binary releases | [DeskDive](https://github.com/lymvista/DeskDive) | Kiki Dive builds on DeskDive. Choose the upstream project if you prefer a TUI-first workflow and single-binary CLI distribution. |
| Background automation tools for an agent you already run | [Cua Driver](https://github.com/trycua/cua/tree/main/libs/cua-driver) | Native local CLI and MCP with no VM required; bring your own agent loop. |
| Model-centered local, remote, and browser operators | [UI-TARS Desktop](https://github.com/bytedance/UI-TARS-desktop) | Electron desktop app centered on GUI vision models with a different setup path. |
| A separate virtual computer for unattended work | [Bytebot](https://github.com/bytebot-ai/bytebot) | Self-hosted Docker virtual desktop instead of sharing your active Windows session. |

## Models and data

- **General Chat (BYOK):** Supports OpenAI, Anthropic, Gemini, Ollama, and OpenAI-compatible HTTP endpoints (including DeepSeek). Choose a model that supports both tool calling and image input (`0.6.0` routing treats `deepseek-v4-pro` as text-only). Hosted providers receive the screenshots and text sent during a task and bill according to your account.
- **SkyDive real-time route (optional):** Separate WebRTC video/audio route configured independently from chat providers. A chat API key (including DeepSeek or OpenAI API keys) does **not** grant OpenAI Skydive service access.
- **Local speech (optional):** Companion ASR (`voice-transcribe`) and TTS (`sherpa-onnx` / `piper`) libraries ship with the Windows bundle; speech models are downloaded separately. Local speech keeps audio recognition/synthesis local, but cloud chat models still receive screenshots and text. End-to-end live microphone and speaker interruption checks on the `0.6.0` package are still in progress, so Kiki Dive is not marketed as a fully offline voice assistant.
- **Configuration & credentials:** Settings live in `~/.kikidive/deskdive.toml` (with automatic read-only fallback to `~/.config/deskdive/`). Credentials stay in environment variables or `~/.kikidive/env` and are never written into `deskdive.toml` or redacted diagnostic exports.

## Platform support

| Surface | Status (`0.6.0`) | Notes & boundaries |
| --- | --- | --- |
| Windows x64 Desktop (`apps/kiki-dive`) | Primary target | Native Shell UI, visible input HUD with `WDA_EXCLUDEFROMCAPTURE` request, multi-DPI Win32 input, UIPI detection, and companion speech runtime. |
| macOS Apple Silicon Desktop (`apps/kiki-dive`) | Preview | Native `.app` bundle (~36 MB, ad-hoc signed) verified for launch, rendering, and exit. No Windows-style on-screen input HUD; interactive GUI input is not yet validated. |
| Linux Desktop | Not packaged | No GUI desktop release is advertised; CLI/core crates retain Linux X11/Wayland backend support (see [docs/wayland.md](docs/wayland.md)). |
| CLI & Stdio MCP (`kikidive`) | Source build / release archive | Built from `apps/rust-cua`; independent of the GUI desktop ZIP. |

<a name="cli-mcp"></a>

## CLI & MCP

The `kikidive` CLI and stdio MCP server are distributed separately from the desktop ZIP. Build from the repository root with Rust `>= 1.97` (on Windows, install Visual Studio C++ Build Tools, CMake, and libclang):

```powershell
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

`kikidive mcp --print-config` prints a local command array under `mcp.servers.rust-cua` and exits. Copy the **absolute binary path** into your MCP client's `command` field and `["mcp"]` into `args` (check your client's exact JSON/TOML wrapper).

Running `kikidive mcp` exposes six local desktop tools over stdio:

- `desktop_observe` — capture a HUD-free screenshot (supports `monitor_id`, `max_size`, `roi`, and `since_observation_id`)
- `desktop_act` — submit one action or semantic update against an observed envelope
- `overlay_annotate` — draw or clear screen annotations
- `session_status` — read current session state and revision counters
- `session_resume` — read-only check of whether local control has resumed (cannot clear a human pause or stop)
- `session_stop` — stop automation, release held input, and flush audio

First-connection smoke test: check `tools/list`, call `session_status`, then call `desktop_observe({})` and verify the returned screenshot shows your test window rather than only a blank desktop background.

Optional host integrations—remote desktops/VMs over `kiki.cua.provider.v1`, Android via `adb`, Ego browser automation, and external MCP clients—run through separate providers or tools and are not bundled inside those six local desktop MCP methods. See [skills/kiki-dive/SKILL.md](skills/kiki-dive/SKILL.md) and [docs/cli-and-tui.md](docs/cli-and-tui.md).

## Build and contribute

```powershell
# Package the Windows x64 desktop app (dist\kiki-dive-0.6.0-windows-x64.zip)
.\scripts\package-desktop.ps1

# Build the standalone single-binary CLI / MCP server (zero shared voice DLLs)
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive

# Type-check the minimal four-tool bridge, desktop app, and standalone CLI crates
cargo check --locked -p cua-kiki-bridge --no-default-features
cargo check --locked -p kiki-dive
cargo check --locked --no-default-features -p rust-cua --bin kikidive
```

On macOS Apple Silicon, package the preview `.app` bundle with `./scripts/package-desktop.sh`. See [CONTRIBUTING.md](CONTRIBUTING.md), [docs/architecture.md](docs/architecture.md), [docs/architecture/desktop-app.md](docs/architecture/desktop-app.md), and [docs/configuration.md](docs/configuration.md).

## Support, security, license, and credits

- **Documentation:** [Configuration](docs/configuration.md) · [CLI & MCP](docs/cli-and-tui.md) · [Architecture](docs/architecture.md) · [Desktop App](docs/architecture/desktop-app.md) · [macOS](docs/macos.md) · [Wayland & X11](docs/wayland.md) · [Changelog](CHANGELOG.md) · [llms.txt](llms.txt)
- **Community & issues:** [GitHub Issues](https://github.com/X-T-E-R/kiki-dive/issues) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) · [GOVERNANCE.md](GOVERNANCE.md)
- **Security:** Report vulnerabilities privately via [SECURITY.md](SECURITY.md).
- **License:** Core crates and the Kiki Dive desktop app are dual-licensed under `MIT OR Apache-2.0` (see [LICENSE](LICENSE), [LICENSE-MIT](LICENSE-MIT), and [LICENSE-APACHE](LICENSE-APACHE)). Individual embedded or vendored components—including `crates/zenpi-embedded` (`MITNC-1.0`, see `crates/zenpi-embedded/LICENSE`), `vendor/nsh` (`Apache-2.0`), and optional external model packs—retain their own license terms documented in [NOTICE](NOTICE) and [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md).
- **Credits:** Kiki Dive builds upon [DeskDive](https://github.com/lymvista/DeskDive) and [Native Shell (`nsh`)](https://github.com/longbridge/nsh), along with upstream projects credited in [NOTICE](NOTICE) and [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md).
