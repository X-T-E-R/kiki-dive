# WU-3.1 Root Cargo & Integration Wiring Patch List

> Owner: `WU-3.1` (hand-off to `WU-0.1` for root-owned files and to `WU-2.2` for optional overlay cleanup after W1 merge).
> Constraint: `WU-3.1` did **not** touch root `Cargo.toml`, `Cargo.lock`, `build.rs`, `src/lib.rs`, `src/desktop/mod.rs`, `THIRD_PARTY_MANIFEST.md`, `scripts/check_architecture.py`, or `crates/cua-a11y/`.

---

## 1. Root `Cargo.toml` — Optional Dependencies & Test Target Registration

### 1.1 Linux Wayland EIS (`reis`) for live `ConnectToEIS` transport

Currently `src/desktop/wayland/remote_desktop.rs` compiles cleanly against the workspace's existing `zbus = "6.6"` dependency (talking `org.freedesktop.portal.RemoteDesktop` D-Bus methods directly) and exposes the complete EIS routing/coordinate/fallback state machine. To enable live `ConnectToEIS` FD handoff on GNOME/COSMIC Wayland hosts, `WU-0.1` should add under `[target.'cfg(target_os = "linux")'.dependencies]` and the `wayland` feature:

```toml
[features]
wayland = [
    "dep:bitflags",
    "dep:libc",
    "dep:reis",
    "dep:wayland-backend",
    "dep:wayland-client",
    "dep:wayland-protocols",
    "dep:wayland-scanner",
    "dep:zbus",
]

[target.'cfg(target_os = "linux")'.dependencies]
reis = { version = "0.7.1", optional = true, features = ["tokio"] }
```

- **Form A isolation check**: `reis` is gated behind the `wayland` feature (not `default`, not `byok`), carries zero LLM/HUD/recording dependencies, and leaves `cargo tree --no-default-features` untouched on non-Wayland builds.
- **zbus lockstep note**: `deskdive` keeps `zbus = "6.6"` (`tokio` feature) while `crates/cua-a11y/xa11y-linux` keeps `zbus = "5"` (`async-io`, `blocking-api`, no `p2p` in prod), per `EXECUTION_PLAN.md` Check #3 and `CODING_STANDARDS.md` §2. Do **not** force-unify zbus 5 and 6.6.

### 1.2 macOS `core-graphics` optional feature `elcapitan` (optional cleanup)

`core_graphics::event::CGEvent::post_to_pid` in `core-graphics 0.25.0` is gated behind the `elcapitan` feature. Because root `Cargo.toml:134` currently declares `core-graphics = "0.25"` without that feature, `src/desktop/macos/background_keyboard.rs` currently calls `CGEventPostToPid` via `extern "C"` (matching `src/desktop/macos.rs:96-112`). If `WU-0.1` enables:

```toml
[target.'cfg(target_os = "macos")'.dependencies]
core-graphics = { version = "0.25", features = ["elcapitan"] }
```

then `QuartzPidKeySink` can replace the `extern "C"` declaration with `event.post_to_pid(pid)` without changing any public API.

### 1.3 Registering `tests/wu-3.1/` in the root workspace (optional)

Right now `tests/wu-3.1/` is a self-contained offline Cargo package (`tests/wu-3.1/Cargo.toml` with an empty `[workspace]` table) so that `cargo test --offline --manifest-path tests/wu-3.1/Cargo.toml` runs all cross-platform WU-3.1 unit and matrix suites on Windows/macOS/Linux without touching root `Cargo.toml` or interfering with `cargo check --all-targets`.

If `WU-0.1` wants these tests included in root `cargo test --workspace`, either:
- Add `"tests/wu-3.1"` to root `[workspace] members` (and remove the empty `[workspace]` table in `tests/wu-3.1/Cargo.toml`), **or**
- Expose the pure platform-agnostic submodules in `src/desktop/mod.rs` and add `[[test]]` entries pointing at `tests/wu-3.1/tests/*.rs`.

---

## 2. Root `build.rs` — Native Hyprland Virtual Input Reference (`hypr_input.c`)

- `src/desktop/wayland/native/hypr_input.c` is ported from `C:/CTF/WorkSpaces/analyses/skydive-codex/extracted/repos-external/jarvis-arc/hypr-cua-mcp/native/hypr-input.c:347-440` as a standalone C reference covering reverse-order held-button/key release (`release_all_inputs`), `xkb_state` reset, and `flush_and_roundtrip`.
- It is **intentionally not wired** into `build.rs` yet because compiling it requires a Linux host with `wayland-client` and `xkbcommon` development headers plus the surrounding protocol headers (`wlr-virtual-pointer-unstable-v1`, `virtual-keyboard-unstable-v1`).
- When W3 Linux Hyprland integration enables native virtual-input linking, wire it in `build.rs` strictly behind `CARGO_CFG_TARGET_OS == "linux"` and a dedicated feature flag (never in Form A default builds), linking `wayland-client` and `xkbcommon`.

---

## 3. `THIRD_PARTY_MANIFEST.md` — Provenance Entries for `WU-0.1`

Please append/update the following ported donor entries in `THIRD_PARTY_MANIFEST.md`:

| Component | Donor Source | Pinned Commit / Path | Original License | Target Path in `workspace/` | Notes |
|---|---|---|---|---|---|
| **cua** (`window_scope`) | `donors/cua` | `b3a4fcebd8f089a362d06e4df4e1a5db95491189` (`libs/cua-driver/rust/crates/platform-macos/src/ax/window_scope.rs:1-449`) | `MIT` | `src/desktop/macos/window_scope.rs` | Same-PID multi-window/dialog/file-panel/`AXSheet` scoping decision model and regression tests; `AXError` mapped to platform-agnostic `AxErrorCode = i32`. |
| **agent-desktop** (`background_keyboard` + chunking) | `donors/agent-desktop` | `5cea3a7d4a06193191602e34b11f61e2d70ddbd6` (`crates/macos/src/actions/background_keyboard.rs:1-74`, `crates/macos/src/input/keyboard/keyboard_event.rs:8-12,41-92,219-260`) | `Apache-2.0` | `src/desktop/macos/background_keyboard.rs` | 32 UTF-16 code-unit chunking without splitting surrogate pairs, 400 ms/chunk deadline preflight, per-chunk process + window + element focus re-verification, `QuartzPidKeySink` on macOS. |
| **computer-use-linux** (`remote_desktop` + `atspi_tree` text readback) | `donors/computer-use-linux` | `src/remote_desktop.rs:63-199,2557-2766`; `src/atspi_tree.rs:108-120,992-1178` | `MIT` | `src/desktop/wayland/remote_desktop.rs`, `src/desktop/x11/text_verify.rs` | Portal/EIS refusal classification, GNOME/COSMIC EIS policy, fractional-scale coordinate mapping, fail-closed revocation & reverse-order release; AT-SPI Unicode scalar & UTF-16 chunked readback with high-surrogate boundary step-back. |
| **jarvis-arc / hypr-cua-mcp** (`hypr-input.c`) | `C:/CTF/WorkSpaces/analyses/skydive-codex/extracted/repos-external/jarvis-arc` | `hypr-cua-mcp/native/hypr-input.c:347-440` | Upstream reference | `src/desktop/wayland/native/hypr_input.c` | Standalone C reference for `flush_and_roundtrip`, `release_all_inputs`, and `xkb_state` reset. |

---

## 4. `scripts/check_architecture.py` — Unwrap Ratchet Update for `WU-0.1`

`WU-3.1` cleared **38** production bare `.unwrap()` calls across all touched legacy files:

- `src/desktop/macos.rs`: `10 -> 0`
- `src/desktop/macos/monitor.rs`: `3 -> 0`
- `src/desktop/wayland.rs`: `16 -> 0`
- `src/desktop/x11.rs`: `9 -> 0`
- All new files (`macos/window_scope.rs`, `macos/background_keyboard.rs`, `wayland/compositor.rs`, `wayland/remote_desktop.rs`, `x11/text_verify.rs`) and `src/session.rs` / `src/desktop/kwin.rs`: `0`

After merging `wu/3.1`, `WU-0.1` can tighten `scripts/check_architecture.py`:
- Lower `UNWRAP_BASELINE_TOTAL` from `397` to `359` (or lower after other W0/W1 packages merge).
- Add `src/desktop/macos.rs`, `src/desktop/macos/monitor.rs`, `src/desktop/wayland.rs`, `src/desktop/x11.rs`, `src/session.rs` to `RATCHET_TOUCHED_ZERO`.

---

## 5. Post-W1 Hand-off Notes

1. **`WU-0.1` + `WU-3.1` W1 Merge Seam (`DesktopDriver::release_backend_inputs` → Wayland Portal Write Enablement in W3)**:
   - During W1 (before `WU-0.1` and `WU-3.1` merge), `src/desktop/wayland.rs` stays **strictly capture-only** (`caps().input_injection == false`, and setting `DESKDIVE_WAYLAND_REMOTE_DESKTOP=1` fails closed with `DesktopError::Unavailable("wayland Portal write requires DesktopDriver::release_backend_inputs wiring in W1 merge / W3")`). This eliminates any reachable production write path whose held-key release failures could bypass `DesktopCore::release` (`src/desktop/driver.rs`).
   - All Portal/EIS pure state machines and Linux D-Bus adapters remain intact and tested in `src/desktop/wayland/remote_desktop.rs` (`type_text_cancellable`, unified cross-device reverse-order `held_inputs` ledger + `CleanupFailure`/`PortalCleanupError`, `CaptureSurfaceMapping` + `resolve_capture_point_to_portal_stream`, `PortalRemoteDesktop`).
   - **W1 merge step (`WU-0.1` in `src/desktop/driver.rs`)**:
     1. Add a default hook to `pub(super) trait Driver`:
        ```rust
        fn release_backend_inputs(&self) -> Result<(), DesktopError> {
            Ok(())
        }
        ```
     2. Invoke `driver.release_backend_inputs()` inside `DesktopCore::release(&self, driver: &impl Driver)` alongside `Self::release_held(driver, &mut held)`, preserving any error so `DesktopBackend::release_all_inputs()` and `core_runtime` never clear `cleanup_pending` while backend-owned held keys/buttons remain unreleased.
   - **W3 Linux host enablement (`WU-3.1` in `src/desktop/wayland.rs`)**:
     1. Override `fn release_backend_inputs(&self) -> Result<(), DesktopError>` on `WaylandDesktop` to delegate to `PortalRemoteDesktop::release_all()`.
     2. Re-enable `DESKDIVE_WAYLAND_REMOTE_DESKTOP=1` write mounting (`move_to` via `capture_surfaces()` → `move_pointer_from_capture`, `type_text` via `CancelOnDrop` + `type_char_cancellable`, and `button`/`wheel`/`key`) and verify live on Linux GNOME/KDE/Sway/Hyprland hosts.
2. **`WU-2.2` (`src/overlay/macos.rs` & `src/overlay/wayland/mod.rs`)**:
   - `src/desktop/macos/monitor.rs` now exposes `register_hover_wake_hook(fn())` while keeping a `#[cfg(all(feature = "byok", feature = "i18n"))]` fallback to `crate::overlay::NativeOverlay::wake_hover()` so Form B preserves hover behavior without requiring immediate edits to `src/overlay/macos.rs`. Once `WU-2.2` registers the hook during `run_with_appkit`, the `#[cfg(...)]` fallback and `#[expect(dead_code)]` / `#[expect(unused_imports)]` attributes in `macos/monitor.rs` and `macos.rs` can be removed for full inversion.
   - `src/desktop/wayland.rs::has_layer_shell()` no longer calls `crate::overlay::wayland::has_layer_shell()`; `WU-2.2` may delete the redundant helper in `src/overlay/wayland/mod.rs:34-41` (updating `src/overlay/wayland/tests.rs:37`) if no other overlay caller needs it.
3. **`WU-1.1` → `WU-3.1` (`crates/cua-a11y/xa11y-{macos,linux}/`)**:
   - Once `WU-1.1` lands the bulk `xa11y` import (`=0.16.4`) onto `integration`, `WU-3.1` will take ownership of `crates/cua-a11y/xa11y-macos/` and `crates/cua-a11y/xa11y-linux/` and wire `window_scope`, `background_keyboard`, and `text_verify` directly into the `xa11y` provider implementations alongside `exception_safe.m` (`xa11y-macos/src/exception_safe.m:20-81`), `atspi/bounded.rs`, and `wayland_input.rs`.
