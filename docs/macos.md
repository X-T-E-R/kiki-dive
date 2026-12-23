# macOS Setup and Display Capture

Kiki Dive targets Windows x64 as its primary desktop platform. On macOS Apple Silicon, `apps/kiki-dive` is published as a **preview** app bundle for launch, rendering and exit checks only: it has no Windows-style on-screen input HUD, and interactive GUI input has not been validated end to end.

## Desktop app preview (`apps/kiki-dive`, Apple Silicon)

- **Release package**: `.github/workflows/release.yml` builds `Kiki Dive.app` on `macos-latest` (`aarch64-apple-darwin`) with `./scripts/package-desktop.sh`, producing `kiki-dive-<version>-macos-arm64.tar.gz` (~36 MB, ad-hoc signed unless `KIKIDIVE_SIGN_IDENTITY` names a certificate). `LSMinimumSystemVersion` in the bundle's `Info.plist` is `13.0`.
- **From source**: run `./scripts/package-desktop.sh` on Apple Silicon to build and sign the bundle locally.
- **Boundaries**: launch, rendering and exit were verified; interactive GUI input, live microphone/speaker interruption and a Windows-style input HUD are not part of this preview. The desktop UI labels are Chinese.
- **Permissions**: macOS prompts separately for Screen Recording (display capture) and Accessibility (pointer and keyboard control) when those features are used. After enabling Kiki Dive in System Settings → Privacy & Security, quit and reopen the app.
- **Quit**: closing the settings window keeps the app in the tray; use the tray's quit action to end it completely.

## `kikidive` CLI on macOS

The `kikidive` CLI and stdio MCP server are separate from the desktop bundle. The release workflow builds an Apple Silicon archive `kikidive-aarch64-apple-darwin.tar.gz` with a `11.0` macOS deployment target for the CLI; there is no prebuilt Intel CLI archive. Build the standalone single-file CLI from source with:

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

The terminal console, Linux session selection and host-registration commands are not part of `kikidive`; those belong to the separately built root `deskdive` binary. See [cli-and-tui.md](cli-and-tui.md) for the 12 real `kikidive` subcommands.

## Display capture

- The macOS desktop backend uses `ScreenCaptureKit` (`SCScreenshotManager`) on macOS 14 and later, falling back to Quartz on older releases. The Objective-C bridge (`build.rs`) defaults to an `11.0` deployment target, matching the release workflow.
- Build from source with the macOS 14 SDK or newer. If you override `MACOSX_DEPLOYMENT_TARGET`, keep it below `14.0` to retain the runtime Quartz fallback on older systems.
- Multi-display layout uses `NSScreen.safeAreaInsets` and AppKit `visibleFrame` for HUD placement; capture fails explicitly if a display disappears, and `desktop_observe` accepts `monitor_id` to target a single display.

Multi-monitor notch layouts and non-standard Dock positions can still have edge cases; report anything unexpected with `kikidive doctor --json`.
