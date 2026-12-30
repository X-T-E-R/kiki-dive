# Troubleshoot by the first failing step

## 1. Shell cannot find the CLI

Both `install.ps1` (Windows) and `install.sh` (macOS/Linux) default to `~/.kikidive/bin` (`%USERPROFILE%\.kikidive\bin`; override via `KIKIDIVE_INSTALL_DIR`). If the full path works, set `$env:Path = "$HOME\.kikidive\bin;$env:Path"` in PowerShell or `export PATH="$HOME/.kikidive/bin:$PATH"` in Git Bash, macOS or Linux for this shell. Give a GUI-launched MCP host the absolute executable path; it may not inherit the shell's `PATH`.

| Shell | Locate | Probe the usual install directly |
| --- | --- | --- |
| Windows PowerShell | `Get-Command kikidive -All` | `& "$HOME\.kikidive\bin\kikidive.exe" --help` |
| Windows Git Bash | `type -a kikidive` | `"$HOME/.kikidive/bin/kikidive.exe" --help` |
| macOS / Linux | `command -v kikidive` | `"$HOME/.kikidive/bin/kikidive" --help` |

In Kiki set `cliBinaryPath` to the standalone `kikidive` CLI (`apps/kiki-dive-cli`), not the desktop app or `bridgeBinaryPath`. An older build may still print `rust-cua` in help. Check `kikidive operator --help` for the actual subcommands.

## 2. Is the service cold or incompatible?

Start with `kikidive doctor --no-hud --json` and `kikidive daemon status --json`. Windowless doctor skips the desktop capture/HUD test. Read `checks[].detail`: `resident_daemon` can be marked `ok` even when **offline**. Online, check the host kind, PID, version, Operator versions, device IPC and executable.

| First failure | Next move |
| --- | --- |
| `service_unavailable` (daemon status can say `unavailable`) | Check the endpoint. With no live owner, use `kikidive daemon start --json` or `kikidive daemon start --headless --json`. Both start a trayless, windowless background service. Recheck status. For a supervised foreground process use `kikidive daemon run --headless`. |
| `operator_unavailable` or older `tool not found` | Check whether the running host advertises Operator. Updating the CLI alone won't replace an old embedded service. |
| `operator_v2_unsupported` | The host lacks v2. Look for **2** in `status.operator_versions`; singular `operator_version:1` can coexist with v2. |
| `invalid_request` or malformed parameters | Check the schema and arguments. A parameter error alone does not identify an old host. |
| `admission_unknown` or interrupted write | Check submission/task status and the destination before retrying. Don't restart and replay. |

Kiki Dive plugin 0.2.0 (`integrations/kiki-dive`, distinct from `kiki-dive-cli` `0.6.0`, `kiki-dive-runtime` `0.4.1`, and `kiki-dive` desktop app `0.6.0`) can start the headless service for explicit `dive_control` or Operator `dive_run` calls. On pre-admission `service_unavailable`, the plugin shares its `daemon start` attempt across calls with the same binary, endpoint and config. Passive session and takeover checks only attach. Let the first `discover` finish before parallel calls: CLI fallback can also start the service. On `store_locked`, check the running owner instead of launching again.

To identify the owner, inspect `status.host_kind` (`desktop_gui` or `cli_daemon`), `status.host_exe` and `status.instance.pid`. On Windows: `$s = (kikidive daemon status --json | ConvertFrom-Json).status; Get-Process -Id $s.instance.pid`. After active work finishes, quit an obsolete `kiki-dive.exe` from the tray or stop an idle standalone daemon with `kikidive daemon stop --json`. Verify the old owner is gone, start the updated app or matching CLI daemon, reconnect MCP and refresh `tools/list`. Recheck `kikidive operator discover --json` and `kikidive operator status --active --json`.

For `config_mismatch`, compare `status.config_path` with `--config`. **`~/.kikidive/config.toml`** is the primary settings file (`KIKIDIVE_HOME` overrides the directory). If only `deskdive.toml` exists, settings read it without editing it. The first save migrates its contents into `config.toml`, preserving comments and unrelated keys. If doctor and SkyDive disagree, pass the same absolute `--config` path to the service and clients once the file exists. Never overwrite a file that failed to load.

## 3. Android absent or slow

- `adb devices -l`: require `device`, not `offline` or `unauthorized`. Unlock, authorize debugging and reconnect as needed. Match the serial; with multiple phones use `phone:<serial>` rather than auto-selection.
- Compare `kikidive targets list --json`, `kikidive operator discover --scope targets --json` and Kiki `dive_targets({"action":"refresh"})`. All expose native online `phone:<serial>` IDs. Check `discovery_warnings`, `unavailable_reasons` and `discoveryWarnings` respectively; a stale snapshot can survive an adapter failure. Check `android_device` under `[tools.permissions.chat]` (BYOK) or `[tools.permissions.skydive]` (live).
- In doctor read `android_adb`, `android_scrcpy` and `android_phones` details. Zero phones can still be `ok`. Use `--all-routes` to include disabled Android checks and inactive routes. Direct ADB screenshots can work without device IPC; phone `act` and takeover `on`/`off` need the resident. Recheck `status.device_ipc_endpoint` and the original serial.
- `scrcpy --version` checks the executable. Release archives and desktop packages bundle `assets/scrcpy-server-v4.0.jar` directly beside the executable (`<exe_dir>/assets/scrcpy-server-v4.0.jar`), and you can also override it via `DIVE_SCRCPY_SERVER_PATH`, `KIKI_SCRCPY_SERVER` or `SCRCPY_SERVER_PATH`. ADB screenshot fallback can still work when smooth streaming fails.

## 4. SkyDive won't connect

| Symptom | Check next |
| --- | --- |
| HTTP 401/403 | An unauthenticated doctor `skydive_gateway_route` probe can mark this **reachable**. On an authenticated call, check `skydive_unauthorized` against `default_endpoint` and `credential_env` from `kikidive skydive status --json`. Renew direct sign-in or correct the relay key reference. `skydive_credential_missing` means no usable local credential was found. |
| HTTP 405, `skydive_request_failed` | The bootstrap is `POST /realtime/sd`. Check relay base URL and proxy method/path routing. Don't append the operation path twice or use a chat-completions endpoint. |
| `skydive_connect_timeout` waiting for `session.created` or `skydive_connect_failed` | Read `stage`, `ice`, `pc`, `dtls`, `sctp`, `dc`, `selected_pair` and `next_step` in the WebRTC diagnostic. `[skydive]` `session_created_timeout_ms` (default 8000 ms) is distinct from the overall `--timeout-secs`. |

No ICE pair: check candidate counts, UDP return path and relay. ICE connected but DTLS failed: check handshake and fingerprint. DTLS connected but data channel closed or stuck: check the peer, SCTP and DC0. Channel open without `session.created`: check gateway forwarding and the first inbound event for an upstream error or session close.

To capture an intended live reproduction, append `--record-trace dive-probe.jsonl` to the same connect command in a writable directory with a fresh filename. Look for `dive-probe.jsonl` and `dive-probe.manifest.json` there; early failures can precede recorder startup. Read `rtc.handshake` events for `stage`, `diagnostics` and the failure `next_step`. Keep the error and timestamps. Review traces for private content before sharing. For read-only offline inspection always pass `--dry-run`: `kikidive skydive replay dive-probe.jsonl --dry-run --no-sleep` (without `--dry-run`, `skydive replay` re-executes real E1 desktop input even with `--no-sleep` or `--headless`).

## 5. Input missed or stopped

- `human_takeover_active` or `emergency_stop_latched`: **zero retries**. Yield until the person releases control and the device is available; observe again. `uipi_elevated_window`: Windows blocked input into an elevated window. Report the window and process; let the person handle it or use a non-elevated instance.
- `target_busy` / `desktop_busy`: inspect the owning task, don't compete for input. `target_unavailable`, `target_not_found` or `target_offline`: check the provider, restore the session and reobserve the same ID.
- `stale_observation` or `stale_zoom_context`: discard the old point and guard. Reobserve the same target, crop before scaling, and recompute from the new image. Plugin: latest `screenshotId` plus `zoomRelative:true` for a crop; CLI: matching `--zoom` then `--zoom-relative`. Both default to 0–1000, not physical pixels. MCP desktop uses 0–1 over the **full** source. Do not multiply by OS DPI.
- Missing post-action image, timeout or uncertain delivery: inspect the destination and executed prefix before any retry. For ordinary misses check focus, overlays and loading, then change the locator. Stop after three interactions without progress on the same subgoal; report the last observed state and blocker. Never use those attempts to repeat an uncertain write.
