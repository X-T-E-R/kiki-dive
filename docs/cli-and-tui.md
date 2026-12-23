# CLI, MCP, and Terminal TUI Notes

Kiki Dive `0.6.0` exposes desktop features through its native desktop app (`apps/kiki-dive`) with graphical settings pages, and ships a separate single-binary CLI `kikidive` built from `apps/rust-cua`. The `kikidive` binary carries its own package version (`0.1.0`), separate from the desktop app's `0.6.0`.

The `kikidive` CLI provides **12 subcommands** (listed below). The terminal console (TUI), host registration and legacy profile management from upstream DeskDive belong to the separate root `deskdive` binary, not to `kikidive`; see [Upstream DeskDive terminal TUI](#5-upstream-deskdive-terminal-tui).

## 1. Build the CLI

Build the standalone CLI from the repository root with Rust `>= 1.97` (on Windows, install Visual Studio C++ Build Tools, CMake and libclang first):

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
```

`--no-default-features` leaves out the optional `voice-hub` speech feature, producing a standalone single-file CLI that does not need companion speech libraries next to it. The binary path is `.\target\release\kikidive.exe` on Windows and `./target/release/kikidive` on macOS and Linux.

```sh
./target/release/kikidive --help
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

## 2. Global flags

Every subcommand accepts these global flags:

| Flag | Meaning |
| --- | --- |
| `--json` | Emit one machine-readable JSON result. |
| `--config <TOML>` | Load model routes and providers from a TOML file instead of the default `deskdive.toml`. |
| `--locale <TAG>` | Interface language: `en`, `zh-cn`, `ja`, `ko`, `es`, `pt-br`, `ru`. |
| `--hud-anchor <ANCHOR>` | HUD pill placement: `top-left`, `top-right`, `middle-left`, `middle-right`, `bottom-left`, `bottom-right`. |
| `--hud-style <STYLE>` | HUD style: `pill`, `companion`, or `tray-only`. |
| `--hud-scale <FACTOR>` | Override automatic HUD scaling (`0.5` to `3.0`). |
| `--hud-top-offset <PX>` | Distance in pixels from the top of the display to the HUD pill. |
| `--skin <ID>` | Skinning preset for the HUD pill. |

Flags apply per invocation. Persistent UI and pacing preferences are changed in the desktop app's settings pages or by editing `~/.kikidive/deskdive.toml`; see [configuration.md](configuration.md).

## 3. The 12 real subcommands

| Subcommand | Syntax | Purpose |
| --- | --- | --- |
| `run` | `kikidive run [--prompt TEXT] [--headless] [--reasoning-effort VALUE] [--provider ID] [--model NAME] [--temperature FLOAT] [--max-tokens TOKENS]` | Run a task through the resident service. |
| `daemon` | `kikidive daemon run [--headless] \| start \| stop \| status \| logs` | Host or control the single local service. |
| `mcp` | `kikidive mcp [--print-config]` | Serve the six desktop tools over stdio JSON-RPC, or print a local stdio server configuration and exit. |
| `history` | `kikidive history list [--days N] \| replay \| export \| delete` | List, replay, export or delete recorded sessions. |
| `doctor` | `kikidive doctor [--auth] [--all-routes]` | Check desktop, audio, workers and model settings. |
| `bench` | `kikidive bench --output <DIR> [--gui]` | Measure capture and the selected models and write reports to `DIR`. |
| `skydive` | `kikidive skydive status \| usage \| tbo \| feedback \| connect \| replay` | Inspect or open a Skydive CPR session through the local service. |
| `console` | `kikidive console [--port 38080]` | Open the opt-in local web console on loopback. |
| `targets` | `kikidive targets list \| select <TARGET_ID> \| takeover <on\|off\|status>` | List, select, or toggle Human Takeover across local displays and remote CUA targets. |
| `observe` | `kikidive observe [--target ID] [--zoom X,Y,W,H] [--overlay none\|grid\|som] [--max-width PX] [--out PNG_PATH] [--a11y]` | Capture a PNG screenshot. |
| `act` | `kikidive act [--target ID] [--actions JSON\|@FILE] [--click X,Y] [--type TEXT] [--key COMBO] [--scroll DX,DY] [--observe-after] ...` | Execute 1..16 deterministic mouse, keyboard, wait, or clipboard actions. |
| `windows` | `kikidive windows list \| focus \| restore` | List, focus, restore, or pin visible local desktop windows. |

### `run`

Runs a task through the single local service (attaching to it, or starting it if needed). `--prompt TEXT` starts with this command; `--headless` does not open HUD surfaces. Per-run overrides `--provider ID`, `--model NAME`, `--reasoning-effort VALUE` (`off`, `none`, `xlow`, `low`, `medium`, `high`, `xhigh`, `2xhigh`, `3xhigh`, `max`), `--temperature FLOAT` (`0.0..=2.0`) and `--max-tokens TOKENS` do not modify `deskdive.toml`.

### `daemon`

`run` hosts the service in the foreground (`--headless` hides the on-screen HUD); `start` launches it in the background; `stop` asks the running service to shut down; `status` shows whether the service is running; `logs` prints recent service log lines.

### `mcp`

Without flags, serves desktop tools over stdio JSON-RPC through the resident service. `--print-config` prints a JSON snippet whose `mcp.servers.rust-cua.command` is `[<absolute binary path>, "mcp"]` and exits; put the absolute binary path into your MCP client's `command` field and `["mcp"]` into `args`.

### `history`

- `list [--days N]` — list recorded sessions (default last `1` day).
- `replay [--session-id UUID] [--timestamp-ms MS] [--frame-id N]` — replay a recorded session read-only; defaults to the most recent spatial trace.
- `export [--days N] [--output FILE]` — export recorded history as JSON (default last `7` days; writes to stdout unless `--output` is given).
- `delete --session-id UUID [--timestamp-ms MS] --yes` — delete recorded history for one session, or one exact timestamp with `--timestamp-ms`; `--yes` confirms deletion.

### `doctor`

Checks the desktop, audio tools, workers and model settings. `--auth` requests an authenticated realtime handshake instead of the public probe; `--all-routes` also checks inactive providers, audio tools and local GPU workers.

### `bench`

Measures capture and the selected models and writes benchmark reports to `--output <DIR>`. `--gui` includes OS-GUI-20, which moves the pointer and draws on the desktop.

### `skydive`

- `status` — show Skydive client and local service status.
- `usage [--endpoint URL] [--local-ledger] [--days N]` — query the CPR account usage snapshot, or read the local model usage ledger (`--local-ledger`, default last `1` day).
- `tbo [--endpoint URL]` — resolve the primary TBO selection.
- `feedback --cause thumbs_up|thumbs_down --description TEXT [--endpoint URL] [--session-id ID] [--share-email]` — submit feedback through the CPR feedback endpoint.
- `connect [--endpoint URL] [--media-mode direct|cpr_relay] [--model ID] [--prompt TEXT] [--headless] [--state-db SQLITE] [--primary-dot] [--record-trace JSONL] [--timeout-secs SECS] [--width PX] [--height PX] [--fps N] [--bitrate BPS] [--gop N]` — open a CPR Skydive session through the local service (`--fps` accepts `1..=30`).
- `replay <TRACE_JSONL> [--dry-run] [--headless] [--no-sleep] [--frame-width PX] [--frame-height PX]` — replay a recorded redacted Skydive trace offline with zero network or API calls.

`usage`, `tbo` and `feedback` send requests to the URL passed as `--endpoint`. Their built-in default is the placeholder `https://relay.example.invalid`, which is not a live service; pass your CPR gateway base URL explicitly.

### `console`

Starts the opt-in local web console on loopback (`--port`, default `38080`). Only this explicit subcommand opens the console listener, and it binds loopback only.

### `targets`

- `list` — list local displays, pinned windows and discovered `kiki.cua.provider.v1` remote targets.
- `select <TARGET_ID>` — persist the active target ID into `<KIKIDIVE_HOME>/run/cli-target.json` (for example `local:primary`, `local:monitor-0`, `local:window:0x...`, `uu:...`, `pve:...`, `v42:...`).
- `takeover <on|off|status> [--target ID] [--reason TEXT]` — inspect or toggle Human Takeover protection for the selected or specified target.

### `observe`

Captures a PNG screenshot. `--target ID` overrides the persisted target. `--zoom x,y,w,h` crops using normalized `0..1000` coordinates; `--overlay none|grid|som` renders a visual overlay onto the saved PNG; `--max-width PX` caps output width after the crop (default `1280`, `0` disables downscaling); `--a11y` includes bounded accessibility controls for the active window; `--out PNG_PATH` chooses the output file (default `<KIKIDIVE_HOME>/run/captures/observe-<ts>.png`).

### `act`

Executes `1..16` deterministic actions. Provide an ordered JSON array with `--actions <JSON>` or `--actions @<file>`, or use shorthands: `--click X,Y` (`--button left|right|middle`, `--count 1..=3`), `--type TEXT` (`--submit` presses Enter afterwards), `--key COMBO` (for example `Ctrl+A`), and `--scroll DX,DY --at X,Y` (positive `dy` scrolls down; `--at` defaults to `500,500`). Coordinates are normalized `0..1000`; `--zoom-relative` interprets them relative to the last zoomed observe region on this target. `--observe-after` captures a settled post-action PNG (`--settle-ms`, default `180`; `--out PNG_PATH`). `--override-takeover` overrides a persisted local Human Takeover lock only when explicitly instructed by the user.

### `windows`

- `list [--query SUBSTR]` — list visible top-level local desktop windows with HWND, bounds, DPI, PID and UIPI elevation.
- `focus [--hwnd ID] [--query SUBSTR] [--pin-target]` — bring a local window to the foreground.
- `restore [--hwnd ID] [--query SUBSTR] [--pin-target]` — restore a minimized local window.

For `focus` and `restore`, pass `--hwnd` (hex like `0x00000000000304A2` or decimal) or an unambiguous `--query` substring; `--pin-target` pins `local:window:<hwnd>` as the active target in `cli-target.json`.

## 4. MCP desktop tools (`kikidive mcp`)

`kikidive mcp` serves six local desktop tools over stdio JSON-RPC through the resident service:

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-free JPEG. Optional `roi` crops virtual desktop pixels before `max_size` scaling. Keep using full source bounds for normalized `desktop_act` points. Supports `monitor_id`, `max_size`, `roi`, and `since_observation_id`. |
| `desktop_act` | Submit one action or update with the observed envelope. `Guide` blocks desktop input. `DryRun` returns a plan. `StepConfirm` waits for the local user to approve the action. Other modes run it without asking. |
| `overlay_annotate` | Append shapes on the captured desktop, including in `Guide`. An empty list clears the canvas. Unavailable during review. |
| `session_status` | Read the current session state and revision counters. |
| `session_resume` | Read-only check of whether local control has resumed; cannot clear a human pause, emergency stop, or pending review. |
| `session_stop` | Stop automation, release held input and flush audio. |

Optional host integrations outside these six tools — remote desktops/VMs over `kiki.cua.provider.v1`, Android via `adb`, Ego browser automation, and external MCP clients — run through separate providers or tools.

## 5. Upstream DeskDive terminal TUI

The terminal console (TUI), first-run wizard, provider/credential management, coding-agent host registration and local ACP uplinks come from the root `deskdive` crate (`src/cli/`, `src/tui/`, `src/connect/`). They are available only from a separately built compatible `deskdive` binary, not from `kikidive`:

```sh
cargo build --locked --release --bin deskdive
./target/release/deskdive ui                     # terminal console (TUI)
./target/release/deskdive connect claude-code    # register in a host config
```

The desktop app (`apps/kiki-dive`) does not need this binary: its settings pages cover model providers, credentials and UI preferences. On Linux, building the root `deskdive` binary with `--features wayland` also enables the Wayland backend and the `deskdive register` subcommand; see [wayland.md](wayland.md).
