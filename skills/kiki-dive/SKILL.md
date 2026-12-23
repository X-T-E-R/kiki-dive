---
name: kiki-dive
description: Operate local desktop displays, windows, and kiki.cua.provider.v1 remote desktop targets from external coding agent harnesses (Claude Code, Codex, OpenCode, Cursor) using the kikidive CLI. Use when inspecting or automating native GUI applications, secondary displays, or remote desktops, or delegating multi-step visual desktop workflows to a configured Kiki Dive agent.
---

# Kiki Dive CLI (`kikidive`)

Use the `kikidive` CLI with `--json` for machine-readable output on stdout.

## 1. Choose the Right Route

| Scenario | Command Route | Why |
| --- | --- | --- |
| Precise, verifiable step-by-step control (inspect pixels, click dense controls, batch deterministic micro-actions, manage windows or remote targets) | `kikidive targets` → `kikidive observe --json` → `kikidive act ... --observe-after --json` → `kikidive windows` | Keeps exact coordinate control, full-resolution `--zoom` inspection, and explicit verification in the calling harness. |
| Multi-step visual GUI workflow where the calling harness does not want to spend context tokens on every screenshot/click round-trip | `kikidive run --prompt "<goal>" --json` | Delegates the full observe-think-act loop to the SkyDive / BYOK agent configured in `~/.kikidive/deskdive.toml`, returning a single structured summary. |

## 2. Atomic Command Surface (`--json`)

### Discover, Select, and Guard Targets (`targets`)

```sh
kikidive --json targets list
kikidive --json targets select local:primary
kikidive --json targets select local:monitor-1
kikidive --json targets select uu:1000001
kikidive --json targets takeover status
kikidive --json targets takeover on --reason "manual edit"
kikidive --json targets takeover off
```

- `list` enumerates `local:primary`, `local:monitor-*` / `\\.\DISPLAYn` display aliases, any pinned `local:window:<hwnd>`, and all healthy `kiki.cua.provider.v1` remote targets (`uu:*`, `pve:*`, `vnc:*`, `v42:*`) along with `selected_target` and `takeover_active`.
- `select <TARGET_ID>` persists the active target in `$KIKIDIVE_HOME/run/cli-target.json` (defaults to `~/.kikidive/run/cli-target.json`). On the Kiki plugin surface, both `local:monitor-N` aliases and native Windows `\\.\DISPLAYn` device names are accepted, and an offline remote selection stays frozen (`target_unavailable`) rather than falling back to `local:primary`.
- `takeover <on|off|status>` accepts optional `--target <ID>` and `--reason <TEXT>`. On the Kiki plugin surface (`dive_targets`), agent-acquired locks (`acquiredBy: "agent"`) can be released symmetrically with `takeoverActive: false`, while human panel or `autoYield` locks (`acquiredBy: "human"`) require release from Dive Preview.

### Capture Screenshots & High-DPI Zoom (`observe`)

```sh
kikidive --json observe --out /tmp/screen.png
kikidive --json observe --zoom 200,150,400,300 --overlay grid --max-width 1280
kikidive --json observe --overlay som --a11y --target local:primary
```

- Flags: `--target <ID>`, `--zoom <X,Y,W,H>` (`0..1000` normalized crop performed on native full-resolution pixels before downscaling), `--overlay <none|grid|som>`, `--max-width <PX>` (default `1280`; `0` disables downscaling), `--out <PNG_PATH>` (defaults to `$KIKIDIVE_HOME/run/captures/observe-<ts>.png`), `--a11y`.
- JSON response fields: `ok`, `target`, `screenshot_path`, `image_width`, `image_height`, `screen_width`, `screen_height`, `coord_space` (`"normalized_1000"`), `overlay`, `cursor`, `active_window`, plus optional `zoom`, `crop_bounds`, `a11y`, and `som_elements`.

### Execute Deterministic Micro-Actions (`act`)

All coordinates default to `normalized_1000` (`0..1000`). Pass either `--actions <JSON|@FILE>` (`1..16` actions) or shorthand flags (`--click`, `--type`, `--key`, `--scroll`), never both.

```sh
# Shorthand batch + settled post-action screenshot
kikidive --json act --click 420,310 --type "quarterly_summary_v2" --submit --observe-after --settle-ms 220

# JSON batch (1..16 actions: click, move, mouse_down, mouse_up, drag, scroll, type, key, hold_key, wait, release_all; remote providers also support clipboard_get, clipboard_set)
kikidive --json act --actions '[{"kind":"click","x":420,"y":310},{"kind":"key","key":"Ctrl+A"},{"kind":"type","text":"hello","submit":true}]' --observe-after --out /tmp/after.png

# Zoom-relative click matching the previous `observe --zoom` on the same target
kikidive --json act --click 500,500 --zoom-relative --observe-after
```

- Flags: `--target <ID>`, `--actions <JSON|@FILE>`, `--click <X,Y>`, `--button <left|right|middle>`, `--count <1..3>` (use `click` with `count: 2` for double-click and `button: "right"` for right-click), `--type <TEXT>`, `--submit`, `--key <COMBO>`, `--scroll <DX,DY>` (120-unit wheel detents), `--at <X,Y>`, `--observe-after`, `--settle-ms <MS>` (default `180`), `--zoom-relative` (`[0..1000]` inside the latest zoom crop), `--out <PNG_PATH>`, `--override-takeover` (overrides only the persisted local CLI lock in `cli-target.json`, never a remote provider takeover lock or a resident E1 daemon pause/emergency-stop state). On the Kiki plugin surface (`dive_act`), pass `screenshotId` or `observationId` from `dive_observe` to enforce stale-frame / geometry-drift protection (`stale_observation`), and inspect `hasText` + `formats` on `clipboard_get`.
- Local `act` always executes through the single resident E1 daemon (attaching if running, or auto-starting it headless if absent); remote targets never start a local daemon.
- JSON execution fields report `executed`, `planned`, and `dry_run` separately (when the resident daemon runs in `dry_run` mode, `executed` is `0`, `planned` holds the planned step count, and `dry_run` is `true`).
- Combine predictable same-screen steps (`click` → `Ctrl+A` → `type` with `submit: true`) into one batch and stop at dialog or navigation boundaries to verify the returned `screenshot_path`.

### Inspect, Focus, Restore, and Pin Windows (`windows`)

```sh
kikidive --json windows list --query "Code"
kikidive --json windows focus --hwnd 0x304A2 --pin-target
kikidive --json windows restore --hwnd 0x304A2 --pin-target
```

- `list` returns visible top-level local windows with `hwnd`, `title`, `process_name`, `class_name`, `pid`, `bounds`, `dpi`, `elevated` (UIPI elevation flag), and `minimized`.
- `focus` and `restore` accept `--hwnd <ID>` (or `--query <SUBSTR>` when unique) and optional `--pin-target` to persist `local:window:<hwnd>` into `cli-target.json` only after focus or restore is confirmed. If the OS refuses foreground activation (`focus_denied`) or the window remains minimized (`restore_not_confirmed` / `restore_failed`), the command returns `ok: false` with non-zero exit code `5` and does not modify `cli-target.json`.

### Delegate Multi-Step Visual Tasks (`run`)

```sh
kikidive --json run --prompt "Open Settings and check the current display scale" --headless
kikidive --json --config /path/to/deskdive.toml run --prompt "Export the current table as CSV" --headless
```

- Uses the resident `kikidive daemon` (auto-starting it with `--headless` when passed on cold start) and the routes/credentials configured in `deskdive.toml`. Optional `--reasoning-effort <off|none|xlow|low|medium|high|xhigh|2xhigh|3xhigh|max>` controls model reasoning depth (and is exposed as optional `reasoningEffort` on plugin `dive_run`).
- Always executes on the local desktop (`executionTargetId: "local:primary"`). Unlike atomic subcommands, `run --prompt --json` prints a direct `BrainRunResult` JSON object (`session_id`, `route`, `completed`, `summary`, `actions_planned`, `actions_executed`, `hit_round_limit`, `cost_micro_usd`). When `hit_round_limit` is set, it prints that JSON result and exits with code `5` (Blocked); exiting `0` without `completed: true` is rejected as `unverified_completion`, and on the plugin surface `verified` stays `false` unless explicit verification proof + matching primary-display `observeAfter` are both present.

## 3. Configuration & Environment

- `KIKIDIVE_HOME`: overrides the default `~/.kikidive` state and config directory (`deskdive.toml`, `env`, `run/cli-target.json`, `run/captures/`).
- `--config <TOML>`: global flag to load model routes and profiles from an explicit `deskdive.toml`.
- `KIKI_CUA_BUS_DIR` / `KIKI_HOME`: locates `kiki.cua.provider.v1` remote provider leases (defaults to `~/.kiki/plugins/data/kiki-cua/providers`).
- Run `kikidive doctor --json` to verify capture readiness, audio, and configured model routes.

## 4. Failure Recovery & Exit Codes

With `--json`, CLI argument/usage errors (including invalid flags) and command failures print `{"ok": false, "error": "<code>", "detail": "..."}` on stdout (with human diagnostics on stderr) and exit non-zero (`2` usage, `3` config, `4` unavailable, `5` blocked, `1` runtime). The sole exception is `run --prompt --json` hitting `hit_round_limit`, which prints the `BrainRunResult` JSON object directly and exits `5`.

- **`human_takeover_active`**: Human Takeover or emergency stop is active on the local or remote target.
  - Stop immediately with `0` retries. Report what paused and wait for explicit user confirmation before running `kikidive targets takeover off` (for remote or local daemon state) or passing `--override-takeover` (local `cli-target.json` lock only).
- **`uipi_elevated_window`**: Windows UIPI blocks standard-integrity input into an elevated Administrator window (`elevated: true` in `windows list`).
  - Do not retry clicks on that window. Report `hwnd` / `title` / `process_name` / `pid` and ask the user to complete the elevated step manually, relaunch the target app without elevation, or switch to a non-elevated window via `kikidive windows focus`.
- **`focus_denied` / `restore_not_confirmed` / `restore_failed`**: Windows refused `SetForegroundWindow` or the window remained minimized after `ShowWindowAsync(SW_RESTORE)`. `cli-target.json` is left unchanged.
  - Inspect `foreground_hwnd` / `window.minimized` in the JSON payload; do not send blind keyboard input to the wrong foreground window.
- **`target_not_found` / `target_offline`**: The selected remote target (`uu:*`, `pve:*`, `v42:*`) is closed, minimized, or disconnected (Kiki Dive never silently falls back to the local desktop).
  - Run `kikidive --json targets list` to inspect live providers and target states, reconnect or restore the remote session in its provider, then re-run `observe`.
- **`stale_zoom_context`**: `--zoom-relative` was used without a matching prior `observe --zoom` on the same target.
  - Run `kikidive --json observe --zoom <X,Y,W,H> --overlay grid` on that target first, then retry `act --zoom-relative`.
