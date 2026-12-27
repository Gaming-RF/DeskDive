# Linux Wayland and X11 Guide

On Linux, DeskDive detects your display server automatically and verifies that it answers, so a Wayland desktop that also exposes XWayland is recognized accurately. Run `deskdive doctor --json` to inspect the active backend and fix commands.

## Wayland is built into official Linux releases

Official Linux release archives (`x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`, `GLIBC 2.39` baseline on Ubuntu 24.04) are compiled with `--features wayland`. When building from source, pass the feature flag explicitly:

```sh
cargo install --locked --features wayland --git https://github.com/lymvista/DeskDive
```

If you build with `--no-default-features` (without `tray` or `wayland`), zero `zbus` / D-Bus crates are linked in.

## Session selection

In ambiguous cases (such as nested compositors), an interactive terminal asks once and remembers your choice. In non-interactive contexts (pipes or `deskdive mcp`), DeskDive follows the declared session automatically.

```sh
deskdive run --session wayland                  # choose explicitly (also: --session x11)
DESKDIVE_SESSION=x11 deskdive run               # override from environment
deskdive run --forget-session                   # clear a remembered choice
deskdive mcp --print-config --session wayland   # keep --session in the printed MCP command
```

## Compositor matrix (`v0.5.0`)

Verified offline in container sessions invoked explicitly with `--session wayland`:

| Compositor | Screen capture & HUD | `daemon status --json` highlights | Honest boundary |
| --- | --- | --- | --- |
| **KDE Plasma (KWin 5.27.11)** | `org.kde.KWin.ScreenShot2` (`spectacle` fallback); `wlr-layer-shell` Pill/Popover and `StatusNotifierWatcher` tray | `protocol_version: 2`, `hud_visible: true`, `confirmation_available: false`, `hold: "free"` | Input injection `ok: false` (capture-only); Stage 3 actuation and Stage 4 trusted confirmation stay gated |
| **Sway 1.10.1 (wlroots)** | `grim` capture (`HEADLESS-1`); `wlr-layer-shell` Pill rendered cleanly below the top bar | `hud_visible: true`, `confirmation_available: false`, clean foreground `daemon run` stop | Capture-only; Alpine container required host `/usr/share/fonts` for `cosmic-text` |
| **GNOME Shell 46.0** | `xdg-desktop-portal` ScreenCast (opened lazily when capture is requested) | `protocol_version: 2`, `hud_visible: false`, `confirmation_available: false` | No `wlr-layer-shell` overlay on GNOME; input injection `ok: false`; Frame Tap sharing is not available when `hud_visible` is `false` |
| **COSMIC (Pop!_OS 24.04, `cosmic-comp` 1.12)** | Built-in `ext-image-copy-capture-v1` client (no `grim`, portal prompt or registration); `wlr-layer-shell` Pill and annotations, excluded from captures | `hud_visible: true`; `confirmation_available: true` with [clicking and typing](#clicking-and-typing) on | Clicking and typing are [opt-in](#clicking-and-typing); tested nested in Xvfb with llvmpipe, not yet on a physical GPU, with physical input devices or with several monitors. See [COSMIC](#cosmic-pop_os) |
| **Hyprland (wlroots)** | `grim` with `hyprctl` output geometry and focused-window metadata (observation only) | `wlr-layer-shell` | Nested llvmpipe container lacks a usable output; physical-GPU reports welcome |

On Linux without `ffmpeg` on `PATH`, `deskdive record start --json` returns `error: "no_ffmpeg"` with an explicit install hint.

## App-exclusion coverage, AT-SPI2, and Hold disclosure

- On X11 and Wayland, optional semantic snapshots (`snapshot` and `focused_entry`) use an in-process bounded async `zbus` AT-SPI2 client (compiled out under `--no-default-features`).
- `[privacy] excluded_apps` checks native window/application identity before reading semantic trees or publishing observations. Windows whose identity cannot be verified fail closed when exclusion coverage is required.
- Wayland reports Hold and clean-exclusion capabilities honestly per compositor, refusing gestures or frame sharing whenever exclusion or hold-release safety cannot be proven.

## Opt-in ScreenCast restore token and evdev monitoring

- `[control] wayland_restore_token = true` (default `false`) stores only the ScreenCast selection token in private user storage so repeated captures can skip re-selecting the screen. Turning it off performs zero token file I/O. Restoring a selection grants zero input or approval authority.
- `[control] wayland_monitor = true` (default `false`) enables opt-in read-only evdev monitoring for physical interruption detection and deduplication. Without verified hardware `/dev/input/event*` monitoring on a live native compositor, Wayland stays strictly capture-only.
- `[control] wayland_input = true` (default `false`) lets DeskDive click and type on COSMIC. It has no effect on other compositors. See [Clicking and typing](#clicking-and-typing).

## COSMIC (Pop!_OS)

DeskDive uses native Wayland on COSMIC automatically, even though COSMIC also runs XWayland, because the X11 view there contains none of the native desktop. `deskdive doctor` shows the selected backend. To drive X11 windows instead, choose that session:

```sh
deskdive ui --session x11
export DESKDIVE_SESSION=x11   # or make it the default for your shell
```

- Capture needs a compositor with `ext-image-copy-capture-v1`, as in current COSMIC releases. Install DeskDive natively: compositors may withhold screen capture from Flatpak and other sandboxed clients.
- Clicking and typing are off until you turn them on, as described below. `--session x11` can also drive X11 (XWayland) windows, but cannot see native ones, and reports an error when no X11 window is visible.
- On a nested `cosmic-comp` 1.12, displays rotated by 90° or 270° are captured upright but partly black. `grim` 1.5 returns the same pixels, so this comes from the compositor.

### Clicking and typing

1. Turn it on in the settings file:

   ```toml
   [control]
   wayland_input = true
   ```

2. Let DeskDive read your keyboard and mouse, so that touching them stops it. Without this it refuses to click or type. Then log out and back in.

   ```sh
   sudo usermod -aG input "$USER"
   ```

   This lets **every** program you run read all keystrokes, including passwords. If you do not want that, use `--session x11`.

3. Start DeskDive. COSMIC asks whether to allow remote control. **Always allow** stores a private token in `~/.config/deskdive/remote-desktop/`, so COSMIC does not ask again. Delete that file to be asked again. If you miss the dialog at startup, answering it later still works.

`deskdive doctor` shows which step is missing. It never opens the dialog.

What to expect:

- Clicks, drags, scrolling, shortcuts and typing work in native and X11 windows. DeskDive acts only on the focused window, and switches windows with `focus_window`.
- **Risky actions wait for you.** Enter, Backspace, Delete, text with a line break and other risky actions show a confirmation card. Click **Confirm** with your mouse or touchpad to approve. Tapping works too. Clicking elsewhere or pressing a key cancels.
- **Only a physical click counts.** DeskDive accepts a click on the card only if a real mouse or touchpad reported a press at the same moment. Input from DeskDive, another program or a virtual device such as the one `ydotool` creates cannot approve. Neither can a touchscreen or pen tablet.
- If the window changes while the card is open, DeskDive does not act and asks to look again.
- Text uses the keys of your current layout. Characters that it lacks, such as `你`, work in native windows only. In X11 windows DeskDive refuses the whole text before typing any of it.
- While a launcher, the lock screen or an unknown overlay is open, DeskDive refuses to act. It also refuses to click on anything that covers the window, such as the panel or a notification.
- COSMIC does not report the popups of panel applets, such as the calendar, or a floating window in front of a focused tiled one. DeskDive cannot tell that these cover its target.
- After typing was refused in a password field, DeskDive does not type in that window again until it restarts.

## KDE Plasma registration

Run `deskdive register` once (or `deskdive register --overwrite` to update an existing entry while keeping unrelated keys) so KWin authorizes `ScreenShot2` in `~/.local/share/applications/deskdive.desktop`. `deskdive doctor` checks whether the entry is present without modifying it.

## Stage 3 and Stage 4 gating on native Wayland

Stage 3 native input actuation and Stage 4 trusted confirmation cards remain strictly gated behind independent per-compositor hardware proof (including physical `evdev` `t2 - t0 <= 100 ms` takeover latency). Container tests carry no `/dev/input/event*` devices, so native Wayland stays capture-only by default. COSMIC input and its confirmation card are opt-in for the same reason: both were tested with simulated devices only. On Wayland desktops exposing XWayland, `--session x11` provides full interactive confirmation and AT-SPI2 semantic reads (with live sampled window identity checks). Always pass `--session wayland` explicitly when testing native Wayland behavior, because automatic detection selects X11 when both are reachable, except on COSMIC.

Note: on Hide-only X11 environments without a compositor, `frame_tap` availability may differ between capability status and the native non-Hide exclusion check performed by the live sharing path.
