# Configuration Guide (`config.toml` v1)

Kiki Dive stores configuration in `~/.kikidive/config.toml` (with read-only fallback from legacy `deskdive.toml` and `~/.config/deskdive/{config,deskdive}.toml`, or pass `--config <FILE>` on any command). Secrets never belong in `config.toml`.

See the full annotated template in [`config.example.toml`](../config.example.toml).

## Why five roles (and why you only need one model)

Kiki Dive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice+screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `kikidive run`** |
| `decide` | Fast yes/no/choice answers (is this speech meant for the assistant, which candidate matches, did the screen change) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role, just like the default template in `config.example.toml`:

```toml
version = 1

[providers.shared]
kind = "deepseek-chat"
endpoint = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
credential_name = "work"
thinking = false

[routing]
speech = "disabled"
brain = { provider = "shared", model = "deepseek-chat" }
decide = "local"
motor = "direct"
verify = { provider = "shared", model = "deepseek-reasoner" }

[control]
model_timeout_secs = 60
action_block_enabled = false

[ui]
locale = "en"
hud_scale = 1.0
```

## Explicit model IDs (no hidden stale defaults)

Starting in `v0.4.0`, generic and local provider kinds do **not** silently inject hardcoded legacy model IDs. Set `model = "<your-model-id>"` explicitly (either on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, Kiki Dive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use either standard environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or Kiki Dive's owner-only credentials store (`~/.kikidive/env`, `chmod 600`; legacy `~/.config/deskdive/env` is read-only fallback). Manage saved keys in the Kiki Dive desktop Settings window or by editing `~/.kikidive/env` directly with `KEY=VALUE` lines; never put raw secrets in `config.toml`.

Local loopback endpoints (`127.0.0.1`, `localhost`) skip API keys unless you explicitly set `api_key_env` or `credential_name`.

## Execution modes, pacing, and HUD settings

Under `[control]`:
- `execution_mode`:
  - `"standard"` (default): runs every action directly. Nothing asks for approval, including confirmations a SkyDive model requests.
  - `"step_confirm"`: asks on the local desktop card before every action, and refuses the action when no card can be shown.
  - `"dry_run"`: plans and reports actions without touching the desktop (`executed = false`).
  - `"guide"`: observes and draws, and never sends mouse or keyboard input.
- `pacing`:
  - `"quick"`: minimal pause before clicking.
  - `"standard"` (default): balanced human-readable motion.
  - `"calm"`: adds a `300 ms` pre-click guard; any user pointer movement past the guard threshold (`3 px` observed on 2x macOS M4) cancels the click cleanly.

Under `[ui]`:
- `locale`: `"en"`, `"zh-cn"`, `"ja"`, `"ko"`, `"es"`, `"pt-br"`, `"ru"`
- `hud_style`: `"pill"`, `"companion"`, `"tray_only"`
- `hud_anchor`: `"top_left"`, `"top_right"`, `"middle_left"`, `"middle_right"`, `"bottom_left"`, `"bottom_right"`
- `hud_scale`: `0.5` to `3.0`

These preferences can be changed persistently in Kiki Dive Settings or by editing `~/.kikidive/config.toml` (when only legacy `deskdive.toml` exists, Kiki Dive reads it read-only and migrates its comments and custom keys into `config.toml` on first save), and temporarily overridden per command via `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, and `--skin`.

## The desktop app's settings

Kiki Dive changes these for you; they can be edited by hand too. An entry it
cannot use is named in the app, counts as its default, and stays in the file
until you change it.

- `[ui]`: `theme` (`"system"`, `"light"`, `"dark"`), `capsule_visible`, `capsule_style` (`"bar"`, `"orb"`), `speaker_muted` (answers are shown but not read out).
- `[ui.feedback]`: which clicks, keys and typing are shown on screen. `reduced_motion` shows them in place and only fades them.
- `[ui.plugins]`: `enabled_plugins`, and `active_ui_pack` for the colors of the built-in hints.
- `[skydive]`: `max_tool_result_bytes` limits what one tool call sends back to the model (`8192` when it is left out, `0` for the channel's own limit of `65536`).

## Optional local recording, watch, EOT, and provider timeouts

- `[recording]` (human-initiated only; never exposed to AI models or MCP):
  - `output_dir`: target directory for finalized MP4 files (defaults to `~/.kikidive/recordings`).
  - `include_hud`: `true` by default; `false` omits the HUD when supported by the OS recorder (on Windows without capture exclusion support, returns a clean unsupported error).
  - `max_disk_mb`: optional positive cap; old recordings are never auto-deleted (stops cleanly when full).
- `[watch]` (optional passive local-first monitor; holds zero desktop control authority):
  - `enabled`: `false` by default; `interval_ms` (default `2000`), `allow_remote` (`false`), optional `max_calls`, optional `condition`.
- `[control.speech_eot]` (optional external HTTP end-of-turn sidecar):
  - `enabled`: `false` by default; optional `endpoint`, `timeout_ms`, and `threshold` (`0.0` to `1.0`).
- Per-provider `[providers.<name>]` fields: optional `timeout_secs` (must be `>= 1`) and `vision_max_edge`.

## Network proxies

Model HTTP requests honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, including `http://`, `https://` and `socks5://` / `socks5h://` proxies. WebSocket model connections connect directly without env proxies. Connectivity probes used by `doctor` and `provider test` stay direct.

## Upgrading from legacy `deskdive.toml` and v0.3

Existing `v0.3` configs (`[profiles.*]` + string `[routing]`) and legacy `deskdive.toml` files continue to load read-only automatically. On the first save from Kiki Dive Settings or runtime settings updates, Kiki Dive writes `~/.kikidive/config.toml` (`version = 1`) preserving your existing comments and unknown custom keys while leaving the original `deskdive.toml` untouched as a backup. Once `config.toml` exists, it takes precedence over `deskdive.toml`.
