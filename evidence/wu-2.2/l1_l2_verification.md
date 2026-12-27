# WU-2.2 L1 Offline & L2 Live CPR Verification Evidence (R2 Candidate)

- **Branch / Worktree**: `wu/2.2` (`C:/Programs/AI/RustCUA/worktrees/wu-2.2`)
- **Base Commit**: `391c55a81bee059ed948d6c2439104a1d254711e`
- **Host**: Windows 10/11 `x86_64-pc-windows-msvc`
- **Secret Hygiene**: Zero credentials printed, logged, or stored in repository or evidence files. Live L2 test reads `<HOME>/.kiki/secrets/skydive-l2-test.key` (configurable via `KIKI_SKYDIVE_L2_KEY_PATH`) directly into process memory via `SecretString`, sanitizes errors before printing, and fails closed when the key file is missing, unreadable, or empty.

## 1. First-Hand Protocol & Technical Calibrations

1. **P4 Feedback Receipt Schema (`SKYDIVE_PROTOCOL_SPEC.md:147`)**:
   - Official P4 `POST /backend-api/conversation/voice/skydive/feedback/complete` returns `{"status":"submitted"}` (not `{"submitted":true}`).
   - `crates/cua-brain/src/skydive/cpr_http.rs` accepts both `{"status":"submitted"}` (canonical) and `{"submitted":true}` (legacy compatibility).
2. **P1 vs P2–P4 Header Contract**:
   - P1 `POST /realtime/sd` sends `User-Agent: Skydive/1.0 (Windows 10.0.26200) SkydiveEvents/1` and `OAI-Client-Version: 26.1215.41732` (enforced by gateway).
   - P2 (`tbo/primary`), P3 (`wham/usage?source=skydive`), and P4 (`feedback/complete`) send `Authorization: Bearer <key>`, `Accept: application/json`, and P2's `X-OpenAI-Product-Sku: aeon` without forcing P1's `User-Agent` / `OAI-Client-Version` headers.
3. **Native WebRTC SDP Codec & Transceiver Order (`freefall-rtc` & Live OpenAI Answer)**:
   - Calibrated `crates/cua-brain/src/skydive/transport/native_worker.rs` to RFC 7587 `opus/48000/2` (`channels: 2`) with `audio` (`Sendrecv`) registered before `screen` (`Sendonly`), matching `freefall` and official Skydive SDP answers.
4. **Official DLL Audio ABI (`OpenDive/src/net/rtc.rs:389-397` vs `SKYDIVE_PROTOCOL_SPEC.md:177`)**:
   - `skydive_rtc_audio_v2` DLL entry requires **multiples of 960, from 960 to 9,600 `i16` samples** (and explicitly rejects 480); the 480-sample/10 ms chunk in `SKYDIVE_PROTOCOL_SPEC.md:177` is the downstream `SoundSource` internal sink block, not the DLL input contract.

## 2. L1 Offline Gate Matrix (All Passed, 0 Warnings, 0 Failures)

| Gate | Command | Result |
|---|---|---|
| `cua-brain` clippy (default) | `cargo clippy --manifest-path crates/cua-brain/Cargo.toml --all-targets -- -D warnings` | **PASS** (0 warnings) |
| `cua-brain` clippy (`skydive-client`) | `cargo clippy --manifest-path crates/cua-brain/Cargo.toml --features skydive-client --all-targets -- -D warnings` | **PASS** (0 warnings) |
| `cua-brain` tests (default) | `cargo test --manifest-path crates/cua-brain/Cargo.toml` | **PASS** (41 lib + 20 `byok_routing` = **61 passed**, 0 failed) |
| `cua-brain` tests (`skydive-client`) | `cargo test --manifest-path crates/cua-brain/Cargo.toml --features skydive-client` | **PASS** (72 lib + 20 `byok_routing` + 22 `skydive_l1_contract` + 1 `skydive_l2_live` loader fail-closed + 7 `skydive_sctp_dcid0` = **122 passed**, 0 failed, 1 ignored live test) |
| `rust-cua` clippy | `cargo clippy --manifest-path apps/rust-cua/Cargo.toml --all-targets -- -D warnings` | **PASS** (0 warnings) |
| `rust-cua` tests | `cargo test --manifest-path apps/rust-cua/Cargo.toml` | **PASS** (1 bin + 3 `b1_run_e2e` + 5 `history_replay` + 8 `overlay_dodge_and_console` + 19 `single_binary_cli` + 5 `skydive_runtime` = **41 passed**, 0 failed) |
| Root Form A lib tests | `cargo test --locked --no-default-features --lib` | **PASS** (**182 passed**, 0 failed, 1 ignored host-clipboard test) |
| Root `config + overlay + telemetry` tests | `cargo test --locked --lib -- config overlay telemetry` | **PASS** (**111 passed**, 0 failed; includes `local_only` parser/validator, real Win32 `WDA_EXCLUDEFROMCAPTURE` readback on 3 HUD windows, `foreground_check_matches_only_own_hud_windows`, `NativeOverlay` Skydive canvas render/clear/error, dodge fail-closed, full multi-step `VisualReplay` wait/cancel, and strict `ContinuationGuard`) |
| Root binary clippy | `cargo clippy --locked --bin deskdive -- -D warnings` | **PASS** (0 warnings on `deskdive`) |
| Form A dependency isolation | `cargo tree --no-default-features -e normal,build,features --locked \| grep -E "webrtc\|openh264\|opus\|libloading\|rusqlite\|axum\|cua-brain"` | **PASS** (`FORM_A_TREE_CLEAN` — 0 matches) |
| Architecture & unwrap ratchet | `PYTHONDONTWRITEBYTECODE=1 python scripts/check_architecture.py . --check-ratchet --diff-base 83eb2ae` | **PASS** (`production bare .unwrap(): 236 across 53 file(s)` vs legacy baseline `283`; 0 in `crates/cua-brain/src/` and `apps/rust-cua/src/`) |

## 3. L2 Live CPR Integration Verification (`https://relay.example.invalid`)

### 3.1 Missing-Key Fail-Closed Negative Test (`B22-08`)
- **Command**:
  ```bash
  CPR_L2_KEY_PATH="C:/nonexistent-wu22-missing.key" cargo test --manifest-path crates/cua-brain/Cargo.toml --features skydive-client --test skydive_l2_live -- --ignored --nocapture
  ```
- **Result**: **FAIL (exit code 101)** — `Error: "L2 credential file C:/nonexistent-wu22-missing.key is unavailable (NotFound)..."` (proves explicit `--ignored` runs never report a false pass when credentials are absent).

### 3.2 Live Network + Isolated RTC Worker Verification (Synthetic RGB Frame + Recording E1 Sink)
- **Scope Boundary**: This live harness verifies real CPR gateway HTTP P1–P3, real WebRTC ICE/DTLS/SRTP/SCTP `dcid=0` handshake through the **isolated credential-free `cua-skydive-rtc` worker process** (`use_worker_process=true`, `env_clear()`), OpenH264 sample transmission of a synthetic 1280×720 RGB frame, live `sd-fast` model `computer.commands` delivery, overlay annotation execution, and `computer.command.results` round-trip. Desktop input uses a recording mock E1 sink (`recorded_e1_actions=0`) and does **not** mutate physical host desktop input; physical desktop `E1` actions are covered separately by `apps/rust-cua/tests/{b1_run_e2e,skydive_runtime}.rs`.
- **Command**:
  ```bash
  cargo test --manifest-path crates/cua-brain/Cargo.toml --features skydive-client --test skydive_l2_live -- --ignored --nocapture
  ```
- **Result**: **`test skydive_l2_live_contract ... ok` (exit code 0, 24.31s)**:
  1. **P2 `GET /backend-api/tbo/primary`**: **HTTP 200** (`available=false`, `aeon_present=false`, `thread_present=false`).
  2. **P3 `GET /backend-api/wham/usage?source=skydive`**: **HTTP 200** (`account_present=true`, `user_present=true`, `rate_limit_reached=None`, `plan=Some("plus")`).
  3. **P1 `POST /realtime/sd` (`direct`, isolated worker process)**:
     - Signaling: **HTTP 201**, `session_id_len=41`, `echoed_media_mode=Some("direct")`, `dot_used=false`.
     - DataChannel `dcid=0`: `session.created` matched HTTP answer `session.id` (`platform=Some("windows")`, `keys=18`).
     - WebRTC media & closed loop: `frames_sent=35`, `bytes_sent=12788` (OpenH264 samples only transmit once `RTCPeerConnectionState::Connected`), received 2 `computer.commands` events, `commands_succeeded=1`, `commands_failed=0`, `commands_skipped=0`, `overlay_annotations=1`, `recorded_e1_actions=0`, `result_frames_sent=1`, `results_sent=1`, `timed_out=false`, clean `CloseReason::ClientClosed`.
  4. **P1 `POST /realtime/sd` (`cpr_relay`, isolated worker process, live public UDP relay)**:
     - Signaling: **HTTP 201**, `session_id_len=41`, **`echoed_media_mode=Some("cpr_relay")`**.
     - Answer SDP relay rewrite verified: **`relay_ip=34.168.67.51`**, **`relay_ports=[40000, 40001, 40002, 40003]`** (all within `40000..=40031`), `relay_sdp_match=true`.
     - DataChannel `dcid=0`: `session.created` matched HTTP answer `session.id` (`platform=Some("windows")`, `keys=18`).
     - WebRTC bidirectional media relay & closed loop: **`frames_sent=35`, `bytes_sent=12788`**, received 2 `computer.commands` events, **`commands_succeeded=1`, `commands_failed=0`, `commands_skipped=0`, `overlay_annotations=1`, `recorded_e1_actions=0`, `result_frames_sent=1`, `results_sent=1`**, `timed_out=false`, clean `CloseReason::ClientClosed`.
     - Protocol invariants upheld across both modes: single POST on 2xx (zero retry), zero `X-OpenAI-Authorization`, zero Statsig/CES calls.
     - Note: offline L1 `p1_error_status_mapping_and_retryability` retains fail-closed HTTP 503 (`skydive_media_relay_unavailable`, `retryable=false`, zero retry) assertions for gateways without relay configured.

## 4. Explicit Remaining Gaps (Honest Non-Passed Scope)

1. **Gap — Live `OfficialDllRtc` FFI Runtime Verification**:
   - Zero proprietary `SkydiveRTC.dll` binaries are committed. The 12-symbol dynamic loader, Annex-B NAL unit splitter, and 960–9,600 sample (`% 960 == 0`, rejecting 480) PCM ABI are covered by L1 unit tests (`skydive::transport::official_dll::tests::*`); live DLL execution requires a host with official Codex/Skydive installed or `SKYDIVE_RTC_DIR`.
2. **Gap — Live Physical-Desktop Skydive + End-to-End `ego.v1` Browser Execution**:
   - Live L2 verified real CPR signaling (`direct` & `cpr_relay`), isolated worker WebRTC, and model command/result round-trip using a synthetic RGB picture and recording E1 sink; full live desktop capture + physical input (`L3`) and live `ego.v1` browser execution through `DaemonServer::with_browser_runtime` await W2 merge joining `WU-0.1`, `WU-1.2` (`crates/cua-browser`), and `WU-2.2`.
3. **Gap — Live Paid Cloud BYOK End-to-End Task (`B1`)**:
   - Local loopback BYOK route (`local_only = true`), E1 lease/observe/submit/release, history/B1 evidence persistence, and conflicting resident route rejection are verified end-to-end in `apps/rust-cua/tests/b1_run_e2e.rs`; live paid external cloud provider execution awaits authorized cloud provider credentials at W2 integration acceptance.
