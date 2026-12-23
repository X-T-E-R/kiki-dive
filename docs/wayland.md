# Linux Wayland and X11 Guide

Kiki Dive's desktop app (`apps/kiki-dive`) is not packaged for Linux, and the Linux `kikidive` CLI archives built by `.github/workflows/release.yml` (`x86_64-unknown-linux-gnu`) do not enable the Cargo `wayland` feature — `apps/rust-cua/Cargo.toml` does not forward it. Out of the box on Linux, the `kikidive` binary and default `deskdive` core build only carry the X11 desktop backend.

## Using the Wayland backend from source

To use the lower-level core runtime on a Linux Wayland desktop, build the root `deskdive` binary from the repository root with the feature explicitly enabled:

```sh
cargo build --locked --release --features wayland --bin deskdive
```

That produces `target/release/deskdive` with the Wayland backend, Linux session selection (`--session wayland|x11`, `--forget-session`, `DESKDIVE_SESSION`) and the Linux `deskdive register` subcommand. These belong to the source-built root `deskdive` binary only; the `kikidive` CLI has no Wayland feature, no session-selection flag and no registration subcommand.

Use the same source-built binary for diagnostics:

```sh
./target/release/deskdive doctor --json
```

On Linux, the core runtime detects the display server and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Only `deskdive` exposes the `--session` override.

## Session selection (source-built `deskdive`)

In ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `deskdive mcp`), the binary follows the declared session automatically.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix (core backend with `--features wayland`)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`spectacle` fallback) | `wlr-layer-shell` Pill/Popover, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live HiDPI scale switching | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## KDE Plasma registration

Using the source-built `deskdive` binary (built with `--features wayland` on Linux), run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

The default mode runs actions directly and is unaffected by this section. With `execution_mode = "step_confirm"`, current Wayland pointer backends do not expose physical input origin, so confirmation cards return `Unavailable` on native Wayland and the step is refused. On Wayland desktops that provide XWayland, `--session x11` remains available in the source-built `deskdive` binary for interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `deskdive doctor --json` output from the source-built binary are welcome in the issue tracker.
