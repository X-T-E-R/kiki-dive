# WU-3.1 Host Verification Matrix & Honest Gap Ledger

> Branch: `wu/3.1` (baseline `80e4a117cba0a3b48edf76cf21782dc5c5afc784`)
> Host OS used for this build/test run: **Windows (`x86_64-pc-windows-msvc`)**
> Verification policy (`CODING_STANDARDS.md` §4 #8 / `EXECUTION_PLAN.md` Check #10):
> Windows unit tests and cross-target compiler checks **never** sign off live macOS or Linux desktop behavior. Every live OS desktop item below is explicitly marked **`Gap: requires_macos_or_linux_host`** with exact one-liner verification commands to run on the target host.

---

## 1. Executed & Verified on Current Windows Host (`Pass` — Pure Logic, Architecture Gates, Cross-Target Static Checks)

| Check ID | Scope | Command Run | Outcome | Measured Result |
|---|---|---|---|---|
| `WIN-BUILD-A` | Form A (`--no-default-features`) root library build on Windows | `cargo check --no-default-features` | **Pass** | Exit 0 (`Finished dev profile`), zero Form A HUD/model/recording dependency errors |
| `WIN-BUILD-ALL` | Full default features + all targets on Windows | `cargo check --all-targets` | **Pass** | Exit 0 (`Finished dev profile`), unaffected by `tests/wu-3.1/` |
| `XPLAT-TEST` | WU-3.1 cross-platform pure logic & matrix suite (all 6 mounted modules: `text_verify`, `window_scope`, `background_keyboard`, `compositor`, `remote_desktop`, `session`, including `W31-01`/`W31-02` & Wayland read-only gate regressions) | `cargo test --offline --locked --manifest-path tests/wu-3.1/Cargo.toml` | **Pass** | Exit 0 — **149 passed / 0 failed** (`99` module unit tests + `28` `cross_platform_matrix` + `22` `text_verify_suite`) |
| `XPLAT-CLIPPY` | Zero-warning Clippy on `tests/wu-3.1/` (zero lint suppressions in `tests/wu-3.1/Cargo.toml`) | `cargo clippy --offline --locked --manifest-path tests/wu-3.1/Cargo.toml --all-targets -- -D warnings` | **Pass** | Exit 0, 0 warnings |
| `XPLAT-FMT` | Rustfmt check on all newly created Rust files & `tests/wu-3.1/` | `rustfmt --edition 2024 --config-path rustfmt.toml --check src/desktop/macos/window_scope.rs src/desktop/macos/background_keyboard.rs src/desktop/wayland/compositor.rs src/desktop/wayland/remote_desktop.rs src/desktop/x11/text_verify.rs tests/wu-3.1/src/lib.rs tests/wu-3.1/tests/text_verify_suite.rs tests/wu-3.1/tests/cross_platform_matrix.rs` | **Pass** | Exit 0, 0 diffs (legacy untouched files in root repo retain upstream 100-col formatting baseline) |
| `LINUX-XCHECK-A` | Linux Form A static compile check (verifies `x11.rs`, `x11/text_verify.rs`, `session.rs`) | `cargo check --target x86_64-unknown-linux-gnu --no-default-features --offline --locked --lib` | **Pass** | Exit 0 |
| `LINUX-XCHECK-WL` | Linux Form A + `wayland` static compile check (verifies `wayland.rs` W0 HUD decoupling, capture-only fail-closed write gate pending `DesktopDriver::release_backend_inputs`, `W31-01`/`W31-02` pure state machines in `wayland/remote_desktop.rs`, `wayland/compositor.rs`, `kwin.rs`) | `cargo check --target x86_64-unknown-linux-gnu --no-default-features --features wayland --offline --locked --lib` | **Pass** | Exit 0 (red before W0 fix at `wayland.rs:1362`; green after W0 + R1 + W1 read-only pivot with 0 new warnings in WU-3.1 files) |
| `MACOS-XCHECK-MODS` | macOS `aarch64-apple-darwin` Clippy on `window_scope.rs` and `background_keyboard.rs` (including `delivered_chunks` / `total_chunks` error variants) | `cargo clippy --target aarch64-apple-darwin --all-targets --offline -- -D warnings` (on mounted consumer crate) | **Pass** | Exit 0, verified `QuartzPidKeySink` `extern "C" { fn CGEventPostToPid(...) }` against `core-graphics 0.25` |
| `ARCH-RATCHET` | Architecture boundaries (A1–A6) + production bare `.unwrap()` ratchet (R1) | `python scripts/check_architecture.py . --check-ratchet` | **Pass** | Exit 0 (`architecture check passed`); total production bare `.unwrap()` reduced **397 -> 359** (`-38`); all 11 WU-3.1 touched & new files have **0** production bare `.unwrap()` calls (legacy `#[cfg(test)]` modules still use `.unwrap()` as allowed by `clippy.toml`) |
| `DESLOP-SWEEP` | Diff sweep across all `*.rs` files since `80e4a117` for bare `#[allow(`, `todo!(`, `unimplemented!(` | Python diff scan over `git diff 80e4a117 --unified=0 -- '*.rs'` | **Pass** | `bad .rs lines: []` |

### Exact Zero-Unwrap Ledger (Touched & New Files)

| File | Before | After |
|---|---|---|
| `src/desktop/macos.rs` | 10 | **0** |
| `src/desktop/macos/monitor.rs` | 3 | **0** |
| `src/desktop/macos/window_scope.rs` (new) | — | **0** |
| `src/desktop/macos/background_keyboard.rs` (new) | — | **0** |
| `src/desktop/wayland.rs` | 16 | **0** |
| `src/desktop/wayland/compositor.rs` (new) | — | **0** |
| `src/desktop/wayland/remote_desktop.rs` (new) | — | **0** |
| `src/desktop/kwin.rs` | 0 | **0** |
| `src/desktop/x11.rs` | 9 | **0** |
| `src/desktop/x11/text_verify.rs` (new) | — | **0** |
| `src/session.rs` | 0 | **0** |

---

## 2. Live macOS & Linux Host Verification Matrix (`Gap: requires_macos_or_linux_host`)

> **Honest status**: None of the items in §2 have been executed on a live macOS or Linux graphical host yet because this build ran on Windows. Every item stays **`Gap: requires_macos_or_linux_host`** until executed on the target OS with real independent readback.

| Item ID | Target Host / Session | Behavior & Must-Fail Counterexample | Status | One-Command Host Verification |
|---|---|---|---|---|
| `MAC-W0-FORMA` | macOS 14+ (`aarch64-apple-darwin`) | Form A builds and runs with zero `AVFoundation`/`macos_recorder.m` link and zero `crate::overlay` HUD hover coupling; Form B keeps hover wake | **Gap: requires_macos_or_linux_host** | `cargo check --no-default-features && cargo clippy --no-default-features --lib -- -D warnings && cargo check --all-targets && otool -L target/debug/libdeskdive.rlib 2>/dev/null \|\| true` |
| `MAC-SCK-PERM` | macOS 14+ (live WindowServer) | ScreenCaptureKit capture (`screenshot.m`) + Screen Recording & Input Monitoring permission revoke -> fail-closed error naming setting -> re-grant -> capture resumes. Red if revoked permission still posts or panics. | **Gap: requires_macos_or_linux_host** | `cargo test --test native_macos_suite -- --nocapture` |
| `MAC-SCOPE-SHEET` | macOS 14+ (AppKit + SwiftUI dual windows + modal `AXSheet` + Open/Save panel) | Same PID two windows + sheet: targeting window B never walks window A or falls back to `AXMenuBar`; targeting sheet walks only sheet; Open/Save panel owned by `openAndSavePanelService` reports `OwnerPidMismatch` with empty walk. | **Gap: requires_macos_or_linux_host** | `cargo test --offline --manifest-path tests/wu-3.1/Cargo.toml && cargo test --lib desktop::macos -- --nocapture` (plus live dual-window + sheet fixture once `xa11y-macos` lands post-W1) |
| `MAC-BG-KBD` | macOS 14+ (live AppKit target + Accessibility grant) | `QuartzPidKeySink` (`CGEventPostToPid`) delivers chunked UTF-16 text (including emoji surrogate pairs) to unfocused window only while `AXFocusedUIElement` matches target window/element; switching window mid-stream stops immediately and reports exact `delivered_chunks`. Red if keystrokes leak into wrong window or activate app. | **Gap: requires_macos_or_linux_host** | `cargo test --lib desktop::macos::background_keyboard -- --nocapture` (plus live two-window focus-drift probe on macOS host) |
| `LIN-X11-LIVE` | Linux Xorg / Xvfb (`DISPLAY=:N`) | MIT-SHM capture + XTest shared-foreground input + XInput2 physical monitoring + `session.rs` live lock/socket probe without breaking bare Xvfb. Red if XTest is advertised as strict background or dead socket answers true. | **Gap: requires_macos_or_linux_host** | `cargo test --lib session -- --nocapture && cargo test --test native_linux_suite -- --nocapture` |
| `LIN-ATSPI-READBACK` | Linux X11 & Wayland (GTK / Qt / Chromium real editable + password widgets) | AT-SPI `EditableText` write + chunked readback across Unicode scalar (GTK) and UTF-16 (Chromium/Qt) peers, including emoji surrogate boundaries; password field returns `PasswordUnverifiable` without reading text; Wayland AT-SPI local coords never treated as global screen coords. | **Gap: requires_macos_or_linux_host** | `cargo test --offline --manifest-path tests/wu-3.1/Cargo.toml text_verify` (plus live GTK/Qt/Chromium AT-SPI fixture after W1 `xa11y-linux` hand-off) |
| `LIN-GNOME-PORTAL` | Linux GNOME Wayland (`XDG_CURRENT_DESKTOP=GNOME`, fractional scale e.g. 125%/150%) | Form A `--no-default-features --features wayland`: `has_layer_shell()` returns `Some(false)` without `crate::overlay`; W1 capture-only `WaylandDesktop` reports `input_injection = false` and fails closed on `DESKDIVE_WAYLAND_REMOTE_DESKTOP=1` until `DesktopDriver::release_backend_inputs` is wired in W1 merge / W3; after W3 write enablement, `PortalRemoteDesktop` delivers pointer/keyboard via D-Bus (and EIS pointer once `reis` is wired) with `DesktopCore::release` cleanup propagation and revoking portal `Session.Closed` fails closed immediately. | **Gap: requires_macos_or_linux_host** | `cargo check --no-default-features --features wayland && cargo test --features wayland --lib desktop::wayland -- --nocapture` (plus live GNOME fractional-scale run after W1 merge / W3 write enablement) |
| `LIN-KDE-KWIN` | Linux KDE Plasma Wayland (`XDG_CURRENT_DESKTOP=KDE`) | KWin `ScreenShot2` capture + `deskdive.desktop` registration preservation + Portal/KWin shared-foreground input; `has_layer_shell()` returns `Some(true)` without `crate::overlay`. | **Gap: requires_macos_or_linux_host** | `cargo test --features wayland --lib desktop::kwin -- --nocapture && cargo test --features wayland --lib desktop::wayland -- --nocapture` |
| `LIN-SWAY-HYPR` | Linux Sway (`SWAYSOCK`) & Hyprland (`HYPRLAND_INSTANCE_SIGNATURE`) | Runtime signature overrides leaked `KDE_FULL_SESSION`; `grim` capture + `has_layer_shell() == Some(true)`; shared virtual seat reported as `SharedForeground` (never strict background); Hyprland opt-in background keyboard only when `COMPUTER_USE_LINUX_HYPRLAND_BACKGROUND=1`. | **Gap: requires_macos_or_linux_host** | `cargo test --features wayland --lib desktop::wayland::compositor -- --nocapture` (plus live Sway & Hyprland session run; do **not** substitute XWayland for native Wayland) |

---

## 3. W1/W3 Pending Wiring Dependencies

1. `src/desktop/driver.rs` (`WU-0.1`) → `src/desktop/wayland.rs` (`WU-3.1`): add default `fn release_backend_inputs(&self) -> Result<(), DesktopError> { Ok(()) }` to `Driver` and invoke it in `DesktopCore::release` during W1 merge, then override on `WaylandDesktop` and re-enable `DESKDIVE_WAYLAND_REMOTE_DESKTOP=1` write mounting for W3 Linux host verification (exact steps in `evidence/wu-3.1/root_cargo_wiring.md` §5.1).
2. `crates/cua-a11y/xa11y-{macos,linux}/`: owned by `WU-1.1` during W0/W1 bulk import; `WU-3.1` takes ownership after W1 merge to wire `window_scope`, `background_keyboard`, and `text_verify` into the `xa11y` provider traits alongside `exception_safe.m`, `atspi/bounded.rs`, and `wayland_input.rs`.
3. Root manifest / `reis` / `THIRD_PARTY_MANIFEST.md` / ratchet baseline updates: documented verbatim in `evidence/wu-3.1/root_cargo_wiring.md` for `WU-0.1`.
