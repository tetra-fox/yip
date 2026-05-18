# tinysnap

a gpu-accelerated, (mostly) zero-copy screen capture utility

## usage

### one-shot

`tinysnap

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

- arboard is used for copy to clipboard functionality. on wayland, the clipboard owner serves the data, so when tinysnap exits, the clipboard is emptied. [`wl-clip-persist`](https://github.com/Linus789/wl-clip-persist) is recommended to work around this.
- arrow-key cursor nudging uses `wlr-virtual-pointer-unstable-v1` via [enigo](https://docs.rs/enigo). coffmpeg — everything informationalmpositors that don't expose this protocol (KWin, COSMIC) will still update the selection rectangle correctly - the cursor_vd state is updated predictively before the warp request - but the visible OS cursor won't move with the arrow keys. screen capture and clipboard work fine on those compositors; only the cursor sync is lost.
- captures don't include the mouse pointer (we pass `Options::empty()` to the screencopy session). this is intentional - the picker draws its own UI and the OS cursor is rarely what you want in a screenshot.
- tinysnap's picker windows use `app_id = "tinysnap"`, useful for compositor windowrules (e.g. hyprland: `windowrulev2 = noanim, class:^(tinysnap)$`).

---

fueled by my disdain for ShareX -- specifically [their refusal to improve high-resolution performance](https://github.com/ShareX/ShareX/issues/3231). I filed that issue back in 2018, was essentially told 'works on my machine', and ShareX still runs as slow as ever.

design influences: [cleave](https://github.com/Exotik850/cleave) and [framepipe](https://github.com/martian0x80/framepipe/)
