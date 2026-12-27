# WU-0.1 Verification Evidence (`C1` Contract & `E1` Headless Core Service)

- **Host**: Windows `x86_64` (`rustc 1.99.1 (58cf8f9c3 2026-10-13)`, `cargo 1.99.1 (5f94df478 2026-08-27)`)
- **Base Donor Commit**: `donors/DeskDive` @ `83eb2ae4b345e237af459d67cc2fa426b4d9b6b4` (unmodified)
- **Branch**: `integration` (`workspace/`)
- **Milestone A Commit**: `80e4a117cba0a3b48edf76cf21782dc5c5afc784`
- **Milestone B Initial Commit**: `c8cc3e30003fc5959b1738905bad0df193b3af0a`
- **R1 Commit**: `4d7337379c210bf7c372267f5f9e945c741d49b1` (R2 unified service + boundary fixes committed on top)

## Artifacts

| File | Scope | How Generated |
|---|---|---|
| `e1_samples.json` | Real Named Pipe `E1` lifecycle: default `preferred` + `auto_yield=false` status, JPEG `Observe`, individual `ClientIdentity` lease isolation (same `GrantOwner::Cli` class rejected on `AcquireLease`/`ReleaseLease`/`Submit`), continuous physical input (1/48/160 px motion, scroll, click, keys, single Escape) non-interruption, ordinary release + TTL expiry rejection, high-priority `Stop` preempting blocked `apply` + 32 queued normal requests (returning full `Stopped(StopReport)` with `latched_epoch=2`, `applied_prefix`, `in_flight_unknown`, `cleanup_confirmed`), stale pre-stop lease AND stale pre-stop `observation_id` rejection after `Resume`, fresh `Observe` + monitor disconnect recovery with `auto_yield=false`, and incompatible protocol v99 rejection | `RUSTCUA_WRITE_EVIDENCE=1 cargo test --no-default-features --test wu_0_1_e1 -- --nocapture` |
| `dual_process_arbitration.json` | Real dual-process arbitration with distinct config directories (`cfg-process-a` vs `cfg-process-b`) contending on the same `InputDomain` lock automatically acquired by `CoreControlHandle::start`: Process B receives `ClaimError::Busy` while Process A holds the domain, cross-process Named Pipe `Status` returns Process A PID & `operation_mode=preferred`/`auto_yield=false`, cross-process `Shutdown` cleanly releases the lock, and Process B subsequently acquires the domain | `RUSTCUA_WRITE_EVIDENCE=1 cargo test --no-default-features --test wu_0_1_e1 -- --nocapture` |

## Deterministic Regression Coverage (`tests/wu_0_1_e1.rs`)

- **W01-01**: `w01_01_core_start_enforces_domain_claim_without_bypass` (Form A & B) + `form_b_r1_regressions::w01_01_form_a_and_form_b_share_domain_lock_and_reject_incompatible_frames` (Form B: bidirectional Form A ↔ Form B arbitration on shared `InputDomain` lock, plus live `CoreLocalIpcClient` native interoperability on production Form B `DaemonServer` / `spawn_ipc_server` verifying identical `instance.nonce`, `AcquireLease` / `Observe` / `Submit` / `ObservePassive` / `Stop -> Stopped(StopReport)` / `ReleaseLease` on the same `Owner` + `Authority` + `CoexistencePolicy`, legacy `IpcRequest` preservation, and `ProtocolMismatch` zero-execution on v99 or malformed frames).
- **W01-02**: `w01_02_release_and_ttl_during_blocking_capture_prevent_apply`, `w01_02_120ms_boundary_handover_and_chunked_text_expiry` (120 ms TTL boundary where Holder B acquires cleanly right after expiry while Holder A's in-flight chunked text is cancelled immediately after partial prefix and post-expiry submit fails with `LeaseExpired`), and `form_b_r1_regressions::w01_02_03_form_b_lease_review_and_background_strict_enforcement` (Form B lease-bound review cancellation).
- **W01-03**: `w01_03_background_strict_dry_run_and_step_confirm_gates` (`BackgroundStrictDenied`, `DryRun -> Planned`, `StepConfirm -> Blocked`, all with `apply == 0`, plus `Preferred + Standard -> apply == 1`), `w01_03_background_strict_switch_during_blocking_capture_denies_apply` (switching to `BackgroundStrict` while initial auto-capture is blocked denies apply with `apply == 0` in both Form A & Form B), and Form B `BackgroundStrict` rejection.
- **W01-04**: Frozen physical stop key constants (`PHYSICAL_KEY_ALT`, `PHYSICAL_KEY_T`, `PHYSICAL_KEY_ALT_T`, `PHYSICAL_KEY_ESCAPE`) verified in `coexistence.rs` unit tests & `explicit_alt_t_stops_live_core_owner_while_auto_yield_off` (Win32 hook emission lives in `WU-1.1` write domain `src/desktop/win32/input.rs`).
- **W01-05**: `form_b_r1_regressions::w01_05_form_b_uplink_respects_coexistence_policy` (active Form B `UplinkPrompt` under default `auto_yield=false` survives single Escape and monitor Err/EOF, stops on double Escape `<= 350 ms` and explicit `Stop`).
- **W01-06**: `w01_06_sync_blocked_apply_stop_latch_and_cleanup_retry_gate`, `w01_06_ipc_stop_report_nonblocking_under_contended_held_lock` (Core), `form_b_r1_regressions::w01_06_form_b_nonblocking_stop_applied_prefix_and_cleanup_retry_gate`, and `form_b_r1_regressions::w01_06_form_b_inline_sync_apply_does_not_starve_stop_or_status` (Form B real IPC: off-loop `Owner::spawn_job` + shared 50 ms stop deadline so inline synchronous 350 ms apply blocking in poll never starves Stop/Status, post-`Text("abc")` capture block reporting `applied_prefix == 1`, and double release failure gating `Resume`/`AcquireLease` until 3rd retry succeeds).
- **W01-07**: `w01_07_observe_boundary_across_reset_and_post_stop_stale_observation` (Core) + `form_b_r1_regressions::w01_07_form_b_queued_observe_cancelled_across_reset_session` (Form B real IPC: queued active `Observe` behind `WaitMs(1800)` returns `Blocked` across `ResetSession` with `observation_id == None` in the new session while `ObservePassive` stays usable when `Terminated`).
- **W01-08**: `w01_08_command_id_idempotency_deduplicates_retries`, `w01_08_evicted_command_never_reexecutes_and_cross_holder_reuse_rejected`, `w01_08_same_holder_new_lease_reuse_command_id_rejected` (Core), `form_b_r1_regressions::w01_08_form_b_idempotency_conflict_and_eviction_watermark`, and `form_b_r1_regressions::w01_08_form_b_same_holder_new_lease_reuse_command_id_rejected` (Form B real IPC sharing `src/control/idempotency.rs` with `lease_id` binding: exact same-lease retry replay, payload-mismatch rejection, cross-holder and same-holder re-lease `InvalidRequest` rejection, and 1,024-Inspect eviction watermark `RevisionConflict` with `observation_id: None`).
- **W01-09**: `src/main.rs:1059,1079` bare `host.unwrap()` eliminated, `scripts/check_architecture.py --check-ratchet --diff-base 83eb2ae` skips `tests/`, `benches/`, and `#[cfg(test)]`/`#[cfg(all/any(test,...))]` (`325 / 325`, 0 production bare `.unwrap()` in all touched files), and `.github/workflows/ci.yml` runs architecture + Form A gates on `[main, integration]`.
- **W12-06**: `w12_06_observe_passive_works_when_terminated_without_mutating_status` (`CoreIpcRequest::ObservePassive` returns JPEG frame in `Paused`/`Terminated` states without mutating `status.observation_id` or authority).

## Reproduction Commands

```bash
# 1. C1 zero-OS/zero-LLM contract tests, clippy, and formatting
cargo test -p cua-contract --locked
cargo clippy -p cua-contract --locked --all-targets -- -D warnings
cargo fmt -p cua-contract -- --check

# 2. Form A (--no-default-features) isolation, unit tests, and real dual-process E1 + R1 regression tests
cargo tree --no-default-features -e normal,build,features --locked
cargo test --locked --no-default-features --lib
RUSTCUA_WRITE_EVIDENCE=1 cargo test --locked --no-default-features --test wu_0_1_e1

# 3. Form B (default features) strict clippy, unwrap check, and full integration suites
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --bin deskdive --locked --no-deps -- -W clippy::unwrap_used
cargo test --locked --test wu_0_1_e1
cargo test --locked --test authority_suite
cargo test --locked --test safety_v04_suite
cargo test --locked --test daemon_suite
cargo test --locked --test contracts_suite

# 4. Architecture & touched-files unwrap ratchet gate
PYTHONDONTWRITEBYTECODE=1 python scripts/check_architecture.py . --check-ratchet --diff-base 83eb2ae
```
