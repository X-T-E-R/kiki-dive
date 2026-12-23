---
name: computer-control
description: Operate local desktop displays, windows, and cross-plugin remote computer-use targets through Kiki Computer Use (kiki-cua). Use when inspecting desktop applications, clicking or typing in native GUI software, operating secondary monitors, or controlling remote desktop targets registered via kiki.cua.provider.v1. Not for logged-in web tabs with native browser tools or Android/iOS phones.
---

# Computer Control (`kiki-cua`)

## 1. Tool Selection & Pre-Checks

All `kiki-cua` tools are namespaced as `plugin__kiki_cua__<tool>`. If deferred, load the exact full names via `SelectTools` first and invoke them via `CallTool` when `CallTool` is present (never call bare `cua_*` names).

| Task | Exact Kiki Tool Name | Notes |
| --- | --- | --- |
| Discover/select monitor or remote target; toggle Takeover | `plugin__kiki_cua__cua_targets` | `list` inspects `local:primary`, `local:monitor-*`, `local:window:<hwnd>`, and remote `kiki.cua.provider.v1` targets (e.g. `uu:*`). `select` persists `targetId`. |
| Screenshot, high-DPI zoom crop, grid/SoM overlay | `plugin__kiki_cua__cua_observe` | Default coordinate space is `normalized_1000` (`0..1000`). Pass `zoom: { x, y, width, height }` to crop native full-res pixels before downscaling. |
| Mouse, keyboard, drag, scroll, wait, clipboard | `plugin__kiki_cua__cua_act` | Batch `1..16` deterministic actions on one screen (`observeAfter: true` returns the settled screenshot). |
| Local window lookup, focus, restore, pin | `plugin__kiki_cua__cua_windows` | `list` with `query` finds HWND/DPI/elevation; `focus`/`restore` with `pinTarget: true` registers `local:window:<hwnd>`. |

## 2. Precision & Batching Rules

1. **Zoom dense high-DPI controls before clicking**: On 4K / 150%+ DPI displays, toolbars, timeline scrubbers, or dense tables, call `plugin__kiki_cua__cua_observe({ zoom: { x, y, width, height }, overlay: "grid" })` first, then run `plugin__kiki_cua__cua_act` with `zoomRelative: true` (or full-screen `zoomRelative: false`).
2. **Coalesce predictable same-screen actions**: Combine click -> `Ctrl+A` -> `type` (`submit: true`) into one `plugin__kiki_cua__cua_act` call (`settleMs: 180..250`). Stop the batch at dialog or page transitions and verify the returned screenshot before continuing.
3. **Text entry**: `mode: "auto"` injects short ASCII via UTF-16 `KEYEVENTF_UNICODE` and uses `Win+V`-excluded clipboard backup/paste for multiline or CJK text.

```json
{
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

- **`human_takeover_active`**: Engaged when the user turns on **Takeover Control (`Alt+T`)** in the `Computer Preview` workspace panel, locks a target via `cua_targets`, or when optional `autoYield` is explicitly enabled and physical mouse displacement exceeds `takeoverThresholdPx` (default `autoYield: false` / `takeoverThresholdPx: 0` so normal user pointer movement does not interrupt work).
  - **Next step**: Stop immediately with `0` retries. Report what paused and wait for the user to release takeover from the Preview Panel (agent tool calls cannot self-release or bypass a human-held takeover lock).
- **`uipi_elevated_window`**: Windows UIPI blocks standard-integrity `SendInput` into elevated Administrator windows.
  - **Next step**: Do not retry clicks on that window. Report `window.title` / `processName` / `pid` and ask the user to complete the elevated prompt manually, relaunch the target app without elevation, or switch focus via `plugin__kiki_cua__cua_windows`.
- **Unknown or offline remote target (`uu:*`)**: Run `plugin__kiki_cua__cua_targets({ action: "list" })`; if the remote provider session closed or minimized, restore/reconnect it via its provider tool (`plugin__kiki_uu_remote__uu_sessions` / `plugin__kiki_uu_remote__uu_launch` / `plugin__kiki_uu_remote__uu_control({ action: "restore" })`) before resuming `plugin__kiki_cua__cua_observe`.
- Never submit payments, destructive deletions, or external publications without explicit user confirmation.
