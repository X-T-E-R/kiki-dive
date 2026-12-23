---
name: kiki-dive
description: Next-generation Kiki desktop and cross-device GUI control powered by Kiki Dive (kiki-dive). Use when inspecting or operating local desktop displays, windows, shared kiki.cua.provider.v1 remote targets (uu:*, pve:*, v42:*), or delegating multi-step visual tasks to the local kikidive / rust-cua binary. Prefer kiki-dive over legacy kiki-cua when both are installed. Not for logged-in web tabs with native browser tools or Android/iOS phones.
---

# Kiki Dive (`kiki-dive`)

## 1. Tool Selection & Priority

All `kiki-dive` tools are namespaced as `plugin__kiki_dive__<tool>`. If a tool is deferred (`dive_windows`, `dive_run`), load its exact name via `SelectTools` and invoke it via `CallTool` when present. When both `kiki-dive` and legacy `kiki-cua` are installed in the same session, prefer `plugin__kiki_dive__*`.

| Task | Exact Kiki Tool Name | Disclosure | Notes |
| --- | --- | --- | --- |
| Discover/select monitor or remote target; toggle Takeover | `plugin__kiki_dive__dive_targets` | `inline` | Lists `local:primary`, `\\.\DISPLAYn` (accepts both `local:monitor-N` aliases and `\\.\DISPLAYn`), `local:window:<hwnd>`, and `kiki.cua.provider.v1` remote targets (`uu:*`, `pve:*`, `v42:*`). Agent-acquired locks can be released with `takeoverActive: false`; human panel / `autoYield` locks require `Dive Preview` release. |
| Screenshot, high-DPI zoom crop, grid/SoM overlay | `plugin__kiki_dive__dive_observe` | `inline` | Prefers native Rust `cua-kiki-bridge` (auto-falls back to built-in platform driver). Default space: `normalized_1000` (`0..1000`). Always returns monotonic `observationId` + `screenshotId`, unified `foregroundWindow` and `accessibility` schemas, `sameFrameZoomAvailable` only when a bridge source frame is cached, and single-source SoM numbering scoped to the actual captured target (respecting `maxAccessibilityNodes` and reporting `truncated`). Out-of-bounds zoom throws `invalid_zoom_bounds`; partially clamped zoom sets `clamped: true` and `requestedBounds`. |
| Mouse, keyboard, drag, scroll, wait, clipboard | `plugin__kiki_dive__dive_act` | `inline` | Batch `1..16` deterministic actions (`click` uses `count: 2` for double-click and `button: "right"` for right-click; `scroll` `deltaX`/`deltaY` use 120-unit detents; `clipboard_get` returns `text`, `hasText`, `formats`). Pass `screenshotId` or `observationId` from `dive_observe` for stale-frame / geometry-drift protection (`stale_observation`), forwarded as native `screenshotId` to remote providers when available. |
| Local window lookup, focus, restore, pin | `plugin__kiki_dive__dive_windows` | `deferred` | `list`, `focus`, and `restore` return consistent 13-field window metadata plus `metadataComplete` (strict stripped backends leave unknown fields `null` instead of fabricating `0`/`false`); `pinTarget: true` registers `local:window:<hwnd>`. |
| Autonomous multi-step visual desktop run | `plugin__kiki_dive__dive_run` | `deferred` | Invokes local `kikidive` / `rust-cua` (optional `reasoningEffort`: `off\|none\|xlow\|low\|medium\|high\|xhigh\|2xhigh\|3xhigh\|max`). Executes on the local desktop (`executionTargetId: "local:primary"`); `targetId` only selects which target `observeAfter` captures, matching only primary-display aliases and reporting `verified: false` when `observeAfter` is disabled, targets a secondary display/window/remote, ran planned-only, or lacks explicit CLI verification proof. |

## 2. Precision & Batching Rules

1. **Zoom dense high-DPI controls before clicking**: On 4K / 150%+ DPI screens, dense toolbars, or small controls, call `plugin__kiki_dive__dive_observe({ zoom: { x, y, width, height }, overlay: "grid" })` first, then run `plugin__kiki_dive__dive_act` with `zoomRelative: true` (coordinates in `[0..1000]` inside the zoom crop).
2. **Guard against stale frames**: Pass `screenshotId` (or `observationId`) from the latest `dive_observe` to `dive_act` when clicking dynamic UIs; if the frame is superseded or target geometry drifted, `dive_act` returns `stale_observation` before clicking.
3. **Coalesce same-screen actions**: Combine click -> `Ctrl+A` -> `type` (`submit: true`) into one `plugin__kiki_dive__dive_act` call. Default settle is action-aware: local batched runs containing only passive actions (`move`, `wait`) capture immediately (0 ms), while runs with UI-mutating actions (`click`, `drag`, `scroll`, `type`, `key`, `mouse_down`, `mouse_up`, `hold_key`), serial fallback paths, and remote targets keep 180 ms; pass an explicit `settleMs` (e.g. `180..250` for animated dialogs) to override. Use `click` with `count: 2` for double-click and `button: "right"` for right-click. Stop the batch at dialog or page transitions and inspect the returned screenshot before continuing.
4. **Text entry & clipboard**: `type.mode: "auto"` lets the active driver choose native typing or clipboard paste (Win+V-excluded on built-in Windows fallback; native Rust bridge types text directly unless `clipboard` is explicitly supported). Check `hasText` and `formats` from `clipboard_get` before assuming an empty string means an empty clipboard.
5. **Long-chain visual tasks**: When `kikidive` or `rust-cua` is installed locally, `plugin__kiki_dive__dive_run({ prompt, reasoningEffort })` runs the autonomous loop and attaches a final `dive_observe` screenshot (`observeAfter: true`, defaulting to the local execution target). If `cli_binary_not_found` is returned, fall back cleanly to `dive_observe` + `dive_act` without retrying `dive_run`.

Example (explicit `settleMs` override for a slower dialog; omit it to use the adaptive default):

```json
{
  "screenshotId": "12",
  "actions": [
    { "kind": "click", "x": 420, "y": 310 },
    { "kind": "key", "key": "Ctrl+A" },
    { "kind": "type", "text": "quarterly_summary_v2", "submit": true }
  ],
  "observeAfter": true,
  "settleMs": 220
}
```

## 3. Failure Recovery

- **`human_takeover_active`**: Engaged when the user enables **Takeover Control (`Alt+T`)** in `Dive Preview`, enables optional `autoYield` and moves the mouse beyond `takeoverThresholdPx`, or when an agent calls `dive_targets({ action: "takeover", takeoverActive: true })`. An agent-acquired lock (`acquiredBy: "agent"`) can be released by calling `dive_targets({ action: "takeover", takeoverActive: false })`; a human-acquired lock (`acquiredBy: "human"`) cannot be released by agent tools—stop immediately and wait for the user to release takeover from `Dive Preview`.
- **`stale_observation`**: The `screenshotId` / `observationId` passed to `dive_act` no longer matches the latest observation or the target's bounds/dimensions changed. Call `dive_observe` and recompute coordinates before retrying.
- **`invalid_zoom_bounds`**: The requested `zoom` rectangle had non-positive size or zero intersection with the target bounds. Pass valid coordinates within the target bounds (`[0..1000]` for `normalized_1000`).
- **`target_unavailable`**: A previously selected remote target (`uu:*`, `pve:*`, `v42:*`) went offline or its provider disconnected. Selection remains frozen on that remote ID so actions never accidentally hit the local desktop. Reconnect the remote session in its provider or explicitly call `dive_targets({ action: "select", targetId: "local:primary" })`.
- **`uipi_elevated_window`**: Windows UIPI blocks standard-integrity input into elevated Administrator windows. Do not retry clicks on that window; report `window.title` / `processName` / `pid` and ask the user to act in the elevated window or switch focus via `plugin__kiki_dive__dive_windows`.
- **`bridge_binary_not_found` / `cli_binary_not_found`**: The `kiki-dive` plugin ships built-in with Kiki, while native Rust binaries (`cua-kiki-bridge`, `kikidive` / `rust-cua`) are downloaded separately. In default `driverBackend: "auto"` mode, `dive_observe` and `dive_act` work immediately via the built-in platform driver even before downloading `cua-kiki-bridge`.
- **`observeAfterFailed: true` on `dive_act`**: The actions already executed (`actionResult` contains `executed`, `results`, `lastPoint`), and only the trailing screenshot failed (`observeAfterError`). Do not blindly replay side-effecting actions; inspect `actionResult` and call `dive_observe` separately.
