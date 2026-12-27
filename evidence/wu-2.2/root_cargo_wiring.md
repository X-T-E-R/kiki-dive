# WU-2.2 -> WU-0.1 Root Workspace & Merge Wiring Manifest

This document records every root-workspace and cross-owner wiring step intentionally deferred out of `WU-2.2`'s exclusive write boundary so `WU-0.1` can apply them cleanly during W2 integration merge.

## 1. Root `Cargo.toml` & `Cargo.lock`

1. **Add workspace members** in root `Cargo.toml:2-12`:
   ```toml
   members = [
       ".",
       "crates/cua-contract",
       "crates/cua-a11y",
       "crates/cua-a11y/xa11y-core",
       "crates/cua-a11y/xa11y-windows",
       "crates/cua-a11y/xa11y-macos",
       "crates/cua-a11y/xa11y-linux",
       "crates/cua-kiki-bridge",
       "crates/cua-brain",
       "apps/rust-cua",
       "tools/cua-testkit",
   ]
   ```
2. **Add `[patch.crates-io]`** in root `Cargo.toml` for the `freefall` SCTP stream-0 reservation patch (SHA-256 verified against `webrtc-sctp 0.17.4` via `freefall/scripts/prepare-deps.sh`):
   ```toml
   [patch.crates-io]
   webrtc-sctp = { path = "apps/rust-cua/vendor/webrtc-sctp" }
   ```
3. **Consolidate sub-workspace manifests**:
   - Remove the temporary `[workspace]` and `[patch.crates-io]` tables from `crates/cua-brain/Cargo.toml` and `apps/rust-cua/Cargo.toml`.
   - Switch both crates to `[lints] workspace = true`.
   - Remove the temporary sub-workspace lockfiles `crates/cua-brain/Cargo.lock` and `apps/rust-cua/Cargo.lock` once root `Cargo.lock` is regenerated.
4. **Remove legacy dual binary entrypoint** in root `Cargo.toml:61-64`:
   - Drop `[[bin]] name = "deskdive"` once `apps/rust-cua` (`rust-cua`) is promoted as the single Form B executable in root workspace CI/packaging.
   - Keep `deskdive` as the root library crate (`src/lib.rs`) until W3/W4 crate extraction retires the transitional layout.
   - Ensure `cargo tree --no-default-features -e normal,build,features --locked` and `cargo tree -p cua-kiki-bridge --no-default-features -e normal,build,features --locked` continue to exclude `cua-brain`, `rust-cua`, `webrtc`, `openh264`, `opus`, `libloading`, `rusqlite`, and `axum`.

## 2. `scripts/check_architecture.py` Ratchet & Form A Guards

1. **Extend `FORM_A_FORBIDDEN_CRATES`** (`scripts/check_architecture.py:70`):
   Add `"webrtc"`, `"webrtc-sctp"`, `"openh264"`, `"opus"`, `"libloading"`, `"rusqlite"`, and `"axum"` (alongside existing `"cua-brain"` / model / audio / TUI / recording entries).
2. **Lower `UNWRAP_BASELINE_TOTAL`** (`scripts/check_architecture.py:124`):
   - Previous baseline: `283`
   - Verified post-`WU-2.2` R1-fix production count (`python scripts/check_architecture.py . --check-ratchet --diff-base 83eb2ae`): **`236` across 53 files** (47 legacy bare `.unwrap()` calls eliminated in touched `src/overlay/` and `src/main.rs`, zero new bare `.unwrap()` introduced in `crates/cua-brain/src/` or `apps/rust-cua/src/`).
   - Update `UNWRAP_BASELINE_TOTAL = 236`.

## 3. Upstream `WU-0.1` (`fc163c10`+) Contract Integration Hooks

1. **Form B Browser Tools (`crates/cua-brain/src/browser_tools.rs` -> `crates/cua-contract/src/browser.rs` + `src/control/browser.rs`)**:
   - `crates/cua-brain/src/browser_tools.rs` aligns the 15 `SessionOp` variants, `RunOp::Steps` / `RunOp::Node { approval_digest, ... }`, and 20 `snake_case` `BrowserStepOp` vocabulary names with `WU-0.1` (`fc163c10705b797c0ee2c1024641f2c27f0835fb`).
   - During W2 merge (once `crates/cua-contract/src/browser.rs` and `crates/cua-browser` are present on the same branch), replace the local `BrowserCaller` / `Value` unbound hook in `crates/cua-brain/src/browser_tools.rs` with direct types from `cua_contract::browser` (`BrowserCall`, `BrowserReceipt`, `ServiceCapabilities { ego_v1 }`, `IpcErrorCode`) and bind `UnwiredEgoBackend` -> the E1 IPC `DaemonServer::with_browser_runtime` client backed by unified `StopHub`.
2. **Skydive Hold/Release Primitives (`apps/rust-cua/src/skydive_cli.rs` -> `WU-0.1` `CoreAction`)**:
   - `E1SinkState::dispatch_hold_or_release` (`apps/rust-cua/src/skydive_cli.rs:536`) is the single 1:1 seam for `KeyHold` / `MouseDown` / `KeyRelease` / `MouseUp` / `ReleaseAll`. Once merged with `WU-0.1`'s `CoreAction::{MouseDown, MouseUp, KeyDown, KeyUp, ReleaseAll}`, wire each arm directly to the corresponding `CoreAction` variant over `CoreLocalIpcClient` so Photoshop brush dragging / modifier holds execute natively through E1.
3. **Model-Free Atomic Secret/Config File Primitive (`src/config/` -> `src/host/private_file.rs`)**:
   - `WU-0.1` (`fc163c10`) generalized Windows native ACL + `sync_all + rename` + `FileLock` into `src/host/private_file.rs` (`PrivateFile`).
   - During W2 merge, wire `src/config/credentials.rs` (and `crates/cua-brain/src/key_ref.rs` file-store backend) to delegate atomic credential persistence directly to `crate::host::private_file::PrivateFile` and delete the duplicated private-file helper in `src/config/`.

## 4. `THIRD_PARTY_MANIFEST.md` Additions

Add entries for the donors/vendored dependencies introduced in `WU-2.2`:

| Component | Upstream / Donor Origin | License | Usage in `WU-2.2` |
|---|---|---|---|
| `apps/rust-cua/vendor/webrtc-sctp` | `webrtc-sctp` v0.17.4 + `freefall/reserve-stream-zero.patch` | MIT OR Apache-2.0 | Pre-negotiated SCTP stream `dcid=0` reservation for Skydive early `session.created` delivery (`crates/cua-brain` `skydive-client` feature only). |
| `crates/cua-brain/src/skydive/transport/native_worker.rs` | Adapted from `freefall` (`freefall-rtc` worker architecture, OpenH264 + Opus + `webrtc` 0.17) | Reference donor (clean Rust rewrite) | Pure-Rust WebRTC/H.264/Opus worker & in-process transport under `skydive-client`. |
| `crates/cua-brain/src/skydive/{protocol,dispatcher,cpr_http}.rs` | Reference-aligned against `OpenDive` + `SKYDIVE_PROTOCOL_SPEC.md` + CPR Skydive gateway contract | Reference donor (clean Rust implementation) | Strict P1–P4 CPR HTTP client, 33 `CommandKind` accumulator/dispatcher, zero-retry 2xx semantics. |
| `src/overlay/dodge.rs` | Adapted from `donors/zavora-cua-mcp/src/session/operator-control.ts` (`moveFloatingStatusCardAwayFromTarget`) | Reference donor (clean Rust rewrite) | Overlay status-card occlusion dodge + fail-closed guard. |
