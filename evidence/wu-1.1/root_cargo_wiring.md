# WU-1.1 → WU-0.1 Root Workspace & Wiring Handoff

> `WU-1.1` did not modify root `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/lib.rs`, `src/desktop/mod.rs`, or `scripts/check_architecture.py` (all exclusively owned by `WU-0.1`). Every patch below is ready for `WU-0.1` to apply during W1 integration.

## 1. Register `WU-1.1` Workspace Members in Root `Cargo.toml`

Add the six new crates to `[workspace].members`:

```toml
[workspace]
members = [
    ".",
    "crates/cua-contract",
    "crates/cua-a11y",
    "crates/cua-a11y/xa11y-core",
    "crates/cua-a11y/xa11y-windows",
    "crates/cua-a11y/xa11y-macos",
    "crates/cua-a11y/xa11y-linux",
    "tools/cua-testkit",
]
```

After registering them in the root `[workspace]`, remove the standalone `[workspace]` blocks from:
- `crates/cua-a11y/Cargo.toml:4-12`
- `tools/cua-testkit/Cargo.toml:7-9`

Also delete the standalone lockfiles (if generated locally during testing; not committed to `wu/1.1`):
- `crates/cua-a11y/Cargo.lock`
- `tools/cua-testkit/Cargo.lock`

## 2. Wire `cua-a11y` into Root `deskdive` Package (Form A & Form B Safe)

In root `Cargo.toml` under `[dependencies]`, add:

```toml
cua-a11y = { path = "crates/cua-a11y" }
```

### Dependency Audit (Form A Isolation Verified)
- `cua-a11y` depends only on `cua-contract`, `serde`, `serde_json`, `thiserror`, `tracing`, `xa11y-core` (`=0.16.4`, `default-features = false`), and OS-gated `xa11y-windows` / `xa11y-macos` / `xa11y-linux` (`=0.16.4`) + `windows = "0.101"` / `windows-core = "0.101"` on Windows.
- Zero model/HTTP/audio/recording/TUI/i18n/overlay crates are pulled in (`reqwest`, `cpal`, `ratatui`, `tokio-tungstenite`, `sys-locale`, `tiny-skia` are all absent from `cua-a11y`'s tree).
- `windows` / `windows-core` version (`0.101`) aligns with `deskdive`'s `windows-sys = "0.101"` and `xa11y-windows`'s `windows = "0.101"` / `windows-core = "0.101"`.
- `xa11y-linux` retains `zbus = "5"` (`p2p` dev-only); `deskdive` only uses `zbus = "6.6"` optionally under `#[cfg(target_os = "linux")]`.

## 3. Promote `src/desktop/mod.rs:23` Visibility & Remove Temporary Re-export

In `src/desktop/mod.rs:23`, change:

```diff
-#[cfg(target_os = "windows")]
-pub(crate) mod win32;
+#[cfg(target_os = "windows")]
+pub mod win32;
```

Once promoted:
1. Remove the temporary re-export in `src/desktop/win32/plan.rs:6-10` (`pub use super::win32::{actions, capture};`).
2. Update `tools/cua-testkit/src/{bridge.rs,experiments.rs}` imports from `deskdive::desktop::win32_plan::{actions, capture}` to `deskdive::desktop::win32::{actions, capture}`.
3. Implement `deskdive::desktop::win32::actions::{UiaValueBackend, UiaClickBackend}` and `capture::WindowCaptureExtensions` directly on `cua_a11y::win32_host::{Win32AutomationHost, WgcDxgiCaptureHost}` inside `src/desktop/win32/` (replacing the thin 60-line trait-forwarding wrapper in `tools/cua-testkit/src/bridge.rs`; all single-UIA management, root-window ownership checks, fail-closed UIPI pre-flight, mandatory `resolve_saved_ref_for_action` / `AuthorizedTarget` replacement-approval gates, and WGC/DXGI capture logic already live in production crates `crates/cua-a11y/` and `src/desktop/win32/`).

## 4. `scripts/check_architecture.py` Unwrap Ratchet Adjustment

`WU-1.1` introduced **0** production `.unwrap()` calls in `src/desktop/` and `crates/cua-a11y/src/`, and reduced `deskdive`'s `src/` baseline from 397 to **391** (removed `src/desktop/geometry.rs:86-87` and `src/desktop/win32/input.rs` mutex lock `.unwrap()`).

However, `python scripts/check_architecture.py . --check-ratchet` currently reports 416 (> 397) because of two scanner blind spots on verbatim-imported `xa11y-*` files:
1. `crates/cua-a11y/xa11y-windows/src/uia.rs` has 19 `.unwrap()` calls inside `#[cfg(all(test, target_os = "windows"))] mod tests { ... }` (the scanner's `#[cfg(test)]` detector misses compound `#[cfg(all(test, ...))]` attributes).
2. `crates/cua-a11y/xa11y-core/benches/selector_scan.rs` has 3 `.unwrap()` calls inside a Criterion benchmark (the scanner does not skip `benches/` directories).
3. Upstream `crates/cua-a11y/xa11y-core/src/element.rs:1058,1060,1063` has 3 infallible `write!(String, ...).unwrap()` calls in `Display` formatting (kept verbatim in the `1d834b4` import).

Recommended fix in `scripts/check_architecture.py`:
- Treat `#[cfg(all(test, ...))]` / `#[cfg(any(test, ...))]` identically to `#[cfg(test)]` when stripping test modules from production unwrap counting.
- Skip `benches/` directories alongside `tests/`.
- Either account for the 3 verbatim upstream `xa11y-core/src/element.rs` `fmt::Write` unwraps in the ratchet (still 391 + 3 = 394 < 397!) or exclude vendored `xa11y-*/` crates from the DeskDive legacy ratchet.

## 5. `WU-0.1` Verification Commands After Merge

```bash
cargo fmt --all -- --check
cargo clippy --lib --no-default-features -- -D warnings
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -p xa11y-core --lib
cargo test --locked -p xa11y-windows --lib
cargo test --locked -p xa11y-windows --test uia_first_touch
cargo test --locked -p xa11y-windows --test send_input_wire -- --ignored --test-threads=1
cargo test --locked -p cua-a11y --lib
cargo test --locked -p cua-testkit --lib
cargo run --locked -p cua-testkit --bin cua-wu11-harness -- --evidence-dir evidence/wu-1.1 --exp all
```

## 6. Post-W1 Ownership Handoffs (Per Root `AGENTS.md`)

- `crates/cua-a11y/xa11y-{macos,linux}/` → hand off to `WU-3.1` after W1 integration.
- `src/doctor.rs` → hand off to `WU-2.2` after W1 integration (`WU-1.1` left `src/doctor.rs` cleanly compatible with both Form A and Form B).
