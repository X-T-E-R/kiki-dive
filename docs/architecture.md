# Architecture and Extension Guide

Kiki Dive `0.6.0` has two entry points over one core runtime:

- **Desktop app (`apps/kiki-dive`)**: a Native Shell native UI (real AppKit and Win32 windows, no WebView) on `crates/kiki-desktop-core`, which owns settings, assistant state, voice, sessions and plugins. It is packaged for Windows x64 and as a macOS Apple Silicon preview bundle.
- **CLI, daemon and MCP (`apps/rust-cua`)**: the standalone `kikidive` binary with 12 subcommands, the single local resident service, and the stdio MCP server.
- **Core runtime (root `deskdive` crate, `src/`)**: desktop backends, overlay HUD, control/safety gate, inference catalog, daemon/IPC, recording and telemetry shared by both entry points.
- **Minimal bridge (`crates/cua-kiki-bridge`)**: a model-free four-tool desktop bridge (`cua_targets`, `cua_observe`, `cua_act`, `cua_windows`) built against `deskdive` with `default-features = false`; it carries no model, recording, audio, TTS, phone or browser code.

## System overview

```mermaid
flowchart TB
  subgraph L1["1. Entry points"]
    APP["apps/kiki-dive\n(Native Shell desktop app)"]
    KDC["crates/kiki-desktop-core\n(settings, assistant, voice, sessions, plugins)"]
    CLI["kikidive CLI (apps/rust-cua)\n12 subcommands"]
    MCP["kikidive mcp / daemon\n(apps/rust-cua)"]
    BRIDGE["cua-kiki-bridge\n(4-tool bridge, no-default-features)"]
  end

  subgraph L2["2. Core runtime (root deskdive crate)"]
    IPC["Local IPC\n(0700 Unix socket / SID-locked Named Pipe)"]
    CLAIM["Single-writer DesktopClaim\n(runtime.lock)"]
    OWNER["Owner / Authority / Gate / Motion\n(Takeover pause, Confirm, Calm guard)"]
    CAT["Inference catalog & RoutePlan\n(deskdive.toml, 0600 credentials)"]
    DESK["Desktop backends\nX11 / Wayland (feature) / macOS / Windows"]
  end

  APP --> KDC --> IPC
  CLI --> IPC
  MCP --> IPC
  BRIDGE -->|"IPC or in-process"| CLAIM
  IPC --> CLAIM --> OWNER
  OWNER --> CAT
  OWNER --> DESK
```

## Module structure

The two entry points share the same core contracts instead of duplicating safety or platform logic:

1. **Entry points (`apps/kiki-dive/`, `apps/rust-cua/`, `crates/cua-kiki-bridge/`)**
   - `apps/kiki-dive` is the Native Shell UI. It implements the window host for `crates/kiki-desktop-core`, which owns all desktop-app state without knowing a UI toolkit; see [desktop-app.md](architecture/desktop-app.md).
   - `apps/rust-cua` builds the `kikidive` CLI. Its 12 subcommands (`run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`) are defined in `apps/rust-cua/src/cli_entry.rs` and `cua_cli.rs`; every client command attaches to the single resident service instead of creating a second writable desktop owner.
   - `crates/cua-kiki-bridge` is the thin keyless bridge exposing four desktop tools to external agent hosts. It reuses `deskdive::control`, `deskdive::desktop`, `deskdive::daemon::CoreLocalIpcClient` and `cua_contract` primitives either over IPC or with an in-process model-free owner.
   - The root `deskdive` binary (`src/cli/`, `src/tui/`, `src/connect/`) still exists for the upstream terminal console (TUI), provider/credential management, host registration and local ACP uplinks when built separately from source. It is not part of the `kikidive` CLI.
2. **Resident daemon and local IPC (`src/daemon/`, `src/host/`)**
   A single background process owns active desktop sessions under an exclusive lock (`DesktopClaim`). Local IPC runs over a `0700` Unix domain socket (falling back cleanly to `$XDG_RUNTIME_DIR` or `/tmp/deskdive-<uid>-<hash>` when `$HOME` exceeds `SUN_LEN`) or a current-SID-restricted Windows Named Pipe. Local ACP agent jobs (`src/daemon/acp.rs`, `src/daemon/uplink.rs`) run through this same layer so their permission requests follow the execution mode: allowed at once by default, shown on the native desktop card under `step_confirm`.
3. **Single-writer control and safety gate (`src/control/`)**
   `Owner`, `Authority`, `Gate`, and `Motion` apply the execution mode (`standard` runs everything directly; `step_confirm`, `dry_run` and `guide` are opt-in), the optional takeover pause (`auto_yield`), instant stop, and the `Calm` pre-click guard. Under `step_confirm`, external MCP calls and synthetic inputs cannot approve a card.
4. **Five-role inference router (`src/models/`, `src/config/`)**
   `Catalog` resolves provider definitions and role bindings from `deskdive.toml` (`version = 1`) into a unified `RoutePlan` across bounded HTTP and realtime WebSocket exchanges (`src/models/exchange/`). Generic endpoints never silently substitute stale default model IDs.
5. **Unified desktop backends (`src/desktop/`)**
   `driver.rs` defines the shared capture, input, monitor, and window contract implemented by `x11/`, `wayland.rs` + `kwin.rs`, `macos/`, and `win32/`. Each backend reports supported capabilities explicitly; when a native Wayland compositor cannot verify physical input origin, confirmation cards return `Unavailable`. The Wayland backend is compiled only with the Cargo `wayland` feature, which the prebuilt `kikidive` CLI does not enable; see [wayland.md](wayland.md) for the source build.
6. **Private state and telemetry (`src/config/memory.rs`, `src/telemetry/`)**
   Secrets stay in the environment or the owner-only credentials file (`~/.kikidive/env`, `0600`), memory rejects secret-like lines and scopes symlink checks to Kiki Dive's own config/memory boundaries, and token/latency ledgers back `kikidive history` and `kikidive skydive usage --local-ledger`.
7. **Overlay HUD, recording and tray (`src/overlay/`, `src/recording/`, `src/tray/`)**
   The layered HUD, capture-excluded hints, tray recovery and local recording live in the core crate so the desktop app, daemon and CLI clients observe the same state.

## Where to extend Kiki Dive

| Task | Primary files |
| --- | --- |
| Add or fix a model provider protocol | `src/models/catalog.rs`, `src/models/brain/`, `src/models/exchange/` |
| Add a local decision or verify backend | `src/models/decider/`, `src/models/verify/`, `engine/vlx/` |
| Add a motor or grounding adapter | `src/models/motor/`, `engine/dexter/`, `engine/grounder/` |
| Fix Linux X11 capture, input, or overlay | `src/desktop/x11/`, `src/overlay/x11.rs` |
| Fix Linux Wayland compositors (KWin, Sway, Hyprland, GNOME) | `src/desktop/wayland.rs`, `src/desktop/kwin.rs`, `src/overlay/wayland/` (requires a source build with `--features wayland`) |
| Fix macOS capture, input, tray, or safe-area HUD | `src/desktop/macos/`, `src/overlay/macos/`, `src/tray/macos.rs` |
| Fix Windows capture, input, DPI, HUD, or tray | `src/desktop/win32/`, `src/overlay/win32.rs`, `src/tray/win32.rs` |
| Adjust safety gate, takeover, or pacing rules | `src/control/owner.rs`, `src/control/gate.rs`, `src/control/motion.rs` |
| Add a `kikidive` subcommand | `apps/rust-cua/src/cli_entry.rs`, `apps/rust-cua/src/cua_cli.rs` |
| Adjust the four-tool bridge | `crates/cua-kiki-bridge/src/backend.rs`, `protocol.rs`, `main.rs` |
| Change the desktop app's windows, settings pages or tray | `apps/kiki-dive/src/` |
| Change what the desktop app does (state, polling, saving, sessions) | `crates/kiki-desktop-core/src/` |
| Add or adjust a coding agent host in upstream `connect` | `src/connect/mod.rs` |
| Update core UI copy | `src/i18n/catalog.rs` |

## Current status and boundaries

- **Desktop packages**: Windows x64 is the primary target. The macOS Apple Silicon `apps/kiki-dive` bundle is a preview verified for launch, rendering and exit only; it has no Windows-style on-screen input HUD and interactive GUI input is not yet validated. No Linux desktop package is advertised.
- **CLI**: `kikidive` exposes 12 subcommands and is built as a standalone single binary with `cargo build --locked --no-default-features --release -p rust-cua --bin kikidive`. The release workflow builds CLI archives for Windows x64, macOS arm64 and Linux x86_64 without the Wayland feature.
- **Workspace validation**: 4K and mixed-DPI behavior was validated on earlier builds and in source; models can still mis-pick coordinates, and elevated target windows report `uipi_elevated_window`. Native Wayland confirmation cards return `Unavailable` without hardware input provenance.
- **Built-in four-tool bridge**: `crates/cua-kiki-bridge` stays model-free and is checked with `cargo check --locked -p cua-kiki-bridge --no-default-features`; shared core changes must keep that build clean.

Issues and PRs with `kikidive doctor --json` output are welcome.
