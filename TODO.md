# tinysnap follow-ups

Deferred work with concrete trigger conditions. Not a wishlist.

---

## Migrate dmabuf import to wgpu 30's `texture_from_dmabuf_fd`

**Trigger:** wgpu 30 stable release. As of 2026-05-15 it's in trunk only;
latest released is 29.0.3. Check <https://github.com/gfx-rs/wgpu/releases>.

**Why:** [PR #9366](https://github.com/gfx-rs/wgpu/pull/9366) (merged
2026-04-09) added `wgpu_hal::vulkan::Device::texture_from_dmabuf_fd(fd, desc,
modifier, stride, offset)` plus a `VULKAN_EXTERNAL_MEMORY_DMA_BUF` feature
flag that auto-enables `VK_KHR_external_memory_fd` +
`VK_EXT_external_memory_dma_buf` + `VK_EXT_image_drm_format_modifier`.
Replaces ~120 lines of hand-rolled `vkCreateImage` + `vkAllocateMemory` +
`ImportMemoryFdInfoKHR` + `bind_image_memory` + `texture_from_raw` glue with
one call. fd lifetime / cleanup-on-error is handled by wgpu-hal.

**Impact:** [src/dmabuf.rs](src/dmabuf.rs) ~550 → ~250 lines. Unsafe footprint
~70 → ~30 lines (only the driver modifier query stays — wgpu doesn't expose
`vkGetPhysicalDeviceFormatProperties2`).

**Concrete deletions:**

- [src/picker/render.rs:65-118](src/picker/render.rs#L65-L118)
  `try_open_device_with_dmabuf_modifier` — gone. Replace with
  `required_features: wgt::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` in the
  `DeviceDescriptor` and let wgpu handle extension wiring.
- [src/dmabuf.rs](src/dmabuf.rs) `import_to_wgpu` body — replace ~150 lines
  with one `texture_from_dmabuf_fd` call wrapped by `as_hal` /
  `create_texture_from_hal`.
- [src/dmabuf.rs](src/dmabuf.rs) `formats_for` — drop the `vk::Format` half;
  only need the wgpu format mapping.
- The drop_callback dance for freeing `VkDeviceMemory` — gone, wgpu-hal
  manages it.

**What stays our problem:**

- gbm allocation half (~120 lines). Out of scope for wgpu by design.
- `driver_supported_modifiers` (~30 lines unsafe). Could be done via
  `vkGetPhysicalDeviceFormatProperties2`; wgpu doesn't wrap it.
- linux-dmabuf-v1 protocol bits in [src/wayland.rs](src/wayland.rs).
- gbm BO keepalive lifetime.
- Modifier negotiation between compositor + driver.

**Risk:** wgpu 30 will likely have unrelated breaking changes (winit
bumps, raw-window-handle, surface API tweaks). Budget time for those, not
just the dmabuf swap.

**Validation:** `TINYSNAP_DEBUG=1 ./target/release/tinysnap -r` should
still report sub-10ms dmabuf capture on the 3× 4K Hyprland setup.

---

## Hint capture blocks the daemon event loop

**Trigger:** any time. Adds ~50-150ms of dead time per request on the
worst-case path.

**Why:** `DaemonApp::handle_hint` (`src/daemon/server.rs`) runs
`capture_outputs` synchronously on the event-loop thread, blocking other
messages (including the actual `Request` that arrives ~ms later). The
intent was parallelism with the worker's read; the implementation
serializes against everything else the event loop wants to do.

**Fix:** spawn the capture on a worker thread; post the result back as a
new `DaemonMsg::HintComplete(CachedCapture)` variant. The event loop keeps
serving pickers + requests; the cache appears asynchronously.

---

## Cache stitch pipeline + bind-group-layout on `Prewarmed`

**Trigger:** any time. Saves ~2-5ms per daemon-served stitch.

**Why:** `create_headless_stitch` and `create_picker_state` both call
`build_stitch_resources(device)` each invocation. The resulting BGL,
pipeline layout, stitch sampler, and stitch pipeline are identical across
requests; they only depend on the device. Daemon mode rebuilds them on
every request.

**Fix:** build them once in `prewarm()`, store as `Arc`s in `Prewarmed`,
clone the handles into HeadlessStitch / PickerState. Same pattern wgpu
itself uses for shared handles
---

make the daemon own the clipboard so that it persists

---

## Install the daemon as a Windows service

**Trigger:** Windows port lands. Not blocking — the current `tinysnap
daemon` foreground-process model works on Windows too — but it's not what
Windows users expect.

**Why:** On Windows, long-lived background helpers conventionally install
into the Service Control Manager (auto-start at login, restart on crash,
manageable via `sc.exe` / Services.msc, runs detached from any user
session). Today's daemon dies when its terminal closes; that maps to "you
have to launch a terminal at every login" which Windows users will (fairly)
call broken.

**Fix:** add a `[target.'cfg(windows)'.dependencies]` entry for the
[`windows-service`](https://docs.rs/windows-service) crate. Expose
`tinysnap daemon install` / `daemon uninstall` / `daemon start` /
`daemon stop` subcommands on Windows that wrap the SCM APIs; the daemon
itself dispatches through `service_dispatcher::start` instead of the
current `run()`. Linux path stays unchanged (still a foreground process,
optionally adopted by systemd-user units if the user wants it).

The IPC transport is already abstracted ([src/daemon/transport/](src/daemon/transport/)),
so the server's listener loop doesn't change — only the *lifecycle wrapper*
around it does.

**Reference:** [windows-service crate](https://docs.rs/windows-service)
ships a `service_dispatcher` + `ServiceControlHandler` pattern that maps
cleanly onto our existing `run()` + main-loop shape.
