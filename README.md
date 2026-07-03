# yip

a screen capture utility that uses your graphics processor for graphics work. selection stays smooth on multi-4k, the picker respects fractional scale, and capture across displays works correctly under mixed dpi.

## features

- **zero-copy capture** - compositor writes straight into a wgpu-imported texture, ~4ms vs ~50-150ms shm. transparent fallback to shm if any step in the chain doesn't cooperate.
- **gpu picker** - wgpu-rendered overlay on `wlr-layer-shell` with mailbox present + 1-frame max latency. 1px crisp selection border, live tooltip showing cursor coords + selection size (logical units with `-i`, physical pixels with `-I`), and a pixel-exact magnifier under the cursor.
- **multi-monitor stitching** - capture or select across displays. HiDPI lands at native resolution, gaps between monitors are transparent. uses the OS's logical layout (not just buffer-scale, which rounds at fractional scales)
- **window-mode picker** - press `Space` in the picker and the selection snaps to whatever window the cursor is over (macOS-style)
- **always-warm daemon** - long-lived process keeps the compositor connection + warmed wgpu state across invocations.
- **fractional-scale aware** - samples at native resolution on HiDPI panels even at non-integer scales (1.25×, 1.5×, 1.666×); falls back to integer scaling on systems that don't expose it
- **multi-destination output** - write to a file, pipe to stdout (`-o -` or just a redirect), copy to clipboard (`-c`), or any combination at once.
- **cross-platform-ready** - capture and picker windowing sit behind traits with cfg-gated backends; daemon IPC sits behind a swappable transport module (unix socket today, named pipe someday). the windows backends themselves are unwritten.
- **screen recording** - `yip rec` captures a region or monitor to H.265 MP4 at a locked 60fps. same transparent picker flow (drag a region on the live desktop), hardware encode via nvenc or vaapi with software x265 fallback, border + control-panel chrome that never lands in the frames
- **so, so many runtime optimizations** - glibc heap tuned to recycle the 96 MB output buffer, hardware crc32 + zlib-rs deflate in [our mtpng fork](https://github.com/tetra-fox/mtpng), pooled wgpu staging, region-filtered captures, fast paths that skip wgpu entirely when there's nothing to stitch. ~80 ms full-desktop on 3×4K. see [OPTIMIZATIONS.md](OPTIMIZATIONS.md).

## install

nix flake:

```nix
inputs.yip.url = "github:tetra-fox/yip";
```

one-shot via nix: `nix run github:tetra-fox/yip`

cargo (any distro with vulkan + wayland dev headers): `cargo install --git https://github.com/tetra-fox/yip`

## optional features

PNG is the unconditional minimum (always works -- lossless, maximally compatible, served by `mtpng`). every other format is a cargo feature, all default-on. slim builds get PNG only:

```shell
cargo install --git https://github.com/tetra-fox/yip --no-default-features
cargo install --git https://github.com/tetra-fox/yip --no-default-features --features jpeg,qoi
```

| feature | default | what it adds                          | extra dependency                       |
| ------- | ------- | ------------------------------------- | -------------------------------------- |
| `jpeg`  | ✓       | JPEG via mozjpeg (`-e jpeg` / `.jpg`) | mozjpeg-sys (vendored, static)         |
| `pnm`   | ✓       | PNM/PPM (`-e pnm` / `.ppm`)           | none -- inline P6 encoder              |
| `qoi`   | ✓       | QOI (`-e qoi` / `.qoi`)               | qoi crate                              |
| `webp`  | ✓       | WebP via libwebp, lossy at `-q`       | libwebp-sys (vendored, static)         |
| `avif`  | ✓       | AVIF (`-e avif` / `.avif`)            | ravif (pure-Rust AV1 still-image enc.) |
| `jxl`   | ✓       | JPEG-XL (`-e jxl` / `.jxl`)           | jpegxl-rs → **libjxl** (system lib)    |

with `--no-default-features`, PNG is the only available encoder. every other `-e <format>` / `.ext` errors at runtime asking you to rebuild with the corresponding feature on.

## usage

```shell
yip                                      # all displays, png to stdout
yip -c                                   # all displays -> clipboard
yip -i                                   # interactive region picker -> stdout
yip -i -c                                # region picker -> clipboard
yip -i -o snap.png                       # region picker -> file
yip -i -o 'snap-%Y%m%d-%H%M%S.png' -c    # region picker -> file + clipboard, timestamped
yip -D -o display.png                    # interactive display picker (hover + click)
yip -d 1 -c                              # display index 1 -> clipboard
yip -r "$(slurp)" -o out.png             # slurp-compatible region (logical coords)
yip -R "0,0 1920x1080" -o out.png        # explicit region in physical pixels at max-scale
yip -i -o snap.webp -q 80                # region picker -> lossy WebP at quality 80
yip -i -o snap.avif                      # region picker -> AVIF (encoding inferred from extension)
yip --include-cursor -c                  # all displays, OS cursor included
yip daemon                               # start the daemon for warm cold-start

yip rec -o demo.mp4                      # drag a region on the live desktop, record it
yip rec -d 0 -o demo.mp4                 # record display 0 until ctrl-c (or the stop button)
yip rec --fullscreen -o demo.mp4         # record the monitor under the cursor
yip rec -r "100,100 800x600" -o demo.mp4 --duration 10   # scripted region recording
```

at least one destination (`-o`, `-c`, or a piped/redirected stdout) is required - running with no destination at an interactive terminal is an error.

## interactive picker keybinds

| key                        | detail                                                                   |
| -------------------------- | ------------------------------------------------------------------------ |
| `MouseDrag`                | select a region (region mode, `-i` / `-I`)                               |
| `Space`                    | toggle window picker mode (region mode only; no-op in display mode `-D`) |
| `Escape`                   | drop active drag → exit window mode → exit picker (display mode: exit)   |
| `Ctrl+MouseDrag`           | translate the region                                                     |
| `Shift+MouseDrag`          | lock region aspect ratio to 1:1                                          |
| `Alt+MouseDrag`            | center-anchored selection                                                |
| `Up/Down/Left/Right`       | nudge mouse by 1px                                                       |
| `Shift+Up/Down/Left/Right` | nudge mouse by 10px                                                      |
| `Scroll`                   | zoom the magnifier (fewer/more source pixels)                            |

## platform support

|                           | hyprland | sway | kwin | cosmic | gnome | windows |
| ------------------------- | -------- | ---- | ---- | ------ | ----- | ------- |
| capture                   | ✓        | ✓    | ✓    | ✓      | -     | -       |
| picker                    | ✓        | ✓    | ✓    | ✓      | -     | -       |
| zero-copy capture         | ✓        | ✓    | ✓    | ✓      | -     | -       |
| window mode (point)       | ✓        | -    | -    | -      | -     | -       |
| window mode (true window) | ✓        | ✓    | -    | -      | -     | -       |
| cursor nudge              | ✓        | ✓    | -    | -      | -     | -       |

capture uses `ext-image-capture-source-v1` + `ext-image-copy-capture-v1`, the modern replacement for `wlr-screencopy`. gnome exposes neither these nor `wlr-layer-shell` for the picker overlay; gnome support would route through `xdg-desktop-portal` and isn't on the roadmap.

window mode has two halves. **Pointing** (which window is under the cursor) needs a per-compositor IPC; only hyprland is wired today (others when their IPC is added). **True window capture** (the buffer of just that window, not a desktop crop) works wherever either `hyprland-toplevel-export-v1` (hyprland-native) or `ext-foreign-toplevel-image-capture-source-manager-v1` (portable) is advertised; the picker prefers the native path when available because it has no metadata-matching ambiguity for same-app duplicate windows. cursor nudge uses `wlr-virtual-pointer-unstable-v1` to send `wl_fixed` (24.8) sub-pixel deltas, so a key press maps to exactly 1 physical pixel even on fractional/HiDPI scales. compositors that don't expose the protocol (KWin, COSMIC) still update the selection rectangle correctly. the cursor state is updated predictively before the warp request, but the visible OS cursor doesn't follow the arrow keys.

## wayland notes

- on wayland the clipboard owner serves the data, so a process that copies and exits takes the clipboard with it. yip handles this the way wl-copy does: `-c` hands the image to a small detached helper process that serves the clipboard until you copy something else, then exits. no clipboard manager or [`wl-clip-persist`](https://github.com/Linus789/wl-clip-persist) required (they coexist fine).
- window-mode capture prefers `hyprland-toplevel-export-v1` on hyprland (identifies the window by its hyprctl address, never ambiguous), falls back to `ext-foreign-toplevel-image-capture-source-manager-v1` on other compositors (1-to-1 `(app_id, title)` matching only), and falls back to cropping the window's rect from the desktop capture when neither protocol can pin the window. both protocols capture zero-copy into a dmabuf where the driver allows, same as output capture, with shm as the fallback. crop will include any overlapping window. occluded windows may also return a stale buffer: the compositor suppresses frame callbacks while a window is fully covered, so animated apps freeze on the last visible frame; static apps are unaffected.

## motivation

a graphics program should use the graphics processor.

fueled by my disdain for ShareX -- specifically [their refusal to improve high-resolution performance](https://github.com/ShareX/ShareX/issues/3231). I filed that issue back in 2018, was essentially told 'works on my machine', and ShareX still runs as slow as ever.

design influences: [cleave](https://github.com/Exotik850/cleave) [framepipe](https://github.com/martian0x80/framepipe/) [wayshot](https://github.com/waycrate/wayshot)
