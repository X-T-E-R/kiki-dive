# Atomic CLI: choose, measure, act, read back

## Target and focus

```sh
kikidive targets list --json
kikidive targets takeover status --target local:primary --json
kikidive windows list --query "Code" --json
```

Read `selected_target` and each candidate's `id`, `online`, `takeover_active`, bounds and capabilities. Local monitor indices start at 0. Remote desktops (UU Remote, PVE/VNC, V42) and Android phones use the native `DeviceRuntime` (with read-only ADB fallback for phone listing/screenshots when the resident is offline). `--target` on observe/act overrides selection for one call. `kikidive targets select local:primary --json` changes the persistent per-scope default in `run/cli-scopes/<scope>.json` under the active config directory (one-time migration imports legacy `selected_target` from `run/cli-target.json` for the default scope); it does not set an Operator target.

- `windows` is local. Match the intended process, `hwnd`, title, `dpi`, `minimized` and `elevated`. `focus` and `restore` accept `--hwnd` with the returned handle or `--query` when unique. Add `--pin-target` to persist `local:window:<hwnd>` after confirmation. Example for a unique match: `kikidive windows focus --query "Code" --pin-target --json`.
- `focus_denied` or `restore_not_confirmed`: inspect `foreground_hwnd` and `window.minimized`. Do not type until the right window actually has focus.
- `targets takeover` accepts `status`, `on`, `off`, optional `--target` and `--reason`. Local manual locks, phone control and remote provider locks are distinct. `act --override-takeover` explicitly requests overriding a soft human takeover where target policy allows it, and cannot clear a manual lock or latched global emergency stop (use `kikidive targets takeover off` or `kikidive estop clear`).

## Android: pin the serial, then inspect control

Replace `<serial>` with the online phone's serial. Selection persists; skip `select` for a one-off `--target`.

```sh
kikidive targets select "phone:<serial>" --json
kikidive targets takeover status --target "phone:<serial>" --json
kikidive observe --target "phone:<serial>" --zoom 300,0,400,200 --overlay grid --json
```

Check `source`. Without the resident, direct ADB can supply inventory, selection and screenshots, and reports `takeover_active: null` / `control_state: "unknown"` (because `adb_direct` cannot verify arbiter authority). Phone `act` and takeover changes need the resident DeviceRuntime over device IPC. For `service_unavailable` start it with `kikidive daemon start --headless --json`, then recheck `source:"device_runtime"`, `controlled_by` and `takeover_active`. A person can replace `status` with `on` to lock or `off` to release. If the phone disappears, the selection stays pinned.

Phone overlays are `none` or `grid` only; `som` returns `unsupported_overlay`. If the observed crop center is the intended tap, use `kikidive act --target "phone:<serial>" --click 500,500 --zoom-relative --observe-after --json`. Use a `drag` for a swipe. Check `execution.delivery_status`, `executed` and the new PNG before another action.

## Read the PNG before deciding coordinates

```sh
kikidive observe --target local:primary --json
kikidive observe --target local:primary --zoom 300,0,400,200 --overlay grid --max-width 1280 --json
```

Open the file at `screenshot_path`. Use `active_window`, `cursor`, `image_width`/`image_height`, `screen_width`/`screen_height` and `crop_bounds` when present. `--out` chooses a PNG path instead of a generated file in `run/captures/`. `--max-width` defaults to 1280 px; 0 disables local downscaling. `--overlay` accepts `none` (default), `grid`, `som`. Use `--a11y` for supported accessibility summaries; `som_elements` may be absent. Use grid on vision-only targets.

`--zoom` takes x,y,width,height in 0–1000, entirely within the target, before downscaling. In the crop above the center (500,500) maps to (500,100) on the full target. **Only if that center is the intended control**, run:

```sh
kikidive act --target local:primary --click 500,500 --zoom-relative --observe-after --json
```

Use `--zoom-relative` immediately after the matching zoom. An unzoomed local or phone observation (including `--observe-after`) clears the crop. CLI `act` has no plugin-style screenshot ID flag. Reobserve if focus, geometry or content changed.

## One batch per decision

Use shorthand **or** `--actions`, not both. Shorthand is built in this order regardless of flag order:

1. `--click X,Y` with `--button left|right|middle` (default left) and `--count 1|2|3` (default 1).
2. `--type TEXT` with optional `--submit` to send Enter.
3. `--key COMBO` such as `Ctrl+A`.
4. `--scroll DX,DY` with optional `--at X,Y` (default 500,500). Local `0,3` is three notches down; use a nonzero vertical delta, not raw wheel units.

For **select-all before typing**, save this UTF-8 array as `actions.json` in the current directory and run `kikidive act --target local:primary --actions "@actions.json" --observe-after --json` only after confirming the field has focus:

```json
[{"kind":"key","key":"Ctrl+A"},{"kind":"type","text":"Quarterly summary","submit":false}]
```

`--actions` also takes inline JSON. Use 1–128 ordered steps. Besides `click` (`x`, `y`, `button`, `count`), `type` and `key` (or `keys` array), use:

- `move`, `mouse_down`, `mouse_up` with a point; `drag` with `startX`, `startY`, `endX`, `endY` (local: left button only); `scroll` with `deltaX`, `deltaY` and optional point.
- `wait` and `hold_key` with `durationMs` (local maximum 10000; defaults 250 and 300 respectively); `hold_key` requires `key`. `release_all` releases held input. `clipboard_get` and `clipboard_set` (`text`) require a supporting remote provider, not local CLI input.

Local input attaches to or starts the resident service. `--observe-after` is opt-in; `--settle-ms` defaults to 180 before capture, and `--out` names the resulting PNG. Compare `execution`, `planned`, `executed`, `dry_run` when returned and inspect the actual PNG. A post-capture error can follow a successful action. Verify the destination before repeating any part.
