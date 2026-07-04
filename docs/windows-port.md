# windows port scoping

reconstructed from reading the source, not from building on windows. nobody
has ever run `cargo build --target x86_64-pc-windows-msvc` against this crate,
so treat every confidence number here as "confident from the design" not
"confident from a green build". the first real step is that build, see
[step 0](#step-0-make-it-compile).

## why this is even plausible

the platform seams are real, not aspirational. three things make the port a
fill-in-the-blank rather than a rewrite of the core:

- **`Capturer` trait** (`src/capture/mod.rs`) returns `OutputCapture`, which is
  physical pixels + logical coords + an `OutputSource` enum. the planner,
  `stitch.rs`, gpu upload, and PNG encode all consume that neutral type, never
  a wayland type. `OutputSource::Shm(Vec<u8>)` is the universal path; the
  `Dmabuf` variant is cfg-gated to linux and a windows backend simply never
  produces it.
- **`FrameSource` trait** (`src/rec/source.rs`) is the recording seam: "pump
  capture until this deadline, let me read the newest frame as packed rgba".
  its doc comment already names the windows impl (Windows.Graphics.Capture +
  d3d readback).
- **`WindowSource`** (`src/picker/toplevels/mod.rs`) and **`CompositorInfo`**
  (`src/compositor.rs`) are `detect()`-dispatched traits for window enumeration
  and compositor introspection. a windows impl slots in beside the hyprland one.

every `#[cfg(not(target_os = "linux"))]` arm today is a clean
`bail!("... not implemented on this platform yet")` with the args explicitly
discarded, so the non-linux build already links and runs, it just refuses every
capture. the boundary comments name the windows equivalents in place (e.g.
`OutputInfo::id` documents "Windows: HMONITOR cast").

## confidence by surface

| surface | confidence | shape of the work |
| - | - | - |
| screenshot to file / stdout / clipboard | ~80% | new `Capturer` impl, shm-only |
| clipboard | ~95% | already falls back to `arboard`, basically free |
| interactive picker | ~55% | from-scratch Win32 windowing, not wiring |
| screen recording | lower, defer | new `FrameSource` impl + WASAPI audio |
| daemon | maybe skip | its value is warming the wayland connection |

## step 0: make it compile

before any feature work:

```
cargo build --target x86_64-pc-windows-msvc
```

this turns every percentage above into a fact. expect a batch of errors from
cfg gates that assumed wayland but weren't gated tightly enough, plus linux-only
deps (wayland-client, the dmabuf stack, pipewire) that need to move behind
`[target.'cfg(target_os = "linux")'.dependencies]` in `Cargo.toml`. clearing
this is mechanical but has to happen first. the arboard clipboard dep needs to
be available on windows (it is, cross-platform), so check it isn't accidentally
linux-gated.

note: the nix dev shell is linux-only. the windows build happens on windows with
a native rust toolchain, not through `nix develop`. the "audit the nix dev shell"
rule in CLAUDE.md still applies to any linux-side dep changes made while
splitting the manifest.

## step 1: screenshots (the 80%)

implement `Capturer` for windows in a new `src/capture/windows/` module, gated
`#[cfg(target_os = "windows")]`, wired into `new_for_platform()`.

- **enumerate outputs**: `EnumDisplayMonitors` -> one `OutputInfo` per
  `HMONITOR`. `id` = the HMONITOR cast to u64 (the trait already documents
  this). pull physical size from the monitor's device mode, logical coords and
  per-monitor DPI from `GetDpiForMonitor`.
- **capture**: Windows.Graphics.Capture (WGC) via the `windows` crate. create a
  `GraphicsCaptureItem` from each HMONITOR, a `Direct3D11CaptureFramePool`, grab
  one frame, map the d3d texture to CPU, hand back `OutputSource::Shm(rgba)`.
- deliver only `Shm`. the whole gpu-upload + stitch + encode path downstream is
  backend-neutral and takes shm captures unchanged.

**the 20% risk is coordinate space.** this codebase's model is "compositor
logical coords + one global physical/logical scale". windows is per-monitor DPI
with physical pixels up front. the mapping is doable (`OutputInfo` already
carries both logical and physical fields per output) but the global-`scale`
assumption in the planner needs an audit under mixed-DPI multi-monitor. the
other risk is WGC lifecycle: it wants a D3D11 device and is frame-callback
based, so even a one-shot grab is more setup than a linux shm grab.

verify with a real multi-monitor mixed-DPI capture, not a single 1080p screen.
the bugs live in the stitch across differently-scaled monitors.

## step 2: the picker (the 55%, the real work)

`src/picker/wayland/mod.rs` is 1281 lines of `wlr-layer-shell` + a wgpu surface
on a wayland window + wayland input event pumping. there is no layer-shell on
windows. this is a from-scratch `src/picker/windows/mod.rs`, not a fill-in.

what carries over, genuinely:

- `render.rs` (778 lines), `geom.rs` (246), `stitch.rs` (970), and the wgsl
  shaders are gpu work behind wgpu and are portable. this is most of the picker
  by line count and all of the hard visual/geometry logic.

what has to be rewritten:

- a topmost, borderless, per-monitor (or one desktop-spanning) layered Win32
  window as the overlay surface
- a wgpu `Surface` created from the `HWND`
- input through the Win32 message loop (`WM_MOUSEMOVE`, `WM_LBUTTONDOWN`, key
  events) instead of wayland pointer/keyboard events, feeding the same
  `picker/input.rs` state machine (only 49 lines, the state logic is neutral;
  it's the event source that changes)

scope: 1-2 focused days with the usual Win32 papercuts (DPI awareness manifest,
per-monitor-v2 context, transparency/click-through flags). the risk isn't
conceptual, it's the volume of small Win32 correctness details.

## step 3: recording (defer)

`FrameSource` is the seam and it's honest, but a windows impl is real work:
WGC's continuous-capture mode feeding a d3d readback, mirroring what
`WaylandFrameSource` does with the dmabuf stream. `--audio` means WASAPI
loopback instead of pipewire (`src/rec/audio/` already has the trait boundary
and a non-linux `bail!`). ffmpeg/encoder side is already platform-neutral. do
this after screenshots + picker land and are verified.

## step 4: daemon (probably skip)

the daemon exists to keep the wayland connection and warmed wgpu state alive
across invocations, because wayland cold-start is the cost it hides. on windows
the cold-start math is different (no persistent compositor connection to warm)
and WGC session setup may not be worth daemonizing. the transport is already
behind a trait (`daemon/transport/`, unix socket today, "named pipe someday" in
the comments) so it's *possible*, but measure windows cold-start before deciding
it's worth porting at all.

## suggested order

1. `cargo build` for the windows target, split the manifest, clear the cfg errors
2. `Capturer` impl, shm-only, verified on mixed-DPI multi-monitor
3. picker windowing, reusing render/geom/stitch
4. recording, if wanted
5. daemon, only if cold-start measurement justifies it

stop after 2 and you have a working `yip -o shot.png` / `yip -c` on windows,
which is most of the tool's value. 3 gets you the interactive region pick. 4 and
5 are separable follow-ons.
