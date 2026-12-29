# SkyDive live sessions

Use `skydive connect` when the user wants a real-time session, not a bounded task receipt. It streams selected views and can capture audio according to settings. Check the intended screens and microphone/system audio first. `--headless` hides the HUD; it is not a mute switch.

## Prepare the route

- **Android:** `adb devices -l` must show the intended serial as `device`. Check `scrcpy --version` and the matching `scrcpy-server` for H.264 streaming. A missing/broken stream may degrade to slower ADB screenshots. For a phone tile enable `android_device = true` under `[tools.permissions.skydive]`; for BYOK phone tasks use `[tools.permissions.chat]`. Omitted permission entries default to allowed.
- **Access:** use the desktop settings or `~/.kikidive/config.toml`. In `[skydive]`, `access_method = "local_oauth"` (default) pairs the direct service with `SKYDIVE_OAUTH_TOKEN`; `RUSTCUA_SKYDIVE_DIRECT_ENDPOINT` overrides the direct URL. For `access_method = "relay"`, set `enabled = true` under `[ui.skydive_gateway]`, with the actual HTTPS `base_url` and `key_env` (default name `CPR_SKYDIVE_CLIENT_KEY`). A blank relay base leaves a placeholder. Keep secrets in the credential store or environment, not in TOML, URLs or arguments.
- **Media:** `--media-mode direct` or `--media-mode cpr_relay` overrides the WebRTC path, not authentication. Omit for configured behavior.

`kikidive skydive status --json` reports `default_endpoint`, `credential_env`, `credential_present` and local `service` status. Check the resolved pair before connecting. `kikidive doctor --no-hud --json` can probe `POST /realtime/sd`; neither check proves a WebRTC session opened.

`kikidive skydive usage --json` (account), `kikidive skydive tbo --json` (primary selection), `feedback` and `connect` use the same configured route. On those commands `--endpoint` overrides the base URL, not the credential source. `usage --local-ledger` reads local data instead.

To submit feedback, use `kikidive skydive feedback --cause thumbs_down --description "<message>" --json` with the intended message and rating (`thumbs_up` or `thumbs_down`). `--session-id` and `--share-email` are optional.

## Choose one canvas

Replace `<serial>` with the actual ADB serial. For the only online phone, `phone:auto` is shorthand. Launch **one** session:

| View | Command |
| --- | --- |
| Phone alone | `kikidive skydive connect --surfaces "phone:<serial>"` |
| Main display and phone | `kikidive skydive connect --surfaces "display:primary,phone:<serial>"` |

Use `display:primary` in surface lists, not the single-device ID `local:primary`. For a remote tile prefix its canonical target with `remote:`. Use `--surface-plan` with a JSON plan instead of `--surfaces` for custom layouts. Optional `--prompt` sets an initial instruction, `--model` overrides the configured model and `--timeout-secs` bounds session duration. For a machine-readable close summary add `--json` and inspect `session_id`, `frames_pushed`, `commands_failed`, `commands_skipped` and `close_reason`.

Verify the changed field or receipt **in the intended tile**. Recheck tile identity and keyboard focus after rotation, reconnect or layout changes. A successful handshake and moving frames do not prove input took effect.

## Visual history vs trace replay

- `kikidive history` is read-only visual review.
- `kikidive skydive replay <trace.jsonl>` defaults to **live re-execution** (`dry_run = false`) and sends real E1 desktop input for valid single-screen recordings (`--no-sleep` and `--headless` do **not** make it read-only). For safe read-only offline inspection, always pass `--dry-run --no-sleep`.
