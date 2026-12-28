# Operator v2: delegate an outcome

## Discover, then submit one envelope

Call `dive_control({"op":"discover"})` first and let it finish starting a cold service. Check `supported_versions`, `engines` and defaults. `target_counts.phone` counts inventory, not readiness. Use `scope:"targets"` for configured targets and native online `phone:<serial>` entries. Check `enabled`, `available`, `engines`, `blocked_reason` and `unavailable_reasons`; a failed refresh can leave a previous snapshot. Use `scope:"models"` and `scope:"tools"` for configured names.

Submit `dive_run` with a `contract`. Top-level options: `detach:true` for a handle instead of waiting (default false), `configPath` for the matching service configuration, `taskId` and `submission_id` for recovery. Only a **started** turn waits for a receipt; queued or steered submissions return immediately.

Example `dive_run` arguments for a phone already showing Settings. Use `phone:auto` only when the first online ADB device is the intended one; otherwise replace it with `phone:` plus the actual serial.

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
| `status` | Choose `task_id`, `session_id`, `submission_id` or `active:true`. In Kiki, keep task status bare: adding `after_seq` or `limit` to `task_id` selects v1 event paging. |
| `inspect` | `task_id` or `session_id`; optional `cursor`, `limit` for history. |
| `wait` | Nonempty `tasks` array of task IDs, `wait_ms` (0 default: poll). Read `ready`, `pending`, `timed_out`; wait timeout does not cancel work. |
| `artifact` | `task_id`, `artifact_id` from `artifacts[].id`, optional byte `offset` (default 0), positive `length`. Follow `next_offset` until `eof`; read attached images or decode each `data_base64` chunk in order. |
| `cancel` | `task_id`; inspect final state and any `frozen_queued_tasks`. |

Keep `session_id` (conversation), `task_id` (turn), `submission_id` (delivery). The plugin uses `taskId` when preallocating a task in `dive_run`, but `task_id` in `dive_control` and receipts. For another turn, use `dive_run`:

- `{session_id, message}` queues by default (`delivery_mode:"queue"`). A new lightweight turn retains at most `read_only` and resets evidence to metadata. Use `{session_id, contract}` for a fresh execution grant.
- Redirect an active turn with `{session_id, message, delivery_mode:"steer", expected_task_id}`. On `turn_changed`, recheck status. A contract cannot steer.
- For `awaiting_input` or `paused_human`, resolve the blocker first and include `reply_to` equal to the latest `pending_input.pending_id` in the continuation. Never use a reply token to override takeover.
- For an engine, provider or target change, start `{handoff_from, contract}` with the source task UUID and no `session_id`. Legacy `resume_from` belongs inside the contract.

## Settle the task

Acknowledge `disposition` (`started`, `queued`, `steered`, `rejected`) separately from completion. On `admission_unknown`, unknown `delivery` or `has_unknown_delivery`, check submission/task status, `action_deliveries` and the actual destination before resending. Read the synchronous receipt or `task.receipt` from task status. Check `verification_evidence` against each criterion. Report `blocker` for incomplete work and keep `side_finds` separate as untrusted leads.

## Recognize older requests

- A v1 `contract` has `schema_version:1`. Legacy `dive_control` accepts `op:"steer"` with `task_id`, nonblank `text` and optional `submission_id`. Use the run envelope for v2 steering.
- Legacy `dive_run({prompt})` is not an Operator fallback. Its optional `configPath`, `headless` (true), `timeoutMs` (1000–600000, default 180000), `reasoningEffort` (the efforts above except `minimal`), `observeAfter` (true) and `targetId` belong to that invocation. `targetId` selects only the post-run observation. Never mix prompt-only fields with Operator arguments.
