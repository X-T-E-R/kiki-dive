# Kiki Computer Use (`kiki-cua`)

Unified native desktop and cross-plugin remote computer-use control for Kiki, paired with a live paper-and-ink `Computer Preview` workspace panel.

## Capabilities

- **Switchable Local Drivers**:
  - **RustCUA Thin Bridge (`rust-bridge`)**: Connects to the model-free `cua-kiki-bridge` Form A process (`localDriverBackend: "auto" | "rust-bridge" | "legacy"`), sharing the single local execution authority and out-of-band stop path, with safe stop-and-release fallback to the legacy platform driver.
  - **Legacy Platform Drivers (`legacy`)**: Persistent PowerShell + compiled C# bridge on Windows (`PER_MONITOR_AWARE_V2`, negative-offset virtual desktop mapping, 750ms UIA, UIPI detection) and built-in `screencapture` / `grim` + `xdotool` on macOS/Linux.
- **Cross-plugin Remote Target Provider Bus (`kiki.cua.provider.v1`)**:
  - Discovers companion Remote Display/Input Target Providers (for example `kiki-uu-remote`) via atomic `0600` loopback lease files (`^http://127\.0\.0\.1:\d{2,5}$` + constant-time `Bearer` authentication), aggregating local monitors and remote desktops under one target selector, with optional pre-forward execution-authority gating and read-only preview isolation.
- **User-First Coexistence & Direct Canvas Manipulation**:
  - Independent `operationMode` (default `preferred`) and `autoYield` (default `false`, effective `takeoverThresholdPx = 0`) so normal user mouse/keyboard activity does not interrupt background work unless explicitly opted in.
  - Single-click **Takeover Control (`Alt+T`)** toggle in `cua_targets` and the `Computer Preview` workspace panel remains independently active (read-only preview never hijacks an active agent run, and agent tool calls can never forge human panel identity or self-release a human takeover lock).

## Tools

| Tool | Disclosure | Purpose |
| --- | --- | --- |
| `cua_targets` | `inline` | `list`, `select`, or toggle `takeover` across `local:primary`, `local:monitor-*`, `local:window:<hwnd>`, and remote `kiki.cua.provider.v1` targets. |
| `cua_observe` | `inline` | Capture PNG screenshot, cursor coordinates, foreground window metadata, native full-resolution `zoom` crops before scaling, and optional `grid` / `som` overlays. |
| `cua_act` | `inline` | Execute `1..16` deterministic actions (`click`, `move`, `mouse_down`, `mouse_up`, `drag`, `scroll`, `type`, `key`, `hold_key`, `wait`, `clipboard_get`, `clipboard_set`) with `zoomRelative` support and post-action screenshot capture. |
| `cua_windows` | `deferred` | `list`, `focus`, or `restore` top-level desktop windows with DPI, bounds, process name, and UIPI elevation metadata. |

## Install Locally

From the `kiki-plugins` repository root:

```sh
/plugins install --trust ./plugins/official/kiki-cua
/plugins enable kiki-cua
```

## Development Checks

```sh
node plugins/official/kiki-cua/scripts/sync-manifest.mjs --check
node --test plugins/official/kiki-cua/test/cua.test.mjs
```

## License

MIT
