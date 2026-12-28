# Connect a stdio MCP client

Print one launcher and merge its server entry into the client configuration. Printing does not start a server.

| Client | Command | Destination |
| --- | --- | --- |
| Generic (default) | `kikidive mcp --print-config` or `kikidive mcp --print-config --client generic` | JSON `mcpServers` |
| Claude Code | `kikidive mcp --print-config --client claude` | `.mcp.json` |
| Cursor | `kikidive mcp --print-config --client cursor` | `.cursor/mcp.json` |
| Codex | `kikidive mcp --print-config --client codex` | `~/.codex/config.toml`, TOML `[mcp_servers.kiki-dive]` |

JSON uses `mcpServers.kiki-dive` with `type:"stdio"`. In both formats `command` is the executable path and `args` is an array starting with `mcp`. Keep paths with spaces intact. The printer forwards `--config` (made absolute), `--ipc-endpoint`, `--headless` and `--no-auto-launch` into `args`, not `--print-config` or `--client`.

Let the client launch `kikidive mcp` over stdin/stdout. It attaches to or starts the resident by default. `--headless` suppresses the HUD on auto-launch; `--no-auto-launch` requires an existing resident. Match any explicit configuration and IPC endpoint to the resident. Check `tools/list` after initialization; use the client's namespace, not Kiki's plugin prefix.

## Desktop: one observed envelope, one action

- Call `desktop_observe({})`. The text block carries JSON metadata including `bounds`, `monitors`, `active_window`, `observation_id` and `envelope`; inspect the JPEG image block too. Optional arguments: `monitor_id`, `max_size:[width,height]`, `roi:{x,y,width,height}` in virtual desktop pixels, `since_observation_id` from this connection (unchanged frames may omit the image).
- Pass the **returned** `envelope` unchanged to `desktop_act` with one `action` or one `update`. No plugin `actions` array or `targetId`. Example **value of `action` only**, if the confirmed target lies at the full source center:

```json
{"click":{"target":{"point":{"x":0.5,"y":0.5}},"button":"left","count":1}}
```

Points are **0–1 over the full source**, even after `roi`. To convert a point from the crop, first map it into virtual desktop pixels, then subtract the source origin and divide by the source dimensions. For a chord use `{"key":{"chord":["Ctrl","A"]}}`; `{"text":"hello"}` types literal text. Observe again after acting. Guide blocks input, DryRun plans only and StepConfirm awaits the person's decision.

- `overlay_annotate` with `shapes:[]` clears annotations. `session_status` inspects state. `session_resume` only checks whether control resumed. `session_stop` stops automation and releases held input.

## Delegated devices

When the resident advertises Operator, look for `operator_control` and `operator_run` in addition to the six desktop tools. Call `operator_control({"op":"discover"})` first. Send `operator_run` a v2 envelope with `contract` for a phone, remote desktop, local display or mosaic. Track the returned task with `operator_control`, not `desktop_act`. Check `isError`, structured output and the final receipt. Six tools alone do not establish Operator readiness.
