# awrf follow-ups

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

**Impact:** [src/dmabuf.rs](src/dmabuf.rs) ~550 -> ~250 lines. Unsafe footprint
~70 -> ~30 lines (only the driver modifier query stays - wgpu doesn't expose
`vkGetPhysicalDeviceFormatProperties2`).

**Concrete deletions:**

- [src/picker/render.rs:65-118](src/picker/render.rs#L65-L118)
  `try_open_device_with_dmabuf_modifier` - gone. Replace with
  `required_features: wgt::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` in the
  `DeviceDescriptor` and let wgpu handle extension wiring.
- [src/dmabuf.rs](src/dmabuf.rs) `import_to_wgpu` body - replace ~150 lines
  with one `texture_from_dmabuf_fd` call wrapped by `as_hal` /
  `create_texture_from_hal`.
- [src/dmabuf.rs](src/dmabuf.rs) `formats_for` - drop the `vk::Format` half;
  only need the wgpu format mapping.
- The drop_callback dance for freeing `VkDeviceMemory` - gone, wgpu-hal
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

**Validation:** `AWRF_DEBUG=1 ./target/release/awrf -r` should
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
hotkey workflow (`awrf -c` or `awrf > foo.png` on a single-monitor
system).

**Why:** Today `-d X` is the only no-wgpu path. Bare `awrf` (no-flag,
full-desktop) routes through `produce_picture` -> `Capturer::capture_all`
-> `gpu_stitch` even when there's only one output - at which point there's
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
the stitch). Don't break `-r 0,0,W,H` on single-monitor either - that
*does* need stitch for cropping.

---

## Optimistic picker UI

**Trigger:** any time. Wall-time unchanged; perceived latency drops
~50–80 ms on cold picker invocations.

**Why:** The picker overlay today can't appear until we've captured and
imported a texture into wgpu, so the time from hotkey press to "user sees
something" is the full capture cold-start. Camera apps solve this by
opening the viewport instantly with a black placeholder, then filling in
pixels asynchronously - feels instant even though the data isn't there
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
persists" item above - both involve `DaemonApp` owning an `arboard`
handle; pre-warming is just the prerequisite step. Implementing
persistence implies this is already done.

---

## Cross-platform global hotkey registration

**Trigger:** when the configurable-hotkey UX becomes important - roughly,
when there's more than a handful of users wanting "set up awrf once,
hotkey works everywhere," OR when the Windows port lands (Win32 has no
"WM-exec-on-keypress" model; hotkey delivery there requires a long-lived
process with a message loop, which is exactly what the daemon is).

**Why:** Linux users today bind hotkeys via their compositor's exec
config (Hyprland: `bind = ..., exec, awrf -r -c`). Workable, but
per-compositor, per-user, and easy to forget. Windows users have nothing
equivalent - the daemon owning a global hotkey is the only path to
"install awrf -> hotkey works."

**Fix:** add the [`global-hotkey`](https://docs.rs/global-hotkey) crate
(cross-platform: `RegisterHotKey` on Win32, X11 + Wayland portal on
Linux, Cocoa on macOS). On daemon startup, read a small config (e.g.
`$XDG_CONFIG_HOME/awrf/hotkeys.toml`) mapping hotkey -> serialized
`Cli` args; register each with `GlobalHotKeyManager`. New `DaemonMsg`
variant `Hotkey(Cli)` routes through the same `handle_request` as a
socket-borne `Request`. On Linux, opt-in - the compositor-exec path
keeps working. On Windows, mandatory.

**Open questions to settle before implementing:**

- Config format and reload story (write `awrf daemon reload` to
  re-read on demand? or watch-the-file? or restart the daemon?).
- Wayland portal permission UX (some compositors prompt the user the
  first time a global-hotkey registers).
- Whether the binary supports both modes simultaneously (compositor
  exec + daemon hotkeys) or whether registering means "stop using your
  WM's bindings for this app."

---

## Install the daemon as a Windows service

**Trigger:** Windows port lands. Not blocking - the current `awrf
daemon` foreground-process model works on Windows too - but it's not what
Windows users expect.

**Why:** On Windows, long-lived background helpers conventionally install
into the Service Control Manager (auto-start at login, restart on crash,
manageable via `sc.exe` / Services.msc, runs detached from any user
session). Today's daemon dies when its terminal closes; that maps to "you
have to launch a terminal at every login" which Windows users will (fairly)
call broken.

**Fix:** add a `[target.'cfg(windows)'.dependencies]` entry for the
[`windows-service`](https://docs.rs/windows-service) crate. Expose
`awrf daemon install` / `daemon uninstall` / `daemon start` /
`daemon stop` subcommands on Windows that wrap the SCM APIs; the daemon
itself dispatches through `service_dispatcher::start` instead of the
current `run()`. Linux path stays unchanged (still a foreground process,
optionally adopted by systemd-user units if the user wants it).

The IPC transport is already abstracted ([src/daemon/transport/](src/daemon/transport/)),
so the server's listener loop doesn't change - only the *lifecycle wrapper*
around it does.

**Reference:** [windows-service crate](https://docs.rs/windows-service)
ships a `service_dispatcher` + `ServiceControlHandler` pattern that maps
cleanly onto our existing `run()` + main-loop shape.

---

## Ship `awrf-pick` as a slurp-compatible binary

**Trigger:** any time after `awrf` 0.1 ships. Probably the
highest-leverage adoption move available — turns every existing
`slurp | grim`, `slurp | wf-recorder`, `slurp | satty`, OCR-tool
pipeline into a one-binary-name swap instead of a "rewrite against
our crate" ask.

**Why:** the slurp ecosystem doesn't consume slurp as a library —
there is no libslurp. Every downstream tool shells out and parses
`X,Y WxH`. So the correct first unit of adoption is a drop-in binary,
not a crate. The `libawrf-pick` library question waits until a
downstream consumer wants the captured *texture*, not just coords.

**Shape:** second `[[bin]]` in this crate. Reuses the existing
picker as-is; the tail that today stitches the selection into a
`Picture` is swapped for "print coords to stdout, exit." No new
wayland/wgpu code.

**CLI surface (slurp-compatible where it matters):**

- bare `awrf-pick` → prints `X,Y WxH` on stdout, slurp's default
  format
- `-f FORMAT` → custom format string, slurp's `%x %y %w %h %o %l`
  syntax
- `-w` → window-mode picker (slurp doesn't have this; bonus, reuses
  the Space-to-snap path already in `picker/app.rs`)
- exit 0 on selection, 1 on cancel — match slurp

**Coord-space default — settle before anyone depends on it:** slurp
emits **compositor logical coords**, not physical pixels. awrf's
tooltip and `-r X,Y,W,H` currently speak physical. For drop-in
compat with `awrf-pick | grim -g -` etc., `awrf-pick`'s default has
to be logical. Add `--physical` to opt into physical for callers
that want it (e.g. piping into `awrf` itself).

**Out of scope:** capture, file/clipboard output, anything beyond
coords. Those are `awrf`'s job. `awrf-pick` stays a selector.

---

## True per-window capture in window mode

**Trigger:** any time. Fixes the "selected window was behind another
window, so the capture has the foreground window in it too" failure
mode — currently we crop the window's rect out of a full-desktop
capture, so anything occluding it ends up in the output.

**Why:** the user pressed Space to snap to a window. The intent is
"I want this window," not "I want this rectangle of pixels." Cropping
from the desktop capture is the wrong primitive; capturing the
window's own buffer is the right one.

**Protocol path:** `ext-foreign-toplevel-image-capture-source-manager-v1`
+ existing `ext-image-copy-capture-manager-v1`. We already enumerate
toplevels via `ext-foreign-toplevel-list-v1` in
[src/picker/wayland/toplevels.rs](src/picker/wayland/toplevels.rs) —
the handles needed to create a toplevel-sourced capture session are
in hand. The new wiring is: in window mode, instead of (or in
addition to) capturing outputs and cropping, create a capture source
from the selected toplevel handle and copy from it. Same dmabuf
import path, same wgpu side; only the *source* changes.

**Hyprland fallback:** `hyprland-toplevel-export-v1` for older
Hyprland or compositors that ship the Hyprland-native path before
the ext-* variant. Lower priority — implement the ext-* path first,
add the hyprland-native path only if a user reports the ext-* path
missing on their version.

**Compositor support:** Hyprland ✓. Sway ✓ (recent versions). KWin
partial — output capture works, toplevel-source variant support is
incomplete; verify before relying on it. GNOME never exposes this
directly (portal-only).

**Fallback behavior:** if the compositor doesn't advertise
`ext-foreign-toplevel-image-capture-source-manager-v1` (nor
`hyprland-toplevel-export-v1`), window mode silently falls back to
the current crop-from-desktop path. No flag, no user-visible knob —
the user picked a window, give them the cleanest window capture the
compositor allows.

**Caveat to document, not work around:** occluded windows may return
a stale buffer (compositor suppresses frame callbacks while
occluded; animated apps freeze on the last visible frame). Static
apps are unaffected. Mention this in the README's wayland-notes
section once the feature lands; don't try to fix it from our side —
the compositor decides what buffer exists.

---

## Screen recording (region + fullscreen → H.265 MP4)

**Trigger:** any time. User-driven feature; sometimes wants little demo
videos instead of still screenshots.

**Why:** The current capture path is one-shot only. Adding video lets the
same `awrf`-from-hotkey flow produce a screencast when the user wants one,
without reaching for a second tool.

Design was walked end-to-end via /grill-me; the below is the resolved
plan, not a sketch.

### CLI surface

A new subcommand `awrf rec` parallel to `awrf daemon`. Recording has its
own flag namespace so the screenshot CLI's help text stays unpolluted and
the (largely different) output semantics — video file, not PNG, no
clipboard, longer-lived process — don't have to coexist with screenshot
flags.

```shell
awrf rec -o PATH                   # picker mode (default)
awrf rec -o PATH --fullscreen      # cursor's monitor, no picker
awrf rec -o PATH -d N              # monitor N, no picker
awrf rec -o PATH -r X,Y,W,H        # explicit region (must fit single monitor)
awrf rec -o PATH -r                # explicit picker (= bare default)
```

Modifiers: `--fps N` (default 60), `--encoder vaapi|nvenc|software|auto`
(default `auto`), `--countdown N` (default 3), `--no-cursor`.

- `-o PATH` is required, same strictness as the screenshot CLI. `-o -`
  pipes the MP4 to stdout (ffmpeg `pipe:1`). Strftime expansion in `-o`
  works the same as today.
- `--fullscreen` resolves "cursor's monitor at invocation time" at
  runtime; `-d N` is parse-time-explicit. Both real flags, not aliases.
- Cursor is **on** by default for recordings (opposite default from
  screenshots, where stills rarely want the cursor). `--no-cursor` to
  opt out.

### Output format & encoder

- Default: H.265 in MP4. `--format` flag deferred; v1 ships MP4/H.265
  only.
- Encoder auto-probe order: **VA-API → NVENC → libx265**. VA-API is the
  cross-vendor Linux standard, NVENC is NVIDIA-only, libx265 is the
  always-available fallback. Quality difference between hardware
  encoders is negligible for screen content at any sensible bitrate;
  prefer the more-portable one and let init-fails-as-fallback do vendor
  detection implicitly.
- Probe = `avcodec_find_encoder_by_name` + actual `avcodec_open2` +
  single dummy-frame encode. The "codec is listed" test alone is
  insufficient — VA-API on a NVIDIA-only box, for example, lists but
  fails to open.
- Explicit `--encoder NAME` failures are **hard errors**, not silent
  fallback. The user expressed intent; substituting a different encoder
  silently produces wrong output.
- If `auto` lands on `software`, print a one-line stderr note so users
  with hardware encoders know something's off.

### Frame rate / pacing

- **Fixed CFR, default 60fps**, configurable via `--fps N`. Output's
  `r_frame_rate` is the target; PTS is purely synthetic from
  `frame_index * (1/fps)`. The encoder is configured with
  `time_base = {1, fps}`, `framerate = {fps, 1}`.
- A frame-pacing layer sits between capture loop and encoder. Per 1/fps
  tick: take the most-recent compositor frame; if no new frame since
  last tick, repeat the previous frame. Hardware encoders compress
  repeated frames to near-zero bitrate.
- Reasoning: VFR MP4 is a compatibility minefield with downstream
  tooling (editors, browser players, social-media uploaders) and idle
  desktops produce arbitrary PTS gaps that some players render as
  "video frozen." CFR sidesteps all of it. 60fps is the right modern
  default for screen content; sub-60 looks choppy on cursor/scroll,
  super-60 quintuples bitrate.

### UX flow

The recording-mode picker is **live + undimmed** — but the way we achieve
"live" is not by continuously capturing into a texture. We render the
picker overlay on a **transparent** layer-shell surface; the compositor
composites the real desktop underneath. No capture during the picker
phase at all. The picker shader takes a `presentation_mode: u32`
uniform: `0 = screenshot` (sample texture + dim + magnifier, existing
behavior) or `1 = recording` (alpha-0 base, no texture, no dim, no
magnifier). Selection rect outline + coord tooltip stay in both modes.

The magnifier is disabled in recording mode because there's no
screenshot texture to sample from, and capturing-during-picker-just-for-
the-magnifier would defeat the simplicity gain. A 1-px-off recording
frame is invisible; the case where pixel-perfect framing matters is the
1% case, not v1.

Phases:

1. **Picker**: transparent overlay, `presentation_mode = 1`. User drags
   to select a region. Drag rect clamps to the **monitor where mouse-down
   happened** — no cross-monitor regions in v1. Picker's selection
   geometry forces even-only width and height during drag (see "even
   dimensions" below) so the user sees what will encode. Minimum size
   16×16 to keep both the encoder block-size requirement and the "this
   is a click, not a drag" heuristic happy.
2. **Region committed**: picker overlay tears down. Four thin
   layer-shell border surfaces snap into place *just outside* the
   recording region (color: white). A floating UI surface anchors in
   whatever outside space is available, with Abort + Stop buttons and a
   countdown text. None of these surfaces overlap the captured region;
   they will not appear in encoded frames.
3. **Countdown** (default 3s, `--countdown N`, min 0): border surfaces
   animate white → light blue. Floating UI shows "3… 2… 1…". Esc =
   cancel session, no file written. Stop button grayed (nothing to save
   yet). Abort = cancel session, no file written.
4. **Recording**: encoder starts ingesting frames. Border surfaces snap
   to green. Floating UI text becomes elapsed-time counter (`0:00.0`).
   Esc = finalize and save. Stop = finalize and save. Abort = finalize
   and **delete the file**.
5. **Finalize**: `av_write_trailer`, close encoder, tear down border +
   floating UI surfaces, exit.

#### Single-monitor fullscreen special case

`awrf rec --fullscreen` (or `-d N` on a single-monitor box, or any case
where the region covers the entire output) has no outside-region space
for the border surfaces or the floating UI. Behavior:

- A transient countdown overlay shows "3… 2… 1…" centered with a small
  hint **"(Esc) to stop recording"**. This overlay is on the same output
  but is torn down *before* the encoder ingests its first frame, so it
  never appears in encoded frames.
- During recording: nothing visible on screen. Esc is the only stop
  affordance.
- No desktop notifications. The hint overlay during the prelude is the
  only piece of UX teaching here.

#### Esc / Stop / Abort behavior matrix

| Phase     | Esc             | Stop button     | Abort button           |
| --------- | --------------- | --------------- | ---------------------- |
| Picker    | cancel, no file | n/a             | n/a                    |
| Countdown | cancel, no file | grayed          | cancel, no file        |
| Recording | finalize + save | finalize + save | finalize + delete file |

The "finalize even on abort" is so the partial MP4 has a valid trailer
on disk for the brief window before `unlink` — avoids leaving a
corrupt half-written file if the unlink fails or races.

The boundary between "no file yet" and "file exists, save partial" is
**first frame muxed**. Esc/Stop before that threshold = no file. Esc/Stop
after = save what's been written.

### Architecture

- **Process model: standalone.** `awrf rec` runs in its own process; the
  daemon stays screenshot-only. Recording's long-lived stateful loop
  doesn't fit the daemon's one-shot request/response IPC, and the
  ~30–80ms wgpu cold start is round-off error against a seconds-to-
  minutes recording.
- **Picker abstraction.** Existing [src/picker/app.rs](src/picker/app.rs),
  [src/picker/geom.rs](src/picker/geom.rs),
  [src/picker/input.rs](src/picker/input.rs) keep doing selection
  geometry / input routing as-is. The split is a single
  `PresentationMode` enum (`Screenshot` vs `Recording`) consumed by
  [src/picker/render.rs](src/picker/render.rs) and the picker shader.
  Branching is shallow: shader has one `if u.presentation_mode == 1`
  branch at the top; CPU side has a couple of conditionals for "skip
  texture binding" and "use AlphaMode::PreMultiplied for the surface."
  Recording mode requires explicit premultiplied-alpha surface
  negotiation (today we take `surface_caps.alpha_modes[0]`, which is
  typically `Opaque`).
- **No `VideoEncoder` trait in v1.** ffmpeg covers all three encoder
  paths through one API (`hevc_vaapi`, `hevc_nvenc`, `libx265`); a trait
  with one impl is pure ceremony. Extract the trait when we add a
  second non-ffmpeg pipeline (e.g. GStreamer for streaming), not before.
- **Live capture pipeline (Linux):**
  - `wlr-screencopy capture_output_region` in a loop. Each frame: create
    capture frame, dmabuf-import via the existing
    `VK_EXT_image_drm_format_modifier` path
    ([src/picker/render.rs:65-118](src/picker/render.rs#L65-L118),
    [src/dmabuf.rs](src/dmabuf.rs)), hand the resulting wgpu texture
    (or raw dmabuf) to the encoder, destroy the frame. Repeat until
    stop.
  - Cursor is rendered into captured frames via screencopy's
    `PaintCursors` option (today we pass `Options::empty()`); a
    parallel option set is added for recording mode that includes it
    by default.
- **Encoder path:**
  - `ffmpeg-the-third` (more actively maintained than `ffmpeg-next`),
    dynamically linked against the system ffmpeg. The user's distro
    ffmpeg carries their VA-API drivers and NVENC support; we don't
    have to bundle anything.
  - Dmabuf → encoder is zero-copy via `AV_PIX_FMT_DRM_PRIME` for VA-API
    and the CUDA-EGL interop path for NVENC. CPU readback per frame
    is not viable on 4K and is explicitly off-the-table.
  - Software fallback (libx265) takes CPU frames; the dmabuf is mapped
    and color-converted on CPU. Acceptable because if you're on the
    software path you're already not optimizing for perf.
- **Pacer + encoder lifecycle in one event loop.** Capture frames
  arrive on the wayland event loop; pacer ticks come from a calloop
  timer at 1/fps; encoder pushes happen at tick time. Single-threaded
  is fine — frame push is microseconds.

### Failure modes

- **Mid-stream encoder failure** (VA-API context lost, NVENC session
  cap, GPU reset, EIO/ENOSPC): finalize whatever's been muxed with
  `av_write_trailer`, close the file cleanly, exit non-zero with a
  stderr error. The user keeps what was recorded up to the failure.
  Don't try to swap encoders mid-stream — ffmpeg has no clean path for
  swapping codec params (SPS/PPS) mid-MP4.
- **Disk full**: same code path as any encoder error — finalize, exit.
  No upfront `statvfs` check; disk pressure is dynamic and the recovery
  path handles it correctly anyway.
- **Crash during recording** (awrf segfault / SIGKILL): file is left
  without a trailer, most players won't open it. Punt to v1.1; possibly
  fragmented-MP4 mode or a sidecar index file.
- **Capture monitor unplugged mid-recording**: same as encoder failure
  — finalize what we have, exit non-zero.

### Out of scope for v1

- Audio capture — opt-in flag later, separate design pass.
- Pause/resume.
- Multi-monitor region recording (mixed-scale → no single physical-pixel
  coordinate system; encoder wants one fixed resolution).
- Region across monitor seams (single-monitor enforcement covers it).
- Streaming output (network sinks); only file/stdout for v1.
- Daemon integration — revisit only when a streaming or long-lived
  screencast-server use case comes up.
