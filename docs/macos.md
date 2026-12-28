# macOS Setup and Display Capture

DeskDive ships prebuilt archives for macOS Apple Silicon (`aarch64-apple-darwin`, `13.4 MiB` in `v0.4.0`) and Intel (`x86_64-apple-darwin`) alongside source builds via `cargo`.

## First launch and permissions

- **Gatekeeper on downloaded binaries**: If macOS warns on the downloaded `deskdive` binary because it is not notarized yet, inspect it in System Settings -> Privacy & Security (Open Anyway) or clear the quarantine attribute after verifying `SHA256SUMS`:
  ```sh
  xattr -d com.apple.quarantine "$(command -v deskdive)"
  ```
- **Screen Recording and Accessibility**: macOS prompts separately for Screen Recording (display capture) and Accessibility (pointer and keyboard control). After enabling DeskDive in System Settings -> Privacy & Security, quit and reopen your terminal or coding agent host so the updated permissions apply.
- **Notch, safe-area HUD, and menu bar tray**: DeskDive reads `NSScreen.safeAreaInsets` and AppKit `visibleFrame` automatically to keep the pill, popover, and bottom-right companion inside the usable display area. You can add extra top padding with `--hud-top-offset <PX>`. Left-clicking the monochrome template `NSStatusBar` icon opens Quick Controls; right-clicking opens the native menu.
- **Headless runs (`--headless`)**: `deskdive run --headless`, `deskdive mcp --headless`, and `deskdive mcp --print-config` skip AppKit initialization when you do not need the floating HUD.

## Display capture (`ScreenCaptureKit` and Quartz fallback)

- Prebuilt release archives and source builds use `ScreenCaptureKit` (`SCScreenshotManager`) on macOS 14 and later with verified HUD window exclusion, and fall back to Quartz on older macOS releases.
- Build from source with the macOS 14 SDK or newer. The Objective-C bridge (`build.rs`) defaults to an `11.0` deployment target, matching the release workflow.
- If you override `MACOSX_DEPLOYMENT_TARGET`, keep it below `14.0` to retain the runtime Quartz fallback on older systems.

## Verified on Apple Silicon (v0.4.0)

Tested on bare-metal Apple M4 (`macOS 27.3`, 4K `3840x2160` 2x Retina, `1920x1080` pt):
- `250/250` core/native tests and `113/113` post-fix cross-platform suite green (including Unix IPC `SUN_LEN` fallback for long `$HOME` paths and scoped symlink checks for `/var -> /private/var`).
- Hardware-event relinquishment measured `5.57–10.63 ms p50` across drag, modifier, wait, confirm, and motor cases (`n = 10` each).
- Calm `300 ms` pre-click guard allows `2 px` drift and cancels cleanly at `3 px` user pointer movement.

## Multi-display opt-in verification

With two extended displays connected and Screen Recording permission granted, leave a visible window on screen and run the live opt-in tests from the repository root:

```sh
cargo test --locked --lib screen_capture_kit_ -- --ignored --test-threads=1
```

If a display disappears mid-run or `ScreenCaptureKit` cannot identify every requested HUD window, capture fails explicitly instead of returning stale coordinates or capturing the visible HUD. Pass `monitor_id` in `desktop_observe` to target a single display.

Multi-monitor notch layouts and non-standard Dock positions can still have edge cases; please report anything unexpected with `deskdive doctor --json`.
