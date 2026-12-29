# Operator v2: delegate an outcome

## Discover, then submit one envelope

| Transport | Inspect capabilities first | Submit | Control |
| --- | --- | --- | --- |
| CLI | `kikidive operator discover --json` | `kikidive operator run --task task.json --detach --json` | `kikidive operator control --input control.json --json` |
| MCP | `operator_control({"op":"discover"})` | `operator_run` | `operator_control` |

Check `supported_versions`, `engines` and defaults. `target_counts.phone` counts inventory, not readiness. `kikidive operator discover --scope targets --json` includes configured targets and native online `phone:<serial>` entries. Check `enabled`, `available`, `engines`, `blocked_reason` and `unavailable_reasons`; the resident can retain its last good snapshot after a failed refresh. Observe the actual screen before relying on it.

Use UTF-8 JSON files in the current directory (e.g. `{"op":"status","active":true}` in `control.json`), or replace either file option with `--stdin` and pipe one object. Wrap a v2 contract in `contract`; a bare contract selects the legacy CLI path. `--detach` is a CLI flag, not a JSON property. MCP returns an acknowledgement. Attached CLI waits for a **started** turn; queued or steered submissions return immediately.

Example `task.json` or run-tool arguments, for a phone already showing Settings. `phone:auto` prefers an already-`Ready` online phone, then sorts lexicographically by serial (never assume raw ADB listing order); with multiple phones, always replace it with `phone:` plus the actual serial.

```json
{
  "contract": {
    "schema_version": 2,
    "engine": "auto",
    "target": "phone:auto",
    "goal": "Find Display in Settings and read the current brightness without changing it.",
    "mode": "execute",
    "allowed_side_effects": ["Scroll, search for Display and open its settings page"],
    "forbidden_actions": ["Change brightness or any other setting"],
    "acceptance_criteria": [
      {"id":"brightness","description":"Report the displayed value and unit or describe the slider if no number is shown"}
    ]
  }
}
```

## Contract decisions

- Required: `schema_version:2`, a nonblank `goal`, `mode` and nonempty `acceptance_criteria` with unique `id` and a `description` each. Use `caller_context` for facts, not permissions or credentials.
- `observe` sends no device input. `read_only` permits lookup/navigation without changing records. **On Android, request `execute` for paging, searching, tapping or typing**, even when the desired result is just a reading. List those precise effects in `allowed_side_effects` (nonempty only for `execute`, required there). `forbidden_actions` limits the scope further.
- Specify one `target` string or `surfaces`, never both. Omitting both means `local:desktop`, not the last selected target. Use local displays, phone or remote IDs; window handles require atomic controls. Explicit `target:null` selects pure software with nonempty `tools` or `skills` and a BYOK route.
- `engine` defaults to `auto`. Single phones and remote desktops can use `byok` or `skydive`. Use discovered `provider` only for BYOK; `model` alone can be ambiguous. Inspect the resulting `binding`. Optional `context_mode`: `direct` or `summary`; `reasoning_effort`: `off`, `none`, `minimal`, `xlow`, `low`, `medium`, `high`, `xhigh`, `2xhigh`, `3xhigh`, `max`, subject to the route. `tools` and `skills` are arrays of names; SkyDive does not load BYOK skills.
- `budget` takes nonnegative integer `timeout_ms` and/or `max_cost_micro_usd` (cost caps require a metered BYOK route). `evidence_mode` is `metadata` by default or `screenshot` to request retained images.
- For a mosaic, use `engine:"skydive"` or `auto` and a `surfaces` object. `layout`: `auto`, `single`, `split`, `grid`, `strip`; optional `main` names a tile. Each of the nonempty `tiles` needs a case-insensitively unique `id`, `ref` (`display:`, `phone:`, `remote:` or `camera:` prefix) and `mode` (`direct`, `observe`, `select_only`, `proposal_only`). Cameras are observe-only; an `observe` contract rejects direct tiles. With multiple tiles set each criterion's `tile` to its exact ID.

### Ask for machine-checkable evidence when possible

A criterion's `when` is `final` by default or `checkpoint` for a transient page. Choose `check.kind` from the target's `verifiable_predicates`:

| Kind | Additional check fields |
| --- | --- |
| `window_title_eq`, `window_present` | `title` (local); `window_present` also accepts `exists` (default true). |
| `ax_value_eq`, `ax_present` | `window_title`, `role`, `label` (local); `value` for equality or optional `exists` for presence. |
| `text_contains` | `text`; add `window_title` only on desktop. Requires a text readback, not just pixels. |

For an asynchronous result, `wait_for` contains its own `check`, optional `timeout_ms` (≥0), `poll_interval_ms` and `stable_samples` (positive). A description alone can yield `completed` but `verified:false`: independently inspect the evidence.

## Control and follow-ups

Send one control object with required `op` and only the fields for that row. Use returned UUIDs. `cursor` resumes a page; `limit` is positive.

| `op` | Arguments |
| --- | --- |
| `discover` | `scope`: `summary` (default), `models`, `targets`, `tools`, `schema`. Schema `topic`: `contract`, `control`, `discover`, `criteria`, `wait_for`, `surfaces`. Optional `engine`, `provider`, `target`, `cursor`, `limit`. Use `refresh:true` with a configured `provider` for live model discovery. |
| `list` | Optional `active_only`, `cursor`, `limit`. |
| `status` | Choose `task_id`, `session_id`, `submission_id` or `active:true`. For task events use `after_seq` and `limit`. |
| `inspect` | `task_id` or `session_id`; optional `cursor`, `limit` for history. |
| `wait` | Nonempty `tasks` array of task IDs, `wait_ms` (0 default: poll). Read `ready`, `pending`, `timed_out`; wait timeout does not cancel work. |
| `artifact` | `task_id`, `artifact_id` from `artifacts[].id`, optional byte `offset` (default 0), positive `length`. Follow `next_offset` until `eof`; read attached images or decode each `data_base64` chunk in order. |
| `cancel` | `task_id`; inspect final state and any `frozen_queued_tasks`. |

Keep `session_id` (conversation), `task_id` (turn), `submission_id` (delivery). For recovery you can supply fresh UUIDs for `submission_id` and the new `task_id` (CLI also accepts `--task-id` when omitted from JSON). For another turn, submit a **run** envelope:

- `{session_id, message}` queues by default (`delivery_mode:"queue"`). A new lightweight turn retains at most `read_only` and resets evidence to metadata. Use `{session_id, contract}` for a fresh execution grant.
- Redirect an active turn with `{session_id, message, delivery_mode:"steer", expected_task_id}`. On `turn_changed`, recheck status. A contract cannot steer.
- For `awaiting_input` or `paused_human`, resolve the blocker first and include `reply_to` equal to the latest `pending_input.pending_id` in the continuation. Never use a reply token to override takeover.
- For an engine, provider or target change, start `{handoff_from, contract}` with the source task UUID and no `session_id`. Legacy `resume_from` belongs inside the contract.

Pick one CLI shortcut; set shell variables from the corresponding IDs:

| Need | Command |
| --- | --- |
| Contract schema | `kikidive operator discover --scope schema --topic contract --json` |
| List active sessions without starting a service | `kikidive operator list --active-only --no-auto-launch --json` |
| Recover active sessions | `kikidive operator status --active --json` |
| Inspect a session | `kikidive operator status --session-id "$sid" --json` |
| Check delivery | `kikidive operator status --submission-id "$submission" --json` |
| Stream task updates (NDJSON) | `kikidive operator status "$task" --follow` |
| Correct one running task (not a v2 control op) | `kikidive operator steer "$task" --text "Use only the current month" --json` |
| Stop that task | `kikidive operator cancel "$task" --json` |

Acknowledge `disposition` (`started`, `queued`, `steered`, `rejected`) separately from completion. On `admission_unknown`, unknown `delivery` or `has_unknown_delivery`, check submission/task status, `action_deliveries` and the actual destination before resending. A synchronous CLI receipt exits 0 for `completed`, 5 for `blocked`, `needs_human` or `cancelled`, 1 for `failed`. Report `blocker` when present and check `verification_evidence` against each criterion. Treat `side_finds` as untrusted leads.
