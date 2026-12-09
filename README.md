# yip

A screen capture utility that uses the graphics processor for graphics work. Selection stays smooth on multi-4K setups, the picker respects fractional scaling, and capture across displays works correctly under mixed DPI.

## Features

- **Zero-copy capture** - The compositor writes straight into a wgpu-imported texture, ~4ms vs ~50-150ms over shm. Falls back to shm if any step in the chain doesn't cooperate.
- **Multi-monitor stitching** - Capture or select across displays. HiDPI lands at native resolution, and gaps between monitors are transparent. Uses the OS's logical layout, which stays exact where buffer-scale rounds at fractional scales.
- **GPU picker** - wgpu-rendered overlay (`wlr-layer-shell` on Wayland, a fullscreen window on GNOME, one topmost window per monitor on Windows) with mailbox present and 1-frame max latency. 1px crisp selection border, a live tooltip with cursor coords and selection size (logical units with `-i`, physical pixels with `-I`), and a pixel-exact magnifier under the cursor.
- **Window-mode picker** - Press `Space` in the picker and the selection snaps to whatever window the cursor is over (macOS-style).
- **Always-warm daemon** - A long-lived process keeps the compositor connection and warmed wgpu state across invocations.
- **Fractional-scale aware** - Samples at native resolution on HiDPI panels even at non-integer scales (1.25x, 1.5x, 1.666x). Falls back to integer scaling on systems that don't expose fractional scale.
- **Multi-destination output** - Write to a file, pipe to stdout (`-o -` or just a redirect), copy to the clipboard (`-c`), or any combination at once.
- **Cross-platform** - Capture, picker windowing and daemon IPC sit behind cfg-gated backends: Wayland and a unix socket on Linux, DXGI desktop duplication, win32 overlay windows and a named pipe on Windows.
- **Screen recording** - `yip rec` captures a region, window or display to H.265 MP4 at a constant frame rate (60fps by default on Linux, `--fps` sets it). Same picker flow as screenshots, NVENC hardware encode with a software x265 fallback, and border + control-panel chrome that never lands in the frames.
- **So, so many runtime optimizations** - ~80 ms full-desktop on 3x 4K
  - glibc heap tuned in the daemon to recycle the 96 MB output buffer
  - Hardware crc32 + zlib-rs deflate in [a mtpng fork](https://github.com/tetra-fox/mtpng)
  - Pooled wgpu staging
  - Region-filtered captures
  - Fast paths that skip wgpu entirely when there's nothing to stitch

## Installation

Nix flake:

```nix
inputs.yip.url = "github:tetra-fox/yip";
```

One-shot via Nix: `nix run github:tetra-fox/yip`

Cargo: `cargo install --git https://github.com/tetra-fox/yip`. On Linux this needs these dev packages:

- wayland, libxkbcommon, libgbm, libdrm, zlib, pipewire
- ffmpeg (for `rec`, dropped by `--no-default-features`)
- pkg-config
- libclang (bindgen for the ffmpeg bindings)

At runtime yip loads Vulkan, so it needs a Vulkan driver and the Vulkan loader.

## Cargo features

yip writes PNG for screenshots and H.265 MP4 for recordings. For another format, pipe: `yip -o - | magick - shot.avif`.

| Feature         | Description                                                                                                      |
| --------------- | ---------------------------------------------------------------------------------------------------------------- |
| `rec` (default) | Screen recording via the system ffmpeg. `--no-default-features` builds screenshot-only and drops the ffmpeg link |
| `ffmpeg-static` | Links ffmpeg statically, for portable release builds                                                             |

## Usage

```shell
yip > shot.png                           # all displays, png via stdout
yip -c                                   # all displays -> clipboard
yip -i | wl-copy --type image/png        # interactive region picker -> stdout
yip -i -c                                # region picker -> clipboard
yip -i -o snap.png                       # region picker -> file
yip -i -o 'snap-%Y%m%d-%H%M%S.png' -c    # region picker -> file + clipboard, timestamped
yip -D -o display.png                    # interactive display picker (hover + click)
yip -d 1 -c                              # display index 1 -> clipboard
yip -r "$(slurp)" -o out.png             # slurp-compatible region (logical coords)
yip -R "0,0 1920x1080" -o out.png        # explicit region in physical pixels at max-scale
yip --include-cursor -c                  # all displays, OS cursor included
yip daemon start                         # keep the capture backend and gpu warm between captures

yip rec -o demo.mp4                      # pick a region or window, record it
yip rec -d 0 -o demo.mp4                 # record display 0 until ctrl-c (or the stop button)
yip rec --fullscreen -o demo.mp4         # record the active display
yip rec -r "100,100 800x600" -o demo.mp4 --duration 10   # scripted region recording
yip rec --audio -d 0 -o demo.mp4         # with desktop audio (aac, straight from pipewire)
```

At least one destination (`-o`, `-c`, or a piped or redirected stdout) is required. Running with no destination at an interactive terminal is an error.

## Picker keybinds

| Key                        | Action                                                                           |
| -------------------------- | -------------------------------------------------------------------------------- |
| `MouseDrag`                | Select a region (region mode, `-i` / `-I`)                                       |
| `Space`                    | Toggle window mode (region mode only, no-op in display mode `-D`)                |
| `Escape`                   | Drop the active drag -> exit window mode -> exit the picker (display mode: exit) |
| `Ctrl+MouseDrag`           | Move the region                                                                  |
| `Shift+MouseDrag`          | Lock the region to a 1:1 square                                                  |
| `Alt+MouseDrag`            | Select from the center out                                                       |
| `Up/Down/Left/Right`       | Move the cursor by 1 physical pixel                                              |
| `Shift+Up/Down/Left/Right` | Move the cursor by 10 physical pixels                                            |
| `Scroll`                   | Zoom the magnifier (fewer/more source pixels)                                    |
| `Tab`                      | Hide/show the tooltip and magnifier                                              |

## Platform support

|                           | Hyprland | sway | KWin (6.8+) | COSMIC | GNOME | Windows |
| ------------------------- | -------- | ---- | ----------- | ------ | ----- | ------- |
| Capture                   | 🗸        | 🗸    | 🗸           | 🗸      | 🗸     | 🗸       |
| Picker                    | 🗸        | 🗸    | 🗸           | 🗸      | 🗸     | 🗸       |
| Zero-copy capture         | 🗸        | 🗸    | ×           | 🗸      | ×     | ×       |
| Window mode (point)       | 🗸        | 🗸    | 🗸           | 🗸      | ×     | 🗸       |
| Window mode (true window) | 🗸        | 🗸    | 🗸           | 🗸      | ×     | 🗸       |
| Cursor nudge              | 🗸        | 🗸    | 🗸           | 🗸      | ?     | 🗸       |
| Recording                 | 🗸        | 🗸    | 🗸           | 🗸      | 🗸     | 🗸       |
| Recording region + audio  | 🗸        | 🗸    | 🗸           | 🗸      | 🗸     | ×       |
| Recording chrome          | 🗸        | 🗸    | 🗸           | 🗸      | ×     | ×       |

- Windows records whole displays only (`-d`, `--fullscreen`)
- Capture uses `ext-image-capture-source-v1` + `ext-image-copy-capture-v1`, the successor to `wlr-screencopy`. Without those, KWin stills go through the `org.kde.KWin.ScreenShot2` D-Bus interface and recordings through `zkde_screencast_unstable_v1`
- Windows captures with DXGI desktop duplication
- GNOME captures and records through mutter's `org.gnome.Mutter.ScreenCast` D-Bus interface, with no permission prompt. GNOME has no `wlr-layer-shell`, so the picker is a fullscreen window, and it shows a still even when picking a recording area
- GNOME has no window mode, no recording chrome (stop with ctrl-c or `--duration`), no `--fullscreen` and no `-c`, since it has no data-control protocol
- Cursor nudge on GNOME is untested on a real session
- On sway 1.11, which lacks the toplevel capture source, a window records as the region it covers. sway 1.12 records the window itself

Window mode, per compositor:

|          | Pointing (which window is under the cursor) | True window capture (the buffer of just that window)   |
| -------- | ------------------------------------------- | ------------------------------------------------------ |
| Hyprland | hyprctl IPC                                 | `hyprland-toplevel-export-v1`                          |
| sway     | sway IPC                                    | `ext-foreign-toplevel-image-capture-source-manager-v1` |
| KWin     | `org_kde_plasma_window_management`          | ScreenShot2 `CaptureWindow`                            |
| COSMIC   | `zcosmic_toplevel_info_v1`                  | `ext-foreign-toplevel-image-capture-source-manager-v1` |
| Windows  | `EnumWindows`                               | `PrintWindow`                                          |

- On COSMIC the snap outline includes the server-side title bar, which the window capture leaves out
- COSMIC reports no stacking order, so overlapping floating windows can snap to the wrong one

`yip rec --fullscreen` records the active display:

| Compositor | Active display                  |
| ---------- | ------------------------------- |
| Hyprland   | Under the cursor                |
| KWin       | KWin's active output            |
| sway       | The focused output              |
| COSMIC     | The output of the active window |
| Windows    | Under the cursor                |

Cursor nudge sends `wl_fixed` (24.8) sub-pixel positions, so a key press moves exactly 1 physical pixel at fractional and HiDPI scales. It uses the first of these the compositor offers:

- `pointer-warp-v1`
- `wlr-virtual-pointer-unstable-v1`
- KWin's `org_kde_kwin_fake_input`
- `SetCursorPos` on Windows

## Wayland notes

- On Wayland the clipboard owner serves the data, so a process that copies and exits takes the clipboard with it. yip handles this the way wl-copy does: `-c` hands the image to a small detached helper process that serves the clipboard until the next copy replaces it, then exits. No clipboard manager or [`wl-clip-persist`](https://github.com/Linus789/wl-clip-persist) required (they coexist fine).
- Window-mode capture on Hyprland prefers `hyprland-toplevel-export-v1` (finds the window by its hyprctl address), then `ext-foreign-toplevel-image-capture-source-manager-v1`, then a crop of the window's rect from the desktop capture. The ext route needs the window paired 1-to-1 with a listed toplevel, by `(app_id, title)` or else by `app_id` alone. Both protocols capture zero-copy into a dmabuf where the driver allows, with shm as the fallback.
- A crop includes any overlapping window.
- An occluded window may return a stale buffer. The compositor suppresses frame callbacks while a window is fully covered, so animated apps freeze on the last visible frame. Static apps are unaffected.

## Motivation

A graphics program should use the graphics processor.

Fueled by disdain for ShareX, specifically [its refusal to improve high-resolution performance](https://github.com/ShareX/ShareX/issues/3231). The issue was filed in 2018, got an answer of 'works on my machine', and ShareX still runs as slow as ever.

Design influences: [cleave](https://github.com/Exotik850/cleave), [framepipe](https://github.com/martian0x80/framepipe/), [wayshot](https://github.com/waycrate/wayshot)
