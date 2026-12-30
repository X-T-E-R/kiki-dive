# Linux Wayland and X11 Guide

On Linux, Kiki Dive (via `X-T-E-R/divekit`'s `divekit-desktop` backend) detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `kikidive doctor --no-hud --json` to inspect the active backend and fix commands.

## Building Linux releases with Wayland support

Official Linux CLI archives (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, `GLIBC 2.39` baseline on Ubuntu 24.04) are built by `.github/workflows/release.yml`. When building `kiki-dive-runtime` or `kikidive` from source with optional Wayland support enabled:

```sh
cargo build --release --locked -p kiki-dive-cli --bin kikidive
# To enable optional Wayland capture/overlay features in kiki-dive-runtime:
cargo check --locked -p kiki-dive-runtime --features wayland
```

## Session selection

In rare ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `kikidive mcp`), Kiki Dive follows the declared session automatically.

```sh
kikidive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 kikidive run               # legacy env override still honored
kikidive run --forget-session                   # clear a remembered choice
kikidive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix (upstream DeskDive v0.4.0 baseline)

| Compositor | Screen capture | Overlay & tray | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin)** | `org.kde.KWin.ScreenShot2` (`21.24 ms` median on virtual KWin; `spectacle` fallback) | `wlr-layer-shell` Pill/Popover, 6 locales, `StatusNotifierWatcher` tray | Trusted `Confirm` / ACP approval cards refuse (`Unavailable`) without hardware input provenance |
| **Sway (wlroots)** | `grim` | `wlr-layer-shell` HUD, verified live `1.0 <-> 1.5` scale switching | Same hardware-origin boundary on trusted confirmation |
| **GNOME Shell** | `xdg-desktop-portal` ScreenCast (`266.5 ms` median nested) | No `wlr-layer-shell` on GNOME | Overlay unavailable; `doctor` and `self-check` report it explicitly |
| **Hyprland (wlroots)** | `grim` | `wlr-layer-shell` | Nested container test lacked a usable output; real-GPU reports and PRs welcome |

## KDE Plasma registration

Run `kikidive register` once (or `kikidive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `kikidive doctor --no-hud` checks whether the entry is present without modifying it.

## Safety boundary on native Wayland

The default mode runs actions directly and is unaffected by this section. With `execution_mode = "step_confirm"`, current Wayland pointer backends do not expose physical input origin, so confirmation cards return `Unavailable` on native Wayland and the step is refused. On Wayland desktops that provide XWayland, `--session x11` remains available for interactive confirmation.

Wayland compositors vary across distributions and GPU drivers. Issues and PRs with `kikidive doctor --no-hud --json` output are welcome.
