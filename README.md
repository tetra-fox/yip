# awrf

a gpu-accelerated, (mostly) zero-copy screen capture utility

## features

- **zero-copy capture** via `linux-dmabuf-v1` + vulkan-hal - compositor writes straight into a wgpu-imported texture, ~4ms vs ~50-150ms shm. transparent fallback to shm if any step in the chain doesn't cooperate.
- **gpu picker** - wgpu-rendered overlay on `wlr-layer-shell` with mailbox present + 1-frame max latency. 1px crisp selection border, live tooltip showing cursor coords + selection size in physical pixels.
- **multi-monitor stitching** - capture or select across displays; HiDPI lands at native resolution; gaps between monitors fill with opaque black. uses xdg-output for the true logical layout (avoids the fractional-scale rounding bugs you get from `wl_output.scale`).
- **window-mode picker** - press `Space` in the picker and the selection snaps to whatever window the cursor is over (macOS-style). hyprland today; sway / kde / cosmic when their IPCs are wired up.
- **always-warm daemon** - long-lived process keeps the wayland connection + warmed wgpu state across invocations. plus a speculative pre-capture that fires the moment a client connects, before the request is even read off the socket.
- **fractional-scale aware** - uses `wp-fractional-scale-v1` for crisp 1:1 sampling on HiDPI panels; falls back to integer `set_buffer_scale` on compositors that don't expose it.
- **strftime in output paths** - `-o snap-%Y%m%d-%H%M%S.png` expands against local time, so hotkey users get timestamped filenames without shell wrapping.
- **multi-destination output** - write to a file, pipe to stdout (`-o -` or just a redirect), copy to clipboard (`-c`), or any combination at once.
- **persistent on-disk pipeline cache** - vulkan shader cache hashes the shader sources and persists between runs, so cold starts skip pipeline compile after the first run on a given GPU.
- **cross-platform-ready** - capture, picker windowing, and daemon IPC transport all live behind traits with cfg-gated backends. the windows port is structurally in place, just unwritten.

## usage

### one-shot

`awrf

## keybinds

| key | detail |
| - | - |
| `MouseDrag` | draws a region to capture |
| `Ctrl+MouseDrag` | translates the selected region |
| `Shift+MouseDrag` | locks region selection to 1:1 aspect ratio |
| `Alt+MouseDrag` | center-anchored selection |
| `Shift+Alt+MouseDrag` | centered square (combines the two above) |
| `Escape` | dismiss region selector/deselect region |
| `Up/Down/Left/Right` | nudge mouse by 1px |
| `Shift+Up/Down/Left/Right` | nudge mouse by 10px |

## wayland notes

- arboard is used for copy to clipboard functionality. on wayland, the clipboard owner serves the data, so when awrf exits, the clipboard is emptied. [`wl-clip-persist`](https://github.com/Linus789/wl-clip-persist) is recommended to work around this.
- arrow-key cursor nudging uses `wlr-virtual-pointer-unstable-v1` directly, sending wl_fixed (24.8) sub-pixel deltas so a press = exactly 1 physical pixel even on fractional/HiDPI scales. compositors that don't expose this protocol (KWin, COSMIC) will still update the selection rectangle correctly — the cursor_vd state is updated predictively before the warp request — but the visible OS cursor won't move with the arrow keys. screen capture and clipboard work fine on those compositors; only the cursor sync is lost.
- captures don't include the mouse pointer (we pass `Options::empty()` to the screencopy session). this is intentional - the picker draws its own UI and the OS cursor is rarely what you want in a screenshot.
- awrf's picker windows use `app_id = "awrf"`, useful for compositor windowrules (e.g. hyprland: `windowrulev2 = noanim, class:^(awrf)$`).

---

fueled by my disdain for ShareX -- specifically [their refusal to improve high-resolution performance](https://github.com/ShareX/ShareX/issues/3231). I filed that issue back in 2018, was essentially told 'works on my machine', and ShareX still runs as slow as ever.

design influences: [cleave](https://github.com/Exotik850/cleave) and [framepipe](https://github.com/martian0x80/framepipe/)
