# Kiki Dive — Control Anything With a Screen

**Next-generation open-source Computer Use Agent (CUA) & OpenAI Skydive alternative — desktops, logged-in browsers, Android phones, remote machines & MCP in one engine.**

Bring DeepSeek, OpenAI, Anthropic, Gemini, Ollama, or connect an optional SkyDive realtime route. Watch every move through a live capture-excluded HUD, press `Alt+T` anytime to step in yourself, then hand the turn right back. No Electron, no WebView2, no VM sandbox required.

[![Desktop 0.6.0](https://img.shields.io/badge/Desktop-0.6.0-D94626?style=flat-square)](#build-from-source) [![Interactive Docs](https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square)](https://x-t-e-r.github.io/kiki-dive/docs/) [![MCP: 6 Tools](https://img.shields.io/badge/MCP-kikidive_mcp-1B7A4E?style=flat-square)](#cli--mcp) [![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-111214?style=flat-square)](LICENSE)

[Interactive Website](https://x-t-e-r.github.io/kiki-dive/) · [Documentation](https://x-t-e-r.github.io/kiki-dive/docs/) · [Beyond Skydive](#beyond-skydive) · [CLI & MCP](#cli--mcp) · [Build from Source](#build-from-source) · [简体中文](README.zh-CN.md)

---

## Beyond Skydive

OpenAI Skydive stays locked inside the ChatGPT desktop app on a single computer. **Kiki Dive** opens the whole stack — models, screens, overlays, and agent protocols:

| Dimension | **Kiki Dive (Open Source)** | OpenAI Skydive |
| --- | --- | --- |
| **Models & Realtime** | **BYOK + SkyDive Route** — DeepSeek, OpenAI, Anthropic, Gemini, Ollama, or any compatible endpoint, plus an independent SkyDive WebRTC realtime route. | Locked to OpenAI models, account tiers, and regional rollout inside ChatGPT. |
| **Control Surfaces** | **6 Unified Targets** — 4K multi-monitor desktop, logged-in Ego browser, physical Android via `adb`, remote PCs / UU Remote / VMs (`kiki.cua.provider.v1`), isolated seats, and external MCP. | Single local desktop inside ChatGPT. |
| **Bidirectional MCP** | **Server + Client** — Standalone `kikidive mcp` gives Claude Code / Cursor / Codex desktop hands & eyes, while Kiki Dive also mounts external MCP servers. | Consumer app; no stdio MCP server or external MCP pool. |
| **HUD & Precision** | Live dart cursor, comet trail, click ripples, keystroke bubbles requesting `WDA_EXCLUDEFROMCAPTURE`, plus continuous `stroke` drawing paths. | Closed black-box overlay. |
| **Takeover & Stop** | Direct execution default, same-turn `Alt+T` handoff, configurable `auto_yield` mouse pause, and double-`Esc` / `Ctrl+Alt+Shift+Backspace` hardware emergency stop. | Fixed ChatGPT defaults. |

---

## Control Anything With a Screen

Backed by the six canonical targets in [`crates/cua-targets/src/lib.rs`](crates/cua-targets/src/lib.rs):

1. **Desktop & 4K Multi-Monitor (`LocalDesktop`)** — Works straight inside your already-open Windows apps on a lightweight Native Shell (no Electron / WebView2). High-DPI mixed-scaling coordinate mapping keeps 4K clicks accurate, continuous point-sequence `stroke` lets models draw smoothly in Photoshop, Paint, or whiteboards, and `WDA_EXCLUDEFROMCAPTURE` requests keep overlays out of the model's screenshots.
2. **Logged-In Browser (`EgoBrowser`)** — Attaches to your existing signed-in Ego Chromium session. No repeated QR logins, no brittle headless scrapers.
3. **Android Phones (`AndroidPhone`)** — Direct `adb` integration with verified PNG capture (`phone_screenshot`), `phone_tap`, `phone_swipe`, `phone_text`, and `phone_keyevent`.
4. **Remote PCs, UU Remote & VMs (`RemoteDesktop` / `IsolatedSeat`)** — Controls remote hosts, NetEase UU Remote, and Proxmox/VNC VMs over `kiki.cua.provider.v1`. Any `HumanTakeover`, `Offline`, `Unauthorized`, or `ViewOnly` state returns a structured refusal and **never** falls back to clicking your local machine.
5. **External MCP & Agent Tools (`ExternalMcp`)** — Mount stdio or Streamable HTTP/SSE MCP servers via `rmcp` with reference-only secret configs (`KeyRef`) and optional tool allowlists.

---

## Live HUD, `Alt+T` Handoff & Emergency Stop

- **Watch without blinding the model:** Spring-driven dart cursor, motion trail, click ripples, and keystroke bubbles render on independent click-through overlays while requesting `WDA_EXCLUDEFROMCAPTURE`.
- **Same-turn `Alt+T` takeover & handback:** Press `Alt+T` (or click the floating card) mid-task to freeze queued actions, tweak a brush stroke or form field yourself, and press `Alt+T` again so the assistant re-observes the updated screen and continues the same turn.
- **Hardware emergency stop:** Double-tap `Esc` or press `Ctrl+Alt+Shift+Backspace` to stop immediately and release all held keys and buttons. Optional mouse-move auto-pause (`auto_yield`) is off by default and fully configurable.

---

## Quick Start

> Explore the full interactive guide at **[x-t-e-r.github.io/kiki-dive/docs/](https://x-t-e-r.github.io/kiki-dive/docs/)**.

### Desktop App (Windows x64)

Desktop `0.6.0` is currently a pre-release source snapshot (Windows x64 ZIP publishes on the release tag; watch [Releases](https://github.com/X-T-E-R/kiki-dive/releases)). Build locally with `.\scripts\package-desktop.ps1`, extract the full ZIP folder (keeping companion DLLs and `bin/` together), and launch `kiki-dive.exe`.

1. **Preview the live HUD with zero API keys:** Open **外观与提示 → 试看操作提示 → 试看** to watch the dart cursor, trail, ripples, and keystroke bubbles render directly on screen.
2. **Plug in your model:** Open **通用对话 → 添加一个模型服务** and connect DeepSeek, OpenAI, Anthropic, Gemini, Ollama, or any OpenAI-compatible vision + tool model (the optional SkyDive realtime WebRTC route is configured separately — a chat API key does not unlock OpenAI Skydive access).
3. **Run something fun:**
   - *"Open Paint or Photoshop, select the ink brush, and sketch a minimalist rabbit in one continuous `stroke` — pause when I press `Alt+T` so I can add a hat, then finish."*
   - *"Filter Q4 Pending invoices in my logged-in dashboard tab and click Export CSV."*

---

<a name="cli-mcp"></a>

## CLI & MCP

Give Claude Code, Cursor, Codex, or any MCP-compatible agent direct desktop hands and eyes with the standalone single-file `kikidive` binary (zero companion voice DLLs):

```powershell
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

Paste the binary path into your MCP client:

```json
{
  "mcpServers": {
    "kiki-dive": {
      "command": "C:/path/to/kikidive.exe",
      "args": ["mcp"]
    }
  }
}
```

- **6 stdio MCP tools (`kikidive mcp`):** `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` (read-only state check; never overrides a human pause), and `session_stop`.
- **12 real CLI subcommands:** `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`. Full reference in [Docs → CLI & MCP](https://x-t-e-r.github.io/kiki-dive/docs/#cli-mcp) and [`docs/cli-and-tui.md`](docs/cli-and-tui.md).

---

## Capability Matrix (`0.6.0`)

| Surface / Runtime | Status | Boundaries & Notes |
| --- | --- | --- |
| **Windows x64 Desktop** (`apps/kiki-dive`) | Primary | Native Shell floating assistant (~43 MB ZIP), 4K mixed-DPI input, `WDA_EXCLUDEFROMCAPTURE` HUD request, `stroke`, `Alt+T` handoff, double-`Esc` stop, bundled `voice-transcribe` & `sherpa-onnx`/`piper` local speech runtime (speech models downloaded on demand; desktop UI labels currently in Chinese). |
| **macOS Apple Silicon** (`apps/kiki-dive`) | Preview | Ad-hoc signed `.app` (~36 MB); launch, rendering, and exit verified; no Windows-style on-screen input HUD yet. |
| **Browser · Android · Remote/VM · External MCP** | Integrated | Logged-in Ego Chromium, Android via official `adb`, remote machines/UU Remote/VMs over `kiki.cua.provider.v1`, and `rmcp` client pool (separate from the 6 local desktop MCP methods). |
| **`kikidive` CLI & Stdio MCP** (`apps/rust-cua`) | Standalone | Single-file `--no-default-features` binary, 12 subcommands, 6 stdio MCP tools. |
| **Linux** | Core / CLI | No GUI desktop installer packaged; core crates & CLI retain X11/Wayland support ([`docs/wayland.md`](docs/wayland.md)). |

Config lives in `~/.kikidive/deskdive.toml`; secrets stay isolated in environment variables or `~/.kikidive/env` and are never written into TOML or redacted diagnostics.

---

<a name="build-from-source"></a>

## Build from Source

Requires the Rust `>= 1.97` toolchain (`cargo`) — on Windows, also Visual Studio C++ Build Tools, CMake, and libclang:

```powershell
# Package the Windows x64 desktop app (dist\kiki-dive-0.6.0-windows-x64.zip)
.\scripts\package-desktop.ps1

# Build the standalone single-file CLI & stdio MCP server
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive

# Fast compile checks
cargo check --locked -p cua-kiki-bridge --no-default-features
cargo check --locked -p kiki-dive
cargo check --locked --no-default-features -p rust-cua --bin kikidive
```

On macOS Apple Silicon, run `./scripts/package-desktop.sh`.

---

## Documentation, License & Credits

- **Docs & References:** [Interactive Docs](https://x-t-e-r.github.io/kiki-dive/docs/) · [Configuration](docs/configuration.md) · [CLI & MCP](docs/cli-and-tui.md) · [Architecture](docs/architecture.md) · [Desktop App](docs/architecture/desktop-app.md) · [macOS](docs/macos.md) · [Wayland & X11](docs/wayland.md) · [llms.txt](llms.txt)
- **Community & Security:** [Issues](https://github.com/X-T-E-R/kiki-dive/issues) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md)
- **License:** Core crates and the Kiki Dive desktop app are dual-licensed under `MIT OR Apache-2.0` ([LICENSE](LICENSE), [LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). Embedded `crates/zenpi-embedded` retains its `MITNC-1.0` license (`crates/zenpi-embedded/LICENSE`), and `vendor/nsh` retains `Apache-2.0`; see [NOTICE](NOTICE) and [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md).
- **Credits:** Kiki Dive builds upon [lymvista/DeskDive](https://github.com/lymvista/DeskDive) and [Native Shell (`nsh`)](https://github.com/longbridge/nsh).
