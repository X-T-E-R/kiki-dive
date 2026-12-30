# Kiki Dive (`kiki-dive`)

Next-generation desktop and cross-device control plugin bundled with Kiki, paired with the live paper-and-ink `Dive Preview` workspace panel. Runs side-by-side with classic `kiki-cua` with zero tool or slot conflicts.

## Device runtime and read-only discovery

`kiki-dive` sends input, window changes and takeover commands only through the Rust `divekit-devices` runtime. When the runtime is unavailable or explicitly detached, these commands and the panel state request return `device_runtime_unavailable`. Directory reads and passive observations remain available during migration.

- **`divekit-bridge`** (optional, backward-compatible with legacy `cua-kiki-bridge`): High-DPI native Rust capture for the read-only fallback. In default `driverBackend: "auto"` mode, `kiki-dive` automatically probes `bridgeBinaryPath`, `DIVEKIT_BRIDGE_BIN` / `KIKI_DIVE_BRIDGE_BIN` / `RUSTCUA_KIKI_BRIDGE_BIN`, `PATH`, `~/.kikidive/bin`, and `~/.cargo/bin`, falling back smoothly to the built-in platform driver when not yet installed.
- **`kikidive` / `rust-cua`** (optional): Autonomous visual desktop task runner invoked by `dive_run`, reading SkyDive relay or BYOK model routes from `~/.kikidive/`.

## Capabilities

- **6-Tool Compact Surface**: `dive_targets`, `dive_observe`, `dive_act` (`inline`), plus `dive_windows`, `dive_run` and `dive_control` (`deferred`).
- **Cross-Plugin Remote Bus Compatibility (`kiki.cua.provider.v1`)**: Reads `$KIKI_HOME/plugins/data/kiki-cua/providers` out of the box so `kiki-uu-remote` (`uu:*`, `pve:*`) and `kiki-v42` (`v42:*`) remote targets remain discoverable via `dive_targets` refresh. The provider bus never receives input or takeover requests.
- **User-First Coexistence**: `operationMode` defaults to `"preferred"` and `autoYield` defaults to `false` (`takeoverThresholdPx: 0`) so normal pointer movement never interrupts work unless explicitly opted in. Closing a preview releases that panel's held inputs without unlocking a manual takeover.

## Tools

| Tool | Disclosure | Purpose |
| --- | --- | --- |
| `dive_targets` | `inline` | `list`, `select`, or toggle `takeover` across `local:primary`, `local:monitor-*` / `\\.\DISPLAYn`, `local:window:<hwnd>`, and runtime-managed remote targets (`uu:*`, `pve:*`, `v42:*`). Agent-acquired locks can be released symmetrically by `takeoverActive: false`, while human panel / `autoYield` locks require `Dive Preview` handback. Offline remote selections stay frozen (`target_unavailable`) instead of falling back to `local:primary`. |
| `dive_observe` | `inline` | Capture PNG screenshot, cursor position, normalized `foregroundWindow` and `accessibility` metadata, native full-resolution `zoom` crops (rejecting out-of-bounds crops with `invalid_zoom_bounds`, reporting `clamped: true` on partial clamps), and optional `grid` / `som` overlays (respecting `maxAccessibilityNodes`). |
| `dive_act` | `inline` | Execute `1..128` deterministic micro-actions (`click` with `count:2` for double-click or `button:"right"` for right-click, `move`, `mouse_down`, `mouse_up`, `drag`, `scroll` in 120-unit wheel detents, `type`, `key`, `hold_key`, `wait`) with optional `screenshotId`/`observationId` stale-frame guard, `zoomRelative` `[0..1000]` coordinates, and resilient `observeAfter` capture. |
| `dive_windows` | `deferred` | `list`, `focus`, or `restore` top-level local desktop windows with consistent 13-field window metadata (HWND, DPI, bounds, process name, minimized/foreground/UIPI elevation, plus `metadataComplete` so strict stripped backends keep unknown fields `null` instead of fabricating `0`/`false`) and uniform `{ ok: false, code, message, error }` failures. |
| `dive_run` | `deferred` | Delegate multi-step natural-language visual tasks to the local `kikidive` / `rust-cua` CLI (with optional `reasoningEffort`: `off\|none\|xlow\|low\|medium\|high\|xhigh\|2xhigh\|3xhigh\|max`) and report `completed`, `verified` (honestly `false` without explicit proof + matching primary-display `observeAfter`), `executionTargetId`, and `observedTargetId`. |
| `dive_control` | `deferred` | Discover Operator capabilities and inspect or control tasks. |

## Development Checks

```sh
node plugins/official/kiki-dive/scripts/sync-manifest.mjs --check
npm run check -- kiki-dive
node --test plugins/official/kiki-dive/test/*.test.mjs
```

## License

MIT
