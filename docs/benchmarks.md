# Benchmarks and Verified Platform Boundaries

This page separates two different bodies of data:

1. **Kiki Dive `0.6.0` current on-site records** — a small set of measurements recorded on one Windows machine for the `0.6.0` desktop package.
2. **Upstream DeskDive `v0.4.x` historical reference** — measurements from the upstream project [lymvista/DeskDive](https://github.com/lymvista/DeskDive) on its own test platforms. They are kept for context and are not Kiki Dive `0.6.0` measurements.

## (a) Kiki Dive 0.6.0 current on-site records

All records below come from one Windows x64 machine and the `0.6.0` desktop package, recorded in December 2026:

| Record | Condition | Result | Boundary |
| --- | --- | --- | --- |
| Windows x64 desktop package size | `kiki-dive-0.6.0-windows-x64.zip` | **~43 MB ZIP** | Bundles `kiki-dive.exe`, companion speech libraries and `bin/voice-transcribe.exe`. |
| Control service cold start | Clean configuration, new empty directory, PATH limited to system directories | **1.7 s** to ready; another run **0.72 s** | Two single-machine observations; not a general startup-time distribution or a memory benchmark. |
| Windows Notepad foreground action chain | Click → `Ctrl+End` → type → `Ctrl+A`, no confirmation prompt | **~1 s** | One recorded scenario on the same machine; not a general success rate for arbitrary cloud-model tasks. |

Scope and limits:

- These are single-machine, single-package observations on Windows x64. They do not establish a cross-model success rate, a timing distribution, or behavior on other hardware.
- 4K and mixed-DPI behavior was validated on earlier builds and in source; models can still mis-pick coordinates, and elevated target windows report `uipi_elevated_window`.
- End-to-end live microphone and speaker-interruption checks on the `0.6.0` package are still in progress; local speech is not marketed as a fully offline assistant.
- macOS Apple Silicon `apps/kiki-dive` is a preview (launch, rendering and exit verified only) and no Linux desktop build is advertised. The `kikidive` CLI is distributed separately from the desktop ZIP.

## (b) Upstream DeskDive v0.4.x historical reference

The tables and figures below are historical measurements from upstream [DeskDive](https://github.com/lymvista/DeskDive) `v0.4.x` and the platforms it was measured on: Linux X11 (`i9-14900KF + RTX 4090`, Ubuntu Kylin 22.04), virtual and nested Linux Wayland compositors, bare-metal Apple M4 (`macOS 27.3`), and Windows 10/11 (`1920x1080`, `96` and `144` DPI). They were **not** re-measured on Kiki Dive `0.6.0` and do not describe the Kiki Dive `0.6.0` desktop ZIP or the `kikidive` binary.

### Upstream release binary sizes (`v0.4.1`, fat-LTO stripped)

| Platform | Target / Features | Size |
| --- | --- | --- |
| **Linux x86_64** | `x86_64-unknown-linux-gnu` (`--features wayland` + TUI + Daemon + 7 locales) | **14,500,800 B (`13.83 MiB`)** |
| **Linux x86_64 (default)** | `x86_64-unknown-linux-gnu` (default features) | **13,862,152 B (`13.22 MiB`)** |
| **macOS Apple Silicon** | `aarch64-apple-darwin` (Apple M4 native build) | **10,728,848 B (`10.23 MiB`)** |
| **Windows x64** | `x86_64-pc-windows-gnu` (cross-compiled release verification) | **11,997,696 B (`11.44 MiB`)** |

### Upstream Linux X11 (`i9-14900KF + RTX 4090`, Ubuntu Kylin 22.04)

| Measurement | Condition | Result |
| --- | --- | --- |
| `1920x1080` screen capture (`MIT-SHM`) | Live X11 desktop (`n = 20`) | **5.74 ms p50** / `8.71 ms p95` |
| OS window-focus check (`FocusChanged`) | Active X11 display (`n = 19`) | **2.3 us p50** (`0.0023 ms`) |
| Isolated `os_gui_20` loop | `1280x720` Xvfb (`n = 20`) | **49.32 ms p50** / `78.09 ms p95` |
| Real Chrome + Excalidraw `Stop` ack | `1440x900`, `284` frames | **10.74 ms** (`Cancel` ack: **15.89 ms**) |
| `SteelmanLabs/Dexter-1-0.8B` (`engine/dexter`) | RTX 4090 (`3,082 MiB` VRAM) | Cold **40.97 ms** -> paired-cache **24.83 ms** (`-39.4%`) |
| `omlab/VLX-Decide-1.0-2B` (`engine/vlx`) | RTX 4090 (`5,700 MiB` VRAM) | **403.71 ms p50** (`12/12` verdict checks) |
| `deepseek-chat` (fast / low reasoning) | API session (`n = 5`) | **1,358.83 ms p50** / **1,489.22 ms p50** TTFT |
| `models/gemini-4-live` | Live bidirectional WebSocket | Text setup `1,622.71 ms`, first audio `2,426.12 ms` |
| TUI PTY matrix | 6 locales x 4 views x 3 sizes (`120x32`, `80x24`, `60x24`) | **72/72** distinct renders |
| Qwen DashScope typed turn fix | Real Chrome target via local protocol peer | **1.146 s** (`SAVE: 0 -> 1`) |

### Upstream Linux native Wayland (source build with `--features wayland`)

| Compositor | Capture / UI verified | Median capture | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `ScreenShot2` + `wlr-layer-shell` Pill/Popover + 6 locales + `StatusNotifierWatcher` tray (`deskdive register`) | **21.24 ms** (`n = 6`, virtual KWin) | Trusted `Confirm`/ACP cards refuse (`Unavailable`) without hardware input provenance |
| **Sway** | `wlr-layer-shell` HUD + live resize & HiDPI scale `1.0 -> 1.5 -> 1.0` | Verified | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast capture + structured `doctor`/`self-check` JSON | **266.5 ms** (`n = 6`, nested) | No `wlr-layer-shell` overlay support on GNOME |
| **Hyprland** | Headless nested test attempted under llvmpipe | Not verified in container | Container hit KMS dumb-buffer/GLES errors; real-GPU reports welcome |

### Upstream macOS Apple Silicon (bare-metal Apple M4, macOS 27.3, 4K `3840x2160` 2x Retina)

- **Test suites**: `250/250` core/native tests (`--lib`, `native_macos_suite`, `authority_suite`, `host_suite`, `tui_suite`, `sensory_fluidity_suite`, 6 ignored) + `113/113` post-fix cross-platform suite (`daemon_suite`, `host_suite`, `memory_suite`, `native_macos_suite`, `qwen_suite`, `realtime_suite`, `verify_suite`).
- **Capture & chrome**: `ScreenCaptureKit` with verified HUD exclusion on black/white backgrounds, monochrome `NSStatusBar` template icon (left-click Quick Controls, right-click `NSMenu`), AppKit `visibleFrame` safe-area layout.
- **Hardware-event relinquishment** (`n = 10` trials each, `CLOCK_MONOTONIC_RAW`):
  - `drag`: **10.63 ms p50** (max `13.09 ms`)
  - `modifier`: **6.04 ms p50** (max `6.28 ms`)
  - `wait`: **6.51 ms p50** (max `6.81 ms`)
  - `confirm`: **5.69 ms p50** (max `8.03 ms`)
  - `motor`: **5.57 ms p50** (max `8.19 ms`)
- **Calm pre-click guard**: `2 px` pointer drift still clicks; `3 px` drift cancels cleanly (`Err(Cancelled)`).
- **Takeover latency during active 4K recording (upstream `v0.4.1`, Apple M4)**: `grant_motion` **3.33 ms p50** (max `10.76 ms`), `drag` **28.19 ms p50** (max `30.57 ms`).

### Upstream Windows 10/11 (`1920x1080`, `96` and `144` DPI)

- **Test suites**: `54/54` passed (`native_win32_suite` 9, `lib win32` 16, `authority_suite` 10, `host_suite` 8, `tui_suite` 11).
- **Desktop & IPC**: Layered HUD (`Pill`, `Popover`, `Confirm`, `ACP`) verified on black and white backgrounds at `100%` and `150%` DPI without taskbar overlap; `TaskbarCreated` tray recovery after Explorer restart; UTF-8/CJK typing verified via clipboard; `dry_run` verified zero side effects; current-SID Named Pipe IPC (`DACL` locked).
- **TUI daemon start**: Starting the daemon from the upstream `deskdive ui` reaches `Ready` at **~872 ms** and exits cleanly (`q` closes UI window within `68 ms`, leaving zero blank console windows).
- **Known limitation**: Simultaneous mixed-DPI multi-monitor verification is still pending.

### Upstream decider model comparison (RTX 4090, 46-case fixture suite)

Suite covers addressability (16 text), risk escalation (12 text), frame verification (10 vision), and 4-way candidate reranking (8 vision).

| Model | License | Peak VRAM | 46-case correct | Text p50 | Vision p50 |
| --- | --- | --- | --- | --- | --- |
| `LiquidAI/d1-2B` | Conditional (`lfm1.0`) | `5,934 MiB` | **41/46** | `9.5 ms` | `111.3 ms` |
| `StrandsAgents/strands-decider-E2B` | `Apache-2.0` | `9,950 MiB` | **40/46** | `48.7 ms` | `135.0 ms` |
| `omlab/VLX-Decide-1.0-2B` | Conditional (`OmAI v1.0`) | `5,150 MiB` | **38/46** | `36.6 ms` | `171.7 ms` |
| OpenCode SystemOne hosted text routes | Hosted | Off GPU | **28/28 text** | `368–386 ms` warm | **Rejected image payloads** (text-only) |

### Uncovered environments and reporting

Four operating systems and multiple compositors exceed what a small set of test machines covers. Known gaps across the upstream reference set and the current Kiki Dive `0.6.0` boundaries include:

- Wayland compositors that do not expose physical input origin (`Confirm` and ACP cards return `Unavailable`).
- GNOME lacking `wlr-layer-shell`, and Hyprland testing on physical GPUs.
- Windows simultaneous mixed-DPI multi-monitor setups and multi-channel laptop microphones.
- Hosted SystemOne endpoints rejecting image payloads in tested wire formats.
- Physical USB HID latency measurements on macOS and Windows (automated suites used injected OS events where noted).
- End-to-end live microphone and speaker-interruption checks on the Kiki Dive `0.6.0` package.

Issues and PRs with `kikidive doctor --json` output are welcome to help cover these cases.
