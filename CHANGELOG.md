# Changelog

All notable changes to Kiki Dive are documented in this file.

## [0.6.0] - Unreleased (Pre-release source snapshot)

Pre-release open-source snapshot of **Kiki Dive** (`X-T-E-R/kiki-dive`), built on top of the upstream [DeskDive](https://github.com/lymvista/DeskDive) desktop-control runtime. Public binary archives will be attached when `v0.6.0` is tagged.

### Highlights

- **Native Rust Desktop App (`apps/kiki-dive`, `kiki-dive.exe`)**: Rebuilt on Native Shell (`vendor/nsh`, Apache-2.0) with no Electron or WebView2 runtime. Ships as a self-contained Windows x64 ZIP package (~43 MB) alongside companion speech libraries and the resident `voice-transcribe` worker.
- **Explicit Human-AI Handoff (`Alt+T`)**: Direct execution is the default; press `Alt+T` (or click the floating assistant card) to take over keyboard and mouse mid-task, make your edit, and press `Alt+T` again to hand control back on the same task.
- **Separately Configurable Guardrails**:
  - Optional pause on mouse movement (`auto_yield`, off by default; configurable pixel threshold).
  - Step-by-step confirmation mode (`step_confirm`) for actions that require explicit approval.
  - Dedicated emergency stop (`Esc` double-tap or `Ctrl+Alt+Shift+Backspace`) decoupled from normal cancellation and voice "stop".
- **Visible Windows Input HUD with Capture Exclusion**: Click-through pointer trail, click ripple, and keystroke bubble hints rendered in a separate native overlay layer requesting `WDA_EXCLUDEFROMCAPTURE` so the model's observation screenshots stay clean when OS capture exclusion is supported.
- **Dual Model Architecture**:
  - Bring-your-own-model general chat supporting OpenAI, Anthropic, Gemini, Ollama, and OpenAI-compatible endpoints (including DeepSeek via a compatible endpoint).
  - Optional SkyDive real-time WebRTC route kept cleanly separated from chat API credentials.
- **Separate Standalone CLI & Stdio MCP Server (`kikidive`)**: Built from `apps/rust-cua` with `--no-default-features` (`cargo build --locked --no-default-features --release -p rust-cua --bin kikidive`) so the CLI binary runs standalone without external speech DLLs. Exposes 12 subcommands (`run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`) and six stdio desktop MCP tools (`desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`, `session_stop`).
- **macOS Apple Silicon Preview**: Native macOS arm64 `.app` packaging script (`scripts/package-desktop.sh`) verified for launch, rendering, and clean exit (preview only: no Windows on-screen input HUD and interactive GUI input not yet validated).

### Compatibility Notes

- Default configuration home is `~/.kikidive/` (`deskdive.toml`, `env`), with automatic read-only fallback to `~/.config/deskdive/` for existing installations.
- Existing `RUSTCUA_*` / `DESKDIVE_*` environment variables, IPC socket/pipe names, lock directory, and MCP server keys are preserved for backwards compatibility.
