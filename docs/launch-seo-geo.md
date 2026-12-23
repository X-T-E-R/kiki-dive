# Kiki Dive Open-Source Launch Metadata (SEO / GEO)

Maintainer checklist and copy-ready metadata for publishing `X-T-E-R/kiki-dive` (`v0.6.0`).

## 1. GitHub Repository About

**Description (302 characters):**

```text
Kiki Dive is a native Rust computer use agent for Windows. Watch clicks and keystrokes in a live HUD, take over with Alt+T, then hand the task back. Bring your own model, including DeepSeek via a compatible endpoint. A Skydive alternative with a separate CLI and MCP server. No VM or Electron required.
```

**Website:**

```text
https://x-t-e-r.github.io/kiki-dive/
```

**Topics (19):**

```text
computer-use, computer-use-agent, desktop-agent, desktop-automation, gui-agent, ai-assistant, windows, win32, rust, byok, deepseek, ollama, openai-compatible, mcp, mcp-server, model-context-protocol, skydive-alternative, human-in-the-loop, screen-capture
```

Do not add unverified capability tags (such as `fully-offline`, `macos-hud`, or `linux-desktop`) until those builds are verified end to end.

## 2. Public Fact Card (Single Source of Truth)

```text
Kiki Dive | Desktop 0.6.0 | Windows x64 | visible input HUD | Alt+T takeover and handback | BYOK chat | separate CLI/MCP | macOS arm64 preview
```

Keep version numbers, platform scope, and control defaults consistent across GitHub About, `README.md`, `README.zh-CN.md`, `site/`, `llms.txt`, and Release notes. Refer to the external product as `OpenAI Skydive` and the in-app route label as `SkyDive`.

## 3. Search Intent & Keyword Matrix

| Intent | Chinese queries | English queries | Primary landing surface |
| --- | --- | --- | --- |
| Category / platform | Windows 桌面 AI 助手；AI 操作本机电脑 | Windows desktop AI assistant; Windows computer use agent | `README.md` H1, `site/index.html`, `site/zh/index.html` |
| Handoff / takeover | AI 抢鼠标怎么办；AI 操作中途接手再继续 | take over AI mouse; pause and resume desktop agent | `README.md#takeover-and-stop`, `README.zh-CN.md#接管与急停` |
| Overlay transparency | 看 AI 点哪里；AI 键鼠轨迹提示；截图排除浮层 | visible AI cursor; keystroke HUD; exclude overlay from capture | `README.md`, `site/index.html`, `site/zh/index.html` |
| High-DPI Windows | Windows 混合 DPI 点偏；4K 200% 多屏自动化 | Windows mixed DPI automation; 4K click offset | `docs/architecture/desktop-app.md`, Release notes |
| Model & Skydive comparison | Skydive 开源替代 Windows；DeepSeek 操作电脑 | Skydive alternative for Windows; BYOK desktop agent DeepSeek | `README.md#models-and-data`, `site/openai-skydive-alternative/` |
| Driver comparison | Cua Driver 和 UI-TARS 区别；DeskDive 图形界面 | Cua vs UI-TARS desktop; DeskDive GUI alternative | `README.md#when-not-to-choose-kiki-dive` |
| Native shell | Rust 原生桌面助手；不用 Electron 的桌面 AI | native Rust desktop agent; computer use without Electron | `docs/architecture/desktop-app.md`, `README.md#build-and-contribute` |
| Developer CLI & MCP | Windows MCP 控制桌面；本地 stdio 截图 | Windows desktop MCP server; MCP screenshot tool | `README.md#cli-mcp`, `docs/cli-and-tui.md`, `skills/kiki-dive/SKILL.md` |
| Installation | Kiki Dive 下载；Windows x64 解压缺 DLL | Kiki Dive download; Windows x64 ZIP missing DLL | GitHub Releases, `README.md#first-task` |
| Local speech | 本地语音识别和朗读；离线语音和云端看屏 | local ASR TTS desktop assistant; offline speech vs cloud vision | `README.md#models-and-data`, `docs/configuration.md` |

## 4. GitHub Release Notes Template (`v0.6.0`)

```markdown
## Kiki Dive v0.6.0

**Watch it work. Take over for a step. Hand it back.**

Kiki Dive is a native Rust desktop AI assistant for Windows (`kiki-dive.exe`) built on Native Shell (no Electron or WebView2), plus a separate `kikidive` CLI and stdio MCP server.

### Assets

- **`kiki-dive-0.6.0-windows-x64.zip`** — Primary Windows x64 desktop bundle (`kiki-dive.exe`, companion speech DLLs, and `bin/voice-transcribe.exe`). Extract the entire archive before running.
- **`kiki-dive-0.6.0-macos-arm64.tar.gz`** — macOS Apple Silicon preview bundle (ad-hoc signed; launch and rendering checked, no Windows-style on-screen input HUD, interactive GUI input not yet validated).
- **`kikidive-<target>.*`** — Standalone CLI and stdio MCP server (`kikidive doctor --json`, `kikidive mcp`).
- **`SHA256SUMS`** — SHA-256 verification checksums for every archive.

### Quick Verification (Windows x64)

1. Verify `kiki-dive-0.6.0-windows-x64.zip` against `SHA256SUMS`, extract the full folder, and launch `kiki-dive.exe`.
2. Without an API key, open **外观与提示 → 试看操作提示 → 试看** to confirm the native input HUD renders.
3. Configure a vision- and tool-capable model under **通用对话**, open a blank non-elevated Notepad window, and test `Alt+T` takeover and handback (`AI 1` → manual `ME` → `AI 2`).

### Known Boundaries

- Desktop UI labels are currently in Chinese.
- Direct execution is enabled by default; double-tap `Esc` or press `Ctrl+Alt+Shift+Backspace` for emergency stop.
- Local ASR/TTS models are downloaded separately; cloud chat providers receive task screenshots and text.
- Core code is dual-licensed `MIT OR Apache-2.0`; embedded `crates/zenpi-embedded` carries its own `MITNC-1.0` license (`crates/zenpi-embedded/LICENSE`).
```

## 5. Launch-Day Manual Switch Checklist

1. **Create a clean orphan public snapshot before pushing or tagging (D0 — MANDATORY FIRST STEP):** Never push the internal development branch history directly to the public repository (ancestor commits before sanitization contained internal evidence artifacts and private test endpoints). From the verified clean worktree, create a fresh orphan snapshot branch (`git checkout --orphan main-public && git commit -m "Initial public release of Kiki Dive 0.6.0"`), verify `git rev-list --count HEAD` is `1` and zero private strings exist in reachable git objects, and push + tag `v0.6.0` strictly from that clean root.
2. **Final ZIP & standalone CLI end-to-end check (D-1):**
   - Extract the exact distributed `kiki-dive-0.6.0-windows-x64.zip` into a clean directory with an empty config home; verify overlay preview without a key, Notepad `hello world` input, `Alt+T` takeover past the wait window, manual edit, `Alt+T` handback, emergency stop (`Esc` ×2), and clean tray exit.
   - Verify the standalone `--no-default-features` `kikidive` CLI archive installs cleanly via `scripts/install.ps1` / `scripts/install.sh` into a directory with system-only `PATH` and runs `kikidive --help` and `kikidive mcp --print-config` with exit code `0`.
3. **Flip pre-release CTAs & replace demo media (only after verified ZIP is published):**
   - Record the real-speed Windows handoff clip and 10-second excerpt (`assets/kiki-dive-handoff.gif`) and replace the temporary typographic `site/assets/kiki-dive-social-preview.png` (1200×630) with the verified real capture card.
   - Update `README.md`, `README.zh-CN.md`, `docs/i18n/README.*.md`, `CHANGELOG.md` (set release date), `llms.txt`, `site/llms.txt`, `site/llms-full.txt`, and `site/*.html` to flip source-build pre-release CTAs to direct `v0.6.0` download links and add `"downloadUrl"` back to `SoftwareApplication` JSON-LD.
4. **Publish tag & GitHub settings (D0):** Push `v0.6.0` tag from the orphan snapshot root, confirm `.github/workflows/release.yml` attaches `kiki-dive-0.6.0-windows-x64.zip`, `kiki-dive-0.6.0-macos-arm64.tar.gz`, `kikidive-*`, and `SHA256SUMS`, enable GitHub Pages from `site/`, and paste the Description, Website, and 19 Topics from §1 into GitHub Repository About.
5. **Search engine & AI index checks:** Verify `https://x-t-e-r.github.io/kiki-dive/`, `/zh/`, `/ru/`, `/llms.txt`, `/sitemap.xml`, and `/robots.txt` return HTTP 200 with matching canonical URLs and symmetric 3-language `hreflang` (note: project-subpath `robots.txt` does not override host-root `x-t-e-r.github.io/robots.txt`), then submit the sitemap in Google Search Console and Bing Webmaster Tools.
