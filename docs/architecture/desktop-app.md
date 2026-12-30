# The desktop app

Kiki Dive's desktop app is one process: a UI on [Native Shell](../../vendor/nsh)
(real AppKit and Win32 windows, no WebView), the backend it drives, and the
resident daemon the backend runs inside the same process.

```text
apps/kiki-dive                the UI                 what is shown, what was pressed (on vendor/nsh)
  └─ crates/kiki-desktop-core the desktop backend    settings, assistant, voice, sessions, plugins
       ├─ apps/kiki-dive-cli  CLI & orchestration    SkyDive, Operator v2, BYOK chat (single bin: kikidive)
       ├─ kiki-dive-runtime   the resident daemon    control, HUD, hotkeys, audio, recording, IPC (src/)
       ├─ workers/voice-transcribe                   separate process: transcribe.cpp ASR worker (MIT)
       └─ X-T-E-R/divekit (external repo, MIT OR Apache-2.0) divekit-desktop, divekit-devices, divekit-frame, divekit-local-ipc
```

Dependencies point down only. `kiki-dive-runtime`, `apps/kiki-dive-cli`, and the standalone `X-T-E-R/divekit` action layer build without the GUI shell (`cargo tree` shows no `nsh`). In desktop packages, `tools/kikidive-shim` is bundled alongside `kiki-dive` as `kikidive` to forward CLI invocations to `kiki-dive --cli` without shipping a second copy of the full runtime.

## Who owns what

**The backend owns all state.** Settings on disk, the assistant's state machine,
polling, retries, downloads, the order in which settings are saved: all of it is
in `kiki-desktop-core`, which knows no UI toolkit and is tested without one. The
UI keeps only what one view needs: a draft being typed, what is folded open.

**The backend asks for windows; the UI makes them.** `WindowHost`
(`crates/kiki-desktop-core/src/host.rs`) is everything the backend needs of a
window system: the monitors, the capsule's place and visibility, the settings
window, plugin overlays, quitting. The calls answer once the window system has,
so a failure reaches the command that asked. `apps/kiki-dive/src/windows`
implements it; a test implements it with a struct.

**What happens is told once.** `DesktopEvent` is the only way the backend speaks
to the UI. `Store` (`apps/kiki-dive/src/store.rs`) turns the events into signals;
views follow the signals. When the UI falls behind and events are dropped, the
store reads everything again.

## Changing a setting

`Store::change(row, edit)` is the only way a page changes a setting:

1. the edit is applied to the shown settings at once;
2. it waits in one queue, saved in the order asked, together with those waiting
   beside it;
3. the backend reads the file, applies the edit to what is there now, checks and
   writes it, then has the running services take it over;
4. if a batch does not go together, each edit is tried alone. One that fails puts
   its error on its own row and leaves the others saved.

A setting that is saved but that a running service has not taken over is reported
as exactly that. A file that cannot be read is never overwritten: changes are
refused until the user keeps a copy and resets it.

## When a page goes

A page's tasks and listeners end with it; what the user asked for does not.

- What is changed through a command goes through `Store::finish` (`Job` on the
  pages does): it runs to its end, second step included, and a failure shows over
  whatever page the user is on by then.
- What is still being typed is taken before the page or the window goes.
  `Nav::leave` queues behind the field's event, since events are heard later than
  they are sent. Whatever leads away from a page has to go through it.

## Windows

| Window | Kind | Notes |
|---|---|---|
| Settings | normal | closing it destroys its content; the app stays in the tray |
| Capsule (orb, bar, card) | floating panel | see-through, on top, on every desktop, out of the taskbar and out of screenshots; takes the keyboard only as the card |
| Plugin overlays | overlay | click-through; out of screenshots; drawn by the host from the plugin's manifest |
| Pointer, keys, annotations | the daemon's own HUD | one layered window, not part of the UI |

On Windows the capsule is placed in physical pixels through Win32, because the
backend counts in them and points round differently on monitors of different
scales. Elsewhere it is placed in points.

Windows itself keeps the floating windows out of every screenshot; where it
refuses, the settings say so. On macOS the app hands their numbers to the capture
in its own process (`cua_desktop::desktop::KeptOut`, re-exported via `kiki_dive_runtime::desktop::KeptOut`): a service that runs outside the
app does not know them, and shows them.

`RUSTCUA_UI_CAPTURABLE=1` leaves the floating windows in screenshots, for tests
that look at them.

## The process

- A second start shows the settings of the first and ends.
- The app's own executable also runs as SkyDive's media worker when its first
  argument asks for that (`kiki_desktop_core::run_as_worker`).
- Quitting stops the running task, then the daemon, then the windows. When the
  system ends the session, the daemon is stopped from the quit listener.

## Building and testing

```
cargo run -p kiki-dive
cargo test -p kiki-dive            # the UI on Native Shell's headless engine: no window, no sound
cargo test -p kiki-desktop-core
scripts/package-desktop.ps1        # Windows: a folder and a zip that run on a clean computer
scripts/package-desktop.sh         # macOS: Kiki Dive.app
```

A page's test presses and types as a user does, then reads the settings file or
the texts on screen. What only a real window shows (colors, placement, focus, the
tray) is checked on a real desktop.
