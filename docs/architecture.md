# Architecture and Extension Guide

Kiki Dive uses a two-repository architecture that cleanly separates the reusable open-source Computer Use action layer ([`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)) from the personal assistant product workspace (`X-T-E-R/kiki-dive`).

## System overview

```mermaid
flowchart TB
  subgraph P["Product Repository (X-T-E-R/kiki-dive)"]
    subgraph L1["1. Entry Points"]
      CLI["apps/kiki-dive-cli (kikidive)\nAtomic CLI, Daemon, Operator v2, SkyDive, MCP"]
      APP["apps/kiki-dive (kiki-dive)\nNative Shell Desktop App + Floating Capsule"]
      SHIM["tools/kikidive-shim\nDesktop-bundle CLI launcher"]
      PLUG["integrations/kiki-dive\nKiki 6-tool Plugin"]
    end

    subgraph L2["2. Product Backend & Runtime"]
      CORE["crates/kiki-desktop-core\nUI-agnostic state, settings, sessions, voice catalog"]
      RT["kiki-dive-runtime (src/)\nResident daemon, HUD, tray, audio, recording, RMCP, ACP"]
      BRAIN["crates/cua-brain\nTurnEngine boundary, SkyDive WebRTC, OAuth\n(optional engine-zenpi -> zenpi-embedded)"]
      TGT["crates/cua-targets & cua-browser\nCatalog projection, Ego browser, v1 compat bus"]
      ASR["workers/voice-transcribe\nSeparate transcribe.cpp ASR worker process"]
    end
  end

  subgraph S["Action Layer SDK Repository (X-T-E-R/divekit, MIT OR Apache-2.0)"]
    DEV["divekit-devices / divekit-core / divekit-tools\nMulti-device runtime, single-target kernel, 4-tool schema"]
    DRV["divekit-desktop / divekit-devices-android / divekit-devices-remote\nWin32, macOS, X11, Wayland, ADB/scrcpy v4, UU, PVE/VNC, V42"]
    BASE["divekit-contract / divekit-screen-wire / divekit-frame / divekit-local-ipc / divekit-a11y\nCoords, arbiter, dive.screen.v2, frame pool, local IPC, xa11y"]
  end

  APP --> CORE --> CLI
  CLI --> RT
  CLI --> BRAIN
  CLI --> TGT
  CLI --> DEV
  CORE --> ASR
  RT --> BASE
  RT --> DRV
  DEV --> DRV --> BASE
```

## Module structure

1. **Pure open-source action layer ([`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit))**
   Lives in its own clean-history repository (`MIT OR Apache-2.0` for original code). Provides `divekit-contract`, `divekit-screen-wire`, `divekit-a11y` (with `xa11y-*`), `divekit-frame`, `divekit-local-ipc`, `divekit-desktop`, `divekit-core`, `divekit-tools`, `divekit-devices`, `divekit-devices-remote`, `divekit-devices-android`, `divekit-bridge`, `bindings/` (C ABI / UniFFI), and `integrations/kiki-cua/`.
2. **Product runtime (`kiki-dive-runtime`, root `src/`)**
   Hosts the single-writer resident daemon (`src/daemon/`), E1/product IPC orchestration, click-through HUD (`src/overlay/`), system tray (`src/tray/`), audio/voice hub (`src/audio/`, `src/models/voice/` — Sherpa-ONNX 2.0.4 lexicon/FST + `audio.cpp`, with GPL `piper-phonemize` removed), optional local screen recording (`src/recording/`), RMCP server (`src/mcp.rs`), local ACP uplinks (`src/daemon/acp.rs`), and 5-role model routing (`src/models/`).
3. **Product contracts, brain, and targets (`crates/`)**
   - `crates/kiki-dive-contract`: product delivery, voice hub, transcribe wire, and combined config/event DTOs layered over `divekit-contract`.
   - `crates/cua-brain`: neutral `TurnEngine`, read-only `SessionJournalReader`, PKCE OAuth, and SkyDive WebRTC client. The short-term embedded BYOK engine (`crates/zenpi-embedded`, `LicenseRef-MITNC-1.0`) is gated behind the single `engine-zenpi` feature switch so it can be omitted (`--no-default-features`) or replaced with an MIT Rust engine without rewriting callers.
   - `crates/cua-browser` & `crates/cua-targets`: software capability layer (Ego browser, external MCP) and device/provider catalog projection.
   - `crates/kiki-desktop-core`: UI-toolkit-free desktop backend (settings persistence, assistant lifecycle, voice model catalog/importer, session trace, plugins).
4. **Delivery entrypoints (`apps/`, `tools/`, `workers/`)**
   - `apps/kiki-dive-cli`: builds the sole standalone CLI binary `kikidive` (`targets`, `observe`, `act`, `windows`, `operator`, `skydive`, `daemon`, `mcp`, `doctor`, `history`, `bench`, etc.).
   - `apps/kiki-dive`: single-core native desktop app built on vendored Native Shell (`vendor/nsh`, Apache-2.0); also serves `--cli` mode when invoked by the desktop-bundle launcher `tools/kikidive-shim`. See [desktop-app.md](architecture/desktop-app.md).
   - `workers/voice-transcribe`: independent Cargo workspace (`MIT`) running `transcribe.cpp` ASR in a separate process.

## Where to extend Kiki Dive

| Task | Primary location |
| --- | --- |
| Desktop capture/input, AX, frame pool, local IPC, or device adapters (local/Android/UU/RFB/V42) | Separate `X-T-E-R/divekit` repository (`crates/divekit-*`) |
| Add or fix a model provider protocol or voice backend | `src/models/catalog.rs`, `src/models/brain/`, `src/models/voice/` |
| Swap or extend the BYOK turn engine or SkyDive client | `crates/cua-brain/src/{turn_engine.rs,zenpi_bridge.rs,skydive/}` |
| Add a local decision, motor, or grounding experimental server | `engine/vlx/`, `engine/dexter/`, `engine/grounder/` |
| Adjust overlay HUD, tray, or product safety-gate/owner rules | `src/overlay/`, `src/tray/`, `src/control/` |
| Add or update a `kikidive` CLI subcommand, Operator v2, or MCP entry | `apps/kiki-dive-cli/src/`, `src/daemon/`, `src/mcp.rs` |
| Change the desktop app's windows, capsule, or settings UI | `apps/kiki-dive/src/` |
| Change desktop backend state, settings saving, voice catalog, or sessions | `crates/kiki-desktop-core/src/` |
| Update 7-locale UI copy | `src/i18n/catalog.rs` |

Issues and PRs with `kikidive doctor --no-hud --json` output are welcome.
