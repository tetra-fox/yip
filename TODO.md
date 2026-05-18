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

## Skip wgpu entirely on the single-monitor bare-capture path

**Trigger:** any time. Saves ~30–80 ms cold-start on the most common
hotkey workflow (`tinysnap -c` or `tinysnap > foo.png` on a single-monitor
system).

**Why:** Today `-d X` is the only no-wgpu path. Bare `tinysnap` (no-flag,
full-desktop) routes through `produce_picture` → `Capturer::capture_all`
→ `gpu_stitch` even when there's only one output — at which point there's
nothing to stitch, and we've paid ~30–80 ms of Vulkan-loader + wgpu init
just to render one quad of one texture into the same dimensions we
already had on the CPU.

**Fix:** after `capturer.ready_outputs()` returns, detect
`outputs.len() == 1 && cli.region.is_none() && cli.display.is_none()` and
route to the single-display shm fast path (same one `-d 0` uses today).
The wrinkle: `prewarm` is already spawned by then based on
`cli.needs_wgpu()`, so the thread is running. Either let it run and exit
with the process (cheap; thread dies on exit), or refactor to pass the
`Prewarm` handle (not the awaited `Prewarmed`) into `produce_picture` and
drop it unread on the fast path.

**Validation:** `just bench-cold` should drop noticeably on a
single-monitor system. No change expected on multi-monitor (still needs
the stitch). Don't break `-r 0,0,W,H` on single-monitor either — that
*does* need stitch for cropping.

---

## Optimistic picker UI

**Trigger:** any time. Wall-time unchanged; perceived latency drops
~50–80 ms on cold picker invocations.

**Why:** The picker overlay today can't appear until we've captured and
imported a texture into wgpu, so the time from hotkey press to "user sees
something" is the full capture cold-start. Camera apps solve this by
opening the viewport instantly with a black placeholder, then filling in
pixels asynchronously — feels instant even though the data isn't there
yet.

**Fix:** in `picker/wayland/mod.rs::run()`, create the layer-shell
overlay surfaces *before* awaiting `capture_all_outputs`. Render them as
solid black via `wgpu::LoadOp::Clear(BLACK)` for the first frame. When
the captured textures arrive, swap the screenshot view bind-groups and
redraw. Selection geometry (dim, selection rect, tooltip with coords)
keeps working against the black background in the meantime.

**Bonus UX:** the user can start dragging immediately. When the texture
appears, the selection rect just snaps onto the (now visible) screenshot
underneath. Functionally lossless; perceptually a big win.

---

## Pre-warm arboard inside the daemon

**Trigger:** when `-c` becomes a common daemon-served workflow. Saves
~10–50 ms on the first clipboard write per process.

**Why:** `arboard::Clipboard::new()` opens its own wayland connection
lazily on first call. The daemon currently constructs an `arboard`
handle per request inside `copy_to_clipboard`, so the cost lands on the
hot path. The daemon is long-lived; doing this once at startup costs
nothing.

**Fix:** add `clipboard: Option<arboard::Clipboard>` to `DaemonApp`,
initialize during daemon startup after `prewarm()`. Add a method on
`DaemonApp` that reuses the warmed handle. `image::copy_to_clipboard`
stays unchanged for one-shot callers.

**Pairs with** the "make the daemon own the clipboard so that it
persists" item above — both involve `DaemonApp` owning an `arboard`
handle; pre-warming is just the prerequisite step. Implementing
persistence implies this is already done.

---

## Cross-platform global hotkey registration

**Trigger:** when the configurable-hotkey UX becomes important — roughly,
when there's more than a handful of users wanting "set up tinysnap once,
hotkey works everywhere," OR when the Windows port lands (Win32 has no
"WM-exec-on-keypress" model; hotkey delivery there requires a long-lived
process with a message loop, which is exactly what the daemon is).

**Why:** Linux users today bind hotkeys via their compositor's exec
config (Hyprland: `bind = ..., exec, tinysnap -r -c`). Workable, but
per-compositor, per-user, and easy to forget. Windows users have nothing
equivalent — the daemon owning a global hotkey is the only path to
"install tinysnap → hotkey works."

**Fix:** add the [`global-hotkey`](https://docs.rs/global-hotkey) crate
(cross-platform: `RegisterHotKey` on Win32, X11 + Wayland portal on
Linux, Cocoa on macOS). On daemon startup, read a small config (e.g.
`$XDG_CONFIG_HOME/tinysnap/hotkeys.toml`) mapping hotkey → serialized
`Cli` args; register each with `GlobalHotKeyManager`. New `DaemonMsg`
variant `Hotkey(Cli)` routes through the same `handle_request` as a
socket-borne `Request`. On Linux, opt-in — the compositor-exec path
keeps working. On Windows, mandatory.

**Open questions to settle before implementing:**

- Config format and reload story (write `tinysnap daemon reload` to
  re-read on demand? or watch-the-file? or restart the daemon?).
- Wayland portal permission UX (some compositors prompt the user the
  first time a global-hotkey registers).
- Whether the binary supports both modes simultaneously (compositor
  exec + daemon hotkeys) or whether registering means "stop using your
  WM's bindings for this app."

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
