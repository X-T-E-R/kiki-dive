# CLI, MCP, Operator, and Local ACP Guide

Kiki Dive ships a single standalone CLI binary (`kikidive`, built from `apps/kiki-dive-cli`) alongside the native desktop application (`kiki-dive`, built from `apps/kiki-dive`). In desktop packages, `tools/kikidive-shim` is placed beside `kiki-dive` as `kikidive` and forwards CLI commands to `kiki-dive --cli`.

> See [`skills/kiki-dive/SKILL.md`](../skills/kiki-dive/SKILL.md) for agent-ready recipes covering atomic actions, Operator v2, SkyDive, MCP, and troubleshooting.

## 1. CLI command overview (`kikidive`)

Every scriptable subcommand supports `--json` and honors `--config <TOML>` (default `~/.kikidive/config.toml`, with read-only fallback from legacy `deskdive.toml`).

| Group | Commands | Purpose |
| --- | --- | --- |
| **Targets & atomic control (0–1000 coords)** | `kikidive targets list\|select\|takeover`<br>`kikidive windows list\|focus\|restore`<br>`kikidive observe --target <ID>`<br>`kikidive act --target <ID> ...` | Inspect displays, local windows, physical Android phones (`phone:<serial>`), and native remote desktops (`uu:*`, `pve:*`, `vnc:*`, `v42:*`), capture screenshots with optional native zoom/grid/a11y, and execute 1–128 ordered steps. |
| **Operator v2 delegation** | `kikidive operator discover\|run\|control\|list\|status\|steer\|cancel` | Delegate bounded GUI tasks (`observe`, `read_only`, `execute`) to BYOK or SkyDive with machine-checkable criteria and artifacts. |
| **Live SkyDive sessions** | `kikidive skydive status\|connect\|usage\|tbo\|feedback\|replay` | Connect real-time multi-surface video + full-duplex voice sessions. Note: `kikidive skydive replay` re-executes live desktop input unless `--dry-run` is passed. |
| **Daemon, session, estop & recording** | `kikidive daemon start\|stop\|status\|run\|logs`<br>`kikidive session status\|pause\|resume\|stop\|reset`<br>`kikidive estop status\|clear`<br>`kikidive record start\|status\|stop` | Manage the single-writer resident daemon, inspect/control sessions, clear latched global emergency stop, or toggle human-initiated local MP4 recording. |
| **BYOK run, config & models** | `kikidive run [--prompt TEXT] [--text-only] [--headless]`<br>`kikidive config show\|migrate`<br>`kikidive provider list\|add\|edit\|remove\|route\|test`<br>`kikidive credential list\|set\|remove` | Run direct BYOK turns, inspect/migrate `config.toml`, wire named providers to roles, and store API keys privately via stdin (`~/.kikidive/env`). |
| **MCP & local ACP uplinks** | `kikidive mcp [--headless] [--no-auto-launch] [--print-config --client <claude\|codex\|cursor\|generic>]`<br>`kikidive uplink list\|prompt\|cancel\|steer\|progress` | Print or serve the stdio MCP server, or dispatch local ACP CLI agent jobs (`codex-acp`, `claude-agent-acp`, `qwen --acp`, `gemini --acp`, `qodercli --acp`). |
| **Diagnostics, history & benchmarks** | `kikidive doctor [--no-hud] [--all-routes] [--json]`<br>`kikidive history` · `kikidive usage` · `kikidive bench` | Check daemon/IPC readiness, local display, Android ADB + bundled `scrcpy-server` v4.0, and configured routes. |

### Common CLI examples

```sh
# Check host readiness without opening HUD windows
kikidive doctor --no-hud --json

# List online targets and capture the primary display
kikidive targets list --json
kikidive observe --target local:primary --json

# Store a secret via stdin without placing it in shell argv
printf '%s\n' "$MY_API_KEY" | kikidive credential set work

# Print stdio MCP launcher config for Claude Code, Codex, Cursor, or generic clients
kikidive mcp --print-config --client claude
```

## 2. Native desktop app (`kiki-dive`)

For graphical settings, floating capsule controls, system tray, voice model management, and session traces, launch the native desktop app (`apps/kiki-dive`):

```sh
cargo run -p kiki-dive
```

See [docs/architecture/desktop-app.md](architecture/desktop-app.md) and [docs/configuration.md](configuration.md) for settings persistence and desktop packaging.

## 3. MCP desktop & Operator tools (`kikidive mcp`)

| Tool | Purpose |
| --- | --- |
| `desktop_observe` | Capture a HUD-excluded screenshot and display geometry (`monitor_id`, `max_size`, `roi`, `since_observation_id`). |
| `desktop_act` | Submit one pointer/key/wait action or semantic update using 0–1 full-source coordinates and the returned `envelope`. |
| `overlay_annotate` | Draw click-through highlights (`circle`, `box`, `arrow`, `label`) or clear with `shapes: []`. |
| `session_status` | Read current session state and revision counters. |
| `session_resume` | Check/resume control state explicitly. |
| `session_stop` | Stop local automation and release held inputs immediately. |
| `operator_run` / `operator_control` | Conditionally exposed when the resident advertises Operator v2 (`discover`, `run`, `status`, `wait`, `artifact`, `cancel`). |

Pass `--headless` to suppress the floating HUD on auto-launch, or `--no-auto-launch` to require an already-running resident.
