# Configuration Guide (`deskdive.toml` v1)

Kiki Dive stores its configuration in `~/.kikidive/deskdive.toml` and its owner-only secret file in `~/.kikidive/env`. The desktop app (`apps/kiki-dive`) provides graphical settings pages for these files, and `kikidive` CLI commands accept `--config <FILE>` to load a specific TOML file. The legacy directory `~/.config/deskdive/` is still read as a fallback when the new location has no file, so existing setups keep working. Secrets never belong in `deskdive.toml`.

See the full annotated template in [`deskdive.example.toml`](../deskdive.example.toml).

## Why five roles (and why you only need one model)

Kiki Dive separates desktop automation into five independent roles under `[routing]`:

| Role | What it does | Built-in default (no model needed) |
| --- | --- | --- |
| `speech` | Turns voice into text or forwards realtime audio | `"disabled"` (or `"passthrough"` for realtime voice+screen models) |
| `brain` | Reads the goal and screenshot, plans the next step | **Required for standalone `kikidive run`** |
| `decide` | Fast yes/no/choice answers (is this speech meant for the assistant, which candidate matches, did the screen change) | `"local"` (built-in deterministic rules) |
| `motor` | Translates a target into pointer coordinates | `"direct"` (direct coordinates, zero CUDA) |
| `verify` | Checks whether an action changed the expected screen/window state | `"os"` (instant OS predicate checks, zero CUDA) |

You can reuse one provider across multiple roles and override `model` per role, just like the default template in `deskdive.example.toml`:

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

Kiki Dive does **not** silently inject hardcoded legacy model IDs for generic and local provider kinds. Set `model = "<your-model-id>"` explicitly (either on `[providers.<name>]` or per role inside `[routing]`) for:

- `openai`, `openai-compat`, `openai-compatible`, `openai-responses`
- `anthropic`
- `gemini-http`
- `ollama`
- `openai-transcribe`
- `cerebras`
- `sglang-omni`, `openai-grounding`

If `model` is omitted on these kinds, Kiki Dive returns a configuration error. Official single-protocol endpoints keep aligned defaults: `deepseek-chat` -> `deepseek-chat`, `gemini-live` -> `gemini-4-live`, and `qwen-omni-realtime` -> `qwen3.8-omni-flash-realtime`.

## Storing API keys privately

Use either standard environment variables (`DEEPSEEK_API_KEY`, `GEMINI_API_KEY`, `DASHSCOPE_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`) or Kiki Dive's owner-only credentials store (`~/.kikidive/env`, `chmod 600`; `~/.config/deskdive/env` is read as a legacy fallback). Add, view or copy saved keys in the desktop app's settings pages, or edit `~/.kikidive/env` directly by hand. Saved keys are never printed into `deskdive.toml` or redacted diagnostic exports.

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
- `hud_style`: `"pill"`, `"companion"`, `"tray-only"`
- `hud_anchor`: `"top-left"`, `"top-right"`, `"middle-left"`, `"middle-right"`, `"bottom-left"`, `"bottom-right"`
- `hud_scale`: `0.5` to `3.0`

Change these preferences persistently in the desktop app's settings pages or by editing `deskdive.toml`; `kikidive` commands override them for a single invocation via `--locale`, `--hud-style`, `--hud-anchor`, `--hud-scale`, and `--skin`.

## The desktop app's settings

The Kiki Dive desktop app changes these for you; they can be edited by hand too. An entry it
cannot use is named in the app, counts as its default, and stays in the file
until you change it.

- `[ui]`: `theme` (`"system"`, `"light"`, `"dark"`), `capsule_visible`, `capsule_style` (`"bar"`, `"orb"`), `speaker_muted` (answers are shown but not read out).
- `[ui.feedback]`: which clicks, keys and typing are shown on screen. `reduced_motion` shows them in place and only fades them.
- `[ui.plugins]`: `enabled_plugins`, and `active_ui_pack` for the colors of the built-in hints.
- `[skydive]`: `max_tool_result_bytes` limits what one tool call sends back to the model (`8192` when it is left out, `0` for the channel's own limit of `65536`).

## Optional local recording, watch, EOT, and provider timeouts

- `[recording]` (human-initiated only from the desktop app or the separately built root `deskdive` terminal console; never exposed to AI models or MCP):
  - `output_dir`: target directory for finalized MP4 files (defaults to `~/.kikidive/recordings`).
  - `include_hud`: `true` by default; `false` omits Kiki Dive's HUD when supported by the OS recorder (on Windows without capture exclusion support, returns a clean unsupported error).
  - `max_disk_mb`: optional positive cap; old recordings are never auto-deleted (stops cleanly when full).
- `[watch]` (optional passive local-first monitor; holds zero desktop control authority):
  - `enabled`: `false` by default; `interval_ms` (default `2000`), `allow_remote` (`false`), optional `max_calls`, optional `condition`.
- `[control.speech_eot]` (optional external HTTP end-of-turn sidecar):
  - `enabled`: `false` by default; optional `endpoint`, `timeout_ms`, and `threshold` (`0.0` to `1.0`).
- Per-provider `[providers.<name>]` fields: optional `timeout_secs` (must be `>= 1`) and `vision_max_edge`.

## Network proxies

Model HTTP requests honor `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` (and lowercase variants) plus `NO_PROXY`, including `http://`, `https://` and `socks5://` / `socks5h://` proxies. WebSocket model connections connect directly without env proxies. Connectivity probes used by `kikidive doctor` and the desktop app's connection test stay direct.

## Upgrading from v0.3

Existing `v0.3` configs (`[profiles.*]` + string `[routing]`) still normalize and load automatically. If you want to convert the file to `version = 1` cleanly, save a private backup and rewrite the provider and role sections by hand against [`deskdive.example.toml`](../deskdive.example.toml). The desktop app's settings pages show the configuration it actually resolved; check them after editing.

Configuration keeps its historical names (`deskdive.toml`, `DESKDIVE_*` and `RUSTCUA_*` environment variables) for compatibility; see the [Kiki Dive repository](https://github.com/X-T-E-R/kiki-dive) for the current code and examples.
