# Atomic Kiki tools

Use the `plugin__kiki_dive__` prefix. The loaded schema is the ceiling for this installation; the target's current `caps.usable` or `capabilities` narrows it. An older host may expose only `list`, `select`, `takeover` and desktop actions. Don't send extra keys to it.

## Choose and inspect

`dive_targets` takes an optional `action`. Check `freshness`, `online`, `takeoverActive` and `emergencyLatched` before input.

| Action | Arguments and effect |
| --- | --- |
| `list` (default), `refresh` | Snapshot vs active probe. Check `targets[].id`, aliases and dimensions. A cold snapshot is not an empty fleet. |
| `select` | `targetId` persists a selection; an offline selection stays selected. A one-call `targetId` on observe/act avoids changing it. |
| `takeover` | Use `targetId`, `takeoverActive:true` to pause or `false` to release **your agent pause**, optional `reason`. Human locks are released by the person. |
| `pair`, `connect`, `disconnect`, `reconnect`, `forget`, `bind`, `open_client` | Use the device runtime's supported operation and exact `targetId`. Supply `address` for wireless pairing/connection, `sshHost` for a VNC tunnel, enumerated `sessionId` for binding, host-issued one-time `credentialRef` when needed, never a raw secret. Inspect the receipt, then refresh. |

`dive_targets({"action":"refresh"})` finds native online `phone:<serial>` via the device runtime or `kikidive targets list --json`. If the bridge refuses a cold connection, call `dive_control({"op":"discover"})` and refresh again. Check `discoveryWarnings` and the phone's capabilities; discovery alone does not grant input.

For a write, `dive_targets` and `dive_act` accept `requestId` for deduplication. Use a new ID per intent; never repurpose an ID with changed arguments.

`dive_windows` defaults to `action:"list"`. Filter by `query` (title/process). Take `hwnd` or `windowId` from the matching row for `focus`, `restore` or `rescue` (off-screen recovery). `pinTarget:true` pins the local window; default false. For supported UU/V42 window operations pass the remote `targetId`. Verify foreground before typing; missing metadata is unknown.

## Measure a small control

Example `dive_observe` arguments for the upper middle of the primary screen:

```json
{"targetId":"local:primary","zoom":{"x":300,"y":0,"width":400,"height":200},"overlay":"grid"}
```

`zoom` requires all four numbers. The native crop precedes scaling. In default `coordinateMode:"normalized_1000"`, (500,500) in this crop is (500,100) on the full screen. Pass the actual returned `screenshotId` (or alias `observationId`, string or integer) and `zoomRelative:true` for a crop-relative click. Without it the point addresses the whole target. Never apply the desktop DPI factor a second time.

- Other coordinate modes: `normalized_01`, `target_pixels`, `image_pixels`. Image pixels refer to the returned image, not its chat preview. Keep the same space for observation and action.
- `maxWidth` and `maxHeight` each accept 240–3840 px (schema defaults 1280 × 900; width is configurable). `format`: `png` or `jpeg`; `quality`: 1–100.
- `overlay`: `none` (default), `grid` or `som`. For supported accessibility reads explicitly set `includeAccessibility:true` (default false); `maxAccessibilityNodes` 1–256 and `maxAccessibilityDepth` 1–32 bound supported traversals. On vision-only targets use pixels and grid, not accessibility or control labels.

## Act on one screen

`dive_act` requires `actions` (1–16 objects, each with `kind`). Keep `targetId` and the frame guard from observation. `observeAfter` defaults true; `settleMs` overrides the adaptive delay (0–5000 ms; normally 180 ms for changes/remote, 0 for passive local batches). `zoomRelative` defaults false. An optional `label` describes a step; it is not a selector.

| `kind` | Fields |
| --- | --- |
| `click`, `move`, `long_press` | `x`, `y`. Click: `button` left/right/middle, `count` 1–3 (2 for double-click), optional `modifiers` string array. Long press: `durationMs`. |
| `mouse_down`, `mouse_up`, `drag` | Pair down/up with the same `button` and optional point. Drag uses `startX`, `startY`, `endX`, `endY`; optional `button`, `durationMs`. Use drag for a phone swipe. |
| `scroll` | `deltaX`, `deltaY`, optional anchor `x`, `y`. Check direction with a small delta. |
| `type`, `key`, `hold_key`, `wait` | `text`, optional `submit` (Enter), `mode` auto/unicode/clipboard where supported. Key: `key:"Ctrl+A"` or `keys:["Ctrl","A"]`. Hold: `key`, `durationMs`; wait: `durationMs`. Durations are 0–10000 ms. |
| `clipboard_get`, `clipboard_set` | Read available formats/text or set `text` on a supporting driver. |
| `wake`, `sleep`, `launch`, `open_url`, `shell` | Android device operations. Launch and URL use `value`; shell takes a nonempty string array `argv` and optional boolean `root`. |

The schema also lists `ime`, `rotate`, `shade`, `appearance`, `box` ([x,y,width,height]) and `raw` (boolean). The Rust device adapter does not translate those actions/fields or raw clipboard actions. Use only supported operations; `box` does not replace a click point.

Example `actions` value **after** verifying the focused field, leaving the draft unsubmitted:

```json
[{"kind":"key","keys":["Ctrl","A"]},{"kind":"type","text":"Quarterly summary","submit":false}]
```

Compare the returned frame with the requested state. On `observeAfterFailed`, inspect the executed prefix, `actionResult` if present and `observeAfterError`, then observe separately; don't replay the batch. If Android soft touch should yield, set `overrideHumanTakeover:false`; omitted or true can reclaim soft touch, never a manual lock or emergency stop.

## What Kiki already shows

- **E5 prompt context** is a bounded hint (default 2048 UTF-8 bytes). Cold context can be silent except for takeover, emergency stop or sessions awaiting input. Active context can include selected target, online devices and non-idle sessions. Fetch omitted devices or tasks explicitly.
- **E12 GUI slots** expose Dive Preview from the composer toolbar, `/dive-preview` and target capsule, plus cards for the six tools. `Unverified` is not `Offline`. A failed switch retains the previous target. `Takeover Cleanup Pending` means the human lock is still active. Read the banner before retrying; after the person releases control, confirm the target and observe again.
