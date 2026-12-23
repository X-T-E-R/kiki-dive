# Kiki Dive Open-Source Launch Metadata (SEO / GEO)

Maintainer checklist and copy-ready metadata for publishing `X-T-E-R/kiki-dive` (`v0.6.0`).

## 1. GitHub Repository About

**Description (278 characters — `<= 350`, zero implementation-language hype):**

```text
Open-source OpenAI Skydive alternative — control anything with a screen. Operate 4K desktops, logged-in browsers, Android phones & remote VMs in one engine. Bring DeepSeek/OpenAI/Anthropic/Gemini/Ollama, watch a clean live HUD, take over with Alt+T, or plug in via kikidive mcp.
```

**Website:**

```text
https://x-t-e-r.github.io/kiki-dive/
```

**Topics (19):**

```text
computer-use, computer-use-agent, skydive-alternative, desktop-agent, gui-agent, browser-automation, android-adb, remote-desktop, mcp, mcp-server, model-context-protocol, byok, deepseek, ollama, openai-compatible, human-in-the-loop, screen-capture, windows, ai-assistant
```

Do not add unverified capability tags (such as `fully-offline`, `macos-hud`, or `linux-desktop`) until those builds are verified end to end.

## 2. Public Fact Card (Single Source of Truth)

```text
Kiki Dive | Desktop 0.6.0 | Open-source OpenAI Skydive alternative | 6 targets (Desktop, EgoBrowser, AndroidPhone, RemoteDesktop, IsolatedSeat, ExternalMcp) | WDA_EXCLUDEFROMCAPTURE HUD & continuous stroke | Alt+T handoff & Esc×2 stop | BYOK + independent SkyDive route | standalone kikidive CLI (12 commands) & 6-tool stdio MCP
```

Keep version numbers, platform scope, and control defaults consistent across GitHub About, `README.md`, `README.zh-CN.md`, `site/`, `site/docs/`, `site/zh/docs/`, `llms.txt`, and Release notes. Refer to the external product as `OpenAI Skydive` and the in-app realtime route label as `SkyDive`.

## 3. Search Intent & Keyword Matrix

| Intent | Chinese queries | English queries | Primary landing surface |
| --- | --- | --- | --- |
| Skydive alternative | OpenAI Skydive 开源替代；开源版 Skydive | open-source OpenAI Skydive alternative; beyond Skydive | `site/index.html`, `site/zh/index.html`, `site/openai-skydive-alternative/` |
| Multi-screen CUA | 下一代 CUA；AI 操作电脑手机浏览器远程桌面 | control anything with a screen; multi-screen computer use agent | `README.md`, `site/index.html`, `site/docs/#targets` |
| Handoff & HUD | AI 接管鼠标 Alt+T；真屏飞镖轨迹无自扰截图 | Alt+T takeover desktop agent; WDA_EXCLUDEFROMCAPTURE HUD | `site/index.html#playground`, `site/docs/#hud-handoff` |
| Creative drawing | AI 连续 stroke 画图 Photoshop 4K 多屏 | continuous stroke CUA drawing; 4K mixed DPI desktop agent | `site/index.html#playground`, `site/docs/#targets` |
| Developer CLI & MCP | Windows 桌面 MCP server；kikidive mcp Claude Code | desktop MCP server Claude Code Cursor; kikidive CLI | `README.md#cli--mcp`, `site/docs/#cli-mcp` |
| BYOK & local models | DeepSeek 操作电脑；Ollama 本地视觉代理 | BYOK desktop agent DeepSeek Ollama; Skydive cost math | `site/skydive-cost-math/`, `site/local-first/`, `site/docs/#models` |

## 4. GitHub Release Notes Template (`v0.6.0`)

```markdown
## Kiki Dive v0.6.0

**Control Anything With a Screen — Open-source OpenAI Skydive alternative.**

Kiki Dive operates 4K Windows desktops (`kiki-dive.exe` on Native Shell — no Electron or WebView2), logged-in Ego browsers, physical Android devices via `adb`, remote PCs/VMs over `kiki.cua.provider.v1`, and external MCP tools, plus ships a standalone single-file `kikidive` CLI & stdio MCP server.

### Highlights

- **6 Unified Targets (`cua-targets`):** `LocalDesktop`, `EgoBrowser`, `AndroidPhone`, `RemoteDesktop`, `IsolatedSeat`, `ExternalMcp`.
- **Clean Live HUD & Continuous `stroke`:** Spring-driven dart cursor, comet trail, click ripples, and keystroke bubbles requesting `WDA_EXCLUDEFROMCAPTURE` so model frames stay clean, plus continuous point-sequence drawing.
- **Same-Turn Handoff & Hardware Stop:** Direct execution default, `Alt+T` takeover & handback, optional `auto_yield` mouse pause, and double-`Esc` / `Ctrl+Alt+Shift+Backspace` emergency stop.
- **BYOK + Independent SkyDive Route:** DeepSeek, OpenAI, Anthropic, Gemini, Ollama, or custom OpenAI-compatible endpoints alongside an independent SkyDive WebRTC realtime route.
- **Standalone CLI & MCP (`kikidive`):** 12 subcommands (`run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`) and 6 stdio MCP tools.

### Assets

- **`kiki-dive-0.6.0-windows-x64.zip`** — Primary Windows x64 desktop bundle (`kiki-dive.exe`, companion speech runtime, and `bin/voice-transcribe.exe`). Extract the entire archive before running.
- **`kiki-dive-0.6.0-macos-arm64.tar.gz`** — macOS Apple Silicon `.app` preview bundle (ad-hoc signed; launch and rendering verified, no Windows-style on-screen input HUD yet).
- **`kikidive-<target>.*`** — Standalone single-file CLI and stdio MCP server (`kikidive doctor --json`, `kikidive mcp --print-config`).
- **`SHA256SUMS`** — SHA-256 verification checksums for every archive.

### Known Boundaries & Licensing

- Desktop UI labels are currently in Chinese; speech model weights download on demand.
- BYOK chat keys do not grant OpenAI Skydive realtime account access.
- Core code is dual-licensed `MIT OR Apache-2.0`; `crates/zenpi-embedded` carries `MITNC-1.0` (`crates/zenpi-embedded/LICENSE`); `vendor/nsh` carries `Apache-2.0`. Built upon `lymvista/DeskDive` and `longbridge/nsh`.
```

## 5. Launch-Day Checklist

1. **Orphan clean public snapshot:** Ensure `git rev-list --count HEAD` stays minimal and clean with zero internal endpoints or private paths before pushing or tagging.
2. **Real-capture media reel upgrade (post-tag):** Record real 4K screen capture reels (continuous `stroke` drawing, `Alt+T` handoff, multi-screen switching) and mount them into the reserved media reel slot beneath the Interactive Playground.
3. **Flip pre-release CTAs:** Once `v0.6.0` ZIP artifacts are uploaded to GitHub Releases, switch source-build CTAs to direct Release ZIP links and verify all pages (`/`, `/zh/`, `/ru/`, `/docs/`, `/zh/docs/`, `/llms.txt`, `/sitemap.xml`, `/robots.txt`) return HTTP 200.
4. **Apply GitHub Repository About:** Paste the 278-character Description, Website, and 19 Topics from §1 into `X-T-E-R/kiki-dive`.
