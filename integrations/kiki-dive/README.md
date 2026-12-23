# Kiki Dive (`kiki-dive`)

Next-generation desktop and cross-device control plugin bundled with Kiki, paired with the live paper-and-ink `Dive Preview` workspace panel. Runs side-by-side with classic `kiki-cua` with zero tool or slot conflicts.

## Built-In Ready, Optional Rust Binaries

`kiki-dive` ships directly with Kiki and works immediately out of the box via its built-in platform driver and shared remote provider bus. Downloading the optional native Rust binaries unlocks full native acceleration and autonomous task execution:

- **`cua-kiki-bridge`** (optional): High-DPI native Rust capture, batch action execution, and coexistence engine. In default `driverBackend: "auto"` mode, `kiki-dive` automatically probes `bridgeBinaryPath`, `KIKI_DIVE_BRIDGE_BIN` / `RUSTCUA_KIKI_BRIDGE_BIN`, `PATH`, `~/.kikidive/bin`, and `~/.cargo/bin`, falling back smoothly to the built-in platform driver when not yet installed.
- **`kikidive` / `rust-cua`** (optional): Autonomous visual desktop task runner invoked by `dive_run`, reading SkyDive relay or BYOK model routes from `~/.kikidive/`.

## Capabilities

- **5-Tool Compact Surface**: `dive_targets`, `dive_observe`, `dive_act` (`inline`), plus `dive_windows` and `dive_run` (`deferred`).
- **Cross-Plugin Remote Bus Compatibility (`kiki.cua.provider.v1`)**: Reads `$KIKI_HOME/plugins/data/kiki-cua/providers` out of the box so `kiki-uu-remote` (`uu:*`, `pve:*`) and `kiki-v42` (`v42:*`) remote targets appear in `dive_targets` and `Dive Preview` with zero provider changes.
- **User-First Coexistence**: `operationMode` defaults to `"preferred"` and `autoYield` defaults to `false` (`takeoverThresholdPx: 0`) so normal pointer movement never interrupts work unless explicitly opted in. Manual **Takeover Control (`Alt+T`)** in `Dive Preview` remains authoritative.

## Tools

| Tool | Disclosure | Purpose |
| --- | --- | --- |
| `dive_targets` | `inline` | `list`, `select`, or toggle `takeover` across `local:primary`, `local:monitor-*` / `\\.\DISPLAYn`, `local:window:<hwnd>`, and `kiki.cua.provider.v1` remote targets (`uu:*`, `pve:*`, `v42:*`). Agent-acquired locks can be released symmetrically by `takeoverActive: false`, while human panel / `autoYield` locks require `Dive Preview` handback. Offline remote selections stay frozen (`target_unavailable`) instead of falling back to `local:primary`. |
| `dive_observe` | `inline` | Capture PNG screenshot, cursor position, normalized `foregroundWindow` and `accessibility` metadata, native full-resolution `zoom` crops (rejecting out-of-bounds crops with `invalid_zoom_bounds`, reporting `clamped: true` on partial clamps), and optional `grid` / `som` overlays (respecting `maxAccessibilityNodes`). |
| `dive_act` | `inline` | Execute `1..16` deterministic micro-actions (`click` with `count:2` for double-click or `button:"right"` for right-click, `move`, `mouse_down`, `mouse_up`, `drag`, `scroll` in 120-unit wheel detents, `type`, `key`, `hold_key`, `wait`, `clipboard_get` with `hasText`/`formats`, `clipboard_set`) with optional `screenshotId`/`observationId` stale-frame guard, `zoomRelative` `[0..1000]` coordinates, and resilient `observeAfter` capture. |
| `dive_windows` | `deferred` | `list`, `focus`, or `restore` top-level local desktop windows with consistent 13-field window metadata (HWND, DPI, bounds, process name, minimized/foreground/UIPI elevation, plus `metadataComplete` so strict stripped backends keep unknown fields `null` instead of fabricating `0`/`false`) and uniform `{ ok: false, code, message, error }` failures. |
| `dive_run` | `deferred` | Delegate multi-step natural-language visual tasks to the local `kikidive` / `rust-cua` CLI (with optional `reasoningEffort`: `off\|none\|xlow\|low\|medium\|high\|xhigh\|2xhigh\|3xhigh\|max`) and report `completed`, `verified` (honestly `false` without explicit proof + matching primary-display `observeAfter`), `executionTargetId`, and `observedTargetId`. |

## Development Checks

```sh
node plugins/official/kiki-dive/scripts/sync-manifest.mjs --check
npm run check -- kiki-dive
node --test plugins/official/kiki-dive/test/*.test.mjs
```

## License

MIT
