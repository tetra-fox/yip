# tinysnap architecture

Region-picker screen capture for Wayland. Two latency wins over the existing tooling:
zero-copy GPU capture (compositor → wgpu texture, no CPU touch), and a GPU-rendered
picker UI with sub-frame input latency. Optional always-warm daemon eliminates cold
start.

This doc explains how the pieces fit together. For protocol/build trivia see
[`README.md`](README.md); for cross-cutting decisions see project memory under
`~/.claude/projects/-home-tetra-Documents-git-tinysnap/memory/`.

## Scope

- **In:** Linux, Wayland, single GPU, ext-image-copy-capture-v1 compositors.
  Hyprland is the dev/test target; KDE Plasma 6+ and GNOME 48+ should work
  unmodified once they ship the protocol.
- **Out:** X11 (forever). Multi-GPU. Tiled-modifier dmabuf import on the daemon
  path (it works in the one-shot path; daemon path falls back to shm).
- **Future:** Windows. Code is structured so a Windows backend can replace
  [`src/wayland.rs`](src/wayland.rs) + [`src/wayland/`](src/wayland/) and
  [`src/picker/wayland.rs`](src/picker/wayland.rs) without touching the
  shared picker logic (input routing, geometry, render, stitch).

## End-to-end pipeline

```
                        ┌── one-shot ─────┐    ┌── daemon-relayed ──┐
$ tinysnap -r           │  cargo run path │    │  unix socket relay │
        │               └────────┬────────┘    └──────────┬─────────┘
        ▼                        ▼                        ▼
   parse Cli ─────► daemon::try_dispatch ─── socket open? ──► daemon handles it
                                                              (rest of pipeline
                                                               runs in daemon
                                                               process)
                                              │
                                              │ no daemon
                                              ▼
              ┌──────────────────────────────────────────────────────┐
              │              start prewarm thread (wgpu)              │
              │  ┌────────────────────────────────────────────────┐  │
              │  │ wgpu::Instance + request_adapter + open_device │  │
              │  │ (open_with_callback injects                    │  │
              │  │  VK_EXT_image_drm_format_modifier when avail)  │  │
              │  └────────────────────────────────────────────────┘  │
              └──────────────┬───────────────────────────────────────┘
                             │ in parallel
                             ▼
              ┌──────────────────────────────────────────────────────┐
              │       wayland::setup: bind globals, enumerate         │
              │  outputs, await xdg-output logical layout             │
              └──────────────┬───────────────────────────────────────┘
                             │
              ┌──────────────▼───────────────────────────────────────┐
              │  capture_all_outputs (Pick, no flags, or -r X,Y,W,H): │
              │    1. try capture_outputs_dmabuf  ──► success: 4ms    │
              │    2. on Ok(None) fall through                        │
              │    3. capture_outputs (shm) ──────► success: ~50-150ms│
              └──────────────┬───────────────────────────────────────┘
                             ▼
              ┌──────────────────────────────────────────────────────┐
              │  picker::pick — wlr-layer-shell OVERLAY per output,   │
              │  wgpu samples screenshot textures + dim shader,       │
              │  mouse drag → selection rectangle,                    │
              │  release → gpu_stitch → mtpng → save / clipboard.     │
              │  Non-pick: capture_full or capture_region runs the    │
              │  same gpu_stitch headlessly (no overlay surfaces).    │
              └──────────────────────────────────────────────────────┘
```

The `-d X` single-display fast path is the one exception: it skips wgpu
entirely, capturing one output via shm and saving the buffer as-is.

## Process model

**One-shot** ([`src/main.rs`](src/main.rs)): every invocation cold-starts wgpu +
wayland. `prewarm()` runs on a background thread to overlap vulkan-loader init
(~30-80ms) with wayland setup (~few ms). The picker path now blocks on prewarm
before capture so it can query the driver's supported dmabuf modifiers — usually
prewarm has already finished by then.

**Daemon** ([`src/daemon/`](src/daemon/)): user runs `tinysnap daemon`, which
binds `$XDG_RUNTIME_DIR/tinysnap.sock`. Subsequent invocations connect, send
their parsed `Cli`, and print the daemon's stdout/stderr verbatim. The daemon
keeps the wayland connection + warmed wgpu state alive, so cold-start drops to
~ms.

The daemon does one extra trick: a **speculative pre-capture**. The socket
worker sends a `Hint` message immediately on accept — before reading the
request — so the event loop can start `capture_outputs` in parallel with the
worker's read+parse. By the time the actual `Request` arrives, the daemon
usually has a fresh capture cached. A registry mutation between `Hint` and
`Request` (hot-plug) invalidates the cache via `take_consistent_cache`.

Concurrency limits: one in-flight picker at a time. Concurrent picker requests
are rejected with a clear error rather than queued — a second picker would
fight the first for keyboard focus.

## Capture pipeline

All capture goes through [`src/wayland.rs`](src/wayland.rs):
[`Capturer`](src/wayland.rs) holds globals, [`State`](src/wayland.rs) holds
session/output state across event-queue dispatches. There are two methods:

### `capture_outputs` (shm fallback, always works)

1. For each output: create source + session, await `BufferSize`/`ShmFormat`/`Done`.
2. Allocate a `memfd_create`'d shm buffer per output; create wl_buffer.
3. Attach buffers to frames; fire `capture()`.
4. Await `Ready` on every frame (parallel — wall time = max(per-monitor), not sum).
5. CPU-decode each shm buffer's pixels via `decode_to_rgba` in a rayon pool
   (Argb8888 → Rgba8 swizzle, optionally y-inverted from frame transform).
6. Tear down: destroy frame, buffer, pool, session, source. Then a single
   `event_queue.roundtrip` so the compositor finishes cleanup before the next
   capture starts. **Required on Hyprland** — sequential captures from the
   same client otherwise get empty buffers for every output after the first.

### `capture_outputs_dmabuf` (zero-copy fast path)

1. Bind `linux-dmabuf-v1` at setup time. If absent, this method always returns
   `Ok(None)` (caller falls back to shm).
2. For each session, the compositor sends `DmabufDevice` (a packed `dev_t`)
   and zero-or-more `DmabufFormat { fourcc, modifiers }` events alongside the
   shm advertisement.
3. Decision: pick a fourcc whose compositor-advertised modifier list overlaps
   with the **vulkan driver's supported list** (queried via the callback —
   see picker pipeline below). `pick_dmabuf_format` drops `DRM_FORMAT_MOD_INVALID`
   from the intersection because Vulkan's explicit-modifier import can't use it.
4. Open the DRM render node from the advertised `dev_t` (matched by `st_rdev`
   in `/dev/dri`). Build a [`gbm::Device`](src/dmabuf.rs).
5. Allocate a `gbm::BufferObject` with the intersection list; gbm + driver
   pick the actual modifier. Verify the chosen modifier is in our list (refuse
   `INVALID` since we can't import it explicitly).
6. Wrap the bo's dmabuf fd as a `wl_buffer` via `linux-dmabuf-v1`'s
   `create_params` + `add` + `create_immed` (synchronous). One `add` call per
   plane; we filter to single-plane formats so this is always plane 0.
7. Attach to the frame as in shm; fire `capture()`; await `Ready`.
8. **Capture failure is recoverable.** If the compositor sends `Failed` (e.g.
   it dislikes the modifier we picked), `capture_outputs_dmabuf` returns
   `Ok(None)` so the caller falls through to shm.
9. On success: each output yields a `DmabufHandle { fd, stride, offset, fourcc,
   modifier, _keepalive: BufferObject }`. The keepalive holds the gbm bo
   alive until import.

### Why two paths

Some compositor + GPU combos won't advertise dmabuf, won't accept any modifier
we can allocate, or fail on capture. Forcing dmabuf would lose those users.
The shm path is what `wl-screenrec` and `wayshot` have always used — it's
slow but reliable. The dmabuf path is a strict latency improvement on top.

On the test rig (Hyprland + NVIDIA + 3× 4K monitors), shm capture takes
**~136ms** end-to-end (compositor copy + CPU swizzle + wgpu upload).
Dmabuf takes **~4ms** (compositor blit only; sampling is free).

## Picker pipeline

[`src/picker/`](src/picker/) is a wgpu app that displays the captured frames
dimmed, with a click-and-drag selection rect. The Linux windowing backend is
[`src/picker/wayland.rs`](src/picker/wayland.rs) — `wlr-layer-shell` directly
on top of `smithay-client-toolkit`, no winit. Backend-agnostic input
([`PickerInput`](src/picker/input.rs)) feeds into
[`handle_picker_input`](src/picker/app.rs) so a future Windows backend (winit
+ transparent topmost HWND per monitor) can drop in alongside without
touching the shared input/geom/render/stitch code.

### Init

[`prewarm()`](src/picker/render.rs) creates the `wgpu::Instance` + `Adapter`,
then opens the `Device` via one of two paths:

- `try_open_device_with_dmabuf_modifier` — drops to wgpu-hal, calls
  `Adapter::open_with_callback` to push `VK_EXT_image_drm_format_modifier`
  onto the enabled-extensions list, then `Adapter::create_device_from_hal`
  to bring up the wgpu Device on top.
- Falls back to `adapter.request_device(...)` on non-vulkan backends or
  when the extension isn't supported.

The result is a `Prewarmed { instance, adapter, device, queue }`.

### Texture upload (the dmabuf vs shm branch)

[`create_picker_state`](src/picker/render.rs) walks the placements and turns
each one's source into a `wgpu::TextureView`:

- **Shm:** `queue.write_texture` uploads the CPU-decoded bytes into a fresh
  `Rgba8UnormSrgb` texture.
- **Dmabuf:** [`dmabuf::import_to_wgpu`](src/dmabuf.rs) goes through wgpu-hal:
  build `vk::ImageCreateInfo` with `ExternalMemoryImageCreateInfo` chained
  (`DMA_BUF_EXT` handle type), `tiling=DRM_FORMAT_MODIFIER_EXT` plus a
  `VkImageDrmFormatModifierExplicitCreateInfoEXT` carrying the per-plane
  `VkSubresourceLayout` for tiled modifiers (or `tiling=LINEAR` for
  `DRM_FORMAT_MOD_LINEAR`). `vkCreateImage` + `vkAllocateMemory` with
  `ImportMemoryFdInfoKHR` + `MemoryDedicatedAllocateInfo`. Wrap the result
  with `Device::texture_from_raw` + `TextureMemory::External` (caller-owned
  memory; we free it via the drop_callback when wgpu drops the texture).

The format mapping for sRGB-decode-on-sample matching the existing pipeline:
- DRM `Argb8888`/`Xrgb8888` → `vk::Format::B8G8R8A8_SRGB` ↔
  `wgpu::TextureFormat::Bgra8UnormSrgb`
- DRM `Abgr8888`/`Xbgr8888` → `vk::Format::R8G8B8A8_SRGB` ↔
  `wgpu::TextureFormat::Rgba8UnormSrgb`

### Windowing

One `zwlr_layer_surface_v1` per output on `Layer::Overlay`, anchored to all
four edges, `KeyboardInteractivity::Exclusive`, `exclusive_zone(-1)`
(ignore other layer-shells' exclusive zones). Namespace `tinysnap` —
useful for compositor windowrules (see [`README.md`](README.md)). HiDPI is
handled via `wp_fractional_scale_v1` + `wp_viewporter` for crisp 1:1
sampling; if either is missing we fall back to integer `set_buffer_scale`.
Cursor is set to `CursorIcon::Crosshair` via `ThemedPointer::set_cursor` on
every pointer enter (the wayland spec requires re-setting per enter — the
fast path is `wp_cursor_shape_v1`, with sctk's xcursor-theme fallback when
the compositor lacks it). Each window's wgpu surface uses `Mailbox` present
mode (with `AutoVsync` fallback) and `desired_maximum_frame_latency: 1` —
vsynced but no vblank stall, no deep frame queue. ~1 frame less input
latency on every drag move.

### Render loop

The picker shader ([`src/shaders/picker.wgsl`](src/shaders/picker.wgsl)) draws
one fullscreen quad per window. Fragment branches:
- Outside selection: `color * DIM_FACTOR` (= 0.35).
- Inside selection: pass through.
- On a 1-pixel border: white, only on edges that aren't clipped at the monitor
  boundary (the `edges_mask` uniform tracks left/right/top/bottom bits).

[`update_uniforms_and_redraw`](src/picker/app.rs) recomputes per-window uniforms
on cursor move / modifier change / drag start. It skips the buffer write +
redraw if a window's uniforms didn't change (cursor movement on monitor A
doesn't dirty B/C). With `Mailbox`, even when we do redraw, we don't stall on
vblank — the latest submitted frame wins at the next compositor cycle.

### Selection geometry

[`src/picker/geom.rs`](src/picker/geom.rs):
- `selection_corners` resolves drag start + cursor under modifiers (shift =
  1:1 square, alt = from-center, shift+alt = centered square; ctrl is applied
  upstream as a translate).
- `local_uv_for_selection` clips the VD-coord rect to a single output and
  emits UVs + an edges-mask saying which sides are real edges (not monitor
  joins).

Surface-local → VD conversion lives in the windowing backend itself
(`send_pointer_moved` in [`src/picker/wayland.rs`](src/picker/wayland.rs)):
it adds the output's `logical_origin` to the pointer's surface-local
coords. Pointer events arrive in surface-logical pixels because we run on
fractional-scale viewports, so no scale-factor math is needed at this
boundary.

## Stitch + save

When the user releases the mouse, [`gpu_stitch`](src/picker/stitch.rs):

1. Compute output resolution: max physical-per-logical scale among
   intersecting outputs × selection size in VD coords. So a HiDPI region
   lands in the PNG at native resolution; a region spanning a HiDPI + a
   normal monitor is rendered at HiDPI throughout.
2. If the result exceeds `max_texture_dimension_2d` (typically 16384), tile
   it. Common case is a single tile.
3. Per tile: build a quad per intersecting output covering its sub-rect.
   The stitch shader ([`src/shaders/stitch.wgsl`](src/shaders/stitch.wgsl))
   draws each into the tile texture. Nearest-neighbor sampler avoids blur at
   monitor seams.
4. `copy_texture_to_buffer` into a wgpu staging buffer (256-aligned bpr),
   `device.poll(wait_indefinitely)` to drain the GPU, `map_async` to read
   the bytes back. Each tile's pixels write directly into their slot in the
   final RGBA `Vec<u8>`.

The CPU then encodes the RGBA via `mtpng` (`Compression::Fast`, parallel
across cores). On `--clipboard`, the same RGBA also goes to the wayland
clipboard via arboard (which serves the data until tinysnap exits — see
[`README.md`](README.md) for `wl-clip-persist` workaround).

## Coordinate spaces

There are three coordinate systems in play:

- **VD (virtual desktop) coords**: compositor logical pixels from xdg-output's
  `logical_position` + `logical_size`. The single source of truth for monitor
  layout. We deliberately bypass `wl_output.scale` (integer, ceiling of
  fractional scale) — on the test rig (scale=1.666) using integer scale would
  leave gaps in the coord space even though the monitors are edge-to-edge in
  the actual layout. xdg-output is the only correct source. (Historical
  note: this is why the picker dropped winit — `MonitorHandle::position()`
  hit the same trap.)
- **Physical pixels**: capture buffer dimensions, and the picker surface's
  buffer size = `logical × fractional_scale` (or `× integer_buffer_scale`
  on compositors without `wp_fractional_scale_v1`). Pointer events arrive
  in surface-local logical coords, not physical.
- **UV**: `[0,1]` per output; what shaders sample. Computed from VD coords by
  dividing by the monitor's logical width/height — physical pixel count and
  scale factor cancel out.

Every `OutputCapture` carries `physical_size`, `logical_origin`, `logical_size`,
so `physical_per_logical()` and `logical_per_physical()` give the per-axis
scale factors for any conversion.

**User-facing coords.** `-r X,Y,W,H` is in **physical pixels** at the
display's max scale — the same units the picker tooltip shows and the same
units as the saved PNG's dimensions. `capture_region` converts physical →
logical via the global max scale before intersecting placements (see
[`src/picker.rs`](src/picker.rs)).

## Module map

| Path | Purpose |
| ---- | ------- |
| [`src/main.rs`](src/main.rs) | CLI parse (+ argv preprocess for `-r` before another flag), daemon try-dispatch, one-shot pipeline |
| [`src/cli.rs`](src/cli.rs) | clap `Cli` + `Region` parser; serde-serializable for daemon IPC |
| [`src/wayland.rs`](src/wayland.rs) | Wayland orchestrator: `Capturer`, `State`, protocol binding, output discovery |
| [`src/wayland/shm.rs`](src/wayland/shm.rs) | SHM capture path: memfd buffer alloc, CPU `decode_to_rgba` swizzle |
| [`src/wayland/dmabuf.rs`](src/wayland/dmabuf.rs) | DMA-BUF capture path: gbm alloc on advertised render node, `linux-dmabuf-v1` wl_buffer wrap, format/modifier negotiation |
| [`src/dmabuf.rs`](src/dmabuf.rs) | gbm allocator wrapper + wgpu-hal dmabuf import (`VK_EXT_image_drm_format_modifier`) |
| [`src/image.rs`](src/image.rs) | `Picture`, mtpng save (stdout or file), arboard clipboard, `Destination` resolution |
| [`src/picker.rs`](src/picker.rs) | Picker entry point + shared types: `OutputCapture`, `OutputSource::{Shm,Dmabuf}`, `Prewarm`. Plus `capture_all_outputs` / `capture_full` / `capture_region` (used by both one-shot and daemon) |
| [`src/picker/wayland.rs`](src/picker/wayland.rs) | Linux windowing backend: `wlr-layer-shell` overlay surfaces, `wp_fractional_scale_v1`, `ThemedPointer` (crosshair cursor), keyboard repeat |
| [`src/picker/input.rs`](src/picker/input.rs) | Backend-agnostic `PickerInput` / `PickerKey` / `PickerButton` (decouples wayland backend from picker logic) |
| [`src/picker/app.rs`](src/picker/app.rs) | `handle_picker_input` — backend-agnostic input handler driving `PickerState` |
| [`src/picker/render.rs`](src/picker/render.rs) | wgpu init (with `VK_EXT_image_drm_format_modifier` injection), `PickerState`, per-window render loop, pipeline cache |
| [`src/picker/stitch.rs`](src/picker/stitch.rs) | `gpu_stitch`, headless stitch context, screenshot texture upload (shared by picker release + `capture_full` + `capture_region`) |
| [`src/picker/geom.rs`](src/picker/geom.rs) | Selection-corner resolution under modifiers, coord-space conversions |
| [`src/shaders/picker.wgsl`](src/shaders/picker.wgsl) | Dim + selection rect + 1px border |
| [`src/shaders/stitch.wgsl`](src/shaders/stitch.wgsl) | Per-output sub-rect into tile texture |
| [`src/daemon.rs`](src/daemon.rs) | Socket path, IPC `Request`/`Response` types, length-prefixed bincode |
| [`src/daemon/client.rs`](src/daemon/client.rs) | `try_dispatch`: open socket, send Cli, print response |
| [`src/daemon/server.rs`](src/daemon/server.rs) | `DaemonApp`, hint-driven speculative capture, picker-session lifecycle |

## Trade-offs and known limitations

**Daemon's `-d X` falls back to shm.** The daemon's picker, full-desktop,
and explicit-region paths all use `capture_all_outputs` (dmabuf-preferred,
shm fallback), same as the one-shot. The single-display path (`-d X`) is
the exception: the hint-driven cache is usually dmabuf, and there's no
cheap GPU→CPU readback to turn a `DmabufHandle` into the CPU-side
`Picture` that path wants, so it does a fresh shm capture for just that
display when the cached entry isn't already shm. See
[`src/daemon/server.rs`](src/daemon/server.rs)'s `handle_simple`.

**Multi-GPU.** The dmabuf path bails to shm if the compositor advertises
different `dev_t`s across outputs, or if the wgpu adapter is on a different
GPU than the compositor's allocation device. Detection is by `st_rdev`
matching only — we don't query `VK_EXT_physical_device_drm` to confirm.

**Multi-plane formats.** Filtered out at modifier query time — we only
handle single-plane RGBA-style 8888 formats. Multi-plane (YUV) would require
extending `Allocator::allocate` and `import_to_wgpu` to walk every plane.
Screen capture rarely advertises YUV anyway.

**y-flip on dmabuf.** The shm path handles `Transform::Flipped180` in
`decode_to_rgba` (writes rows in reverse order). The dmabuf path doesn't —
if a compositor reports a y-flip transform on a dmabuf capture, we'd render
upside-down. Hyprland doesn't, but if we hit a compositor that does, the
fix is either (a) flip the V coord in the picker + stitch shaders behind a
uniform bit, or (b) bail to shm.

**Speculative capture wastes work** when the user's request was just an
explicit-region or non-pick capture of one specific display, since the hint
captures all outputs. The waste is bounded: at most one extra capture per
request, and the cache is dropped if the request comes in for a different
output set. Worth it for the common-case latency win.
